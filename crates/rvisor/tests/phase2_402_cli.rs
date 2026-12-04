#![forbid(unsafe_code)]

//! Live CLI integration tests for Issue #402 snapshot lifecycle surfaces:
//! 1. `rvisor get <ID>` (human + `--json`) displays `last_snapshot`.
//! 2. `rvisor resume <ID>` without `--manifest-digest` omits `manifest_digest` so the API defaults to `last_snapshot`.
//! 3. `rvisor snapshot delete <64-HEX> [--tenant-id N] [--json]` (`DELETE /v1/snapshots/<hex64>`),
//!    including uppercase normalization, plain-text response fallback, `404 snapshot_not_found` -> exit 3,
//!    and strict client-side digest validation without hitting the network (exit 2).

use rvisor::json::{JsonValue, parse_json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

fn rvisor_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rvisor")
}

#[derive(Debug, Clone)]
struct RecordedReq {
    method: String,
    path: String,
    body: String,
}

struct MockApiServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    recorded: Arc<Mutex<Vec<RecordedReq>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockApiServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        listener
            .set_nonblocking(true)
            .expect("set_nonblocking mock server");
        let addr = listener.local_addr().expect("local_addr");
        let stop = Arc::new(AtomicBool::new(false));
        let recorded = Arc::new(Mutex::new(Vec::new()));

        let stop_bg = Arc::clone(&stop);
        let rec_bg = Arc::clone(&recorded);
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        handle_conn(stream, &rec_bg);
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
            stop,
            recorded,
            handle: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn take_requests(&self) -> Vec<RecordedReq> {
        std::mem::take(&mut *self.recorded.lock().unwrap())
    }
}

impl Drop for MockApiServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_conn(mut stream: TcpStream, recorded: &Arc<Mutex<Vec<RecordedReq>>>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return;
    }
    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    let method = parts[0].to_string();
    let path = parts[1].to_string();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim();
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
        let _ = reader.read_exact(&mut body);
    }
    let body_str = String::from_utf8_lossy(&body).into_owned();
    recorded.lock().unwrap().push(RecordedReq {
        method: method.clone(),
        path: path.clone(),
        body: body_str,
    });

    let digest_a = "aa".repeat(32);
    let digest_b = "bb".repeat(32);
    let digest_c = "cc".repeat(32);
    let digest_missing = "dd".repeat(32);

    let (status, ctype, resp_body) = match (method.as_str(), path.as_str()) {
        ("GET", "/v1/sandboxes/job-0000000000000001") => (
            "200 OK",
            "application/json",
            format!(
                r#"{{"job_id":"job-0000000000000001","state":"stopped","last_snapshot":"{digest_a}"}}"#
            ),
        ),
        ("POST", "/v1/sandboxes") => (
            "201 Created",
            "application/json",
            format!(
                r#"{{"job_id":"job-0000000000000001","state":"running","attempt":2,"last_snapshot":"{digest_a}"}}"#
            ),
        ),
        ("DELETE", p) if p == format!("/v1/snapshots/{digest_a}") => (
            "200 OK",
            "application/json",
            format!(r#"{{"deleted":true,"manifest_digest":"{digest_a}"}}"#),
        ),
        ("DELETE", p) if p == format!("/v1/snapshots/{digest_b}?tenant_id=42") => (
            "200 OK",
            "application/json",
            format!(r#"{{"deleted":true,"manifest_digest":"{digest_b}"}}"#),
        ),
        ("DELETE", p) if p == format!("/v1/snapshots/{digest_c}") => {
            ("200 OK", "text/plain", format!("deleted {digest_c}\n"))
        }
        ("DELETE", p) if p == format!("/v1/snapshots/{digest_missing}") => (
            "404 Not Found",
            "application/json",
            format!(
                r#"{{"error":"snapshot_not_found","message":"snapshot `{digest_missing}` not found"}}"#
            ),
        ),
        _ => (
            "404 Not Found",
            "application/json",
            r#"{"error":"not_found","message":"unexpected route"}"#.to_string(),
        ),
    };

    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
        resp_body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

#[test]
fn cli_get_and_resume_surface_last_snapshot_and_default_resume() {
    let srv = MockApiServer::start();
    let url = srv.url();
    let digest_a = "aa".repeat(32);

    // Human `rvisor get` prints `last_snapshot: <hex64>`.
    let out_human = Command::new(rvisor_bin())
        .args(["--url", &url, "sandbox", "get", "job-0000000000000001"])
        .output()
        .expect("run get human");
    assert!(
        out_human.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out_human.stderr)
    );
    let human_stdout = String::from_utf8_lossy(&out_human.stdout);
    assert!(
        human_stdout.contains(&format!("last_snapshot: {digest_a}")),
        "stdout={human_stdout}"
    );

    // JSON `rvisor get --json` includes `"last_snapshot"`.
    let out_json = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "sandbox",
            "get",
            "job-0000000000000001",
            "--json",
        ])
        .output()
        .expect("run get --json");
    assert!(out_json.status.success());
    let val = parse_json(std::str::from_utf8(&out_json.stdout).unwrap().trim()).expect("json");
    assert_eq!(
        val.as_object()
            .unwrap()
            .get("last_snapshot")
            .and_then(JsonValue::as_str),
        Some(digest_a.as_str())
    );

    // `rvisor resume 0:1` omits `manifest_digest` so the API defaults to `last_snapshot`.
    let out_resume = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "sandbox",
            "resume",
            "job-0000000000000001",
            "--json",
        ])
        .output()
        .expect("run resume");
    assert!(
        out_resume.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out_resume.stderr)
    );
    let reqs = srv.take_requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs[2].method, "POST");
    assert_eq!(reqs[2].path, "/v1/sandboxes");
    let resume_body = parse_json(&reqs[2].body).expect("resume request json");
    let resume_obj = resume_body.as_object().unwrap();
    assert_eq!(
        resume_obj.get("mode").and_then(JsonValue::as_str),
        Some("resume")
    );
    assert_eq!(
        resume_obj.get("job_id").and_then(JsonValue::as_str),
        Some("job-0000000000000001")
    );
    assert!(
        resume_obj.get("manifest_digest").is_none(),
        "resume without --manifest-digest must omit manifest_digest: {:?}",
        reqs[2].body
    );
}

#[test]
fn cli_snapshot_delete_json_human_tenant_404_and_validation() {
    let srv = MockApiServer::start();
    let url = srv.url();
    let digest_a = "aa".repeat(32);
    let digest_b = "bb".repeat(32);
    let digest_c = "cc".repeat(32);
    let digest_missing = "dd".repeat(32);

    // Uppercase digest normalized to lowercase, JSON output.
    let out_a = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "snapshot",
            "rm",
            &digest_a.to_uppercase(),
            "--json",
        ])
        .output()
        .expect("run snapshot delete --json");
    assert!(
        out_a.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out_a.stderr)
    );
    let val_a = parse_json(std::str::from_utf8(&out_a.stdout).unwrap().trim()).expect("json");
    let obj_a = val_a.as_object().unwrap();
    assert_eq!(
        obj_a.get("deleted").and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        obj_a.get("manifest_digest").and_then(JsonValue::as_str),
        Some(digest_a.as_str())
    );

    // Plural alias + `--tenant-id 42` + human output.
    let out_b = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "snapshot",
            "rm",
            &digest_b,
            "--tenant-id",
            "42",
        ])
        .output()
        .expect("run snapshots rm --tenant-id");
    assert!(
        out_b.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out_b.stderr)
    );
    let b_stdout = String::from_utf8_lossy(&out_b.stdout);
    assert!(b_stdout.contains("deleted: true"), "stdout={b_stdout}");
    assert!(
        b_stdout.contains(&format!("manifest_digest: {digest_b}")),
        "stdout={b_stdout}"
    );

    // Plain-text fallback `deleted <hex64>\n`.
    let out_c = Command::new(rvisor_bin())
        .args(["--url", &url, "snapshot", "rm", &digest_c, "--json"])
        .output()
        .expect("run snapshot delete plain-text");
    assert!(out_c.status.success());
    let val_c = parse_json(std::str::from_utf8(&out_c.stdout).unwrap().trim()).expect("json");
    assert_eq!(
        val_c
            .as_object()
            .unwrap()
            .get("manifest_digest")
            .and_then(JsonValue::as_str),
        Some(digest_c.as_str())
    );

    // 404 snapshot_not_found -> exit code 3 (EXIT_NOT_FOUND).
    let out_404 = Command::new(rvisor_bin())
        .args(["--url", &url, "snapshot", "rm", &digest_missing])
        .output()
        .expect("run snapshot delete 404");
    assert_eq!(out_404.status.code(), Some(3));

    let reqs = srv.take_requests();
    assert_eq!(reqs.len(), 4);
    assert_eq!(reqs[0].method, "DELETE");
    assert_eq!(reqs[0].path, format!("/v1/snapshots/{digest_a}"));
    assert_eq!(
        reqs[1].path,
        format!("/v1/snapshots/{digest_b}?tenant_id=42")
    );
    assert_eq!(reqs[2].path, format!("/v1/snapshots/{digest_c}"));
    assert_eq!(reqs[3].path, format!("/v1/snapshots/{digest_missing}"));

    // Invalid digest fails client-side with exit code 2 (EXIT_USAGE) without hitting the network.
    let out_bad = Command::new(rvisor_bin())
        .args(["--url", &url, "snapshot", "rm", "not-hex"])
        .output()
        .expect("run snapshot delete bad digest");
    assert_eq!(out_bad.status.code(), Some(2));
    assert!(
        srv.take_requests().is_empty(),
        "invalid digest must not hit the network"
    );
}
