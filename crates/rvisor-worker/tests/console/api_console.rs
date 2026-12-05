use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, TenantQuotaMode, TenantRecord, TenantRegistry,
};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::console::{
    CONSOLE_RESIZE, CONSOLE_STDIN, CONSOLE_STDIN_EOF, put_console_frame,
};
use rvisor_protocol::{
    Attempt, ConsoleAttachRequest, ConsoleReadRequest, ConsoleStatus, ExitReason, HostArch, JobId,
    LeaderTerm, LeaseTerm, PlacementEpoch, PlacementRecord, TerminateRequest, TerminateStatus,
    WorkerMessage,
};

use crate::harness::{
    EPOCH, LEADER, LEASE, MIB, Seen, Stream, TempDir, WAIT, WORKER_ID, Worker, launcher, read_msg,
    setup, start_worker,
};

// ---------------------------------------------------------------------------
// Through the real API.
// ---------------------------------------------------------------------------

struct ApiStack {
    api: ApiServer,
    log: SharedShardLog,
    k1: String,
    k2: String,
}

fn api_stack(w: &Worker) -> ApiStack {
    api_stack_with_key(w, None)
}

fn api_stack_with_key(w: &Worker, peer_key: Option<&[u8]>) -> ApiStack {
    api_stack_on(
        w,
        SharedShardLog::new(ShardLog::in_memory(0, LEADER)),
        peer_key,
    )
}

fn api_stack_on(w: &Worker, log: SharedShardLog, peer_key: Option<&[u8]>) -> ApiStack {
    log.register_worker(WorkerSummary {
        worker_id: WORKER_ID,
        identity: "w".into(),
        spiffe_uri: String::new(),
        listen_addr: w.listen.to_string(),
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
    let tenants = TenantRegistry::new();
    for (id, name) in [(1, "t1"), (2, "t2")] {
        tenants
            .create_tenant(TenantRecord::new(id, name, TenantQuotaMode::HomeShard))
            .unwrap();
    }
    let k1 = tenants.issue_api_key(1, "k1").unwrap().plaintext_key;
    let k2 = tenants.issue_api_key(2, "k2").unwrap().plaintext_key;
    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(log.clone()),
        )
        .with_tenants(tenants)
        .with_peer_key(peer_key.map(<[u8]>::to_vec)),
    )
    .unwrap();
    ApiStack { api, log, k1, k2 }
}

struct Http {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Http {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn read_head(s: &mut TcpStream) -> (u16, Vec<(String, String)>) {
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        assert_eq!(s.read(&mut b).unwrap(), 1, "EOF in head");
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

fn http(api: SocketAddr, method: &str, path: &str, key: &str) -> Http {
    let mut s = TcpStream::connect(api).unwrap();
    s.set_read_timeout(Some(WAIT)).unwrap();
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: t\r\nAuthorization: Bearer {key}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
    )
    .unwrap();
    let (status, headers) = read_head(&mut s);
    let mut body = Vec::new();
    s.read_to_end(&mut body).unwrap();
    Http {
        status,
        headers,
        body,
    }
}

fn api_attach(
    api: SocketAddr,
    job: JobId,
    query: &str,
    key: &str,
    early: &[u8],
) -> Result<Stream, u16> {
    let mut s = TcpStream::connect(api).unwrap();
    s.set_read_timeout(Some(WAIT)).unwrap();
    let mut req = format!(
        "GET /v1/sandboxes/{}/attach{query} HTTP/1.1\r\nHost: t\r\nAuthorization: Bearer {key}\r\nConnection: Upgrade\r\nUpgrade: rvisor-console/1\r\n\r\n",
        job)
    .into_bytes();
    req.extend_from_slice(early);
    s.write_all(&req).unwrap();
    match read_head(&mut s) {
        (101, _) => Ok(Stream { s, buf: Vec::new() }),
        (status, _) => Err(status),
    }
}

fn api_create(stack: &ApiStack, w: &mut Worker, key: &str) -> JobId {
    let c = http(stack.api.local_addr(), "POST", "/v1/sandboxes", key);
    assert_eq!(c.status, 201, "{}", String::from_utf8_lossy(&c.body));
    let body = String::from_utf8_lossy(&c.body);
    let rest = body
        .split_once(r#""job_id":""#)
        .unwrap_or_else(|| panic!("no job_id in {body}"))
        .1;
    let job: JobId = rest[..rest.find('"').unwrap()].parse().unwrap();
    w.spawn(job);
    stack
        .log
        .append_placement(
            LEADER,
            PlacementRecord::assigned(job, WORKER_ID, Attempt(1), EPOCH, 0, 0, 1_000),
        )
        .unwrap();
    job
}

#[test]
fn api_attach_and_output_through_the_real_worker() {
    let (_tmp, _cp, mut w) = setup("rvisor-console-api", "echo", 0, &[]);
    let stack = api_stack(&w);
    let api = stack.api.local_addr();
    let job = api_create(&stack, &mut w, &stack.k1);
    let path = |route: &str| format!("/v1/sandboxes/{}/{route}", job);

    let mut early = Vec::new();
    put_console_frame(&mut early, CONSOLE_STDIN, b"early\n");
    let mut c = api_attach(api, job, "?offset=0", &stack.k1, &early).expect("101");
    let mut seen = Seen::default();
    c.until_output(&mut seen, b"early\n");
    assert_eq!(seen.starts, [0]);
    assert_eq!(seen.output, b"hello$ early\n");

    let out = http(api, "GET", &format!("{}?offset=6", path("logs")), &stack.k1);
    assert_eq!(out.status, 200);
    assert_eq!(out.header("content-type"), Some("application/octet-stream"));
    assert_eq!(out.header("x-rvisor-output-offset"), Some("6"));
    assert_eq!(out.header("x-rvisor-output-next"), Some("13"));
    assert_eq!(out.body, b" early\n");

    let foreign = http(api, "GET", &format!("/v1/sandboxes/{}", job), &stack.k2);
    assert_eq!(foreign.status, 404);
    let r = http(api, "GET", &path("logs"), &stack.k2);
    assert_eq!((r.status, &r.body), (404, &foreign.body));
    assert_eq!(api_attach(api, job, "", &stack.k2, &[]).err(), Some(404));
    let unknown = http(
        api,
        "GET",
        "/v1/sandboxes/job-00000000000000z7/logs",
        &stack.k1,
    );
    assert_eq!(unknown.status, 404);

    c.send(CONSOLE_STDIN_EOF, &[]);
    let rest = c.drain_all();
    assert_eq!(rest.output, b"bye\n");
    assert_eq!(rest.exit, Some((ExitReason::Exited, 7)));
    assert_eq!(rest.after_exit, 0);
    w.wait_exit(job);

    let all = http(api, "GET", &path("logs"), &stack.k1);
    assert_eq!(all.status, 200);
    assert_eq!(all.body, b"hello$ early\nbye\n");
    assert_eq!(all.header("x-rvisor-output-offset"), Some("0"));
    assert_eq!(all.header("x-rvisor-output-next"), Some("17"));
    let replay = api_attach(api, job, "", &stack.k1, &[])
        .expect("attach after exit")
        .drain_all();
    assert_eq!(replay.output, b"hello$ early\nbye\n");
    assert_eq!(replay.exit, Some((ExitReason::Exited, 7)));
}

#[test]
fn api_kill_on_close_terminates_through_the_real_worker() {
    let (_tmp, _cp, mut w) = setup("rvisor-console-kill", "noread", 0, &[]);
    let stack = api_stack(&w);
    let api = stack.api.local_addr();

    let kept = api_create(&stack, &mut w, &stack.k1);
    let mut c = api_attach(api, kept, "?kill_on_close=0", &stack.k1, &[]).expect("101");
    let mut seen = Seen::default();
    c.until_output(&mut seen, b"ready\n");
    drop(c);

    let killed = api_create(&stack, &mut w, &stack.k1);
    let mut c = api_attach(api, killed, "?kill_on_close=1", &stack.k1, &[]).expect("101");
    let mut seen = Seen::default();
    c.until_output(&mut seen, b"ready\n");
    drop(c);
    let rec = w.wait_exit(killed);
    assert_eq!(rec.reason, ExitReason::Killed);

    let r = http(
        api,
        "GET",
        &format!("/v1/sandboxes/{}/logs", kept),
        &stack.k1,
    );
    assert_eq!((r.status, r.body.as_slice()), (200, &b"ready\n"[..]));
    let (_, reply) = w.rpc(WorkerMessage::TerminateRequest(TerminateRequest {
        leader_term: LEADER,
        lease_term: LEASE,
        job_id: kept,
        epoch: EPOCH,
        grace_ms: 1_000,
    }));
    assert!(
        matches!(reply, WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered)
    );
    w.wait_exit(kept);
}

// ---------------------------------------------------------------------------
// Peer authentication, a client that vanishes mid-paste, a busy worker.
// ---------------------------------------------------------------------------

const PEER_KEY: &[u8] = b"console-test-peer-key";

fn signed(key: &[u8], mut msg: WorkerMessage) -> WorkerMessage {
    let input = msg.peer_auth_input().unwrap();
    let tag = ring::hmac::sign(&ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key), &input);
    assert!(msg.set_peer_auth(tag.as_ref().try_into().unwrap()));
    msg
}

fn attach_msg(job_id: JobId, lease: LeaseTerm, epoch: PlacementEpoch) -> WorkerMessage {
    WorkerMessage::ConsoleAttachRequest(ConsoleAttachRequest {
        leader_term: LeaderTerm(u64::MAX),
        lease_term: lease,
        job_id,
        epoch,
        offset: 0,
        auth: [0; 32],
    })
}

fn status_of(reply: &WorkerMessage) -> ConsoleStatus {
    match reply {
        WorkerMessage::ConsoleAttachResponse(r) => r.status,
        WorkerMessage::ConsoleReadResponse(r) => r.status,
        other => panic!("expected a console reply, got {other:?}"),
    }
}

fn keyed_setup(prefix: &str, mode: &str) -> (TempDir, TcpListener, Worker) {
    let tmp = TempDir::new(prefix);
    let key_file = tmp.0.join("peer.key");
    fs::write(&key_file, [PEER_KEY, b"\n"].concat()).unwrap();
    let warden = launcher(&tmp.0, mode, 0);
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let w = start_worker(
        &tmp,
        &cp,
        &warden,
        &["--peer-key-file", key_file.to_str().unwrap()],
    );
    (tmp, cp, w)
}

#[test]
fn guessing_counters_without_the_peer_key_gets_nothing() {
    let (_tmp, _cp, mut w) = keyed_setup("rvisor-console-probe", "echo");
    let job = JobId::new(1, 3);
    for seq in 1..=3 {
        w.spawn(JobId::new(1, seq));
    }
    let mut tries = 0;
    for lease in 1..=8 {
        for epoch in 0..=3 {
            for seq in 0..=4 {
                let id = JobId::new(1, seq);
                let read = WorkerMessage::ConsoleReadRequest(ConsoleReadRequest {
                    leader_term: LeaderTerm(u64::MAX),
                    lease_term: LeaseTerm(lease),
                    job_id: id,
                    epoch: PlacementEpoch(epoch),
                    offset: 0,
                    max_len: 1 << 20,
                    auth: [0; 32],
                });
                for msg in [
                    attach_msg(id, LeaseTerm(lease), PlacementEpoch(epoch)),
                    read,
                ] {
                    let (_, reply) = w.rpc(msg);
                    assert_eq!(status_of(&reply), ConsoleStatus::NotFound);
                    if let WorkerMessage::ConsoleReadResponse(r) = reply {
                        assert!(r.data.is_empty());
                    }
                    tries += 1;
                }
            }
        }
    }
    assert_eq!(tries, 320);

    let (_, reply) = w.rpc(signed(b"wrong-key", attach_msg(job, LEASE, EPOCH)));
    assert_eq!(status_of(&reply), ConsoleStatus::NotFound);
    let good = signed(PEER_KEY, attach_msg(job, LEASE, EPOCH));
    let mut replayed = good.clone();
    if let WorkerMessage::ConsoleAttachRequest(m) = &mut replayed {
        m.job_id = JobId::new(1, 2);
    }
    let (_, reply) = w.rpc(replayed);
    assert_eq!(
        status_of(&reply),
        ConsoleStatus::NotFound,
        "a MAC verifies only its own request"
    );

    let (s, reply) = w.rpc(good);
    assert_eq!(status_of(&reply), ConsoleStatus::Ok);
    let mut c = Stream { s, buf: Vec::new() };
    let mut seen = Seen::default();
    c.until_output(&mut seen, b"hello$ ");
    c.send(CONSOLE_STDIN_EOF, &[]);
    assert_eq!(c.drain_all().exit, Some((ExitReason::Exited, 7)));
    w.wait_exit(job);
}

#[test]
fn api_with_the_peer_key_reaches_a_keyed_worker_and_a_wrong_key_does_not() {
    let (_tmp, _cp, mut w) = keyed_setup("rvisor-console-keyed-api", "echo");
    let stack = api_stack_with_key(&w, Some(PEER_KEY));
    let api = stack.api.local_addr();
    let job = api_create(&stack, &mut w, &stack.k1);
    let mut c = api_attach(api, job, "", &stack.k1, &[]).expect("101 with the right key");
    let mut seen = Seen::default();
    c.until_output(&mut seen, b"hello$ ");
    let out = http(
        api,
        "GET",
        &format!("/v1/sandboxes/{}/logs", job),
        &stack.k1,
    );
    assert_eq!((out.status, out.body.as_slice()), (200, &b"hello$ "[..]));

    for key in [None, Some(&b"not-the-worker-key"[..])] {
        let other = api_stack_on(&w, stack.log.clone(), key);
        let r = http(
            other.api.local_addr(),
            "GET",
            &format!("/v1/sandboxes/{}/logs", job),
            &other.k1,
        );
        assert_eq!(
            r.status,
            409,
            "{key:?}: {}",
            String::from_utf8_lossy(&r.body)
        );
        assert_eq!(
            api_attach(other.api.local_addr(), job, "", &other.k1, &[]).err(),
            Some(409),
            "{key:?}"
        );
    }
    c.send(CONSOLE_STDIN_EOF, &[]);
    assert_eq!(c.drain_all().exit, Some((ExitReason::Exited, 7)));
    w.wait_exit(job);
}

#[test]
fn kill_on_close_when_the_client_vanishes_mid_paste() {
    let (_tmp, _cp, mut w) = setup("rvisor-console-paste", "noread", 0, &[]);
    let stack = api_stack(&w);
    let api = stack.api.local_addr();
    let job = api_create(&stack, &mut w, &stack.k1);
    let mut c = api_attach(api, job, "?kill_on_close=1", &stack.k1, &[]).expect("101");
    let mut seen = Seen::default();
    c.until_output(&mut seen, b"ready\n");
    c.s.set_write_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let mut frame = Vec::new();
    put_console_frame(&mut frame, CONSOLE_STDIN, &[b'y'; 65536]);
    let mut sent = 0usize;
    while sent < 256 * MIB && c.s.write_all(&frame).is_ok() {
        sent += frame.len();
    }
    drop(c);

    let mut cp2 = w.cp.try_clone().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        while let Some((_, msg)) = read_msg(&mut cp2) {
            if let WorkerMessage::ExitReport(rep) = msg
                && rep.record.job_id == job
            {
                let _ = tx.send(rep.record.reason);
                return;
            }
        }
    });
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(8)).ok(),
        Some(ExitReason::Killed)
    );
}

#[test]
fn a_busy_worker_is_not_reported_as_too_old() {
    let (_tmp, _cp, mut w) = setup("rvisor-console-busy", "noread", 0, &[]);
    let stack = api_stack(&w);
    let api = stack.api.local_addr();
    let job = api_create(&stack, &mut w, &stack.k1);
    let path = format!("/v1/sandboxes/{}/logs", job);
    assert_eq!(http(api, "GET", &path, &stack.k1).status, 200);

    let idle: Vec<TcpStream> = (0..32)
        .map(|_| TcpStream::connect(w.listen).unwrap())
        .collect();
    thread::sleep(Duration::from_millis(200));
    let busy = http(api, "GET", &path, &stack.k1);
    assert_eq!(busy.status, 503, "{}", String::from_utf8_lossy(&busy.body));
    assert_eq!(api_attach(api, job, "", &stack.k1, &[]).err(), Some(503));
    drop(idle);

    let deadline = Instant::now() + WAIT;
    while http(api, "GET", &path, &stack.k1).status != 200 {
        assert!(Instant::now() < deadline, "worker never served again");
        thread::sleep(Duration::from_millis(100));
    }
}

fn find_resize_log(tmp: &TempDir) -> Option<String> {
    for entry in fs::read_dir(tmp.0.join("journal")).ok()?.flatten() {
        if entry.path().extension().is_some_and(|e| e == "resize")
            && let Ok(text) = fs::read_to_string(entry.path())
        {
            return Some(text);
        }
    }
    None
}

#[test]
fn console_resize_forwards_to_v3_warden_through_api() {
    let (tmp, _cp, mut w) = setup("rvisor-console-resize-v3", "resize_v3", 0, &[]);
    let stack = api_stack(&w);
    let api = stack.api.local_addr();
    let job = api_create(&stack, &mut w, &stack.k1);

    let mut c = api_attach(api, job, "", &stack.k1, &[]).expect("101");
    let mut seen = Seen::default();
    c.until_output(&mut seen, b"hello$ ");

    // Zero dimensions are ignored; valid resizes are forwarded in order.
    c.send(CONSOLE_RESIZE, &[0, 0, 0, 0]);
    c.send(CONSOLE_RESIZE, &[0, 0, 80, 0]);
    c.send(CONSOLE_RESIZE, &[40, 0, 120, 0]);

    let deadline = Instant::now() + WAIT;
    while find_resize_log(&tmp).as_deref() != Some("40x120\n") {
        assert!(
            Instant::now() < deadline,
            "v3 warden did not receive first ConsoleResize; log={:?}",
            find_resize_log(&tmp)
        );
        thread::sleep(Duration::from_millis(10));
    }

    c.send(CONSOLE_RESIZE, &[55, 0, 200, 0]);
    let deadline = Instant::now() + WAIT;
    while find_resize_log(&tmp).as_deref() != Some("40x120\n55x200\n") {
        assert!(
            Instant::now() < deadline,
            "v3 warden did not receive second ConsoleResize; log={:?}",
            find_resize_log(&tmp)
        );
        thread::sleep(Duration::from_millis(10));
    }

    c.send(CONSOLE_STDIN_EOF, &[]);
    assert_eq!(c.drain_all().exit, Some((ExitReason::Exited, 7)));
    w.wait_exit(job);
}
