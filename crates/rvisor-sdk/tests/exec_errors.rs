#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_sdk::{
    Client, ClientConfig, DEFAULT_EXEC_TIMEOUT_MS, Error, ExecRequest, ExecResponse, JobId,
    MAX_EXEC_TIMEOUT_MS, parse_json,
};

type ResponseFn = Box<dyn FnOnce(&str, &str, &str) -> Vec<u8> + Send>;

struct ScriptedServer {
    addr: SocketAddr,
    requests: Arc<AtomicUsize>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl ScriptedServer {
    fn start(replies: Vec<ResponseFn>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind scripted server");
        let addr = listener.local_addr().unwrap();
        let queue = Arc::new(Mutex::new(VecDeque::from(replies)));
        let requests = Arc::new(AtomicUsize::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));

        let q = Arc::clone(&queue);
        let reqs = Arc::clone(&requests);
        let stop = Arc::clone(&shutdown);

        let handle = thread::spawn(move || {
            let mut conns = Vec::new();
            for incoming in listener.incoming() {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let Ok(stream) = incoming else { break };
                let q = Arc::clone(&q);
                let reqs = Arc::clone(&reqs);
                let stop = Arc::clone(&stop);
                conns.push(thread::spawn(move || {
                    let _ = stream.set_nodelay(true);
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                    let mut reader = BufReader::new(stream);
                    while !stop.load(Ordering::Acquire) {
                        let Some((method, target, body)) = read_request(&mut reader, &stop) else {
                            break;
                        };
                        reqs.fetch_add(1, Ordering::SeqCst);
                        let next = q.lock().unwrap().pop_front();
                        let Some(reply_fn) = next else {
                            break;
                        };
                        let raw = reply_fn(&method, &target, &body);
                        if raw.is_empty() {
                            break;
                        }
                        if reader.get_mut().write_all(&raw).is_err() {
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
            requests,
            shutdown,
            handle: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn request_count(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

impl Drop for ScriptedServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_request(
    reader: &mut BufReader<TcpStream>,
    stop: &AtomicBool,
) -> Option<(String, String, String)> {
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return None,
            Ok(_) => break,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if stop.load(Ordering::Acquire) {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
    let mut parts = line.trim_end().split(' ');
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let mut content_length = 0usize;
    loop {
        let mut hdr = String::new();
        reader.read_line(&mut hdr).ok()?;
        let trimmed = hdr.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            content_length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).ok()?;
    }
    Some((method, target, String::from_utf8_lossy(&body).into_owned()))
}

fn http_reply_with_headers(
    status_line: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &str,
) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: keep-alive\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("\r\n");
    out.push_str(body);
    out.into_bytes()
}

fn http_reply(status_line: &str, content_type: &str, body: &str) -> Vec<u8> {
    http_reply_with_headers(status_line, content_type, &[], body)
}

fn json_reply(status_line: &'static str, body: String) -> ResponseFn {
    Box::new(move |_, _, _| http_reply(status_line, "application/json", &body))
}

fn json_reply_with_headers(
    status_line: &'static str,
    headers: Vec<(&'static str, &'static str)>,
    body: String,
) -> ResponseFn {
    Box::new(move |_, _, _| {
        http_reply_with_headers(status_line, "application/json", &headers, &body)
    })
}

#[test]
fn exec_error_mappings_prefer_error_code_and_preserve_api_fields() {
    let mut replies: Vec<ResponseFn> = Vec::new();
    // 408 exec_timeout with echoed timeout_ms
    replies.push(json_reply(
        "408 Request Timeout",
        r#"{"error":"exec_timeout","message":"command timed out","timeout_ms":450}"#.into(),
    ));
    // 408 exec_timeout plain text without timeout_ms
    replies.push(Box::new(|_, _, _| {
        http_reply(
            "408 Request Timeout",
            "text/plain",
            "error=exec_timeout\nmessage=timed out\n",
        )
    }));
    // 408 request_timeout stays HttpStatus (not a timeout variant)
    replies.push(json_reply(
        "408 Request Timeout",
        r#"{"error":"request_timeout","message":"slow body"}"#.into(),
    ));
    // 409 sandbox-not-running codes
    let not_running_codes = [
        "sandbox_exited",
        "sandbox_not_ready",
        "job_not_placed",
        "worker_job_not_found",
        "stale_placement",
        "not_running",
    ];
    for code in not_running_codes {
        replies.push(json_reply(
            "409 Conflict",
            format!(r#"{{"error":"{code}","message":"msg {code}"}}"#),
        ));
    }
    // 409 stale_term and exec_request_refused are fencing/replay conflicts, not SandboxNotRunning;
    // unknown/non-state conflicts also stay generic HttpStatus.
    let generic_409_bodies = [
        (
            r#"{"error":"stale_term","message":"stale leader or lease term"}"#,
            Some("stale_term"),
        ),
        (
            r#"{"error":"exec_request_refused","message":"duplicate exec request"}"#,
            Some("exec_request_refused"),
        ),
        (
            r#"{"error":"conflict","message":"generic"}"#,
            Some("conflict"),
        ),
        (
            r#"{"error":"no_console","message":"no console"}"#,
            Some("no_console"),
        ),
        (
            r#"{"error":"unknown_conflict","message":"unknown"}"#,
            Some("unknown_conflict"),
        ),
        (r#"{"message":"no code"}"#, None),
    ];
    for (body, _) in generic_409_bodies {
        replies.push(json_reply("409 Conflict", body.into()));
    }
    // 413 output/input limits on /exec (by code and by status fallback)
    for body in [
        r#"{"error":"exec_limit","message":"output too large"}"#,
        r#"{"error":"payload_too_large","message":"body too large"}"#,
        r#"{"error":"proxy_limit","message":"proxy limit"}"#,
        r#"{"message":"bare 413"}"#,
    ] {
        replies.push(json_reply("413 Content Too Large", body.into()));
    }
    // 422 exec_failed -> ExecFailed; 500 exec_failed -> generic HttpStatus
    replies.push(json_reply(
        "422 Unprocessable Content",
        r#"{"error":"exec_failed","message":"ENOENT"}"#.into(),
    ));
    replies.push(json_reply(
        "500 Internal Server Error",
        r#"{"error":"exec_failed","message":"internal errno"}"#.into(),
    ));
    // 503 exec_busy with and without Retry-After -> ExecBusy; other 503s -> generic HttpStatus
    replies.push(json_reply_with_headers(
        "503 Service Unavailable",
        vec![("Retry-After", "1")],
        r#"{"error":"exec_busy","message":"all slots full"}"#.into(),
    ));
    replies.push(json_reply_with_headers(
        "503 Service Unavailable",
        vec![("Retry-After", "0")],
        r#"{"error":"exec_busy","message":"retry now"}"#.into(),
    ));
    replies.push(json_reply(
        "503 Service Unavailable",
        r#"{"error":"exec_busy","message":"no header"}"#.into(),
    ));
    for bad_retry_after in [
        "-1",
        "+1",
        "1.5",
        "Wed, 21 Oct 2015 07:28:00 GMT",
        "abc",
        "²",
    ] {
        replies.push(json_reply_with_headers(
            "503 Service Unavailable",
            vec![("Retry-After", bad_retry_after)],
            r#"{"error":"exec_busy","message":"bad retry-after"}"#.into(),
        ));
    }
    for body in [
        r#"{"error":"worker_unavailable","message":"retry"}"#,
        r#"{"error":"service_unavailable","message":"shutting down"}"#,
        r#"{"message":"bare 503"}"#,
    ] {
        replies.push(json_reply("503 Service Unavailable", body.into()));
    }
    // Code-first dispatch beats status
    replies.push(json_reply(
        "500 Internal Server Error",
        r#"{"error":"exec_busy","message":"proxied busy"}"#.into(),
    ));
    // Existing 404, 501, and 502 mappings stay unchanged
    replies.push(json_reply(
        "404 Not Found",
        r#"{"error":"not_found","message":"missing"}"#.into(),
    ));
    replies.push(json_reply(
        "501 Not Implemented",
        r#"{"error":"not_implemented","message":"old warden"}"#.into(),
    ));
    replies.push(json_reply(
        "502 Bad Gateway",
        r#"{"error":"exec_no_reply","message":"unknown status"}"#.into(),
    ));

    let server = ScriptedServer::start(replies);
    let client = Client::connect(server.url()).unwrap();
    let id = JobId::new(0, 1);
    let req = ExecRequest::new(["/bin/true"]);

    // 408 exec_timeout with timeout_ms
    let err = client.exec_sandbox(id, &req).unwrap_err();
    assert!(err.is_timeout());
    assert_eq!(err.status_code(), Some(408));
    assert_eq!(err.error_code(), Some("exec_timeout"));
    assert_eq!(err.timeout_ms(), Some(450));
    assert!(matches!(
        err,
        Error::ExecTimeout {
            status: 408,
            timeout_ms: Some(450),
            ..
        }
    ));

    // 408 exec_timeout without timeout_ms
    let err = client.exec_sandbox(id, &req).unwrap_err();
    assert!(err.is_timeout());
    assert_eq!(err.status_code(), Some(408));
    assert_eq!(err.error_code(), Some("exec_timeout"));
    assert_eq!(err.timeout_ms(), None);

    // 408 request_timeout stays HttpStatus
    let err = client.exec_sandbox(id, &req).unwrap_err();
    assert!(!err.is_timeout());
    assert!(matches!(err, Error::HttpStatus { status: 408, .. }));

    // 409 sandbox-not-running codes
    for code in not_running_codes {
        let err = client.exec_sandbox(id, &req).unwrap_err();
        assert!(err.is_sandbox_not_running(), "code={code} err={err:?}");
        assert_eq!(err.status_code(), Some(409));
        assert_eq!(err.error_code(), Some(code));
    }

    // 409 stale_term, exec_request_refused, and unknown/other conflicts stay HttpStatus
    for (_, expected_code) in generic_409_bodies {
        let err = client.exec_sandbox(id, &req).unwrap_err();
        assert!(
            !err.is_sandbox_not_running(),
            "code={expected_code:?} err={err:?}"
        );
        assert!(matches!(err, Error::HttpStatus { status: 409, .. }));
        assert_eq!(err.error_code(), expected_code);
    }

    // 413 output/input limits on /exec
    for expected_code in [
        Some("exec_limit"),
        Some("payload_too_large"),
        Some("proxy_limit"),
        None,
    ] {
        let err = client.exec_sandbox(id, &req).unwrap_err();
        assert!(err.is_exec_limit(), "err={err:?}");
        assert_eq!(err.status_code(), Some(413));
        assert_eq!(err.error_code(), expected_code);
    }

    // 422 exec_failed
    let err = client.exec_sandbox(id, &req).unwrap_err();
    assert!(err.is_exec_failed());
    assert_eq!(err.status_code(), Some(422));
    assert_eq!(err.error_code(), Some("exec_failed"));

    // 500 exec_failed stays HttpStatus
    let err = client.exec_sandbox(id, &req).unwrap_err();
    assert!(!err.is_exec_failed());
    assert!(matches!(err, Error::HttpStatus { status: 500, .. }));

    // 503 exec_busy with Retry-After: 1 (and not retried)
    let before = server.request_count();
    let err = client.exec_sandbox(id, &req).unwrap_err();
    assert_eq!(server.request_count(), before + 1);
    assert!(err.is_exec_busy());
    assert_eq!(err.status_code(), Some(503));
    assert_eq!(err.error_code(), Some("exec_busy"));
    assert_eq!(err.retry_after_s(), Some(1));
    assert!(err.to_string().contains("retry_after_s=1"));

    // 503 exec_busy with Retry-After: 0
    let err = client.exec_sandbox(id, &req).unwrap_err();
    assert!(err.is_exec_busy());
    assert_eq!(err.retry_after_s(), Some(0));

    // 503 exec_busy without Retry-After
    let err = client.exec_sandbox(id, &req).unwrap_err();
    assert!(err.is_exec_busy());
    assert_eq!(err.retry_after_s(), None);

    // 503 exec_busy with invalid Retry-After values
    for _ in 0..6 {
        let err = client.exec_sandbox(id, &req).unwrap_err();
        assert!(err.is_exec_busy(), "err={err:?}");
        assert_eq!(err.retry_after_s(), None, "err={err:?}");
    }

    // Other 503s stay HttpStatus
    for _ in 0..3 {
        let err = client.exec_sandbox(id, &req).unwrap_err();
        assert!(!err.is_exec_busy());
        assert!(matches!(err, Error::HttpStatus { status: 503, .. }));
    }

    // Code-first dispatch
    let err = client.exec_sandbox(id, &req).unwrap_err();
    assert!(err.is_exec_busy());
    assert_eq!(err.status_code(), Some(500));
    assert_eq!(err.retry_after_s(), None);

    // 404, 501, 502
    assert!(client.exec_sandbox(id, &req).unwrap_err().is_not_found());
    assert!(
        client
            .exec_sandbox(id, &req)
            .unwrap_err()
            .is_not_implemented()
    );
    let err = client.exec_sandbox(id, &req).unwrap_err();
    assert!(matches!(err, Error::HttpStatus { status: 502, .. }));
}

#[test]
fn exec_limit_and_payload_too_large_scoping_and_non_413_codes() {
    let replies: Vec<ResponseFn> = vec![
        // Code-matched exec_limit with a non-413 status on /exec -> ExecLimit
        json_reply(
            "500 Internal Server Error",
            r#"{"error":"exec_limit","message":"limit via 500"}"#.into(),
        ),
        // Code-matched payload_too_large with a non-413 status on /exec -> ExecLimit
        json_reply(
            "400 Bad Request",
            r#"{"error":"payload_too_large","message":"too large via 400"}"#.into(),
        ),
        // exec_limit is exec-specific by name and stays code-matched on any route
        json_reply(
            "500 Internal Server Error",
            r#"{"error":"exec_limit","message":"limit on non-exec"}"#.into(),
        ),
        // 413 payload_too_large on a non-exec route stays generic HttpStatus
        json_reply(
            "413 Content Too Large",
            r#"{"error":"payload_too_large","message":"request body too large"}"#.into(),
        ),
        // Bare 413 on a non-exec route stays generic HttpStatus
        json_reply(
            "413 Content Too Large",
            r#"{"message":"bare 413 on health"}"#.into(),
        ),
    ];

    let server = ScriptedServer::start(replies);
    let client = Client::connect(server.url()).unwrap();
    let id = JobId::new(0, 1);
    let req = ExecRequest::new(["/bin/true"]);

    let err = client.exec_sandbox(id, &req).unwrap_err();
    assert!(err.is_exec_limit(), "err={err:?}");
    assert_eq!(err.status_code(), Some(500));
    assert_eq!(err.error_code(), Some("exec_limit"));

    let err = client.exec_sandbox(id, &req).unwrap_err();
    assert!(err.is_exec_limit(), "err={err:?}");
    assert_eq!(err.status_code(), Some(400));
    assert_eq!(err.error_code(), Some("payload_too_large"));

    let err = client.health().unwrap_err();
    assert!(err.is_exec_limit(), "err={err:?}");
    assert_eq!(err.status_code(), Some(500));
    assert_eq!(err.error_code(), Some("exec_limit"));

    let err = client.health().unwrap_err();
    assert!(!err.is_exec_limit(), "err={err:?}");
    assert!(matches!(err, Error::HttpStatus { status: 413, .. }));
    assert_eq!(err.error_code(), Some("payload_too_large"));

    let err = client.health().unwrap_err();
    assert!(!err.is_exec_limit(), "err={err:?}");
    assert!(matches!(err, Error::HttpStatus { status: 413, .. }));
    assert_eq!(err.error_code(), None);
}

#[test]
fn plain_text_and_json_timeout_ms_parsing_rejects_invalid_values() {
    let mut replies: Vec<ResponseFn> = Vec::new();
    // Plain-text valid ASCII digits
    replies.push(Box::new(|_, _, _| {
        http_reply(
            "408 Request Timeout",
            "text/plain",
            "error=exec_timeout\nmessage=timed out\ntimeout_ms=450\n",
        )
    }));
    // Plain-text non-ASCII / signed / fractional values must yield timeout_ms=None
    for bad in ["+450", "-5", "1.5", "²", "٢", "abc", ""] {
        let body = format!("error=exec_timeout\nmessage=timed out\ntimeout_ms={bad}\n");
        replies.push(Box::new(move |_, _, _| {
            http_reply("408 Request Timeout", "text/plain", &body)
        }));
    }
    // JSON error body with wrong-type timeout_ms -> timeout_ms=None
    for bad_json in ["true", "false", "-5", "1.5", r#""450""#, "null"] {
        replies.push(json_reply(
            "408 Request Timeout",
            format!(r#"{{"error":"exec_timeout","message":"timed out","timeout_ms":{bad_json}}}"#),
        ));
    }
    // JSON 200 body with wrong-type timeout_ms -> timeout_ms=None
    for bad_json in ["true", "false", "-5", "1.5", r#""450""#, "null"] {
        replies.push(json_reply(
            "200 OK",
            format!(r#"{{"exit_code":0,"stdout":"","stderr":"","timeout_ms":{bad_json}}}"#),
        ));
    }

    let server = ScriptedServer::start(replies);
    let client = Client::connect(server.url()).unwrap();
    let id = JobId::new(0, 1);
    let req = ExecRequest::new(["/bin/true"]);

    // Plain-text ASCII digits
    let err = client.exec_sandbox(id, &req).unwrap_err();
    assert!(err.is_timeout());
    assert_eq!(err.timeout_ms(), Some(450));

    // Plain-text invalid values
    for _ in 0..7 {
        let err = client.exec_sandbox(id, &req).unwrap_err();
        assert!(err.is_timeout(), "err={err:?}");
        assert_eq!(err.timeout_ms(), None, "err={err:?}");
    }

    // JSON 408 error body wrong types
    for _ in 0..6 {
        let err = client.exec_sandbox(id, &req).unwrap_err();
        assert!(err.is_timeout(), "err={err:?}");
        assert_eq!(err.timeout_ms(), None, "err={err:?}");
    }

    // JSON 200 body wrong types
    for _ in 0..6 {
        let resp = client.exec_sandbox(id, &req).unwrap();
        assert_eq!(resp.exit_code, 0);
        assert_eq!(resp.timeout_ms, None, "resp={resp:?}");
    }
}

#[test]
fn exec_timeout_ms_validation_happens_before_request_and_response_parses_optional_timeout_ms() {
    let replies: Vec<ResponseFn> = vec![
        json_reply(
            "200 OK",
            format!(
                r#"{{"exit_code":0,"stdout":"ok\n","stderr":"","timeout_ms":{DEFAULT_EXEC_TIMEOUT_MS}}}"#
            ),
        ),
        json_reply(
            "200 OK",
            r#"{"exit_code":0,"stdout":"","stderr":"","timeout_ms":1}"#.into(),
        ),
        json_reply(
            "200 OK",
            format!(
                r#"{{"exit_code":0,"stdout":"","stderr":"","timeout_ms":{MAX_EXEC_TIMEOUT_MS}}}"#
            ),
        ),
        // Older API omitting timeout_ms still parses.
        json_reply(
            "200 OK",
            r#"{"exit_code":0,"stdout":"legacy","stderr":""}"#.into(),
        ),
    ];
    let server = ScriptedServer::start(replies);
    let client = Client::connect(server.url()).unwrap();
    let id = JobId::new(0, 1);

    for bad in [0, MAX_EXEC_TIMEOUT_MS + 1, u64::MAX] {
        let err = client
            .exec_sandbox(id, &ExecRequest::new(["/bin/true"]).with_timeout_ms(bad))
            .unwrap_err();
        assert!(
            matches!(err, Error::InvalidInput(_)),
            "bad={bad} err={err:?}"
        );
    }
    assert_eq!(server.request_count(), 0);

    let r_default = client
        .exec_sandbox(id, &ExecRequest::new(["/bin/true"]))
        .unwrap();
    assert_eq!(r_default.timeout_ms, Some(DEFAULT_EXEC_TIMEOUT_MS));

    let r_min = client
        .exec_sandbox(id, &ExecRequest::new(["/bin/true"]).with_timeout_ms(1))
        .unwrap();
    assert_eq!(r_min.timeout_ms, Some(1));

    let r_max = client
        .exec_sandbox(
            id,
            &ExecRequest::new(["/bin/true"]).with_timeout_ms(MAX_EXEC_TIMEOUT_MS),
        )
        .unwrap();
    assert_eq!(r_max.timeout_ms, Some(MAX_EXEC_TIMEOUT_MS));

    let r_legacy = client
        .exec_sandbox(id, &ExecRequest::new(["/bin/true"]))
        .unwrap();
    assert_eq!(r_legacy.timeout_ms, None);
    assert_eq!(r_legacy.stdout, "legacy");

    // Round-trip ExecResponse JSON with and without timeout_ms.
    let parsed_with = ExecResponse::from_json_value(&r_min.to_json_value()).unwrap();
    assert_eq!(parsed_with.timeout_ms, Some(1));
    let parsed_without = ExecResponse::from_json_value(
        &parse_json(r#"{"exit_code":0,"stdout":"","stderr":""}"#).unwrap(),
    )
    .unwrap();
    assert_eq!(parsed_without.timeout_ms, None);
}

#[test]
fn exec_read_timeout_exceeds_client_default_and_restores_pooled_socket_timeout() {
    let replies: Vec<ResponseFn> = vec![
        Box::new(|_, _, _| {
            thread::sleep(Duration::from_millis(250));
            http_reply(
                "200 OK",
                "application/json",
                r#"{"exit_code":0,"stdout":"default","stderr":"","timeout_ms":60000}"#,
            )
        }),
        Box::new(|_, _, _| {
            thread::sleep(Duration::from_millis(250));
            http_reply(
                "200 OK",
                "application/json",
                r#"{"exit_code":0,"stdout":"explicit","stderr":"","timeout_ms":100}"#,
            )
        }),
        Box::new(|_, _, _| {
            thread::sleep(Duration::from_millis(250));
            http_reply(
                "200 OK",
                "application/json",
                r#"{"exit_code":0,"stdout":"snap","stderr":"","timeout_ms":100,"snapshot_id":"aa"}"#,
            )
        }),
        Box::new(|_, _, _| {
            thread::sleep(Duration::from_millis(250));
            http_reply("200 OK", "application/json", r#"{"status":"ok"}"#)
        }),
    ];
    let server = ScriptedServer::start(replies);
    let client = Client::new(
        ClientConfig::new(server.url()).with_request_timeout(Duration::from_millis(80)),
    )
    .unwrap();
    let id = JobId::new(0, 1);

    // Omitted, explicit, and snapshot exec calls all outlast the 80 ms client default read timeout.
    let r1 = client
        .exec_sandbox(id, &ExecRequest::new(["/bin/true"]))
        .unwrap();
    assert_eq!(r1.stdout, "default");
    assert_eq!(r1.timeout_ms, Some(60_000));

    let r2 = client
        .exec_sandbox(id, &ExecRequest::new(["/bin/true"]).with_timeout_ms(100))
        .unwrap();
    assert_eq!(r2.stdout, "explicit");
    assert_eq!(r2.timeout_ms, Some(100));

    let r3 = client
        .exec_sandbox(
            id,
            &ExecRequest::new(["/bin/true"])
                .with_timeout_ms(100)
                .with_snapshot(true),
        )
        .unwrap();
    assert_eq!(r3.stdout, "snap");
    assert_eq!(r3.snapshot_id.as_deref(), Some("aa"));

    // A subsequent non-exec call reusing the pooled connection must still honor the 80 ms timeout.
    let err = client.health().unwrap_err();
    match err {
        Error::Transport(io_err) => {
            assert!(
                matches!(io_err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock),
                "expected read timeout on health(), got {io_err:?}"
            );
        }
        other => panic!("expected Transport timeout on health(), got {other:?}"),
    }
}

#[test]
fn exec_is_never_retried_after_server_disconnect() {
    let replies: Vec<ResponseFn> = vec![
        Box::new(|_, _, _| Vec::new()),
        json_reply(
            "200 OK",
            r#"{"exit_code":0,"stdout":"should not run","stderr":""}"#.into(),
        ),
    ];
    let server = ScriptedServer::start(replies);
    let client = Client::connect(server.url()).unwrap();
    let err = client
        .exec_sandbox(JobId::new(0, 1), &ExecRequest::new(["/bin/true"]))
        .unwrap_err();
    assert!(err.is_transport(), "expected transport error, got {err:?}");
    assert_eq!(server.request_count(), 1);
}
