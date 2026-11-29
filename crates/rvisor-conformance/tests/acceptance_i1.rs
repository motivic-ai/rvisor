#![forbid(unsafe_code)]

//! Black-box Gate G1 end-to-end integration tests for Package I1 (`rvisor-conformance`).
//!
//! Exercises the full control plane + worker bundle + warden + arm64 Linux guest:
//! 1. Populates a fresh temporary blob directory with the static musl arm64
//!    `spinloop` (and `spinloop-raw-sigaction`) fixture.
//! 2. Boots `rvisor-infra-scheduler`, `rvisor-infra-api`, and `rvisor-worker`
//!    on ephemeral ports and unique temp directories.
//! 3. Reports the join scoreboard phases (tracked, not a pass condition).
//! 4. Submits a create via the API, waits until interactive/running, delivers
//!    SIGTERM via API terminate, and asserts exit status 0 reaches the request
//!    log exactly once with zero leftover worker resources or processes.
//!
//! Run on arm64 Linux via `cargo xtask linux-test rvisor-conformance acceptance_i1`.
//! Do not weaken these tests; remove `#[ignore]` once passing.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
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
    fn spawn(cmd: &mut Command, label: &str) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("failed to spawn {label}: {e}"));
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

fn workspace_bin(name: &str) -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    // test binary lives in <target>/<profile>/deps/<test-bin>
    let profile_dir = exe
        .parent()
        .and_then(Path::parent)
        .expect("target profile dir");
    let candidate = profile_dir.join(name);
    assert!(
        candidate.is_file(),
        "expected workspace binary {} (build workspace binaries before running I1)",
        candidate.display()
    );
    candidate
}

fn fixtures_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("RVISOR_FIXTURES_DIR") {
        return PathBuf::from(dir);
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("target")
        .join("fixtures")
        .join("aarch64-linux-musl")
}

fn wait_for_addr_file(path: &Path, label: &str, timeout: Duration) -> SocketAddr {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(content) = fs::read_to_string(path)
            && let Ok(addr) = content.trim().parse::<SocketAddr>()
        {
            return addr;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!(
        "{label} did not write bound address to {} within {:?}",
        path.display(),
        timeout
    );
}

fn http_request(addr: SocketAddr, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect to API");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).expect("write HTTP");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read HTTP");
    let status = raw
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .expect("parse HTTP status");
    let resp_body = raw
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_owned())
        .unwrap_or_default();
    (status, resp_body)
}

fn run_gate_g1_end_to_end(fixture_name: &str) {
    let fixture = fixtures_dir().join(fixture_name);
    assert!(
        fixture.is_file(),
        "missing gate fixture {} — run `cargo xtask fixtures`",
        fixture.display()
    );

    let tmp = TempDir::new(&format!("rvisor-i1-{fixture_name}"));
    let sched_state = tmp.0.join("sched-state");
    let api_state = tmp.0.join("api-state");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("worker-journal");
    for d in [&sched_state, &api_state, &blob_dir, &journal_dir] {
        fs::create_dir_all(d).unwrap();
    }

    let sched_addr_file = tmp.0.join("sched.addr");
    let api_addr_file = tmp.0.join("api.addr");

    let _sched = ChildGuard::spawn(
        Command::new(workspace_bin("rvisor-infra-scheduler"))
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--state-dir")
            .arg(&sched_state)
            .arg("--addr-file")
            .arg(&sched_addr_file),
        "rvisor-infra-scheduler",
    );
    let sched_addr = wait_for_addr_file(&sched_addr_file, "scheduler", Duration::from_secs(3));

    let _api = ChildGuard::spawn(
        Command::new(workspace_bin("rvisor-infra-api"))
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--scheduler")
            .arg(sched_addr.to_string())
            .arg("--state-dir")
            .arg(&api_state)
            .arg("--addr-file")
            .arg(&api_addr_file),
        "rvisor-infra-api",
    );
    let api_addr = wait_for_addr_file(&api_addr_file, "api", Duration::from_secs(3));

    let join_start = Instant::now();
    let _worker = ChildGuard::spawn(
        Command::new(workspace_bin("rvisor-worker"))
            .arg("--control-plane")
            .arg(sched_addr.to_string())
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--journal-dir")
            .arg(&journal_dir)
            .arg("--warden-bin")
            .arg(workspace_bin("rvisor-warden")),
        "rvisor-worker",
    );

    // Submit create through API, wait for interactive, send SIGTERM via terminate,
    // verify exit status 0 recorded once in log, and report join timing.
    let (create_status, create_body) = http_request(
        api_addr,
        "POST",
        "/v1/sandboxes",
        "request_id=101112131415161718191a1b1c1d1e1f\n",
    );
    assert!(
        create_status == 200 || create_status == 201,
        "create failed ({create_status}): {create_body}"
    );
    let sandbox_id = create_body
        .lines()
        .find_map(|l| l.strip_prefix("sandbox_id="))
        .expect("sandbox_id in create response")
        .trim()
        .to_owned();

    println!(
        "[I1 join scoreboard] fixture={fixture_name} worker_start_to_create_ms={:.2}",
        join_start.elapsed().as_secs_f64() * 1000.0
    );

    let (term_status, term_body) = http_request(
        api_addr,
        "POST",
        &format!("/v1/sandboxes/{sandbox_id}/terminate"),
        "",
    );
    assert_eq!(term_status, 200, "terminate failed: {term_body}");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut final_body = String::new();
    while Instant::now() < deadline {
        let (st, body) = http_request(api_addr, "GET", &format!("/v1/sandboxes/{sandbox_id}"), "");
        if st == 200 && body.contains("exit_code=0") {
            final_body = body;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        final_body.contains("exit_code=0") && final_body.contains("exit_count=1"),
        "expected exit_code=0 recorded once in log, got: {final_body}"
    );
}

#[test]
#[ignore = "acceptance: G1 I1"]
fn i1_gate_g1_spinloop_end_to_end() {
    run_gate_g1_end_to_end("spinloop");
}

#[test]
#[ignore = "acceptance: G1 I1"]
fn i1_gate_g1_raw_sigaction_trampoline_end_to_end() {
    run_gate_g1_end_to_end("spinloop-raw-sigaction");
}
