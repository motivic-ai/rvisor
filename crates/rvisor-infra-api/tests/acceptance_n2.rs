#![forbid(unsafe_code)]

//! Black-box acceptance tests for Package N2 (`rvisor-infra-api`).
//!
//! Launches `rvisor-infra-api` on an ephemeral port (`127.0.0.1:0`) with a
//! fresh temp state directory and exercises create ingest, idempotent retry,
//! and terminate routing. Do not weaken; remove `#[ignore]` once passing.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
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
        if let Ok(content) = fs::read_to_string(path) {
            let trimmed = content.trim();
            if let Ok(addr) = trimmed.parse::<SocketAddr>() {
                return addr;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!(
        "rvisor-infra-api did not write bound address to {} within {:?}",
        path.display(),
        timeout
    );
}

fn http_request(addr: SocketAddr, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect to rvisor-infra-api");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).expect("send HTTP request");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read HTTP response");
    let status = raw
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .expect("parse HTTP status code");
    let resp_body = raw
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_owned())
        .unwrap_or_default();
    (status, resp_body)
}

#[test]
#[ignore = "acceptance: G1 N2"]
fn n2_create_idempotent_retry_and_terminate_routing() {
    let tmp = TempDir::new("rvisor-n2");
    let state_dir = tmp.0.join("state");
    let addr_file = tmp.0.join("api.addr");
    fs::create_dir_all(&state_dir).unwrap();

    // Ephemeral placeholder scheduler endpoint for API startup.
    let sched_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let sched_addr = sched_listener.local_addr().unwrap();

    let _api = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-api"))
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--scheduler")
            .arg(sched_addr.to_string())
            .arg("--state-dir")
            .arg(&state_dir)
            .arg("--addr-file")
            .arg(&addr_file),
    );

    let api_addr = wait_for_addr_file(&addr_file, Duration::from_secs(3));

    let (health_status, _) = http_request(api_addr, "GET", "/healthz", "");
    assert_eq!(health_status, 200);

    let create_body = "request_id=0102030405060708090a0b0c0d0e0f10\nspec_digest=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nimage_digest=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n";
    let (status1, body1) = http_request(api_addr, "POST", "/v1/sandboxes", create_body);
    assert!(
        status1 == 200 || status1 == 201,
        "create failed: {status1} {body1}"
    );
    assert!(
        body1.contains("sandbox_id="),
        "expected log-assigned sandbox_id in response, got: {body1}"
    );

    // Idempotent retry with identical request_id must return the exact same sandbox_id.
    let (status2, body2) = http_request(api_addr, "POST", "/v1/sandboxes", create_body);
    assert!(status2 == 200 || status2 == 201);
    assert_eq!(body1.trim(), body2.trim());

    // Terminating a nonexistent sandbox must return 404.
    let (missing_status, _) =
        http_request(api_addr, "POST", "/v1/sandboxes/0:999999/terminate", "");
    assert_eq!(missing_status, 404);
}
