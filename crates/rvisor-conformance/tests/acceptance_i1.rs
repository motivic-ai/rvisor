#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]

//! Black-box Gate G1 end-to-end integration tests for Package I1 (`rvisor-conformance`).
//!
//! Exercises the full control plane + worker bundle + warden + Linux guest:
//! 1. Populates a fresh temporary `rvisor-blob` [`LocalDirStore`] with the static
//!    musl `spinloop` (and `spinloop-raw-sigaction`) fixture for the host
//!    architecture and its [`ColdBootSpec`] index blob.
//! 2. Boots `rvisor-infra-scheduler`, `rvisor-infra-api`, and `rvisor-worker`
//!    on ephemeral ports and unique temp directories.
//! 3. Reports the join scoreboard phases (tracked, not a pass condition).
//! 4. Submits a create carrying `spec_digest` via the API (retrying idempotently
//!    while the worker joins), waits until the sandbox is running/ready, delivers
//!    SIGTERM via API terminate, and asserts exit status 0 reaches the request
//!    log exactly once (`exit_count=1`) with zero lingering worker child
//!    processes or temporary Unix sockets.
//!
//! Runs live on `aarch64` and `x86_64` Linux (default `SeccompTrapPlatform`) in default `cargo test --workspace` and via
//! `cargo xtask linux-test rvisor-conformance acceptance_i1`.

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore, hex_encode};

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

struct ChildGuard {
    label: String,
    child: Option<Child>,
}

impl ChildGuard {
    fn spawn(cmd: &mut Command, label: &str) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("failed to spawn {label}: {e}"));
        Self {
            label: label.to_owned(),
            child: Some(child),
        }
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().expect("child already reaped").id()
    }

    fn assert_alive(&mut self) {
        if let Some(child) = self.child.as_mut()
            && let Some(status) = child.try_wait().expect("poll child status")
        {
            let mut stderr = String::new();
            if let Some(mut err) = child.stderr.take() {
                let _ = err.read_to_string(&mut stderr);
            }
            self.child = None;
            panic!(
                "{} exited unexpectedly with {status}; stderr: {}",
                self.label,
                stderr.trim()
            );
        }
    }

    fn terminate_tree(&mut self) {
        if let Some(mut child) = self.child.take() {
            let root_pid = child.id();
            let descendants = collect_descendant_pids(root_pid);
            let _ = child.kill();
            for (pid, starttime) in descendants.into_iter().rev() {
                if pid <= 1 || pid == std::process::id() {
                    continue;
                }
                if read_proc_starttime(pid) != Some(starttime) {
                    continue;
                }
                let _ = Command::new("kill")
                    .arg("-9")
                    .arg(pid.to_string())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            let _ = child.wait();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.terminate_tree();
    }
}

fn read_proc_starttime(pid: u32) -> Option<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = text.rfind(')')?;
    let after = text.get(rparen + 2..)?;
    after.split_whitespace().nth(19)?.parse::<u64>().ok()
}

/// Recursively collect descendant `(pid, starttime)` pairs strictly from
/// `/proc/<pid>/task/*/children` of a tracked child PID (never by process name).
fn collect_descendant_pids(root_pid: u32) -> Vec<(u32, u64)> {
    let self_pid = std::process::id();
    let mut visited = BTreeSet::new();
    let mut queue = vec![root_pid];
    let mut out = Vec::new();
    while let Some(pid) = queue.pop() {
        let task_dir = PathBuf::from(format!("/proc/{pid}/task"));
        let Ok(entries) = fs::read_dir(&task_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let children_file = entry.path().join("children");
            let Ok(text) = fs::read_to_string(&children_file) else {
                continue;
            };
            for tok in text.split_whitespace() {
                if let Ok(child_pid) = tok.parse::<u32>()
                    && child_pid > 1
                    && child_pid != root_pid
                    && child_pid != self_pid
                    && visited.insert(child_pid)
                    && let Some(starttime) = read_proc_starttime(child_pid)
                {
                    out.push((child_pid, starttime));
                    queue.push(child_pid);
                }
            }
        }
    }
    out
}

/// Recursively discover any leftover Unix domain sockets under `dir`.
fn find_leftover_sockets(dir: &Path) -> Vec<PathBuf> {
    let mut sockets = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(entries) = fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
                continue;
            }
            let mut is_sock = path.extension().and_then(|e| e.to_str()) == Some("sock");
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                if meta.file_type().is_socket() {
                    is_sock = true;
                }
            }
            if is_sock {
                sockets.push(path);
            }
        }
    }
    sockets
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

fn ensure_workspace_bins(profile_dir: &Path) {
    static BUILT: OnceLock<()> = OnceLock::new();
    let required = [
        "rvisor-infra-scheduler",
        "rvisor-infra-api",
        "rvisor-worker",
        "rvisor-warden",
    ];
    if required.iter().all(|b| profile_dir.join(b).is_file()) {
        return;
    }
    BUILT.get_or_init(|| {
        if required.iter().all(|b| profile_dir.join(b).is_file()) {
            return;
        }
        let mut cmd = Command::new("cargo");
        cmd.current_dir(workspace_root()).args([
            "build",
            "-p",
            "rvisor-infra-scheduler",
            "-p",
            "rvisor-infra-api",
            "-p",
            "rvisor-worker",
            "-p",
            "rvisor-warden",
        ]);
        if profile_dir.file_name().and_then(|s| s.to_str()) == Some("release") {
            cmd.arg("--release");
        }
        let status = cmd
            .status()
            .expect("invoke cargo build for I1 sibling binaries");
        assert!(
            status.success(),
            "failed to build I1 sibling binaries (exit {status})"
        );
    });
}

fn target_profile_dir() -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    // Cargo 1.100+ places test binaries under `<target>/<profile>/build/<pkg>/<hash>/out/<test>`
    // (older Cargo used `<target>/<profile>/deps/<test>`). Walk up to `<target>/<profile>`.
    for ancestor in exe.ancestors().skip(1) {
        if matches!(
            ancestor.file_name().and_then(|s| s.to_str()),
            Some("debug" | "release")
        ) {
            return ancestor.to_path_buf();
        }
    }
    if let Some(dir) = std::env::var_os("CARGO_TARGET_DIR") {
        return PathBuf::from(dir).join("debug");
    }
    workspace_root().join("target").join("debug")
}

fn workspace_bin(name: &str) -> PathBuf {
    let profile_dir = target_profile_dir();
    ensure_workspace_bins(&profile_dir);
    let candidate = profile_dir.join(name);
    assert!(
        candidate.is_file(),
        "expected workspace binary {} (build workspace binaries before running I1)",
        candidate.display()
    );
    candidate
}

fn fixture_arch_config() -> (&'static str, &'static str, &'static str) {
    #[cfg(target_arch = "aarch64")]
    {
        (
            "RVISOR_FIXTURES_DIR",
            "aarch64-linux-musl",
            "aarch64-unknown-linux-musl",
        )
    }
    #[cfg(target_arch = "x86_64")]
    {
        (
            "RVISOR_X86_64_FIXTURES_DIR",
            "x86_64-linux-musl",
            "x86_64-unknown-linux-musl",
        )
    }
}

fn load_fixture(name: &str) -> Vec<u8> {
    let (env_var, subdir, target_triple) = fixture_arch_config();
    if let Some(dir) = std::env::var_os(env_var) {
        let p = PathBuf::from(dir).join(name);
        if p.is_file() {
            return fs::read(&p)
                .unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", p.display()));
        }
    }

    let root = workspace_root();
    let fallback = root.join("target").join("fixtures").join(subdir).join(name);
    let src_rel = match name {
        "spinloop" => "fixtures/spinloop.rs",
        "spinloop-raw-sigaction" => "fixtures/spinloop_raw_sigaction.rs",
        other => panic!(
            "unknown fixture `{other}` and {} does not exist (run `cargo xtask fixtures`)",
            fallback.display()
        ),
    };
    let src = root.join(src_rel);
    let fallback_fresh = fallback.is_file()
        && match (
            fs::metadata(&fallback).and_then(|m| m.modified()),
            fs::metadata(&src).and_then(|m| m.modified()),
        ) {
            (Ok(bin_m), Ok(src_m)) => bin_m >= src_m,
            _ => true,
        };
    if fallback_fresh {
        return fs::read(&fallback).unwrap_or_else(|e| {
            panic!(
                "failed to read fixture `{name}` from {}: {e}",
                fallback.display()
            )
        });
    }

    // Plain `cargo test --workspace` may run before `cargo xtask fixtures`; compile
    // the fixture on demand inside an RAII TempDir so panics never leak artifacts.
    let build_dir = TempDir::new("rvisor-i1-fixture");
    let tmp_out = build_dir.0.join(name);
    let status = Command::new("rustc")
        .current_dir(&root)
        .args([
            "--edition=2024",
            "--target",
            target_triple,
            "-C",
            "linker=rust-lld",
            "-C",
            "target-feature=+crt-static",
            "-C",
            "relocation-model=static",
            "-O",
            "-o",
        ])
        .arg(&tmp_out)
        .arg(&src)
        .status()
        .unwrap_or_else(|e| {
            panic!("failed to invoke rustc to build {target_triple} fixture `{name}`: {e}")
        });
    assert!(
        status.success(),
        "{target_triple} fixture `{name}` missing/stale at {} and on-demand rustc build exited with {status}",
        fallback.display()
    );
    fs::read(&tmp_out).unwrap_or_else(|e| panic!("failed to read compiled fixture `{name}`: {e}"))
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

fn wait_for_healthz(api_addr: SocketAddr, api: &mut ChildGuard, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        api.assert_alive();
        if let Ok(mut stream) = TcpStream::connect(api_addr) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let req =
                format!("GET /healthz HTTP/1.1\r\nHost: {api_addr}\r\nConnection: close\r\n\r\n");
            if stream.write_all(req.as_bytes()).is_ok() {
                let mut raw = String::new();
                if stream.read_to_string(&mut raw).is_ok()
                    && raw
                        .lines()
                        .next()
                        .is_some_and(|l| l.split_whitespace().nth(1) == Some("200"))
                {
                    return;
                }
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("rvisor-infra-api /healthz did not return 200 within {timeout:?}");
}

fn body_indicates_ready(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("state=running")
        || lower.contains("status=running")
        || lower.contains("state=ready")
        || lower.contains("status=ready")
        || lower.contains("ready=true")
        || lower.contains("\"state\":\"running\"")
        || lower.contains("\"status\":\"running\"")
        || lower.contains("\"state\":\"ready\"")
        || lower.contains("\"status\":\"ready\"")
        || lower.contains("\"ready\":true")
}

fn body_indicates_exited(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("exit_code=")
        || lower.contains("state=exited")
        || lower.contains("status=exited")
        || lower.contains("state=failed")
        || lower.contains("status=failed")
}

fn run_gate_g1_end_to_end(fixture_name: &str, request_id_hex: &str) {
    let fixture_bytes = load_fixture(fixture_name);

    let tmp = TempDir::new(&format!("rvisor-i1-{fixture_name}"));
    let sched_state = tmp.0.join("sched-state");
    let api_state = tmp.0.join("api-state");
    let blob_dir = tmp.0.join("blobs");
    let journal_dir = tmp.0.join("worker-journal");
    for d in [&sched_state, &api_state, &blob_dir, &journal_dir] {
        fs::create_dir_all(d).unwrap();
    }

    // 1. Populate the B0 LocalDirStore with the static fixture ELF and ColdBootSpec index blob.
    let blob_store = LocalDirStore::open(&blob_dir).expect("open LocalDirStore");
    let (image_blob, _) = blob_store
        .put_data(&fixture_bytes)
        .expect("store fixture ELF data blob");
    let spec = ColdBootSpec {
        image: image_blob,
        argv: vec![fixture_name.to_owned()],
        env: Vec::new(),
        tty: false,
        options: Default::default(),
    };
    let (spec_blob, _) = blob_store
        .put_cold_boot_spec(&spec)
        .expect("store ColdBootSpec index blob");
    assert_eq!(
        blob_store
            .get_cold_boot_spec(&spec_blob)
            .expect("verify ColdBootSpec round-trip"),
        spec
    );
    let spec_digest_hex = hex_encode(&spec_blob.digest);
    let image_digest_hex = hex_encode(&image_blob.digest);

    let sched_addr_file = tmp.0.join("sched.addr");
    let api_addr_file = tmp.0.join("api.addr");

    let mut sched = ChildGuard::spawn(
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

    let mut api = ChildGuard::spawn(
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
    wait_for_healthz(api_addr, &mut api, Duration::from_secs(3));

    let join_start = Instant::now();
    let mut worker = ChildGuard::spawn(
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

    // 2. Submit create carrying spec_digest (and image_digest), retrying idempotently
    //    if the API returns 503 while rvisor-worker completes its one-round-trip join.
    let create_payload = format!(
        "request_id={request_id_hex}\nspec_digest={spec_digest_hex}\nimage_digest={image_digest_hex}\n"
    );
    let create_deadline = Instant::now() + Duration::from_secs(5);
    let create_body = loop {
        sched.assert_alive();
        api.assert_alive();
        worker.assert_alive();
        let (status, body) = http_request(api_addr, "POST", "/v1/sandboxes", &create_payload);
        if status == 200 || status == 201 {
            break body;
        }
        assert!(
            status == 503 && Instant::now() < create_deadline,
            "create failed ({status}): {body}"
        );
        thread::sleep(Duration::from_millis(50));
    };
    let worker_start_to_create_ms = join_start.elapsed().as_secs_f64() * 1000.0;

    let job_id = create_body
        .lines()
        .find_map(|l| l.strip_prefix("job_id="))
        .expect("job_id in create response")
        .trim()
        .to_owned();

    // 3. Wait for worker join + placement + sandbox readiness before sending SIGTERM.
    let ready_start = Instant::now();
    let ready_deadline = Instant::now() + Duration::from_secs(10);
    let mut last_status_body = String::new();
    let mut is_ready = false;
    while Instant::now() < ready_deadline {
        sched.assert_alive();
        api.assert_alive();
        worker.assert_alive();
        let (st, body) = http_request(api_addr, "GET", &format!("/v1/sandboxes/{job_id}"), "");
        if st == 200 {
            if body_indicates_ready(&body) {
                is_ready = true;
                break;
            }
            assert!(
                !body_indicates_exited(&body),
                "sandbox {job_id} exited prematurely before terminate was sent: {body}"
            );
            last_status_body = body;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        is_ready,
        "sandbox {job_id} did not reach running/ready state within 10s (last status: {last_status_body})"
    );
    let create_to_ready_ms = ready_start.elapsed().as_secs_f64() * 1000.0;

    // Brief settle window after `Ready` so the guest binary completes musl CRT
    // initialization and `rt_sigaction(SIGTERM)` before we deliver `SIGTERM`,
    // and verify the sandbox remains alive rather than exiting prematurely.
    thread::sleep(Duration::from_millis(250));
    sched.assert_alive();
    api.assert_alive();
    worker.assert_alive();
    let (pre_term_st, pre_term_body) =
        http_request(api_addr, "GET", &format!("/v1/sandboxes/{job_id}"), "");
    assert_eq!(pre_term_st, 200);
    assert!(
        !body_indicates_exited(&pre_term_body),
        "sandbox {job_id} exited prematurely during post-ready settle: {pre_term_body}"
    );

    // 4. Send SIGTERM via API terminate and wait for exact-once ExitRecord(exit_code=0).
    let term_start = Instant::now();
    let (term_status, term_body) = http_request(
        api_addr,
        "POST",
        &format!("/v1/sandboxes/{job_id}/terminate"),
        "",
    );
    assert_eq!(term_status, 200, "terminate failed: {term_body}");

    let exit_deadline = Instant::now() + Duration::from_secs(10);
    let mut final_body = String::new();
    while Instant::now() < exit_deadline {
        sched.assert_alive();
        api.assert_alive();
        worker.assert_alive();
        let (st, body) = http_request(api_addr, "GET", &format!("/v1/sandboxes/{job_id}"), "");
        if st == 200 && body.contains("exit_code=") {
            final_body = body;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let terminate_to_exit_ms = term_start.elapsed().as_secs_f64() * 1000.0;

    println!(
        "[I1 join scoreboard] fixture={fixture_name} worker_start_to_create_ms={worker_start_to_create_ms:.2} create_to_ready_ms={create_to_ready_ms:.2} terminate_to_exit_ms={terminate_to_exit_ms:.2}"
    );

    let has_exact_kv = |body: &str, expected: &str| body.lines().any(|l| l.trim() == expected);
    assert!(
        has_exact_kv(&final_body, "exit_code=0") && has_exact_kv(&final_body, "exit_count=1"),
        "expected exit_code=0 recorded once in log, got: {final_body}"
    );

    // Re-check after a short settle window to confirm outbox retries do not duplicate the exit.
    thread::sleep(Duration::from_millis(250));
    let (recheck_status, recheck_body) =
        http_request(api_addr, "GET", &format!("/v1/sandboxes/{job_id}"), "");
    assert_eq!(recheck_status, 200);
    assert!(
        has_exact_kv(&recheck_body, "exit_code=0") && has_exact_kv(&recheck_body, "exit_count=1"),
        "exit_count drifted after settle window (duplicate exit record?): {recheck_body}"
    );

    // 5. Verify zero lingering child processes under rvisor-worker and zero leftover Unix sockets.
    let cleanup_deadline = Instant::now() + Duration::from_secs(2);
    let mut lingering_pids = Vec::new();
    let mut lingering_sockets = Vec::new();
    while Instant::now() < cleanup_deadline {
        lingering_pids = collect_descendant_pids(worker.pid());
        lingering_sockets = find_leftover_sockets(&tmp.0);
        if lingering_pids.is_empty() && lingering_sockets.is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        lingering_pids.is_empty(),
        "rvisor-worker still has lingering child/stub processes after sandbox exit: {lingering_pids:?}"
    );
    assert!(
        lingering_sockets.is_empty(),
        "leftover temporary Unix sockets found after sandbox exit: {lingering_sockets:?}"
    );

    sched.assert_alive();
    api.assert_alive();
    worker.assert_alive();
}

#[test]
fn i1_gate_g1_spinloop_end_to_end() {
    run_gate_g1_end_to_end("spinloop", "101112131415161718191a1b1c1d1e1f");
}

#[test]
fn i1_gate_g1_raw_sigaction_trampoline_end_to_end() {
    run_gate_g1_end_to_end("spinloop-raw-sigaction", "202122232425262728292a2b2c2d2e2f");
}
