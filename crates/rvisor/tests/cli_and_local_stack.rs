#![forbid(unsafe_code)]

//! Black-box integration tests for the `rvisor` CLI and local stack (`rvisor local up`,
//! `rvisor local smoke`, and user commands against the in-process simulator backend).
//!
//! Shared-machine isolation: ephemeral port `0`, fresh PID+counter temporary directories,
//! and RAII `ChildGuard` reaping every spawned subprocess by PID.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_sdk::{JsonValue, parse_json};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

fn rvisor_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rvisor")
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let n = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-cli-test-{}-{}-{n}",
            std::process::id(),
            label
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn inner_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("child already taken")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            // Close stdin first so supervisors launched with `--exit-on-stdin-eof`
            // (such as `rvisor local up`) can tear down grandchild daemons cleanly
            // via `LocalStack::drop` before we fall back to SIGKILL.
            drop(child.stdin.take());
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(20));
                    }
                    _ => break,
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn wait_for_nonempty_file(path: &Path, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(content) = fs::read_to_string(path) {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!(
        "expected non-empty file {} within {:?}",
        path.display(),
        timeout
    );
}

fn run_cli(url: &str, api_key: Option<&str>, args: &[&str]) -> Output {
    let mut cmd = Command::new(rvisor_bin());
    cmd.env_remove("RVISOR_API_URL")
        .env_remove("RVISOR_GATEWAY_URL")
        .env_remove("RVISOR_PLATFORM_GATEWAY_URL")
        .env_remove("RVISOR_API_KEY")
        .env_remove("RVISOR_RPC_URL")
        .env("RVISOR_API_URL", url);
    if let Some(key) = api_key {
        cmd.env("RVISOR_API_KEY", key);
    }
    cmd.args(args).output().expect("run rvisor CLI")
}

#[test]
fn local_smoke_sim_and_strict_g1_succeed() {
    let sim = Command::new(rvisor_bin())
        .args(["local", "smoke", "--mode", "sim", "--json"])
        .output()
        .expect("run rvisor local smoke sim");
    assert!(
        sim.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&sim.stderr)
    );
    let sim_json = parse_json(&String::from_utf8_lossy(&sim.stdout)).expect("parse sim smoke json");
    let obj = sim_json.as_object().expect("json object");
    assert_eq!(obj.get("ok").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(obj.get("simulator").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(obj.get("exit_code").and_then(|v| v.as_i64()), Some(0));
    assert_eq!(obj.get("exit_count").and_then(|v| v.as_u64()), Some(1));
    assert_eq!(
        obj.get("m2_m3_status").and_then(|v| v.as_str()),
        Some("simulated-ok")
    );

    let strict = Command::new(rvisor_bin())
        .args(["local", "smoke", "--mode", "sim", "--strict-g1", "--json"])
        .output()
        .expect("run rvisor local smoke strict-g1");
    assert!(
        strict.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&strict.stderr)
    );
    let strict_json =
        parse_json(&String::from_utf8_lossy(&strict.stdout)).expect("parse strict-g1 json");
    assert_eq!(
        strict_json
            .as_object()
            .and_then(|o| o.get("m2_m3_status"))
            .and_then(|v| v.as_str()),
        Some("strict-g1-501")
    );
}

#[test]
fn local_smoke_sim_creates_a_missing_tmpdir() {
    let tmp = TempDir::new("missing-tmpdir");
    let missing = tmp.path().join("missing");
    let out = Command::new(rvisor_bin())
        .args(["local", "smoke", "--mode", "sim", "--json"])
        .env("TMPDIR", &missing)
        .output()
        .expect("run rvisor local smoke sim");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(missing.is_dir());
}

#[test]
fn a_refused_atomic_write_leaves_the_file_that_was_in_its_way() {
    let tmp = TempDir::new("atomic");
    let out = Command::new("sh")
        .arg("-c")
        .arg(r#": > "$1/.marker.tmp.$$.0" && exec "$0" local up --mode sim --env-file "$1/marker" --exit-on-stdin-eof"#)
        .arg(rvisor_bin())
        .arg(tmp.path())
        .stdin(Stdio::null())
        .output()
        .expect("run rvisor local up sim");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("File exists"),
        "{out:?}"
    );
    let left: Vec<_> = fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(left[0].starts_with(".marker.tmp."), "{left:?}");
}

#[test]
fn local_up_sim_and_full_cli_lifecycle() {
    let tmp = TempDir::new("local-up");
    let addr_file = tmp.path().join("api.addr");
    let env_file = tmp.path().join("stack.env");

    let mut stack = ChildGuard::new(
        Command::new(rvisor_bin())
            .args([
                "local",
                "up",
                "--mode",
                "sim",
                "--port",
                "0",
                "--addr-file",
                addr_file.to_str().unwrap(),
                "--env-file",
                env_file.to_str().unwrap(),
                "--api-key",
                "test-secret-key",
                "--exit-on-stdin-eof",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor local up"),
    );

    let addr = wait_for_nonempty_file(&addr_file, Duration::from_secs(5));
    let env_text = wait_for_nonempty_file(&env_file, Duration::from_secs(5));
    let url = format!("http://{addr}");
    assert!(
        env_text.contains(&format!("RVISOR_API_URL={url}")),
        "unexpected env file: {env_text}"
    );

    // Read stdout announcement line.
    let stdout = stack.inner_mut().stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut first_line = String::new();
    reader
        .read_line(&mut first_line)
        .expect("read RVISOR_API_URL line");
    assert!(
        first_line.contains(&format!("RVISOR_API_URL={url}")),
        "unexpected stdout line: {first_line}"
    );

    // Health works without auth or with auth.
    let health = run_cli(&url, Some("test-secret-key"), &["--json", "health"]);
    assert!(health.status.success());
    assert!(String::from_utf8_lossy(&health.stdout).contains("\"ok\""));

    // Create without required API key fails (401 -> exit code 1).
    let unauth = run_cli(&url, None, &["create", "--json"]);
    assert_eq!(unauth.status.code(), Some(1));

    // Create sandbox with explicit request_id (idempotent).
    let req_id = "0102030405060708090a0b0c0d0e0f10";
    let c1 = run_cli(
        &url,
        Some("test-secret-key"),
        &[
            "--json",
            "create",
            "--request-id",
            req_id,
            "--tier",
            "spot",
            "--preemption-outcome",
            "stop",
            "--cpu-millis",
            "1000",
            "--memory-mib",
            "512",
        ],
    );
    assert!(
        c1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&c1.stderr)
    );
    let c1_json = parse_json(&String::from_utf8_lossy(&c1.stdout)).expect("parse create json");
    let job_id = c1_json
        .as_object()
        .and_then(|o| o.get("job_id"))
        .and_then(|v| v.as_str())
        .expect("job_id in create response")
        .to_owned();

    // Retry with identical request_id returns identical job_id.
    let c2 = run_cli(
        &url,
        Some("test-secret-key"),
        &["--json", "create", "--request-id", req_id],
    );
    assert!(c2.status.success());
    let c2_json = parse_json(&String::from_utf8_lossy(&c2.stdout)).expect("parse retry json");
    assert_eq!(
        c2_json
            .as_object()
            .and_then(|o| o.get("job_id"))
            .and_then(|v| v.as_str()),
        Some(job_id.as_str())
    );

    // List sandboxes and workers.
    let ls = run_cli(&url, Some("test-secret-key"), &["--json", "ls"]);
    assert!(ls.status.success());
    assert!(String::from_utf8_lossy(&ls.stdout).contains(&job_id));

    let workers = run_cli(&url, Some("test-secret-key"), &["--json", "workers"]);
    assert!(workers.status.success());
    let workers_json = parse_json(std::str::from_utf8(&workers.stdout).unwrap()).unwrap();
    let first_worker = workers_json
        .as_object()
        .unwrap()
        .get("workers")
        .and_then(JsonValue::as_array)
        .unwrap()[0]
        .as_object()
        .unwrap();
    assert_eq!(
        first_worker.get("worker_id").and_then(JsonValue::as_str),
        Some("worker-0000000000001")
    );
    assert_eq!(
        first_worker.get("region_id").and_then(JsonValue::as_str),
        Some("local")
    );
    assert_eq!(
        first_worker.get("az_id").and_then(JsonValue::as_str),
        Some("local-a")
    );
    assert_eq!(
        first_worker.get("vpc_id").and_then(JsonValue::as_str),
        Some("vpc-local")
    );
    assert_eq!(
        first_worker.get("cpus").and_then(JsonValue::as_u64),
        Some(4)
    );
    assert_eq!(
        first_worker.get("mem_mb").and_then(JsonValue::as_u64),
        Some(4096)
    );

    let workers_human = run_cli(&url, Some("test-secret-key"), &["workers"]);
    assert!(workers_human.status.success());
    let workers_human_out = String::from_utf8_lossy(&workers_human.stdout);
    assert!(workers_human_out.contains("REGION"));
    assert!(workers_human_out.contains("AZ"));
    assert!(workers_human_out.contains("local-a"));
    assert!(
        workers_human_out.contains("\nworker-0000000000001 "),
        "{workers_human_out}"
    );

    // Exec + snapshot + fork in sim mode.
    let ex = run_cli(
        &url,
        Some("test-secret-key"),
        &["--json", "exec", &job_id, "--snapshot", "--", "echo", "hi"],
    );
    assert!(
        ex.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ex.stderr)
    );
    let ex_json = parse_json(&String::from_utf8_lossy(&ex.stdout)).expect("parse exec json");
    assert_eq!(
        ex_json
            .as_object()
            .and_then(|o| o.get("exit_code"))
            .and_then(|v| v.as_i64()),
        Some(0)
    );

    let snap = run_cli(
        &url,
        Some("test-secret-key"),
        &["--json", "snapshot", &job_id, "--mode", "fork"],
    );
    assert!(snap.status.success());
    assert!(String::from_utf8_lossy(&snap.stdout).contains("snapshot_id"));

    let forked = run_cli(&url, Some("test-secret-key"), &["--json", "fork", &job_id]);
    assert!(forked.status.success());
    let forked_json = parse_json(&String::from_utf8_lossy(&forked.stdout)).expect("fork json");
    let forked_id = forked_json
        .as_object()
        .and_then(|o| o.get("job_id"))
        .and_then(|v| v.as_str())
        .expect("forked job_id")
        .to_owned();
    assert_ne!(forked_id, job_id);

    // Terminate + wait -> exit_code 0, exit_count 1.
    let term = run_cli(
        &url,
        Some("test-secret-key"),
        &["--json", "terminate", &job_id, "--grace-ms", "2000"],
    );
    assert!(term.status.success());

    let waited = run_cli(
        &url,
        Some("test-secret-key"),
        &["--json", "wait", &job_id, "--timeout-ms", "5000"],
    );
    assert!(waited.status.success());
    let waited_json = parse_json(&String::from_utf8_lossy(&waited.stdout)).expect("wait json");
    let exit_obj = waited_json
        .as_object()
        .and_then(|o| o.get("exit"))
        .and_then(|v| v.as_object())
        .expect("exit object");
    assert_eq!(exit_obj.get("exit_code").and_then(|v| v.as_i64()), Some(0));
    assert_eq!(exit_obj.get("exit_count").and_then(|v| v.as_u64()), Some(1));

    // Missing sandbox returns exit code 3 (HTTP 404).
    let missing = run_cli(
        &url,
        Some("test-secret-key"),
        &["get", "job-000000000000yghz"],
    );
    assert_eq!(missing.status.code(), Some(3));

    // `batch` parses but is refused by name until batch scheduling exists (HTTP 501 -> exit 4).
    let batch = run_cli(
        &url,
        Some("test-secret-key"),
        &["create", "--tier", "batch"],
    );
    assert_eq!(batch.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&batch.stderr).contains("JobTier::Batch"));

    // `--within-ms` is rejected client-side (exit 2) on non-batch tiers and accepted in `create --help`.
    let bad_within = run_cli(
        &url,
        Some("test-secret-key"),
        &["create", "--tier", "spot", "--within-ms", "60000"],
    );
    assert_eq!(bad_within.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad_within.stderr).contains("within_ms"));

    let create_help = Command::new(rvisor_bin())
        .args(["create", "--help"])
        .output()
        .expect("run create --help");
    assert!(create_help.status.success());
    let help_text = String::from_utf8_lossy(&create_help.stdout);
    assert!(
        help_text.contains("--tier <on-demand|spot|batch>"),
        "{help_text}"
    );
    assert!(help_text.contains("--within-ms <MS>"), "{help_text}");

    // Closing stdin causes `--exit-on-stdin-eof` to shut down cleanly.
    drop(stack.inner_mut().stdin.take());
    let status = stack
        .inner_mut()
        .wait()
        .expect("wait for clean local up exit");
    assert!(status.success(), "local up exited with {status}");
}

#[test]
fn strict_g1_returns_exit_code_4_for_exec_snapshot_fork() {
    let tmp = TempDir::new("strict-g1");
    let addr_file = tmp.path().join("api.addr");

    let mut stack = ChildGuard::new(
        Command::new(rvisor_bin())
            .args([
                "local",
                "up",
                "--mode",
                "sim",
                "--strict-g1",
                "--port",
                "0",
                "--addr-file",
                addr_file.to_str().unwrap(),
                "--exit-on-stdin-eof",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn strict-g1 local up"),
    );

    let addr = wait_for_nonempty_file(&addr_file, Duration::from_secs(5));
    let url = format!("http://{addr}");

    let created = run_cli(&url, None, &["--json", "create"]);
    assert!(created.status.success());
    let job_id = parse_json(&String::from_utf8_lossy(&created.stdout))
        .unwrap()
        .as_object()
        .and_then(|o| o.get("job_id"))
        .and_then(|v| v.as_str())
        .unwrap()
        .to_owned();

    // Exec, snapshot, and fork must return HTTP 501 -> exit code 4.
    assert_eq!(
        run_cli(&url, None, &["exec", &job_id, "--", "true"])
            .status
            .code(),
        Some(4)
    );
    assert_eq!(
        run_cli(&url, None, &["snapshot", &job_id]).status.code(),
        Some(4)
    );
    assert_eq!(
        run_cli(&url, None, &["fork", &job_id]).status.code(),
        Some(4)
    );

    drop(stack.inner_mut().stdin.take());
    let status = stack.inner_mut().wait().expect("wait strict-g1 exit");
    assert!(status.success());
}

#[test]
fn sim_head_healthz_keep_alive_and_cli_resume_and_usage_exit_codes() {
    let tmp = TempDir::new("head-and-cli");
    let addr_file = tmp.path().join("api.addr");

    let mut stack = ChildGuard::new(
        Command::new(rvisor_bin())
            .args([
                "local",
                "up",
                "--mode",
                "sim",
                "--port",
                "0",
                "--addr-file",
                addr_file.to_str().unwrap(),
                "--exit-on-stdin-eof",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sim local up"),
    );

    let addr = wait_for_nonempty_file(&addr_file, Duration::from_secs(5));
    let url = format!("http://{addr}");

    // 1. HEAD /healthz followed by GET /healthz on the SAME keep-alive TCP connection
    //    must not leave body bytes behind to corrupt the second response.
    {
        let mut stream = TcpStream::connect(&addr).expect("connect to sim");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
            .write_all(
                b"HEAD /healthz HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\nConnection: keep-alive\r\n\r\n\
                  GET /healthz HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        // First response has headers only (empty body), immediately followed by second HTTP/1.1 200 OK.
        let parts: Vec<&str> = raw.split("\r\n\r\n").collect();
        assert!(
            parts.len() >= 3,
            "expected two HTTP responses on keep-alive connection, got: {raw:?}"
        );
        assert!(parts[0].starts_with("HTTP/1.1 200 OK"));
        assert!(
            parts[1].starts_with("HTTP/1.1 200 OK"),
            "HEAD leaked body bytes before second response: {:?}",
            parts[1]
        );
        assert_eq!(parts[2], r#"{"status":"ok"}"#);
    }

    // 2. CLI create + resume via canonical --job-id flag, plus JOB_ID table header in `ls`.
    let created = run_cli(&url, None, &["--json", "create"]);
    assert!(created.status.success());
    let job_id = parse_json(&String::from_utf8_lossy(&created.stdout))
        .unwrap()
        .as_object()
        .and_then(|o| o.get("job_id"))
        .and_then(|v| v.as_str())
        .unwrap()
        .to_owned();

    let ls_text = run_cli(&url, None, &["ls"]);
    assert!(ls_text.status.success());
    let ls_stdout = String::from_utf8_lossy(&ls_text.stdout);
    assert!(
        ls_stdout.contains("JOB_ID"),
        "expected JOB_ID header in `rvisor ls`, got:\n{ls_stdout}"
    );
    assert!(
        ls_stdout.contains(" worker-0000000000001 "),
        "expected the worker's id in `rvisor ls`, got:\n{ls_stdout}"
    );

    // Only a stopped job is resumed: a running one is refused, and so is one that exited.
    let resume = ["--json", "create", "--mode", "resume", "--job-id", &job_id];
    let refused = run_cli(&url, None, &resume);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("HTTP 409 (conflict)"),
        "expected conflict for a running job, got: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
    let stopped = run_cli(&url, None, &["snapshot", &job_id, "--mode", "stop"]);
    assert!(stopped.status.success());
    let resumed = run_cli(&url, None, &resume);
    assert!(
        resumed.status.success(),
        "resume failed: {}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let resumed_id = parse_json(&String::from_utf8_lossy(&resumed.stdout))
        .unwrap()
        .as_object()
        .and_then(|o| o.get("job_id"))
        .and_then(|v| v.as_str())
        .unwrap()
        .to_owned();
    assert_eq!(resumed_id, job_id);
    assert!(
        run_cli(&url, None, &["terminate", &job_id])
            .status
            .success()
    );
    let refused = run_cli(&url, None, &resume);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("resume_conflict"),
        "expected resume_conflict for a terminated job, got: {}",
        String::from_utf8_lossy(&refused.stderr)
    );

    // 3. CLI usage error returns exit code 2 (and preserves --job-id flag name in error).
    let missing_val = run_cli(&url, None, &["create", "--job-id"]);
    assert_eq!(missing_val.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&missing_val.stderr).contains("--job-id"),
        "stderr: {}",
        String::from_utf8_lossy(&missing_val.stderr)
    );

    // 4. The id is `job-` and 16 characters; the old `<shard>:<sequence>` form is a usage error.
    assert_eq!(job_id.len(), 20, "{job_id}");
    assert!(job_id.starts_with("job-"), "{job_id}");
    assert!(run_cli(&url, None, &["get", &job_id]).status.success());
    for args in [
        &["get", "0:1"][..],
        &["create", "--mode", "resume", "--job-id", "0:1"][..],
    ] {
        let old_form = run_cli(&url, None, args);
        assert_eq!(old_form.status.code(), Some(2), "{args:?}");
        assert!(
            String::from_utf8_lossy(&old_form.stderr).contains("invalid job_id"),
            "{args:?} stderr: {}",
            String::from_utf8_lossy(&old_form.stderr)
        );
    }

    drop(stack.inner_mut().stdin.take());
    let status = stack.inner_mut().wait().expect("wait exit");
    assert!(status.success());
}

#[cfg(unix)]
#[test]
fn local_up_prints_and_writes_rvisor_data_url_when_data_bin_available() {
    let tmp = TempDir::new("local-up-data");
    let bin_dir = tmp.path().join("bin");
    let addr_file = tmp.path().join("api.addr");
    let env_file = tmp.path().join("stack.env");
    fs::create_dir_all(&bin_dir).expect("create bin_dir");

    let fake_data = bin_dir.join("rvisor-infra-data");
    let script = "#!/bin/sh\n\
        addr_file=\"\"\n\
        while [ \"$#\" -gt 0 ]; do\n\
          if [ \"$1\" = \"--addr-file\" ]; then\n\
            addr_file=\"$2\"\n\
            shift 2\n\
            continue\n\
          fi\n\
          shift\n\
        done\n\
        exec python3 -c \"import socket, sys, time; s = socket.socket(); s.bind(('127.0.0.1', 0)); s.listen(4); h, p = s.getsockname(); open(sys.argv[1], 'w').write(f'{h}:{p}\\n'); time.sleep(60)\" \"$addr_file\"\n";
    // Written by a child, so no other test's forked child holds it open for writing (`ETXTBSY`).
    let wrote = Command::new("sh")
        .args(["-c", r#"printf %s "$1" > "$0" && chmod 755 "$0""#])
        .arg(&fake_data)
        .arg(script)
        .status()
        .expect("run sh");
    assert!(wrote.success(), "write fake rvisor-infra-data");

    let mut stack = ChildGuard::new(
        Command::new(rvisor_bin())
            .args([
                "local",
                "up",
                "--mode",
                "sim",
                "--port",
                "0",
                "--bin-dir",
                bin_dir.to_str().unwrap(),
                "--addr-file",
                addr_file.to_str().unwrap(),
                "--env-file",
                env_file.to_str().unwrap(),
                "--exit-on-stdin-eof",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor local up with data service"),
    );

    let addr = wait_for_nonempty_file(&addr_file, Duration::from_secs(5));
    let env_text = wait_for_nonempty_file(&env_file, Duration::from_secs(5));
    let api_url = format!("http://{addr}");
    assert!(env_text.contains(&format!("RVISOR_API_URL={api_url}")));
    let data_line = env_text
        .lines()
        .find(|l| l.starts_with("RVISOR_DATA_URL="))
        .unwrap_or_else(|| panic!("expected RVISOR_DATA_URL in env_file, got:\n{env_text}"));
    let data_addr_str = data_line.strip_prefix("RVISOR_DATA_URL=").unwrap().trim();
    assert!(
        data_addr_str.parse::<std::net::SocketAddr>().is_ok(),
        "expected SocketAddr in RVISOR_DATA_URL, got: {data_addr_str}"
    );

    // Stdout emits RVISOR_API_URL first, then RVISOR_DATA_URL.
    let stdout = stack.inner_mut().stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line1 = String::new();
    let mut line2 = String::new();
    reader.read_line(&mut line1).expect("read line 1");
    reader.read_line(&mut line2).expect("read line 2");
    assert_eq!(line1.trim(), format!("RVISOR_API_URL={api_url}"));
    assert_eq!(line2.trim(), format!("RVISOR_DATA_URL={data_addr_str}"));

    drop(stack.inner_mut().stdin.take());
    let status = stack.inner_mut().wait().expect("wait clean exit");
    assert!(status.success());
}

#[test]
fn cli_and_sdk_frontend_readonly_surface() {
    let server =
        rvisor::sim::SimServer::start(rvisor::sim::SimConfig::default()).expect("start sim server");
    let url = server.api_url();

    let create_out = run_cli(
        &url,
        None,
        &[
            "--json",
            "create",
            "--tier",
            "on-demand",
            "--cpu-millis",
            "750",
            "--memory-mib",
            "512",
        ],
    );
    assert!(create_out.status.success());
    let created = parse_json(std::str::from_utf8(&create_out.stdout).unwrap()).unwrap();
    let job_id_str = created
        .as_object()
        .unwrap()
        .get("job_id")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_owned();
    let job_id = rvisor_sdk::parse_job_id(&job_id_str).unwrap();

    // SDK client methods
    let client =
        rvisor_sdk::Client::new(rvisor_sdk::ClientConfig::new(&url)).expect("create sdk client");
    let fe_sbs = client.frontend_sandboxes().expect("frontend_sandboxes");
    assert_eq!(fe_sbs.surface, "frontend_readonly_v1");
    assert_eq!(fe_sbs.summary.total, 1);
    assert_eq!(fe_sbs.summary.running, 1);
    assert_eq!(fe_sbs.sandboxes.len(), 1);
    assert_eq!(fe_sbs.sandboxes[0].info.job_id, job_id);

    let fe_one = client.frontend_sandbox(job_id).expect("frontend_sandbox");
    assert_eq!(fe_one.surface, "frontend_readonly_v1");
    assert_eq!(fe_one.sandbox.tenant_id, Some(1));
    assert_eq!(fe_one.sandbox.cpu_millis, Some(750));
    assert_eq!(fe_one.sandbox.memory_mib, Some(512));

    let fe_workers = client.frontend_workers().expect("frontend_workers");
    assert_eq!(fe_workers.surface, "frontend_readonly_v1");
    assert_eq!(fe_workers.summary.total, 1);
    assert_eq!(fe_workers.summary.ready, 1);

    let fe_quotas = client.frontend_quotas(Some(1)).expect("frontend_quotas");
    assert_eq!(fe_quotas.surface, "frontend_readonly_v1");
    assert_eq!(fe_quotas.quotas.len(), 1);
    assert_eq!(fe_quotas.quotas[0].tenant_id, 1);
    assert_eq!(fe_quotas.quotas[0].on_demand.active_jobs, 1);
    assert_eq!(fe_quotas.quotas[0].on_demand.active_memory_mib, 512);

    // tenant_id=0 is forbidden on the real server (`DEFAULT_TENANT_ID = 1`), so 404.
    assert!(matches!(
        client.frontend_quotas(Some(0)),
        Err(rvisor_sdk::Error::NotFound { .. })
    ));

    // CLI commands (`frontend sandboxes|sandbox|workers|quotas` and `quotas` shorthand)
    let cli_sbs = run_cli(&url, None, &["--json", "frontend", "sandboxes"]);
    assert!(cli_sbs.status.success());
    let cli_sbs_json = parse_json(std::str::from_utf8(&cli_sbs.stdout).unwrap()).unwrap();
    assert_eq!(
        cli_sbs_json
            .as_object()
            .unwrap()
            .get("surface")
            .and_then(JsonValue::as_str),
        Some("frontend_readonly_v1")
    );

    let cli_one = run_cli(&url, None, &["--json", "frontend", "sandbox", &job_id_str]);
    assert!(cli_one.status.success());

    let cli_workers = run_cli(&url, None, &["frontend", "workers"]);
    assert!(cli_workers.status.success());
    let cli_workers_out = String::from_utf8_lossy(&cli_workers.stdout);
    assert!(cli_workers_out.contains("frontend_readonly_v1"));
    assert!(cli_workers_out.contains("REGION"));
    assert!(cli_workers_out.contains("AZ"));
    assert!(cli_workers_out.contains("local-a"));
    assert!(
        cli_workers_out.contains("\nworker-0000000000001 "),
        "{cli_workers_out}"
    );

    let cli_workers_json = run_cli(&url, None, &["--json", "frontend", "workers"]);
    assert!(cli_workers_json.status.success());
    let fe_workers_val =
        parse_json(std::str::from_utf8(&cli_workers_json.stdout).unwrap()).unwrap();
    let fe_first_worker = fe_workers_val
        .as_object()
        .unwrap()
        .get("workers")
        .and_then(JsonValue::as_array)
        .unwrap()[0]
        .as_object()
        .unwrap();
    assert_eq!(
        fe_first_worker.get("worker_id").and_then(JsonValue::as_str),
        Some("worker-0000000000001")
    );
    assert_eq!(
        fe_first_worker.get("region_id").and_then(JsonValue::as_str),
        Some("local")
    );
    assert_eq!(
        fe_first_worker.get("az_id").and_then(JsonValue::as_str),
        Some("local-a")
    );
    assert_eq!(
        fe_first_worker.get("cpus").and_then(JsonValue::as_u64),
        Some(4)
    );
    assert_eq!(
        fe_first_worker.get("mem_mb").and_then(JsonValue::as_u64),
        Some(4096)
    );

    let cli_quotas = run_cli(&url, None, &["--json", "quotas", "--tenant-id", "1"]);
    assert!(cli_quotas.status.success());
    let cli_quotas_json = parse_json(std::str::from_utf8(&cli_quotas.stdout).unwrap()).unwrap();
    assert_eq!(
        cli_quotas_json
            .as_object()
            .unwrap()
            .get("quotas")
            .and_then(JsonValue::as_array)
            .map(<[_]>::len),
        Some(1)
    );

    // Bare `?tenant_id` without value must return 400 Bad Request (`invalid_request`).
    let mut bad_q = TcpStream::connect(server.addr()).expect("connect sim");
    bad_q
        .write_all(b"GET /v1/frontend/quotas?tenant_id HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .expect("write bad query");
    let mut bad_raw = String::new();
    bad_q.read_to_string(&mut bad_raw).expect("read 400");
    assert!(bad_raw.starts_with("HTTP/1.1 400 "), "response: {bad_raw}");

    // Read-only enforcement: POST /v1/frontend/sandboxes returns 405 with Allow: GET, HEAD.
    let mut stream = TcpStream::connect(server.addr()).expect("connect sim");
    stream
        .write_all(
            b"POST /v1/frontend/sandboxes HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        )
        .expect("write POST");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read 405");
    assert!(raw.starts_with("HTTP/1.1 405 "), "response: {raw}");
    assert!(
        raw.to_ascii_lowercase().contains("allow: get, head"),
        "missing Allow header in: {raw}"
    );
}

#[test]
fn cli_and_sdk_m5_aliases_tenants_and_ingress_against_real_stack() {
    // Only run against real binaries if built in the sibling target profile directory;
    // CI builds all control-plane binaries in step 10, and developers can run via `cargo xtask`.
    let bin_dir = std::path::Path::new(rvisor_bin())
        .ancestors()
        .skip(1)
        .find(|p| {
            matches!(
                p.file_name().and_then(|s| s.to_str()),
                Some("debug" | "release")
            )
        })
        .or_else(|| std::path::Path::new(rvisor_bin()).parent())
        .expect("rvisor target profile dir")
        .to_path_buf();
    let required = ["rvisor-infra-scheduler", "rvisor-infra-api", "rvisor-bench"];
    if !required.iter().all(|b| bin_dir.join(b).is_file()) {
        return;
    }

    let tmp = TempDir::new("m5-real-cli");
    let addr_file = tmp.path().join("api.addr");
    let state_dir = tmp.path().join("state");
    let admin_key = "rvk_test_m5_cli_admin_key";

    let mut stack = ChildGuard::new(
        Command::new(rvisor_bin())
            .args([
                "local",
                "up",
                "--mode",
                "real",
                "--worker",
                "null",
                "--port",
                "0",
                "--state-dir",
                state_dir.to_str().unwrap(),
                "--bin-dir",
                bin_dir.to_str().unwrap(),
                "--addr-file",
                addr_file.to_str().unwrap(),
                "--api-key",
                admin_key,
                "--startup-timeout-ms",
                "15000",
                "--exit-on-stdin-eof",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn real local up"),
    );

    let addr = wait_for_nonempty_file(&addr_file, Duration::from_secs(15));
    let url = format!("http://{addr}");

    // Create a sandbox via CLI first.
    let created = run_cli(&url, Some(admin_key), &["--json", "create"]);
    assert!(
        created.status.success(),
        "create failed: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    let job_id_str = parse_json(std::str::from_utf8(&created.stdout).unwrap())
        .unwrap()
        .as_object()
        .unwrap()
        .get("job_id")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_owned();

    // 1. CLI `rvisor alias set|get|list|delete`
    let set_out = run_cli(
        &url,
        Some(admin_key),
        &["--json", "alias", "set", "api-v1", &job_id_str],
    );
    assert!(
        set_out.status.success(),
        "alias set: {}",
        String::from_utf8_lossy(&set_out.stderr)
    );
    let get_out = run_cli(&url, Some(admin_key), &["--json", "alias", "get", "api-v1"]);
    assert!(get_out.status.success());
    assert_eq!(
        parse_json(std::str::from_utf8(&get_out.stdout).unwrap())
            .unwrap()
            .as_object()
            .unwrap()
            .get("job_id")
            .and_then(JsonValue::as_str),
        Some(job_id_str.as_str())
    );
    let list_out = run_cli(&url, Some(admin_key), &["alias", "list"]);
    assert!(list_out.status.success());
    assert!(String::from_utf8_lossy(&list_out.stdout).contains("api-v1"));
    let del_out = run_cli(
        &url,
        Some(admin_key),
        &["--json", "alias", "delete", "api-v1"],
    );
    assert!(del_out.status.success());
    let missing_alias = run_cli(&url, Some(admin_key), &["alias", "get", "api-v1"]);
    assert_eq!(missing_alias.status.code(), Some(3));

    // 2. CLI `rvisor tenant create|list|get|issue-key|keys|quotas`
    let t_create = run_cli(
        &url,
        Some(admin_key),
        &[
            "--json",
            "tenant",
            "create",
            "77",
            "--name",
            "cli-acme",
            "--issue-key",
        ],
    );
    assert!(
        t_create.status.success(),
        "tenant create: {}",
        String::from_utf8_lossy(&t_create.stderr)
    );
    let t_list = run_cli(&url, Some(admin_key), &["tenant", "list"]);
    assert!(t_list.status.success());
    assert!(String::from_utf8_lossy(&t_list.stdout).contains("cli-acme"));
    let t_issue = run_cli(
        &url,
        Some(admin_key),
        &["--json", "tenant", "issue-key", "77", "--label", "ci"],
    );
    assert!(t_issue.status.success());
    let t_keys = run_cli(&url, Some(admin_key), &["--json", "tenant", "keys", "77"]);
    assert!(t_keys.status.success());
    assert_eq!(
        parse_json(std::str::from_utf8(&t_keys.stdout).unwrap())
            .unwrap()
            .as_object()
            .unwrap()
            .get("keys")
            .and_then(JsonValue::as_array)
            .map(<[_]>::len),
        Some(2)
    );
    let t_get = run_cli(&url, Some(admin_key), &["--json", "tenant", "get", "77"]);
    assert!(t_get.status.success());
    let t_quotas = run_cli(&url, Some(admin_key), &["tenant", "quotas", "77"]);
    assert!(t_quotas.status.success());
    assert!(String::from_utf8_lossy(&t_quotas.stdout).contains("tenant_id=77"));

    // 3. CLI `rvisor ingress domain-register|domain-get|domain-verify|route-set|lookup|route-delete|domain-revoke`
    let host = "cli-m5.example.com";
    let d_reg = run_cli(
        &url,
        Some(admin_key),
        &["--json", "ingress", "domain-register", host],
    );
    assert!(
        d_reg.status.success(),
        "domain-register: {}",
        String::from_utf8_lossy(&d_reg.stderr)
    );
    let txt_token = parse_json(std::str::from_utf8(&d_reg.stdout).unwrap())
        .unwrap()
        .as_object()
        .unwrap()
        .get("txt_token")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_owned();
    let d_get = run_cli(
        &url,
        Some(admin_key),
        &["--json", "ingress", "domain-get", host],
    );
    assert!(d_get.status.success());
    let d_ver = run_cli(
        &url,
        Some(admin_key),
        &[
            "--json",
            "ingress",
            "domain-verify",
            host,
            "--txt-token",
            &txt_token,
        ],
    );
    assert!(
        d_ver.status.success(),
        "domain-verify: {}",
        String::from_utf8_lossy(&d_ver.stderr)
    );
    let r_set = run_cli(
        &url,
        Some(admin_key),
        &[
            "--json",
            "ingress",
            "route-set",
            host,
            "--job-id",
            &job_id_str,
            "--port",
            "8080",
        ],
    );
    assert!(
        r_set.status.success(),
        "route-set: {}",
        String::from_utf8_lossy(&r_set.stderr)
    );
    let r_lk = run_cli(
        &url,
        Some(admin_key),
        &["--json", "ingress", "lookup", host],
    );
    assert!(
        r_lk.status.success(),
        "lookup: {}",
        String::from_utf8_lossy(&r_lk.stderr)
    );
    let lk_json = parse_json(std::str::from_utf8(&r_lk.stdout).unwrap()).unwrap();
    assert_eq!(
        lk_json
            .as_object()
            .unwrap()
            .get("routable")
            .and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        lk_json
            .as_object()
            .unwrap()
            .get("target")
            .and_then(JsonValue::as_object)
            .and_then(|t| t.get("port"))
            .and_then(JsonValue::as_u64),
        Some(8080)
    );
    let r_lk_text = run_cli(&url, Some(admin_key), &["ingress", "lookup", host]);
    assert!(r_lk_text.status.success());
    let r_lk_stdout = String::from_utf8_lossy(&r_lk_text.stdout);
    assert!(
        r_lk_stdout.contains("port=8080") && !r_lk_stdout.contains("Some("),
        "unexpected lookup text output: {r_lk_stdout}"
    );
    let r_del = run_cli(
        &url,
        Some(admin_key),
        &["--json", "ingress", "route-delete", host],
    );
    assert!(r_del.status.success());
    let d_rev = run_cli(
        &url,
        Some(admin_key),
        &["--json", "ingress", "domain-revoke", host],
    );
    assert!(d_rev.status.success());

    // Usage error exit code 2 on forbidden URL chars and path traversal segments.
    for bad in ["../bad", ".", ".."] {
        let bad_alias = run_cli(&url, Some(admin_key), &["alias", "get", bad]);
        assert_eq!(
            bad_alias.status.code(),
            Some(2),
            "expected exit 2 for alias {bad:?}"
        );
    }

    drop(stack.inner_mut().stdin.take());
    let status = stack.inner_mut().wait().expect("wait real local up");
    assert!(status.success());
}

fn real_bin_dir() -> Option<PathBuf> {
    let dir = Path::new(rvisor_bin()).parent()?.to_path_buf();
    ["rvisor-infra-scheduler", "rvisor-infra-api", "rvisor-bench"]
        .iter()
        .all(|b| dir.join(b).is_file())
        .then_some(dir)
}

fn json_str(out: &Output, key: &str) -> String {
    assert!(
        out.status.success(),
        "CLI failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    parse_json(std::str::from_utf8(&out.stdout).unwrap())
        .unwrap()
        .as_object()
        .unwrap()
        .get(key)
        .and_then(JsonValue::as_str)
        .unwrap_or_else(|| {
            panic!(
                "missing `{key}` in {}",
                String::from_utf8_lossy(&out.stdout)
            )
        })
        .to_owned()
}

#[test]
fn local_up_exports_rvisor_rpc_url_and_cli_lifecycle_runs_over_rvrp() {
    let Some(bin_dir) = real_bin_dir() else {
        eprintln!("skipping: build the local-stack binaries first (cargo xtask e2e)");
        return;
    };
    let tmp = TempDir::new("rvrp-real-cli");
    let env_file = tmp.path().join("stack.env");
    let admin_key = "rvk_test_rvrp_cli_admin_key";
    let mut stack = ChildGuard::new(
        Command::new(rvisor_bin())
            .args([
                "local", "up", "--mode", "real", "--worker", "null", "--port", "0",
            ])
            .arg("--state-dir")
            .arg(tmp.path().join("state"))
            .arg("--bin-dir")
            .arg(&bin_dir)
            .arg("--env-file")
            .arg(&env_file)
            .args(["--api-key", admin_key, "--startup-timeout-ms", "15000"])
            .arg("--exit-on-stdin-eof")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn real local up"),
    );
    let env_text = wait_for_nonempty_file(&env_file, Duration::from_secs(15));
    let var = |k: &str| {
        env_text
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{k}=")))
            .unwrap_or_else(|| panic!("missing {k} in env file:\n{env_text}"))
            .to_owned()
    };
    let api_url = var("RVISOR_API_URL");
    let rpc_url = var("RVISOR_RPC_URL");
    assert!(rpc_url.starts_with("rvrp://127.0.0.1:"), "{rpc_url}");

    // `--url rvrp://...` has no HTTP endpoint at all, so these calls can only succeed over RVRP.
    let rpc = |args: &[&str]| run_cli(&rpc_url, Some(admin_key), args);
    let job = json_str(&rpc(&["--json", "create", "--tier", "spot"]), "job_id");
    assert_eq!(json_str(&rpc(&["--json", "get", &job]), "job_id"), job);
    let ls = rpc(&["--json", "ls"]);
    assert!(String::from_utf8_lossy(&ls.stdout).contains(&job));
    assert!(rpc(&["health"]).status.success());
    assert_eq!(
        rpc(&["get", "job-0000000000xsnjfz"]).status.code(),
        Some(3),
        "RVRP NotFound maps to exit code 3"
    );
    assert_eq!(rpc(&["workers"]).status.code(), Some(2), "HTTP-only call");
    let term = json_str(&rpc(&["--json", "terminate", &job]), "status");
    assert_eq!(term, "delivered");
    let waited = rpc(&["--json", "wait", &job, "--timeout-ms", "10000"]);
    assert!(waited.status.success());
    assert!(String::from_utf8_lossy(&waited.stdout).contains("\"exit_code\":0"));

    // RVISOR_API_URL + RVISOR_RPC_URL together: lifecycle over RVRP, workers over HTTP.
    let both = Command::new(rvisor_bin())
        .env("RVISOR_API_URL", &api_url)
        .env("RVISOR_RPC_URL", &rpc_url)
        .env("RVISOR_API_KEY", admin_key)
        .args(["--json", "create"])
        .output()
        .unwrap();
    let job2 = json_str(&both, "job_id");
    assert_eq!(
        json_str(
            &run_cli(&api_url, Some(admin_key), &["--json", "get", &job2]),
            "job_id"
        ),
        job2
    );
    assert!(
        run_cli(&api_url, Some(admin_key), &["workers"])
            .status
            .success()
    );

    drop(stack.inner_mut().stdin.take());
    assert!(stack.inner_mut().wait().unwrap().success());
}

#[test]
fn local_smoke_real_reports_rvrp_endpoint() {
    let Some(bin_dir) = real_bin_dir() else {
        return;
    };
    let out = Command::new(rvisor_bin())
        .args([
            "--json", "local", "smoke", "--mode", "real", "--worker", "null",
        ])
        .arg("--bin-dir")
        .arg(&bin_dir)
        .args(["--startup-timeout-ms", "15000"])
        .output()
        .unwrap();
    assert!(json_str(&out, "rpc_url").starts_with("rvrp://"));
}

#[test]
fn cli_m3_snapshot_clone_and_resume_against_sim() {
    let srv = rvisor::sim::SimServer::start(rvisor::sim::SimConfig::default()).expect("start sim");
    let url = srv.api_url();

    // Create a running sandbox.
    let created = run_cli(&url, None, &["--json", "create"]);
    assert!(created.status.success());
    let job_id = json_str(&created, "job_id");

    // 1. Fork-mode snapshot (JSON + text) keeps sandbox running and returns captured_parts.
    let snap_fork = run_cli(
        &url,
        None,
        &["--json", "snapshot", &job_id, "--mode", "fork"],
    );
    assert!(
        snap_fork.status.success(),
        "snapshot fork failed: {}",
        String::from_utf8_lossy(&snap_fork.stderr)
    );
    let snap_fork_json = parse_json(std::str::from_utf8(&snap_fork.stdout).unwrap()).unwrap();
    let manifest_digest = snap_fork_json
        .get("manifest_digest")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_owned();
    assert_eq!(manifest_digest.len(), 64);
    assert_eq!(
        snap_fork_json
            .get("captured_parts")
            .and_then(JsonValue::as_u64),
        Some(3)
    );
    assert_eq!(
        snap_fork_json.get("mode").and_then(JsonValue::as_str),
        Some("fork")
    );
    assert_eq!(
        json_str(&run_cli(&url, None, &["--json", "get", &job_id]), "state"),
        "running"
    );

    // Text output includes captured_parts and manifest_digest.
    let snap_text = run_cli(
        &url,
        None,
        &["sandbox", "snapshot", &job_id, "--mode", "fork"],
    );
    assert!(snap_text.status.success());
    let snap_stdout = String::from_utf8_lossy(&snap_text.stdout);
    assert!(snap_stdout.contains("manifest_digest:"), "{snap_stdout}");
    assert!(snap_stdout.contains("captured_parts: 3"), "{snap_stdout}");

    // 2. Clone from manifest digest (both top-level and `sandbox clone`).
    let cloned = run_cli(
        &url,
        None,
        &[
            "--json",
            "clone",
            "--manifest-digest",
            &manifest_digest,
            "--tier",
            "spot",
            "--cpu-millis",
            "500",
            "--memory-mib",
            "256",
            "--name",
            "clone-1",
            "--wait-ready",
        ],
    );
    assert!(
        cloned.status.success(),
        "clone failed: {}",
        String::from_utf8_lossy(&cloned.stderr)
    );
    let clone_id = json_str(&cloned, "job_id");
    assert_ne!(clone_id, job_id);
    assert_eq!(json_str(&cloned, "tier"), "spot");

    let cloned_text = run_cli(
        &url,
        None,
        &["sandbox", "clone", "--manifest-digest", &manifest_digest],
    );
    assert!(cloned_text.status.success());
    assert!(String::from_utf8_lossy(&cloned_text.stdout).contains("job_id:"));

    // 3. Stop-mode snapshot transitions sandbox to `stopped`, then `resume` restores same job_id.
    let stop = ["--json", "snapshot", &job_id, "--mode", "stop"];
    let snap_stop = run_cli(&url, None, &stop);
    assert!(
        snap_stop.status.success(),
        "snapshot stop failed: {}",
        String::from_utf8_lossy(&snap_stop.stderr)
    );
    let stop_digest = json_str(&snap_stop, "manifest_digest");
    let repeat = run_cli(&url, None, &stop);
    assert_eq!(json_str(&repeat, "manifest_digest"), stop_digest);
    assert_eq!(
        json_str(&repeat, "snapshot_id"),
        json_str(&snap_stop, "snapshot_id")
    );
    let snapshot_refused = |mode: &str, code: &str| {
        let out = run_cli(&url, None, &["snapshot", &job_id, "--mode", mode]);
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(&format!("HTTP 409 ({code})")), "{stderr}");
    };
    snapshot_refused("fork", "not_running");
    let stopped_info = run_cli(&url, None, &["--json", "get", &job_id]);
    assert_eq!(json_str(&stopped_info, "state"), "stopped");
    assert_eq!(json_str(&stopped_info, "last_snapshot"), stop_digest);

    let resumed = run_cli(
        &url,
        None,
        &["--json", "sandbox", "resume", &job_id, "--wait-ready"],
    );
    assert!(
        resumed.status.success(),
        "resume failed: {}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    assert_eq!(json_str(&resumed, "job_id"), job_id);
    assert_eq!(json_str(&resumed, "state"), "running");

    // 3b. `rvisor snapshot delete <hex64>` deletes the manifest and returns 404 on repeat.
    let stop_digest = json_str(&run_cli(&url, None, &stop), "manifest_digest");
    let del_ok = run_cli(&url, None, &["--json", "snapshot", "delete", &stop_digest]);
    assert!(
        del_ok.status.success(),
        "snapshot delete failed: {}",
        String::from_utf8_lossy(&del_ok.stderr)
    );
    assert_eq!(json_str(&del_ok, "manifest_digest"), stop_digest);
    assert_eq!(
        run_cli(&url, None, &["snapshot", "delete", &stop_digest])
            .status
            .code(),
        Some(3)
    );
    snapshot_refused("stop", "stop_not_recorded");
    let info = run_cli(&url, None, &["--json", "get", &job_id]);
    assert_eq!(json_str(&info, "state"), "stopped");
    assert_eq!(json_str(&info, "last_snapshot"), stop_digest);

    assert!(
        run_cli(&url, None, &["terminate", &job_id])
            .status
            .success()
    );
    for mode in ["stop", "fork"] {
        snapshot_refused(mode, "not_running");
        let info = run_cli(&url, None, &["--json", "get", &job_id]);
        assert_eq!(json_str(&info, "state"), "exited");
        assert_eq!(json_str(&info, "last_snapshot"), stop_digest);
    }

    // 4. Error cases: missing --manifest-digest on clone, invalid snapshot mode, missing ID on resume.
    assert_eq!(run_cli(&url, None, &["clone"]).status.code(), Some(2));
    assert_eq!(
        run_cli(&url, None, &["clone", "--manifest-digest", "not-hex"])
            .status
            .code(),
        Some(2)
    );
    assert_eq!(
        run_cli(&url, None, &["snapshot", &job_id, "--mode", "bogus"])
            .status
            .code(),
        Some(2)
    );
    assert_eq!(run_cli(&url, None, &["resume"]).status.code(), Some(2));
}
