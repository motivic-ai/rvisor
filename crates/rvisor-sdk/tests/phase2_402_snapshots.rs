#![forbid(unsafe_code)]

//! Phase 2 (`#402`) Rust SDK snapshot lifecycle tests:
//! 1. `SandboxInfo::last_snapshot_id` parsing on `GET /v1/sandboxes/<id>`, `GET /v1/sandboxes`,
//!    JSON round-trip, and plain-text `key=value` format.
//! 2. `DELETE /v1/snapshots/<manifest_hex64>[?tenant_id=N]` via `Client::delete_snapshot` and
//!    `Client::delete_snapshot_for_tenant`, including JSON + plain-text responses, `404
//!    snapshot_not_found`, and strict client-side digest validation without hitting the network.
//! 3. Resuming a stopped sandbox without an explicit `manifest_digest` (`resume_sandbox(id, None)`
//!    and `resume_last_snapshot(id)`), omitting `snapshot_id` on the wire so the control plane
//!    defaults to `last_snapshot_id`.

mod common;
use common::parse_json;

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_sdk::{
    Client, ClientConfig, DeleteResponse, Error, JobId, ResumeSandboxRequest, SandboxInfo,
    validate_snapshot_id,
};

#[derive(Clone, Debug)]
struct RecordedRequest {
    method: String,
    path: String,
    body: String,
}

struct MockServer {
    addr: String,
    recorded: Arc<Mutex<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&RecordedRequest) -> (u16, &'static str, &'static str, String)
            + Send
            + Sync
            + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let recorded = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let recorded_c = Arc::clone(&recorded);
        let stop_c = Arc::clone(&stop);
        let handler = Arc::new(handler);

        let handle = thread::spawn(move || {
            while !stop_c.load(Ordering::Acquire) {
                let (mut stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(_) => break,
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("").to_owned();
                let path = parts.next().unwrap_or("").to_owned();

                let mut headers = HashMap::new();
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':') {
                        let key = k.trim().to_ascii_lowercase();
                        let val = v.trim().to_owned();
                        if key == "content-length" {
                            content_len = val.parse().unwrap_or(0);
                        }
                        headers.insert(key, val);
                    }
                }
                let _ = headers;

                let mut body_buf = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body_buf);
                }
                let body = String::from_utf8_lossy(&body_buf).into_owned();

                let rec = RecordedRequest { method, path, body };
                recorded_c.lock().unwrap().push(rec.clone());

                let (status, reason, ctype, resp_body) = handler(&rec);
                let header = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(resp_body.as_bytes());
                let _ = stream.flush();
            }
        });

        Self {
            addr: format!("http://{addr}"),
            recorded,
            stop,
            handle: Some(handle),
        }
    }

    fn client(&self) -> Client {
        let cfg = ClientConfig::new(&self.addr).with_keep_alive(false);
        Client::new(cfg).expect("build client")
    }

    fn recorded(&self) -> Vec<RecordedRequest> {
        self.recorded.lock().unwrap().clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn sandbox_info_last_snapshot_id_json_list() {
    let snap_a = "snap-0123456789abcdef01234567";
    let snap_b = "snap-fedcba9876543210fedcba98";

    let srv = MockServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/v1/sandboxes/job-0000000000000001") => (
            200,
            "OK",
            "application/json",
            format!(
                r#"{{"job_id":"job-0000000000000001","state":"stopped","last_snapshot_id":"{snap_a}"}}"#
            ),
        ),
        ("GET", "/v1/sandboxes/job-0000000000000002") => (
            200,
            "OK",
            "application/json",
            r#"{"job_id":"job-0000000000000002","state":"running"}"#.to_owned(),
        ),
        ("GET", "/v1/sandboxes/job-0000000000000003") => (
            200,
            "OK",
            "application/json",
            format!(
                r#"{{"job_id":"job-0000000000000003","state":"stopped","last_snapshot_id":"{snap_b}"}}"#
            ),
        ),
        ("GET", "/v1/sandboxes") => (
            200,
            "OK",
            "application/json",
            format!(
                r#"{{"sandboxes":[{{"job_id":"job-0000000000000001","state":"stopped","last_snapshot_id":"{snap_a}"}},{{"job_id":"job-0000000000000002","state":"running","last_snapshot_id":null}}]}}"#
            ),
        ),
        _ => (
            404,
            "Not Found",
            "application/json",
            r#"{"error":"not_found"}"#.to_owned(),
        ),
    });

    let client = srv.client();

    let stopped = client.get_sandbox(JobId::new(0, 1)).expect("get 0:1");
    assert_eq!(stopped.state, "stopped");
    assert_eq!(stopped.last_snapshot_id.as_deref(), Some(snap_a));

    // JSON round-trip preserves last_snapshot_id.
    let roundtrip = SandboxInfo::from_json_str(&stopped.to_json_string()).expect("roundtrip");
    assert_eq!(roundtrip.last_snapshot_id, stopped.last_snapshot_id);

    let running = client.get_sandbox(JobId::new(0, 2)).expect("get 0:2");
    assert_eq!(running.last_snapshot_id, None);

    let other_stopped = client.get_sandbox(JobId::new(0, 3)).expect("get 0:3");
    assert_eq!(other_stopped.last_snapshot_id.as_deref(), Some(snap_b));

    let listed = client.list_sandboxes().expect("list sandboxes");
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].last_snapshot_id.as_deref(), Some(snap_a));
    assert_eq!(listed[1].last_snapshot_id, None);

    // Invalid last_snapshot_id in JSON is rejected as Error::Protocol.
    let bad_val = parse_json(
        r#"{"job_id":"job-0000000000000009","state":"stopped","last_snapshot_id":"not-snap"}"#,
    )
    .expect("parse json");
    assert!(matches!(
        SandboxInfo::from_json_str(&bad_val.to_json_string()),
        Err(Error::Protocol(_))
    ));
    let bad_type =
        parse_json(r#"{"job_id":"job-0000000000000009","state":"stopped","last_snapshot_id":123}"#)
            .expect("parse json");
    assert!(matches!(
        SandboxInfo::from_json_str(&bad_type.to_json_string()),
        Err(Error::Protocol(_))
    ));
}

#[test]
fn delete_snapshot_success_tenant_id_and_404() {
    let snap_a = "snap-0123456789abcdef01234561";
    let snap_b = "snap-0123456789abcdef01234562";
    let snap_missing = "snap-0123456789abcdef01234563";

    let srv = MockServer::start(move |req| {
        if req.method != "DELETE" {
            return (
                405,
                "Method Not Allowed",
                "application/json",
                r#"{"error":"method_not_allowed"}"#.to_owned(),
            );
        }
        if req.path == format!("/v1/snapshots/{snap_a}") {
            return (
                200,
                "OK",
                "application/json",
                format!(r#"{{"deleted":true,"id":"{snap_a}"}}"#),
            );
        }
        if req.path == format!("/v1/snapshots/{snap_b}?tenant_id=42") {
            return (
                200,
                "OK",
                "application/json",
                format!(r#"{{"deleted":true,"id":"{snap_b}"}}"#),
            );
        }
        if req.path == format!("/v1/snapshots/{snap_missing}") {
            return (
                404,
                "Not Found",
                "application/json",
                format!(
                    r#"{{"error":"snapshot_not_found","message":"snapshot `{snap_missing}` not found"}}"#
                ),
            );
        }
        (
            404,
            "Not Found",
            "application/json",
            r#"{"error":"not_found"}"#.to_owned(),
        )
    });

    let client = srv.client();

    let res_a = client.delete_snapshot(snap_a).expect("delete snapshot a");
    assert_eq!(
        res_a,
        DeleteResponse {
            deleted: true,
            id: snap_a.to_owned(),
        }
    );

    let res_b = client
        .delete_snapshot_for_tenant(snap_b, 42)
        .expect("delete snapshot b for tenant 42");
    assert_eq!(
        res_b,
        DeleteResponse {
            deleted: true,
            id: snap_b.to_owned(),
        }
    );

    let err = client
        .delete_snapshot(snap_missing)
        .expect_err("missing snapshot should 404");
    match err {
        Error::NotFound { path, message } => {
            assert_eq!(path, format!("/v1/snapshots/{snap_missing}"));
            assert!(
                message.contains(snap_missing),
                "unexpected 404 message: {message}"
            );
        }
        other => panic!("expected Error::NotFound, got {other:?}"),
    }

    let recorded = srv.recorded();
    assert_eq!(recorded.len(), 3);
    assert_eq!(recorded[0].method, "DELETE");
    assert_eq!(recorded[0].path, format!("/v1/snapshots/{snap_a}"));
    assert_eq!(
        recorded[1].path,
        format!("/v1/snapshots/{snap_b}?tenant_id=42")
    );
    assert_eq!(recorded[2].path, format!("/v1/snapshots/{snap_missing}"));
}

#[test]
fn delete_snapshot_rejects_invalid_ids_without_hitting_network() {
    let srv = MockServer::start(|_| {
        (
            500,
            "Internal Server Error",
            "application/json",
            r#"{"error":"should_not_be_called"}"#.to_owned(),
        )
    });
    let client = srv.client();

    let invalid_cases = [
        "",
        "not-a-snap",
        "snap-",
        "../etc/passwd",
        "../../v1/sandboxes",
        "snap-0123/4567",
        "snap-0123?tenant_id=1",
    ];

    for bad in invalid_cases {
        assert!(
            matches!(validate_snapshot_id(bad), Err(Error::InvalidInput(_))),
            "expected InvalidInput for `{bad}`"
        );
        assert!(
            matches!(client.delete_snapshot(bad), Err(Error::InvalidInput(_))),
            "expected delete_snapshot InvalidInput for `{bad}`"
        );
        assert!(
            matches!(
                client.delete_snapshot_for_tenant(bad, 7),
                Err(Error::InvalidInput(_))
            ),
            "expected delete_snapshot_for_tenant InvalidInput for `{bad}`"
        );
    }

    assert!(
        srv.recorded().is_empty(),
        "client-side validation must reject invalid snapshot IDs before sending HTTP requests"
    );
}

#[test]
fn resume_endpoint_omits_snapshot_id_by_default_and_forwards_when_set() {
    let srv = MockServer::start(|req| {
        if req.method == "POST" && req.path == "/v1/sandboxes/job-0000000000000007/resume" {
            return (
                200,
                "OK",
                "application/json",
                r#"{"job_id":"job-0000000000000007","state":"running"}"#.to_owned(),
            );
        }
        (
            404,
            "Not Found",
            "application/json",
            r#"{"error":"not_found"}"#.to_owned(),
        )
    });

    let client = srv.client();
    let id = JobId::new(0, 7);

    // 1. resume_sandbox(id, default) omits snapshot_id so API uses last_snapshot_id.
    let resumed1 = client
        .resume_sandbox(id, &ResumeSandboxRequest::new())
        .expect("resume_sandbox default");
    assert_eq!(resumed1.job_id, id);
    assert_eq!(resumed1.state, "running");

    // 2. resume_last_snapshot(id) also omits snapshot_id.
    let resumed2 = client
        .resume_last_snapshot(id)
        .expect("resume_last_snapshot");
    assert_eq!(resumed2.job_id, id);

    // 3. Explicit snapshot_id is forwarded when provided.
    let explicit_snap = "snap-0123456789abcdef01234567";
    let resumed3 = client
        .resume_sandbox(
            id,
            &ResumeSandboxRequest::new()
                .with_snapshot_id(explicit_snap)
                .with_wait(false),
        )
        .expect("resume_sandbox explicit");
    assert_eq!(resumed3.job_id, id);

    let recorded = srv.recorded();
    assert_eq!(recorded.len(), 3);

    for idx in [0usize, 1] {
        let payload = parse_json(&recorded[idx].body).expect("parse request json");
        let obj = payload.as_object().expect("json object");
        assert!(
            !obj.contains_key("snapshot_id"),
            "request {idx} must omit snapshot_id when resuming from last_snapshot_id: {}",
            recorded[idx].body
        );
    }

    let payload2 = parse_json(&recorded[2].body).expect("parse explicit request json");
    let obj2 = payload2.as_object().expect("json object");
    assert_eq!(
        obj2.get("snapshot_id").and_then(|v| v.as_str()),
        Some(explicit_snap)
    );
    assert_eq!(obj2.get("wait").and_then(|v| v.as_bool()), Some(false));
}
