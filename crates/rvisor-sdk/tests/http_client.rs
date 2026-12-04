#![forbid(unsafe_code)]

mod common;
use common::{JsonValue, parse_json};

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_sdk::{
    Client, ClientConfig, CreateSandboxRequest, Error, ExecRequest, ExitReason, ForkRequest, JobId,
    JobTier, PreemptionOutcome, SnapshotMode, SnapshotRequest, TerminateOutcome, WaitOptions,
};

#[derive(Clone, Debug)]
struct CapturedRequest {
    method: String,
    target: String,
    headers: BTreeMap<String, String>,
    body: String,
}

type Handler = Arc<dyn Fn(&CapturedRequest, usize) -> Vec<u8> + Send + Sync>;

struct MockServer {
    addr: SocketAddr,
    accepted: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockServer {
    fn start(keep_alive: bool, handler: Handler) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));

        let acc = Arc::clone(&accepted);
        let reqs = Arc::clone(&requests);
        let stop = Arc::clone(&shutdown);

        let handle = thread::spawn(move || {
            let mut conns = Vec::new();
            for incoming in listener.incoming() {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let Ok(stream) = incoming else { break };
                let conn_idx = acc.fetch_add(1, Ordering::SeqCst);
                let h = Arc::clone(&handler);
                let r = Arc::clone(&reqs);
                let s = Arc::clone(&stop);
                conns.push(thread::spawn(move || {
                    let _ = stream.set_nodelay(true);
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                    let mut reader = BufReader::new(stream);
                    let mut req_idx_on_conn = 0usize;
                    while !s.load(Ordering::Acquire) {
                        let Some(cap) = read_request(&mut reader, &s) else {
                            break;
                        };
                        let close_hdr = cap
                            .headers
                            .get("connection")
                            .is_some_and(|v| v.to_ascii_lowercase().contains("close"));
                        r.lock().unwrap().push(cap.clone());
                        let raw_resp = h(&cap, conn_idx * 1000 + req_idx_on_conn);
                        req_idx_on_conn += 1;
                        if raw_resp.is_empty() {
                            break;
                        }
                        let resp_closes = raw_resp.starts_with(b"HTTP/1.0 ")
                            || raw_resp
                                .windows(b"Connection: close".len())
                                .any(|w| w.eq_ignore_ascii_case(b"Connection: close"));
                        if reader.get_mut().write_all(&raw_resp).is_err() {
                            break;
                        }
                        if !keep_alive || close_hdr || resp_closes {
                            break;
                        }
                    }
                }));
            }
            for c in conns {
                let _ = c.join();
            }
        });

        Self {
            addr,
            accepted,
            requests,
            shutdown,
            handle: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn accepted_connections(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }

    fn captured_requests(&self) -> Vec<CapturedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_request(reader: &mut BufReader<TcpStream>, stop: &AtomicBool) -> Option<CapturedRequest> {
    let mut line = String::new();
    loop {
        if stop.load(Ordering::Acquire) {
            return None;
        }
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return None,
            Ok(_) => break,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => return None,
        }
    }
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();

    let mut headers = BTreeMap::new();
    let mut content_length = 0usize;
    loop {
        line.clear();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_owned();
            if key == "content-length" {
                content_length = val.parse::<usize>().unwrap_or(0);
            }
            headers.insert(key, val);
        }
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).ok()?;
    }

    Some(CapturedRequest {
        method,
        target,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

fn http_json(status: &str, body: &str, keep_alive: bool) -> Vec<u8> {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: {conn}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn http_text(status: &str, body: &str, keep_alive: bool) -> Vec<u8> {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: {conn}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

#[test]
fn full_api_v1_contract_and_keep_alive_reuse() {
    let poll_count = Arc::new(AtomicUsize::new(0));
    let poll_bg = Arc::clone(&poll_count);

    let server = MockServer::start(
        true,
        Arc::new(
            move |req, _| match (req.method.as_str(), req.target.as_str()) {
                ("GET", "/healthz") => http_json("200 OK", r#"{"status":"ok"}"#, true),
                ("POST", "/v1/sandboxes?wait=false") => {
                    assert_eq!(
                        req.headers.get("authorization").map(String::as_str),
                        Some("Bearer test-key-123")
                    );
                    let parsed = parse_json(&req.body).unwrap();
                    assert_eq!(
                        parsed.get("request_id").and_then(JsonValue::as_str),
                        Some("0102030405060708090a0b0c0d0e0f10")
                    );
                    assert_eq!(
                        req.headers.get("idempotency-key").map(String::as_str),
                        Some("0102030405060708090a0b0c0d0e0f10")
                    );
                    assert_eq!(parsed.get("tier").and_then(JsonValue::as_str), Some("spot"));
                    assert_eq!(
                        parsed.get("preemption_outcome").and_then(JsonValue::as_str),
                        Some("stop")
                    );
                    assert_eq!(
                        parsed.get("cpu_millis").and_then(JsonValue::as_u64),
                        Some(500)
                    );
                    assert_eq!(
                        parsed.get("memory_mib").and_then(JsonValue::as_u64),
                        Some(128)
                    );
                    assert_eq!(
                        parsed.get("shape_class").and_then(JsonValue::as_u64),
                        Some(7)
                    );
                    assert_eq!(
                        parsed.get("wait_ready").and_then(JsonValue::as_bool),
                        Some(false)
                    );
                    http_json(
                        "201 Created",
                        r#"{"job_id":"job-000000000000001a","state":"running","worker_id":"worker-0000000000001","attempt":1,"epoch":1,"control_endpoint":"unix:///tmp/w1","tier":"spot","preemption_outcome":"stop"}"#,
                        true,
                    )
                }
                ("GET", "/v1/sandboxes/job-000000000000001a") => {
                    let n = poll_bg.fetch_add(1, Ordering::SeqCst);
                    if n < 2 {
                        http_json(
                            "200 OK",
                            r#"{"job_id":"job-000000000000001a","state":"running","worker_id":"worker-0000000000001","attempt":1,"epoch":1}"#,
                            true,
                        )
                    } else {
                        http_json(
                            "200 OK",
                            r#"{"job_id":"job-000000000000001a","state":"exited","worker_id":"worker-0000000000001","attempt":1,"epoch":1,"exit":{"reason":"exited","exit_code":0,"exited_at_unix_ms":1700000000000,"exit_count":1}}"#,
                            true,
                        )
                    }
                }
                ("GET", "/v1/sandboxes") => http_json(
                    "200 OK",
                    r#"{"sandboxes":[{"job_id":"job-000000000000001a","state":"running","worker_id":"worker-0000000000001"}]}"#,
                    true,
                ),
                ("GET", "/v1/workers") => http_json(
                    "200 OK",
                    r#"{"workers":[{"worker_id":"worker-0000000000001","state":"ready","endpoint":"127.0.0.1:9000","arch":"x86_64","reclaimable":false,"active_jobs":1}]}"#,
                    true,
                ),
                ("POST", "/v1/sandboxes/job-000000000000001a/terminate") => {
                    let parsed = parse_json(&req.body).unwrap();
                    assert_eq!(
                        parsed.get("grace_ms").and_then(JsonValue::as_u64),
                        Some(5000)
                    );
                    http_json(
                        "200 OK",
                        r#"{"job_id":"job-000000000000001a","status":"delivered"}"#,
                        true,
                    )
                }
                ("POST", "/v1/sandboxes/job-000000000000001a/exec") => http_json(
                    "200 OK",
                    r#"{"exit_code":0,"stdout":"hi 🚀\n","stderr":"","snapshot_id":"snap-1"}"#,
                    true,
                ),
                ("POST", "/v1/sandboxes/job-000000000000001a/snapshot") => http_json(
                    "200 OK",
                    r#"{"snapshot_id":"snap-2","manifest_digest":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#,
                    true,
                ),
                ("POST", "/v1/sandboxes/job-000000000000001a/fork") => http_json(
                    "201 Created",
                    r#"{"job_id":"job-000000000000001b","state":"running","worker_id":"worker-0000000000001","attempt":1,"epoch":1,"tier":"on-demand","preemption_outcome":"move"}"#,
                    true,
                ),
                ("GET", "/v1/sandboxes/job-00000000000000z7") => http_json(
                    "404 Not Found",
                    r#"{"error":"not_found","message":"sandbox 0:999 does not exist"}"#,
                    true,
                ),
                ("POST", "/v1/sandboxes/job-00000000000000z7/exec") => http_json(
                    "501 Not Implemented",
                    r#"{"error":"not_implemented","message":"exec requires M2"}"#,
                    true,
                ),
                _ => http_json(
                    "500 Internal Server Error",
                    r#"{"error":"boom","message":"unexpected route"}"#,
                    true,
                ),
            },
        ),
    );

    let cfg = ClientConfig::new(server.url()).with_api_key("test-key-123");
    let client = Client::new(cfg).unwrap();

    assert!(client.health().unwrap().is_ok());

    let create_req = CreateSandboxRequest::new()
        .with_request_id([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16])
        .with_image("demo/spinloop")
        .with_spec_digest([0xaa; 32])
        .with_image_digest([0xbb; 32])
        .with_tier(JobTier::Spot)
        .with_preemption_outcome(PreemptionOutcome::Stop)
        .with_cpu_millis(500)
        .with_memory_mib(128)
        .with_shape_class(7)
        .with_deadline_unix_ms(1_800_000_000_000)
        .with_wait_ready(false);
    let created = client.create_sandbox(&create_req).unwrap();
    assert_eq!(created.job_id, JobId::new(0, 42));
    assert_eq!(created.tier, Some(JobTier::Spot));
    assert_eq!(created.preemption_outcome, Some(PreemptionOutcome::Stop));

    let list = client.list_sandboxes().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].job_id, JobId::new(0, 42));

    let workers = client.admin().list_workers().unwrap();
    assert_eq!(workers.len(), 1);
    assert_eq!(workers[0].worker_id, 1);
    assert_eq!(workers[0].reclaimable, Some(false));

    let term = client
        .terminate_sandbox(JobId::new(0, 42), Some(5000))
        .unwrap();
    assert_eq!(term.status, TerminateOutcome::Delivered);

    let exited = client
        .wait_for_exit(
            JobId::new(0, 42),
            WaitOptions::new()
                .with_poll_interval(Duration::from_millis(5))
                .with_timeout(Duration::from_secs(2)),
        )
        .unwrap();
    let exit = exited.exit.expect("exit record");
    assert_eq!(exit.reason, ExitReason::Exited);
    assert_eq!(exit.exit_code, 0);
    assert_eq!(exit.exit_count, 1);

    let exec_resp = client
        .exec_sandbox(
            JobId::new(0, 42),
            &ExecRequest::new(["echo", "hi"])
                .with_env("FOO", "bar")
                .with_workdir("/work")
                .with_timeout_ms(1000)
                .with_snapshot(true),
        )
        .unwrap();
    assert_eq!(exec_resp.exit_code, 0);
    assert_eq!(exec_resp.stdout, "hi 🚀\n");
    assert_eq!(exec_resp.snapshot_id.as_deref(), Some("snap-1"));

    let snap = client
        .snapshot_sandbox(
            JobId::new(0, 42),
            &SnapshotRequest::new(SnapshotMode::Template),
        )
        .unwrap();
    assert_eq!(snap.snapshot_id, "snap-2");

    let forked = client
        .fork_sandbox(JobId::new(0, 42), &ForkRequest::new())
        .unwrap();
    assert_eq!(forked.job_id, JobId::new(0, 43));

    let nf = client.get_sandbox(JobId::new(0, 999)).unwrap_err();
    assert!(nf.is_not_found());
    assert_eq!(nf.status_code(), Some(404));

    let ni = client
        .exec_sandbox(JobId::new(0, 999), &ExecRequest::new(["true"]))
        .unwrap_err();
    assert!(ni.is_not_implemented());
    assert_eq!(ni.status_code(), Some(501));

    // All sequential calls reused a single keep-alive TCP connection!
    assert_eq!(server.accepted_connections(), 1);
    assert!(server.captured_requests().len() >= 11);
}

#[test]
fn accepts_bare_json_arrays_and_json_responses() {
    let server = MockServer::start(
        true,
        Arc::new(|req, _| match (req.method.as_str(), req.target.as_str()) {
            ("GET", "/healthz") => http_text("200 OK", "ok\n", true),
            ("POST", "/v1/sandboxes") => http_json(
                "201 Created",
                r#"{"job_id":"job-0000000000000007","state":"running","worker_id":"worker-0000000000002"}"#,
                true,
            ),
            ("GET", "/v1/sandboxes/job-0000000000000007") => http_json(
                "200 OK",
                r#"{"job_id":"job-0000000000000007","state":"exited","exit":{"reason":"exited","exit_code":0,"exited_at_unix_ms":1000,"exit_count":1}}"#,
                true,
            ),
            ("GET", "/v1/sandboxes") => http_json(
                "200 OK",
                r#"[{"job_id":"job-0000000000000007","state":"exited"}]"#,
                true,
            ),
            ("GET", "/v1/workers") => http_json(
                "200 OK",
                r#"[{"worker_id":"worker-0000000000002","state":"ready"}]"#,
                true,
            ),
            ("POST", "/v1/sandboxes/job-0000000000000007/terminate") => http_json(
                "200 OK",
                r#"{"job_id":"job-0000000000000007","status":"already_exited"}"#,
                true,
            ),
            _ => http_text("404 Not Found", "not found\n", true),
        }),
    );

    let client = Client::connect(server.url()).unwrap();
    assert!(client.health().unwrap().is_ok());

    let sb = client.create_sandbox(&CreateSandboxRequest::new()).unwrap();
    assert_eq!(sb.job_id, JobId::new(0, 7));
    assert_eq!(sb.worker_id, Some(2));

    let handle = client.sandbox(JobId::new(0, 7));
    assert_eq!(handle.id(), JobId::new(0, 7));
    let got = handle.info().unwrap();
    assert_eq!(got.exit.as_ref().map(|e| e.exit_code), Some(0));
    assert_eq!(got.exit.as_ref().map(|e| e.exit_count), Some(1));

    assert_eq!(client.list_sandboxes().unwrap().len(), 1);
    assert_eq!(client.admin().list_workers().unwrap().len(), 1);

    let term = handle.terminate(None).unwrap();
    assert_eq!(term.status, TerminateOutcome::AlreadyExited);
}

#[test]
fn handles_chunked_encoding_interim_100_close_delimited_and_base_prefix() {
    let server = MockServer::start(
        true,
        Arc::new(|req, _| match req.target.as_str() {
            "/prefix/healthz" => {
                // 100 Continue followed by chunked response with chunk extension & trailer.
                let mut raw = Vec::new();
                raw.extend_from_slice(b"HTTP/1.1 100 Continue\r\n\r\n");
                raw.extend_from_slice(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n",
                );
                raw.extend_from_slice(b"7;ext=1\r\n{\"statu\r\n");
                raw.extend_from_slice(b"8\r\ns\":\"ok\"}\r\n");
                raw.extend_from_slice(b"0\r\nX-Trailer: done\r\n\r\n");
                raw
            }
            "/prefix/v1/sandboxes" => {
                // HTTP/1.0 close-delimited body without Content-Length.
                b"HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"sandboxes\":[]}"
                    .to_vec()
            }
            _ => http_json("404 Not Found", r#"{"error":"not_found"}"#, false),
        }),
    );

    let client = Client::connect(format!("{}/prefix/", server.url())).unwrap();
    assert!(client.health().unwrap().is_ok());
    assert!(client.list_sandboxes().unwrap().is_empty());
    // Follow-up request still succeeds even though close-delimited HTTP/1.0 closed the socket.
    assert!(client.health().unwrap().is_ok());
}

#[test]
fn recovers_transparently_when_server_closes_idle_keep_alive_socket() {
    // Server closes connection immediately after replying to request 1 despite saying keep-alive.
    let server = MockServer::start(
        false,
        Arc::new(|_, _| http_json("200 OK", r#"{"status":"ok"}"#, true)),
    );

    let client = Client::connect(server.url()).unwrap();
    assert!(client.health().unwrap().is_ok());
    // Give server a moment to close socket so pooled stream is stale.
    thread::sleep(Duration::from_millis(20));
    assert!(client.health().unwrap().is_ok());
    assert_eq!(server.accepted_connections(), 2);
}

#[test]
fn post_is_retried_after_a_reused_socket_drops_only_with_an_idempotency_key() {
    let execs = Arc::new(AtomicUsize::new(0));
    let creates = Arc::new(AtomicUsize::new(0));
    let (seen_execs, seen_creates) = (Arc::clone(&execs), Arc::clone(&creates));
    let server = MockServer::start(
        true,
        Arc::new(move |req, _| {
            if req.target.ends_with("/exec") {
                if seen_execs.fetch_add(1, Ordering::SeqCst) == 1 {
                    return Vec::new();
                }
                return http_json("200 OK", r#"{"exit_code":0,"stdout":"","stderr":""}"#, true);
            }
            if req.target == "/v1/sandboxes?wait=false" {
                if seen_creates.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Vec::new();
                }
                return http_json(
                    "201 Created",
                    r#"{"job_id":"job-0000000000000001","state":"running"}"#,
                    true,
                );
            }
            http_json("200 OK", r#"{"status":"ok"}"#, true)
        }),
    );

    let client = Client::connect(server.url()).unwrap();
    let exec = || client.exec_sandbox(JobId::new(0, 1), &ExecRequest::new(["true"]));
    assert!(client.health().unwrap().is_ok());
    assert_eq!(exec().unwrap().exit_code, 0);
    assert!(exec().unwrap_err().is_transport());
    assert_eq!(execs.load(Ordering::SeqCst), 2);
    assert_eq!(server.accepted_connections(), 1);

    assert!(client.health().unwrap().is_ok());
    let create = CreateSandboxRequest::new().with_wait_ready(false);
    assert_eq!(
        client.create_sandbox(&create).unwrap().job_id,
        JobId::new(0, 1)
    );
    assert_eq!(creates.load(Ordering::SeqCst), 2);
    assert_eq!(server.accepted_connections(), 3);
}

#[test]
fn wait_for_exit_times_out_and_malformed_http_is_rejected() {
    let server = MockServer::start(
        true,
        Arc::new(|req, _| match req.target.as_str() {
            "/v1/sandboxes/job-0000000000000001" => http_json(
                "200 OK",
                r#"{"job_id":"job-0000000000000001","state":"running"}"#,
                true,
            ),
            "/healthz" => {
                // Conflicting Content-Length headers.
                b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 10\r\nConnection: close\r\n\r\nhello"
                    .to_vec()
            }
            "/v1/workers" => {
                // Truncated Content-Length body.
                b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nshort".to_vec()
            }
            "/v1/sandboxes" => b"GARBAGE NOT HTTP\r\n\r\n".to_vec(),
            _ => http_json(
                "400 Bad Request",
                r#"{"error":"bad_request","message":"invalid payload"}"#,
                true,
            ),
        }),
    );

    let client = Client::new(ClientConfig::new(server.url()).with_keep_alive(false)).unwrap();
    let timeout_err = client
        .wait_for_exit(
            JobId::new(0, 1),
            WaitOptions::new()
                .with_poll_interval(Duration::from_millis(10))
                .with_timeout(Duration::from_millis(40)),
        )
        .unwrap_err();
    assert!(timeout_err.is_timeout());

    assert!(matches!(client.health(), Err(Error::Protocol(_))));
    assert!(matches!(
        client.admin().list_workers(),
        Err(Error::Protocol(_))
    ));
    assert!(matches!(client.list_sandboxes(), Err(Error::Protocol(_))));

    let status_err = client
        .terminate_sandbox(JobId::new(0, 5), None)
        .unwrap_err();
    assert_eq!(status_err.status_code(), Some(400));
    assert!(matches!(
        status_err,
        Error::HttpStatus {
            status: 400,
            error: Some(ref code),
            ..
        } if code == "bad_request"
    ));

    // Connection refused on an unbound ephemeral port produces Transport error.
    let closed_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_addr = closed_listener.local_addr().unwrap();
    drop(closed_listener);
    let dead_client = Client::connect(format!("http://{closed_addr}")).unwrap();
    assert!(dead_client.health().unwrap_err().is_transport());
}

#[test]
fn rejects_malformed_chunked_responses() {
    let server = MockServer::start(
        false,
        Arc::new(|req, _| match req.target.as_str() {
            "/healthz" => {
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\nZZZ\r\n"
                    .to_vec()
            }
            "/v1/sandboxes" => {
                // Missing CRLF after chunk payload.
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n2\r\nhiXX0\r\n\r\n"
                    .to_vec()
            }
            _ => {
                // Truncated before terminating 0-chunk.
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\ntest\r\n"
                    .to_vec()
            }
        }),
    );

    let client = Client::connect(server.url()).unwrap();
    assert!(matches!(client.health(), Err(Error::Protocol(_))));
    assert!(matches!(client.list_sandboxes(), Err(Error::Protocol(_))));
    assert!(matches!(
        client.admin().list_workers(),
        Err(Error::Protocol(_))
    ));
}

#[test]
fn concurrent_client_threads_share_keep_alive_pool() {
    let server = MockServer::start(
        true,
        Arc::new(|_, _| http_json("200 OK", r#"{"status":"ok"}"#, true)),
    );
    let client = Arc::new(Client::connect(server.url()).unwrap());
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let c = Arc::clone(&client);
            thread::spawn(move || {
                for _ in 0..25 {
                    assert!(c.health().unwrap().is_ok());
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(server.captured_requests().len(), 100);
    // Bounded keep-alive pool reuses far fewer TCP connections than 100 requests.
    assert!(
        server.accepted_connections() <= 8,
        "expected <= 8 pooled TCP connections, got {}",
        server.accepted_connections()
    );
}

#[test]
fn rejects_unsupported_transfer_encodings_leading_plus_and_excessive_1xx() {
    let server = MockServer::start(
        false,
        Arc::new(|req, _| match req.target.as_str() {
            "/healthz" => {
                // Non-final gzip transfer coding must be rejected.
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\nConnection: close\r\n\r\n0\r\n\r\n"
                    .to_vec()
            }
            "/v1/sandboxes" => {
                // Duplicate Transfer-Encoding headers must be rejected.
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n0\r\n\r\n"
                    .to_vec()
            }
            "/v1/workers" => {
                // Leading '+' in Content-Length must be rejected.
                b"HTTP/1.1 200 OK\r\nContent-Length: +2\r\nConnection: close\r\n\r\n[]".to_vec()
            }
            "/v1/sandboxes/job-0000000000000001" => {
                // Leading '+' in chunk length must be rejected.
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n+2\r\n{}\r\n0\r\n\r\n"
                    .to_vec()
            }
            _ => {
                // Excessive interim 100 Continue responses (> 8) must fail cleanly.
                let mut raw = Vec::new();
                for _ in 0..10 {
                    raw.extend_from_slice(b"HTTP/1.1 100 Continue\r\n\r\n");
                }
                raw.extend_from_slice(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
                raw
            }
        }),
    );

    let client = Client::connect(server.url()).unwrap();
    assert!(matches!(client.health(), Err(Error::Protocol(_))));
    assert!(matches!(client.list_sandboxes(), Err(Error::Protocol(_))));
    assert!(matches!(
        client.admin().list_workers(),
        Err(Error::Protocol(_))
    ));
    assert!(matches!(
        client.get_sandbox(JobId::new(0, 1)),
        Err(Error::Protocol(_))
    ));
    assert!(matches!(
        client.get_sandbox(JobId::new(0, 2)),
        Err(Error::Protocol(_))
    ));
}

#[test]
fn handles_204_101_and_te_plus_cl_non_reuse() {
    let server = MockServer::start(
        true,
        Arc::new(|req, _| match req.target.as_str() {
            "/healthz" => {
                // Both Transfer-Encoding: chunked and Content-Length: response must decode
                // chunked AND force non-reuse (next call opens a fresh TCP connection).
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 999\r\nContent-Type: application/json\r\nConnection: keep-alive\r\n\r\nf\r\n{\"status\":\"ok\"}\r\n0\r\n\r\n"
                    .to_vec()
            }
            "/v1/sandboxes/job-000000000000006c" => {
                // 204 No Content must not hang waiting for Content-Length body.
                b"HTTP/1.1 204 No Content\r\nContent-Length: 100\r\nConnection: close\r\n\r\n"
                    .to_vec()
            }
            _ => {
                // 101 Switching Protocols must return immediately without reading until EOF.
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n"
                    .to_vec()
            }
        }),
    );

    let client = Client::connect(server.url()).unwrap();
    assert!(client.health().unwrap().is_ok());
    assert!(client.health().unwrap().is_ok());
    assert_eq!(server.accepted_connections(), 2);

    // 204 and 101 complete promptly (no read timeout) and return Api/Protocol errors as expected.
    let err204 = client.get_sandbox(JobId::new(0, 204)).unwrap_err();
    assert!(!matches!(err204, Error::Transport(_)));
    let err101 = client.get_sandbox(JobId::new(0, 101)).unwrap_err();
    assert_eq!(err101.status_code(), Some(101));
}

#[test]
fn inline_spec_create_serializes_image_argv_env_tty_and_parses_spec_digest() {
    let digest_hex = "ab".repeat(32);
    let digest_resp = digest_hex.clone();
    let seen_body = Arc::new(std::sync::Mutex::new(String::new()));
    let seen_body_srv = Arc::clone(&seen_body);
    let server = MockServer::start(
        true,
        Arc::new(move |req, _| {
            *seen_body_srv.lock().unwrap() = req.body.clone();
            let resp = format!(
                r#"{{"job_id":"job-0000000000000007","state":"running","image":"ubuntu","spec_digest":"{digest_resp}"}}"#
            );
            http_json("201 Created", &resp, true)
        }),
    );

    let client = Client::connect(server.url()).unwrap();
    let req = CreateSandboxRequest::new()
        .with_image("ubuntu")
        .with_argv(["/bin/bash", "-i"])
        .with_env_var("TERM", "xterm-256color")
        .with_tty(true)
        .with_wait_ready(true);
    let info = client.create_sandbox(&req).unwrap();
    assert_eq!(info.job_id, JobId::new(0, 7));
    assert_eq!(info.image.as_deref(), Some("ubuntu"));
    assert_eq!(info.spec_digest, Some([0xab; 32]));

    let body = seen_body.lock().unwrap().clone();
    assert!(body.contains(r#""image":"ubuntu""#), "body={body}");
    assert!(body.contains(r#""argv":["/bin/bash","-i"]"#), "body={body}");
    assert!(
        body.contains(r#""env":{"TERM":"xterm-256color"}"#),
        "body={body}"
    );
    assert!(body.contains(r#""tty":true"#), "body={body}");

    // Inline-spec fields cannot be combined with spec_digest or missing image.
    let bad_no_img = CreateSandboxRequest::new().with_tty(true);
    assert!(client.create_sandbox(&bad_no_img).is_err());
    let bad_both = CreateSandboxRequest::new()
        .with_image("ubuntu")
        .with_spec_digest([0x11; 32])
        .with_tty(true);
    assert!(client.create_sandbox(&bad_both).is_err());
}

#[test]
fn batch_tier_within_ms_serialization_validation_and_deadline_parsing() {
    use rvisor_sdk::SandboxInfo;

    // Non-batch tiers with `within_ms` are rejected client-side before any HTTP call.
    let dummy = Client::connect("http://127.0.0.1:1").unwrap();
    for tier in [JobTier::OnDemand, JobTier::Spot] {
        let req = CreateSandboxRequest::new()
            .with_tier(tier)
            .with_within_ms(60_000);
        assert!(
            matches!(dummy.create_sandbox(&req), Err(Error::InvalidInput(_))),
            "expected InvalidInput for tier {tier:?} with within_ms"
        );
    }

    let deadline = 1_700_000_060_000u64;
    let server = MockServer::start(
        true,
        Arc::new(
            move |req, idx| match (req.method.as_str(), req.target.as_str()) {
                ("POST", "/v1/sandboxes") if idx == 0 => {
                    let body = format!(
                        r#"{{"job_id":"job-0000000000000001","state":"pending","tier":"batch","batch_start_deadline_unix_ms":{deadline},"preemption_outcome":"move"}}"#
                    );
                    format!(
                    "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
                    body.len()
                )
                .into_bytes()
                }
                ("POST", "/v1/sandboxes") => {
                    let body = format!(
                        r#"{{"job_id":"job-0000000000000002","state":"pending","tier":"batch","batch_start_deadline_unix_ms":{deadline}}}"#
                    );
                    format!(
                    "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
                    body.len()
                )
                .into_bytes()
                }
                _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec(),
            },
        ),
    );

    let client = Client::connect(server.url()).unwrap();
    let batch_req = CreateSandboxRequest::new()
        .with_tier(JobTier::Batch)
        .with_within_ms(60_000);

    // JSON response parsing + roundtrip serialization.
    let created = client.create_sandbox(&batch_req).unwrap();
    assert_eq!(created.job_id, JobId::new(0, 1));
    assert_eq!(created.tier, Some(JobTier::Batch));
    assert_eq!(created.batch_start_deadline_unix_ms, Some(deadline));

    let roundtrip_json = SandboxInfo::from_json_str(&created.to_json_string()).unwrap();
    assert_eq!(roundtrip_json, created);
    assert!(
        created
            .to_json_string()
            .contains(&format!(r#""batch_start_deadline_unix_ms":{deadline}"#))
    );

    let created_two = client.create_sandbox(&batch_req).unwrap();
    assert_eq!(created_two.job_id, JobId::new(0, 2));
    assert_eq!(created_two.tier, Some(JobTier::Batch));
    assert_eq!(created_two.batch_start_deadline_unix_ms, Some(deadline));
    let json_text = created_two.to_json_string();
    assert!(json_text.contains(&format!(r#""batch_start_deadline_unix_ms":{deadline}"#)));
    assert_eq!(SandboxInfo::from_json_str(&json_text).unwrap(), created_two);

    // Verify wire request body carried `"tier":"batch"` and `"within_ms":60000`.
    let captured = server.captured_requests();
    assert_eq!(captured.len(), 2);
    let parsed = parse_json(&captured[0].body).unwrap();
    assert_eq!(
        parsed.get("tier").and_then(JsonValue::as_str),
        Some("batch")
    );
    assert_eq!(
        parsed.get("within_ms").and_then(JsonValue::as_u64),
        Some(60_000)
    );
}
