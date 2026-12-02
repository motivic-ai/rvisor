#![forbid(unsafe_code)]

//! Phase 2 (`#402`) Rust SDK snapshot lifecycle tests:
//! 1. `SandboxInfo::last_snapshot` parsing on `GET /v1/sandboxes/<id>`, `GET /v1/sandboxes`,
//!    JSON round-trip, and plain-text `key=value` format.
//! 2. `DELETE /v1/snapshots/<manifest_hex64>[?tenant_id=N]` via `Client::delete_snapshot` and
//!    `Client::delete_snapshot_for_tenant`, including JSON + plain-text responses, `404
//!    snapshot_not_found`, and strict client-side digest validation without hitting the network.
//! 3. Resuming a stopped sandbox without an explicit `manifest_digest` (`resume_sandbox(id, None)`
//!    and `resume_last_snapshot(id)`), omitting `manifest_digest` on the wire so the control plane
//!    defaults to `last_snapshot`.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_sdk::{
    ApiDeletedSnapshot, Client, ClientConfig, CreateSandboxRequest, Error, JobId, SandboxInfo,
    parse_digest, parse_json, validate_snapshot_manifest_digest,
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
fn sandbox_info_last_snapshot_json_list_and_kv() {
    let snap_hex = "aa".repeat(32);
    let snap_upper = "BB".repeat(32);
    let snap_lower = "bb".repeat(32);

    let snap_hex_c = snap_hex.clone();
    let snap_upper_c = snap_upper.clone();
    let srv = MockServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/v1/sandboxes/job-0000000000000001") => (
            200,
            "OK",
            "application/json",
            format!(
                r#"{{"job_id":"job-0000000000000001","state":"stopped","last_snapshot":"{snap_hex_c}"}}"#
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
            "text/plain",
            format!("job_id=job-0000000000000003\nstate=stopped\nlast_snapshot={snap_upper_c}\n"),
        ),
        ("GET", "/v1/sandboxes") => (
            200,
            "OK",
            "application/json",
            format!(
                r#"{{"sandboxes":[{{"job_id":"job-0000000000000001","state":"stopped","last_snapshot":"{snap_hex_c}"}},{{"job_id":"job-0000000000000002","state":"running","last_snapshot":null}}]}}"#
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
    assert_eq!(stopped.last_snapshot.as_deref(), Some(snap_hex.as_str()));

    // JSON round-trip preserves last_snapshot.
    let roundtrip = SandboxInfo::from_json_value(&stopped.to_json_value()).expect("roundtrip");
    assert_eq!(roundtrip.last_snapshot, stopped.last_snapshot);

    // KV round-trip preserves last_snapshot.
    let kv_roundtrip = SandboxInfo::from_kv_text(&stopped.to_kv_text()).expect("kv roundtrip");
    assert_eq!(kv_roundtrip.last_snapshot, stopped.last_snapshot);

    let running = client.get_sandbox(JobId::new(0, 2)).expect("get 0:2");
    assert_eq!(running.last_snapshot, None);

    let kv_stopped = client.get_sandbox(JobId::new(0, 3)).expect("get 0:3");
    assert_eq!(
        kv_stopped.last_snapshot.as_deref(),
        Some(snap_lower.as_str())
    );

    let listed = client.list_sandboxes().expect("list sandboxes");
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].last_snapshot.as_deref(), Some(snap_hex.as_str()));
    assert_eq!(listed[1].last_snapshot, None);

    // Invalid last_snapshot in JSON is rejected as Error::Protocol.
    let bad_val = parse_json(
        r#"{"job_id":"job-0000000000000009","state":"stopped","last_snapshot":"not-hex"}"#,
    )
    .expect("parse json");
    assert!(matches!(
        SandboxInfo::from_json_value(&bad_val),
        Err(Error::Protocol(_))
    ));
    let bad_type =
        parse_json(r#"{"job_id":"job-0000000000000009","state":"stopped","last_snapshot":123}"#)
            .expect("parse json");
    assert!(matches!(
        SandboxInfo::from_json_value(&bad_type),
        Err(Error::Protocol(_))
    ));
}

#[test]
fn delete_snapshot_success_tenant_id_plain_text_and_404() {
    let digest_a = "aa".repeat(32);
    let digest_b = "bb".repeat(32);
    let digest_c = "cc".repeat(32);
    let digest_missing = "dd".repeat(32);

    let da = digest_a.clone();
    let db = digest_b.clone();
    let dc = digest_c.clone();
    let dm = digest_missing.clone();

    let srv = MockServer::start(move |req| {
        if req.method != "DELETE" {
            return (
                405,
                "Method Not Allowed",
                "application/json",
                r#"{"error":"method_not_allowed"}"#.to_owned(),
            );
        }
        if req.path == format!("/v1/snapshots/{da}") {
            return (
                200,
                "OK",
                "application/json",
                format!(r#"{{"deleted":true,"manifest_digest":"{da}"}}"#),
            );
        }
        if req.path == format!("/v1/snapshots/{db}?tenant_id=42") {
            return (
                200,
                "OK",
                "application/json",
                format!(r#"{{"deleted":true,"manifest_digest":"{db}"}}"#),
            );
        }
        if req.path == format!("/v1/snapshots/{dc}") {
            return (200, "OK", "text/plain", format!("deleted {dc}\n"));
        }
        if req.path == format!("/v1/snapshots/{dm}") {
            return (
                404,
                "Not Found",
                "application/json",
                format!(
                    r#"{{"error":"snapshot_not_found","message":"snapshot manifest `{dm}` not found"}}"#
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

    // Uppercase hex input is normalized to lowercase on the wire.
    let res_a = client
        .delete_snapshot(&digest_a.to_ascii_uppercase())
        .expect("delete snapshot a");
    assert_eq!(
        res_a,
        ApiDeletedSnapshot {
            deleted: true,
            manifest_digest: digest_a.clone(),
        }
    );

    // Explicit tenant_id variant appends `?tenant_id=<u64>`.
    let res_b = client
        .delete_snapshot_for_tenant(&digest_b, 42)
        .expect("delete snapshot b for tenant 42");
    assert_eq!(
        res_b,
        ApiDeletedSnapshot {
            deleted: true,
            manifest_digest: digest_b.clone(),
        }
    );

    // Plain-text fallback `deleted <hex64>\n`.
    let res_c = client
        .delete_snapshot(&digest_c)
        .expect("delete snapshot c plain text");
    assert_eq!(
        res_c,
        ApiDeletedSnapshot {
            deleted: true,
            manifest_digest: digest_c.clone(),
        }
    );

    // 404 snapshot_not_found surfaces as Error::NotFound with path & message.
    let err = client
        .delete_snapshot(&digest_missing)
        .expect_err("missing snapshot should 404");
    match err {
        Error::NotFound { path, message } => {
            assert_eq!(path, format!("/v1/snapshots/{digest_missing}"));
            assert!(
                message.contains(&digest_missing),
                "unexpected 404 message: {message}"
            );
        }
        other => panic!("expected Error::NotFound, got {other:?}"),
    }

    let recorded = srv.recorded();
    assert_eq!(recorded.len(), 4);
    assert_eq!(recorded[0].method, "DELETE");
    assert_eq!(recorded[0].path, format!("/v1/snapshots/{digest_a}"));
    assert_eq!(
        recorded[1].path,
        format!("/v1/snapshots/{digest_b}?tenant_id=42")
    );
    assert_eq!(recorded[2].path, format!("/v1/snapshots/{digest_c}"));
    assert_eq!(recorded[3].path, format!("/v1/snapshots/{digest_missing}"));
}

#[test]
fn delete_snapshot_rejects_invalid_digests_without_hitting_network() {
    let srv = MockServer::start(|_| {
        (
            500,
            "Internal Server Error",
            "application/json",
            r#"{"error":"should_not_be_called"}"#.to_owned(),
        )
    });
    let client = srv.client();

    let zero = "00".repeat(32);
    let too_short = "aa".repeat(31);
    let too_long = "aa".repeat(33);
    let padded = format!(" {} ", "aa".repeat(32));
    let query_inject = format!("{}?tenant_id=1", "aa".repeat(32));
    let invalid_cases = [
        "",
        "not-a-digest",
        zero.as_str(),
        too_short.as_str(),
        too_long.as_str(),
        "../etc/passwd",
        "../../v1/sandboxes",
        "aa/bb",
        "aa\\bb",
        padded.as_str(),
        query_inject.as_str(),
    ];

    for bad in invalid_cases {
        assert!(
            matches!(
                validate_snapshot_manifest_digest(bad),
                Err(Error::InvalidInput(_))
            ),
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
        "client-side validation must reject invalid digests before sending HTTP requests"
    );
}

#[test]
fn resume_without_manifest_digest_defaults_to_last_snapshot() {
    let srv = MockServer::start(|req| {
        if req.method == "POST" && req.path == "/v1/sandboxes" {
            return (
                201,
                "Created",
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

    // 1. resume_sandbox(id, None) omits manifest_digest so API uses last_snapshot.
    let resumed1 = client
        .resume_sandbox(id, None)
        .expect("resume_sandbox None");
    assert_eq!(resumed1.job_id, id);
    assert_eq!(resumed1.state, "running");

    // 2. resume_last_snapshot(id) companion also omits manifest_digest.
    let resumed2 = client
        .resume_last_snapshot(id)
        .expect("resume_last_snapshot");
    assert_eq!(resumed2.job_id, id);

    // 3. Explicit manifest_digest is still forwarded when provided.
    let explicit_hex = "ee".repeat(32);
    let explicit_digest = parse_digest(&explicit_hex).expect("parse digest");
    let resumed3 = client
        .resume_sandbox(id, Some(explicit_digest))
        .expect("resume_sandbox Some");
    assert_eq!(resumed3.job_id, id);

    // 4. Direct CreateSandboxRequest::resume(id) omits manifest_digest.
    let req = CreateSandboxRequest::resume(id);
    let resumed4 = client.create_sandbox(&req).expect("create_sandbox resume");
    assert_eq!(resumed4.job_id, id);

    let recorded = srv.recorded();
    assert_eq!(recorded.len(), 4);

    for idx in [0usize, 1, 3] {
        let payload = parse_json(&recorded[idx].body).expect("parse request json");
        let obj = payload.as_object().expect("json object");
        assert_eq!(obj.get("mode").and_then(|v| v.as_str()), Some("resume"));
        assert_eq!(
            obj.get("job_id").and_then(|v| v.as_str()),
            Some("job-0000000000000007")
        );
        assert!(
            !obj.contains_key("manifest_digest"),
            "request {idx} must omit manifest_digest when resuming from last_snapshot: {}",
            recorded[idx].body
        );
    }

    let payload2 = parse_json(&recorded[2].body).expect("parse explicit request json");
    let obj2 = payload2.as_object().expect("json object");
    assert_eq!(obj2.get("mode").and_then(|v| v.as_str()), Some("resume"));
    assert_eq!(
        obj2.get("job_id").and_then(|v| v.as_str()),
        Some("job-0000000000000007")
    );
    assert_eq!(
        obj2.get("manifest_digest").and_then(|v| v.as_str()),
        Some(explicit_hex.as_str())
    );
}
