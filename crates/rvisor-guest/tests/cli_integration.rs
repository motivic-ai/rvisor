#![forbid(unsafe_code)]

//! Black-box CLI integration tests for the `rvisor-guest` binary.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn inner_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("child already taken")
    }

    fn wait_with_output(mut self) -> Output {
        self.0
            .take()
            .expect("child already taken")
            .wait_with_output()
            .expect("wait_with_output")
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

/// Wait until a spawned child process has opened `target_path` (checked via `/proc/<pid>/fd` on Linux).
fn wait_until_child_opens(pid: u32, target_path: &Path, timeout: Duration) {
    #[cfg(target_os = "linux")]
    {
        let deadline = Instant::now() + timeout;
        let canonical = fs::canonicalize(target_path).unwrap_or_else(|_| target_path.to_path_buf());
        while Instant::now() < deadline {
            if let Ok(entries) = fs::read_dir(format!("/proc/{pid}/fd")) {
                for entry in entries.flatten() {
                    if let Ok(link) = fs::read_link(entry.path())
                        && (link == target_path || link == canonical)
                    {
                        return;
                    }
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!(
            "child {pid} did not open {} within {timeout:?}",
            target_path.display()
        );
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (pid, target_path, timeout);
        thread::sleep(Duration::from_millis(150));
    }
}

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_rvisor-guest")
}

struct CliFixture {
    root: tempfile::TempDir,
    guest_dir: PathBuf,
    cgroup_dir: PathBuf,
}

impl CliFixture {
    fn new(label: &str) -> Self {
        let root = tempfile::Builder::new()
            .prefix(&format!("rvisor-guest-cli-{label}-"))
            .tempdir()
            .expect("create cli fixture temp dir");
        let guest_dir = root.path().join("run-rvisor");
        let cgroup_dir = root.path().join("cgroup");
        fs::create_dir_all(guest_dir.join("meta")).unwrap();
        fs::create_dir_all(&cgroup_dir).unwrap();

        fs::write(
            guest_dir.join("events"),
            "cloned 1\nresumed 0\nmaintenance 0\n",
        )
        .unwrap();
        fs::write(
            guest_dir.join("maintenance"),
            "m-10 migrate 12000\nm-11 pause 4000\n",
        )
        .unwrap();
        fs::write(guest_dir.join("hold"), "").unwrap();
        fs::write(guest_dir.join("signal"), "").unwrap();
        fs::write(guest_dir.join("lifetime"), "7200\n").unwrap();
        fs::write(guest_dir.join("snapshot"), "").unwrap();
        fs::write(guest_dir.join("fork"), "").unwrap();
        fs::write(guest_dir.join("meta/job_id"), "job-000g000000000033\n").unwrap();
        fs::write(guest_dir.join("meta/template"), "python-3.12\n").unwrap();
        fs::write(guest_dir.join("meta/region"), "eu-west-1\n").unwrap();
        fs::write(guest_dir.join("meta/tier"), "on-demand\n").unwrap();

        fs::write(cgroup_dir.join("memory.max"), "1073741824\n").unwrap();
        fs::write(cgroup_dir.join("memory.current"), "4096\n").unwrap();
        fs::write(
            cgroup_dir.join("memory.events"),
            "low 0\nhigh 0\nmax 3\noom 0\noom_kill 0\n",
        )
        .unwrap();
        fs::write(cgroup_dir.join("cpu.max"), "max 100000\n").unwrap();
        fs::write(cgroup_dir.join("pids.max"), "512\n").unwrap();
        fs::write(cgroup_dir.join("pids.current"), "4\n").unwrap();

        Self {
            root,
            guest_dir,
            cgroup_dir,
        }
    }

    fn run_cli(&self, args: &[&str]) -> Output {
        Command::new(bin_path())
            .env_remove("RVISOR_GUEST_DIR")
            .env_remove("RVISOR_CGROUP_DIR")
            .arg("--root")
            .arg(&self.guest_dir)
            .arg("--cgroup-root")
            .arg(&self.cgroup_dir)
            .args(args)
            .output()
            .expect("spawn rvisor-guest")
    }
}

fn stdout_str(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("stdout utf-8")
}

fn stderr_str(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("stderr utf-8")
}

#[test]
fn cli_help_and_usage_errors() {
    let help = Command::new(bin_path()).arg("--help").output().unwrap();
    assert!(help.status.success());
    let text = stdout_str(&help);
    assert!(text.contains("Usage: rvisor-guest"));
    assert!(text.contains("events"));
    assert!(text.contains("signal"));
    assert!(text.contains("limits"));

    let no_args = Command::new(bin_path()).output().unwrap();
    assert_eq!(no_args.status.code(), Some(2));
    assert!(stderr_str(&no_args).contains("Usage: rvisor-guest"));

    let unknown = Command::new(bin_path()).arg("bogus").output().unwrap();
    assert_eq!(unknown.status.code(), Some(2));
    assert!(stderr_str(&unknown).contains("unknown subcommand"));
}

#[test]
fn cli_info_and_meta_text_and_json_and_env_override() {
    let fx = CliFixture::new("info-meta");

    // Global flags placed AFTER subcommand with `--root=...`.
    let info_json = Command::new(bin_path())
        .env_remove("RVISOR_GUEST_DIR")
        .arg("info")
        .arg(format!("--root={}", fx.guest_dir.display()))
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        info_json.status.success(),
        "stderr: {}",
        stderr_str(&info_json)
    );
    let out = stdout_str(&info_json);
    assert!(out.contains("\"job_id\": \"job-000g000000000033\""));
    assert!(out.contains("\"template\": \"python-3.12\""));
    assert!(out.contains("\"region\": \"eu-west-1\""));
    assert!(out.contains("\"tier\": \"on-demand\""));
    assert!(out.contains("\"cloned\": 1"));
    assert!(out.contains("\"id\": \"m-10\""));

    // Environment variable override (`RVISOR_GUEST_DIR`) without `--root`.
    let info_env = Command::new(bin_path())
        .env("RVISOR_GUEST_DIR", &fx.guest_dir)
        .arg("info")
        .output()
        .unwrap();
    assert!(info_env.status.success());
    let text = stdout_str(&info_env);
    assert!(text.contains("job_id: job-000g000000000033"));
    assert!(text.contains("m-10 migrate 12000ms"));

    // `meta` all keys + single key.
    let meta_all = fx.run_cli(&["meta"]);
    assert!(meta_all.status.success());
    assert!(stdout_str(&meta_all).contains("region=eu-west-1\n"));

    let meta_one = fx.run_cli(&["meta", "template"]);
    assert!(meta_one.status.success());
    assert_eq!(stdout_str(&meta_one).trim(), "python-3.12");

    let meta_one_json = fx.run_cli(&["meta", "region", "--json"]);
    assert!(meta_one_json.status.success());
    assert!(stdout_str(&meta_one_json).contains("\"value\": \"eu-west-1\""));

    let meta_missing = fx.run_cli(&["meta", "does_not_exist"]);
    assert_eq!(meta_missing.status.code(), Some(1));
    assert!(stderr_str(&meta_missing).contains("not found"));
}

#[test]
fn cli_events_snapshot_watch_streaming_and_timeout() {
    let fx = CliFixture::new("events");

    let snap = fx.run_cli(&["events"]);
    assert!(snap.status.success());
    assert_eq!(stdout_str(&snap), "cloned 1\nmaintenance 0\nresumed 0\n");

    let snap_json = fx.run_cli(&["events", "--json"]);
    assert!(snap_json.status.success());
    assert!(stdout_str(&snap_json).contains("\"cloned\": 1"));

    // Passing --timeout-ms without --watch is a usage error.
    let bad_flags = fx.run_cli(&["events", "--timeout-ms", "100"]);
    assert_eq!(bad_flags.status.code(), Some(2));

    // Watch with synchronized writer (waits until child opens `events` before writing).
    let events_path = fx.guest_dir.join("events");
    let mut watch_child = ChildGuard::new(
        Command::new(bin_path())
            .env_remove("RVISOR_GUEST_DIR")
            .env_remove("RVISOR_CGROUP_DIR")
            .arg("--root")
            .arg(&fx.guest_dir)
            .arg("--cgroup-root")
            .arg(&fx.cgroup_dir)
            .args([
                "events",
                "--watch",
                "--interval-ms",
                "10",
                "--timeout-ms",
                "5000",
                "--json",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-guest watch"),
    );
    wait_until_child_opens(
        watch_child.inner_mut().id(),
        &events_path,
        Duration::from_secs(3),
    );
    fs::write(&events_path, "cloned 2\nresumed 0\nmaintenance 1\n").unwrap();
    let watch_out = watch_child.wait_with_output();
    assert!(
        watch_out.status.success(),
        "stderr: {}",
        stderr_str(&watch_out)
    );
    let watch_json = stdout_str(&watch_out);
    assert!(watch_json.contains("\"key\": \"cloned\""));
    assert!(watch_json.contains("\"current\": 2"));
    assert!(watch_json.contains("\"key\": \"maintenance\""));

    // Watch with `--count 2` emits two NDJSON lines; trigger update #2 only after line #1 arrives.
    let mut stream_child = ChildGuard::new(
        Command::new(bin_path())
            .env_remove("RVISOR_GUEST_DIR")
            .env_remove("RVISOR_CGROUP_DIR")
            .arg("--root")
            .arg(&fx.guest_dir)
            .arg("--cgroup-root")
            .arg(&fx.cgroup_dir)
            .args([
                "events",
                "--watch",
                "--count",
                "2",
                "--interval-ms",
                "10",
                "--timeout-ms",
                "5000",
                "--json",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-guest stream watch"),
    );
    wait_until_child_opens(
        stream_child.inner_mut().id(),
        &events_path,
        Duration::from_secs(3),
    );
    let child_stdout = stream_child.inner_mut().stdout.take().unwrap();
    let mut reader = BufReader::new(child_stdout);

    fs::write(&events_path, "cloned 3\nresumed 0\nmaintenance 1\n").unwrap();
    let mut line1 = String::new();
    reader.read_line(&mut line1).expect("read NDJSON line 1");
    assert!(
        line1.contains("\"key\":\"cloned\""),
        "unexpected line 1: {line1}"
    );

    fs::write(&events_path, "cloned 3\nresumed 1\nmaintenance 1\n").unwrap();
    let mut line2 = String::new();
    reader.read_line(&mut line2).expect("read NDJSON line 2");
    assert!(
        line2.contains("\"key\":\"resumed\""),
        "unexpected line 2: {line2}"
    );

    let stream_status = stream_child.inner_mut().wait().expect("wait stream child");
    assert!(stream_status.success());

    // Watch timeout when nothing changes.
    let timed_out = fx.run_cli(&[
        "events",
        "--watch",
        "--interval-ms",
        "10",
        "--timeout-ms",
        "40",
    ]);
    assert_eq!(timed_out.status.code(), Some(1));
    assert!(stderr_str(&timed_out).contains("timed out"));
}

#[test]
fn cli_maintenance_hold_snapshot_fork_lifetime_and_limits() {
    let fx = CliFixture::new("commands");

    // `maintenance` (3-token and 4-token with reason, JSON + human output)
    let maint = fx.run_cli(&["maintenance", "--json"]);
    assert!(maint.status.success());
    assert!(stdout_str(&maint).contains("\"kind\": \"migrate\""));
    assert!(stdout_str(&maint).contains("\"kind\": \"pause\""));
    assert!(!stdout_str(&maint).contains("\"reason\""));

    fs::write(
        fx.guest_dir.join("maintenance"),
        "m-12 terminate 5000 quota_exhausted\nm-13 migrate 10000\n",
    )
    .unwrap();
    let maint_reason_text = fx.run_cli(&["maintenance"]);
    assert!(maint_reason_text.status.success());
    assert_eq!(
        stdout_str(&maint_reason_text),
        "m-12 terminate 5000ms quota_exhausted\nm-13 migrate 10000ms\n"
    );
    let maint_reason_json = fx.run_cli(&["maintenance", "--json"]);
    assert!(maint_reason_json.status.success());
    assert!(stdout_str(&maint_reason_json).contains("\"reason\": \"quota_exhausted\""));

    fs::write(fx.guest_dir.join("maintenance"), "").unwrap();
    let maint_empty = fx.run_cli(&["maintenance"]);
    assert!(maint_empty.status.success());
    assert!(stdout_str(&maint_empty).is_empty());

    // `hold` with `--wait-ms` and `--ack`.
    let start = Instant::now();
    let hold = fx.run_cli(&[
        "hold",
        "terminate",
        "3000",
        "--wait-ms",
        "25",
        "--ack",
        "m-10",
        "--json",
    ]);
    let elapsed = start.elapsed();
    assert!(hold.status.success(), "stderr: {}", stderr_str(&hold));
    assert!(elapsed >= Duration::from_millis(20));
    let hold_out = stdout_str(&hold);
    assert!(hold_out.contains("\"event_kind\": \"terminate\""));
    assert!(hold_out.contains("\"max_ms\": 3000"));
    assert!(hold_out.contains("\"ack\": \"m-10\""));
    assert!(hold_out.contains("\"released\": true"));
    assert_eq!(
        fs::read_to_string(fx.guest_dir.join("hold")).unwrap(),
        "terminate 3000\nack m-10\n"
    );

    // `snapshot` writes at offset 0 over `O_RDWR` (on a passive regular file with no kernel
    // responder, reading back yields a parse error after the exact wire request is written).
    let snap = fx.run_cli(&["snapshot", "--mode", "durable", "--option", "tag=v2"]);
    assert_eq!(snap.status.code(), Some(1));
    assert_eq!(
        fs::read_to_string(fx.guest_dir.join("snapshot")).unwrap(),
        "action snapshot\nmode durable\ntag v2\n"
    );

    // Reserved option keys fail validation with usage/error before writing.
    let snap_bad = fx.run_cli(&["snapshot", "--option", "action=other"]);
    assert_eq!(snap_bad.status.code(), Some(1));

    // `fork` writes at offset 0 over `O_RDWR`.
    let fork = fx.run_cli(&["fork"]);
    assert_eq!(fork.status.code(), Some(1));
    assert_eq!(
        fs::read_to_string(fx.guest_dir.join("fork")).unwrap(),
        "action fork\n"
    );

    // Empty `--root ""` is rejected as a usage error.
    let empty_root = Command::new(bin_path())
        .args(["--root", "", "info"])
        .output()
        .expect("run empty root");
    assert_eq!(empty_root.status.code(), Some(2));

    // `lifetime` read & update
    let lt_read = fx.run_cli(&["lifetime"]);
    assert!(lt_read.status.success());
    assert_eq!(stdout_str(&lt_read).trim(), "7200");

    let lt_set = fx.run_cli(&["lifetime", "120", "--json"]);
    assert!(lt_set.status.success());
    assert!(stdout_str(&lt_set).contains("\"updated\": true"));
    assert_eq!(
        fs::read_to_string(fx.guest_dir.join("lifetime")).unwrap(),
        "120\n"
    );

    // `load` (Issue #212 guest-reported numeric load score in /run/rvisor/load)
    let load_set = fx.run_cli(&["load", "set", "42", "--json"]);
    assert!(
        load_set.status.success(),
        "stderr: {}",
        stderr_str(&load_set)
    );
    assert!(stdout_str(&load_set).contains("\"load_score\": 42"));
    assert!(stdout_str(&load_set).contains("\"updated\": true"));
    assert_eq!(
        fs::read_to_string(fx.guest_dir.join("load")).unwrap(),
        "42\n"
    );

    let load_get = fx.run_cli(&["load", "get"]);
    assert!(load_get.status.success());
    assert_eq!(stdout_str(&load_get).trim(), "42");

    let load_short = fx.run_cli(&["load", "7"]);
    assert!(load_short.status.success());
    assert_eq!(stdout_str(&load_short).trim(), "7");
    assert_eq!(
        rvisor_guest::GuestInterface::from_paths(&fx.guest_dir, &fx.cgroup_dir)
            .read_load_score()
            .unwrap(),
        7
    );

    let load_bad = fx.run_cli(&["load", "set", "not-a-number"]);
    assert_eq!(load_bad.status.code(), Some(2));
    let load_missing_arg = fx.run_cli(&["load", "set"]);
    assert_eq!(load_missing_arg.status.code(), Some(2));
    assert!(stderr_str(&load_missing_arg).contains("requires a `<u64-score>`"));

    // `limits` (also works when RVISOR_GUEST_DIR points to a non-existent path!)
    let limits = Command::new(bin_path())
        .env("RVISOR_GUEST_DIR", fx.root.path().join("no-guest-dir"))
        .env("RVISOR_CGROUP_DIR", &fx.cgroup_dir)
        .args(["limits", "--json"])
        .output()
        .unwrap();
    assert!(limits.status.success(), "stderr: {}", stderr_str(&limits));
    let limits_out = stdout_str(&limits);
    assert!(limits_out.contains("\"memory_max\": 1073741824"));
    assert!(limits_out.contains("\"memory_current\": 4096"));
    assert!(limits_out.contains("\"quota_us\": \"max\""));
    assert!(limits_out.contains("\"period_us\": 100000"));
    assert!(limits_out.contains("\"pids_max\": 512"));
    assert!(limits_out.contains("\"pids_current\": 4"));
    assert!(limits_out.contains("\"max\": 3"));

    // Missing guest root returns clean NotInsideSandbox error.
    let missing = Command::new(bin_path())
        .env_remove("RVISOR_GUEST_DIR")
        .arg("--root")
        .arg(fx.root.path().join("missing-rvisor"))
        .arg("info")
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(1));
    assert!(stderr_str(&missing).contains("not inside an rvisor sandbox"));
}

#[test]
fn cli_signal_get_set_clear_and_rejections() {
    let fx = CliFixture::new("signal");

    // Empty `signal get` in text and JSON modes
    let empty_text = fx.run_cli(&["signal", "get"]);
    assert!(
        empty_text.status.success(),
        "stderr: {}",
        stderr_str(&empty_text)
    );
    assert!(stdout_str(&empty_text).is_empty());

    let empty_json = fx.run_cli(&["signal", "get", "--json"]);
    assert!(empty_json.status.success());
    assert_eq!(stdout_str(&empty_json).trim(), "{}");

    // Populated `/run/rvisor/signal` read in text and JSON modes (including `--root=` override)
    fs::write(
        fx.guest_dir.join("signal"),
        "cloned 10\nresumed 34\nmaintenance 12\n",
    )
    .unwrap();
    let read_text = fx.run_cli(&["signal", "get"]);
    assert!(read_text.status.success());
    assert_eq!(
        stdout_str(&read_text),
        "cloned 10\nresumed 34\nmaintenance 12\n"
    );

    let read_json = Command::new(bin_path())
        .env_remove("RVISOR_GUEST_DIR")
        .arg("signal")
        .arg("get")
        .arg(format!("--root={}", fx.guest_dir.display()))
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        read_json.status.success(),
        "stderr: {}",
        stderr_str(&read_json)
    );
    let json_out = stdout_str(&read_json);
    assert!(json_out.contains("\"cloned\": 10"));
    assert!(json_out.contains("\"resumed\": 34"));
    assert!(json_out.contains("\"maintenance\": 12"));

    // `signal set maintenance SIGUSR1 --json`
    let set_out = fx.run_cli(&["signal", "set", "maintenance", "SIGUSR1", "--json"]);
    assert!(set_out.status.success(), "stderr: {}", stderr_str(&set_out));
    let set_json = stdout_str(&set_out);
    assert!(set_json.contains("\"event\": \"maintenance\""));
    assert!(set_json.contains("\"signal\": \"SIGUSR1\""));
    assert!(set_json.contains("\"signo\": 10"));
    assert!(set_json.contains("\"updated\": true"));
    assert_eq!(
        fs::read_to_string(fx.guest_dir.join("signal")).unwrap(),
        "maintenance SIGUSR1\n"
    );

    // `signal clear maintenance --json`
    let clear_out = fx.run_cli(&["signal", "clear", "maintenance", "--json"]);
    assert!(
        clear_out.status.success(),
        "stderr: {}",
        stderr_str(&clear_out)
    );
    let clear_json = stdout_str(&clear_out);
    assert!(clear_json.contains("\"event\": \"maintenance\""));
    assert!(clear_json.contains("\"signo\": 0"));
    assert!(clear_json.contains("\"cleared\": true"));
    assert_eq!(
        fs::read_to_string(fx.guest_dir.join("signal")).unwrap(),
        "maintenance clear\n"
    );

    // Rejections: uncatchable signals (exit 1), invalid signal number (exit 1), bad event/arity (exit 2)
    for bad_sig in ["SIGKILL", "9", "SIGSTOP", "19", "99"] {
        let out = fx.run_cli(&["signal", "set", "maintenance", bad_sig]);
        assert_eq!(
            out.status.code(),
            Some(1),
            "expected exit 1 for signal `{bad_sig}`, stdout: {}, stderr: {}",
            stdout_str(&out),
            stderr_str(&out)
        );
    }

    let bad_event = fx.run_cli(&["signal", "set", "unknown_event", "SIGUSR1"]);
    assert_eq!(bad_event.status.code(), Some(2));
    assert!(stderr_str(&bad_event).contains("invalid signal event"));

    let missing_arg = fx.run_cli(&["signal", "set", "maintenance"]);
    assert_eq!(missing_arg.status.code(), Some(2));

    let missing_clear_arg = fx.run_cli(&["signal", "clear"]);
    assert_eq!(missing_clear_arg.status.code(), Some(2));
}

#[test]
fn cli_version_flags_and_subcommand_without_sandbox() {
    let nonexistent_root = tempfile::Builder::new()
        .prefix("rvisor-guest-nonexistent-")
        .tempdir()
        .expect("create nonexistent parent temp dir");
    let nonexistent = nonexistent_root.path().join("missing");
    let expected_text = format!("rvisor-guest {}", rvisor_guest::BINARY_VERSION_TAG);

    for args in [&["-V"][..], &["--version"][..], &["version"][..]] {
        let out = Command::new(bin_path())
            .env("RVISOR_GUEST_DIR", &nonexistent)
            .env("RVISOR_CGROUP_DIR", &nonexistent)
            .args(args)
            .output()
            .expect("spawn rvisor-guest");
        assert!(
            out.status.success(),
            "args={args:?} stderr={}",
            stderr_str(&out)
        );
        assert_eq!(stdout_str(&out).trim(), expected_text, "args={args:?}");
        assert!(stderr_str(&out).is_empty(), "args={args:?}");
    }

    for args in [&["version", "--json"][..], &["--json", "version"][..]] {
        let out = Command::new(bin_path())
            .env("RVISOR_GUEST_DIR", &nonexistent)
            .env("RVISOR_CGROUP_DIR", &nonexistent)
            .args(args)
            .output()
            .expect("spawn rvisor-guest");
        assert!(
            out.status.success(),
            "args={args:?} stderr={}",
            stderr_str(&out)
        );
        let stdout = stdout_str(&out);
        assert!(
            stdout.contains("\"binary\": \"rvisor-guest\""),
            "stdout={stdout}"
        );
        assert!(
            stdout.contains(&format!(
                "\"binary_version\": {}",
                rvisor_guest::BINARY_VERSION
            )),
            "stdout={stdout}"
        );
        assert!(
            stdout.contains(&format!(
                "\"binary_version_tag\": \"{}\"",
                rvisor_guest::BINARY_VERSION_TAG
            )),
            "stdout={stdout}"
        );
        assert!(stderr_str(&out).is_empty(), "args={args:?}");
    }

    let extra_arg = Command::new(bin_path())
        .env("RVISOR_GUEST_DIR", &nonexistent)
        .args(["version", "extra"])
        .output()
        .expect("spawn rvisor-guest");
    assert_eq!(extra_arg.status.code(), Some(2));
}
