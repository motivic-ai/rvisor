#![forbid(unsafe_code)]

//! Black-box CLI integration tests for the `rvisor-guest` binary.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static NEXT_CLI_TEMP_ID: AtomicU64 = AtomicU64::new(0);

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_rvisor-guest")
}

struct CliFixture {
    root: PathBuf,
    guest_dir: PathBuf,
    cgroup_dir: PathBuf,
}

impl CliFixture {
    fn new(label: &str) -> Self {
        let id = NEXT_CLI_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "rvisor-guest-cli-{}-{}-{id}",
            std::process::id(),
            label
        ));
        let guest_dir = root.join("run-rvisor");
        let cgroup_dir = root.join("cgroup");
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
        fs::write(guest_dir.join("lifetime"), "7200\n").unwrap();
        fs::write(
            guest_dir.join("snapshot"),
            "role parent\nsnapshot_id snap-cli-1\nmanifest_digest sha256:aaaabbbb\n",
        )
        .unwrap();
        fs::write(
            guest_dir.join("fork"),
            "role clone\nmanifest_digest sha256:ccccdddd\n",
        )
        .unwrap();
        fs::write(guest_dir.join("meta/sandbox_id"), "1:99\n").unwrap();
        fs::write(guest_dir.join("meta/template"), "python-3.12\n").unwrap();
        fs::write(guest_dir.join("meta/region"), "eu-west-1\n").unwrap();
        fs::write(guest_dir.join("meta/tier"), "general\n").unwrap();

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

impl Drop for CliFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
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
    assert!(out.contains("\"sandbox_id\": \"1:99\""));
    assert!(out.contains("\"template\": \"python-3.12\""));
    assert!(out.contains("\"region\": \"eu-west-1\""));
    assert!(out.contains("\"tier\": \"general\""));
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
    assert!(text.contains("sandbox_id: 1:99"));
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

    // Watch with concurrent writer bumping `cloned` and `maintenance`.
    let events_path = fx.guest_dir.join("events");
    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(40));
        fs::write(&events_path, "cloned 2\nresumed 0\nmaintenance 1\n").unwrap();
    });

    let watch_out = fx.run_cli(&[
        "events",
        "--watch",
        "--interval-ms",
        "10",
        "--timeout-ms",
        "3000",
        "--json",
    ]);
    writer.join().unwrap();
    assert!(
        watch_out.status.success(),
        "stderr: {}",
        stderr_str(&watch_out)
    );
    let watch_json = stdout_str(&watch_out);
    assert!(watch_json.contains("\"key\": \"cloned\""));
    assert!(watch_json.contains("\"current\": 2"));
    assert!(watch_json.contains("\"key\": \"maintenance\""));

    // Watch with `--count 2` emits two NDJSON lines.
    let events_path2 = fx.guest_dir.join("events");
    let writer2 = thread::spawn(move || {
        thread::sleep(Duration::from_millis(30));
        fs::write(&events_path2, "cloned 3\nresumed 0\nmaintenance 1\n").unwrap();
        thread::sleep(Duration::from_millis(40));
        fs::write(&events_path2, "cloned 3\nresumed 1\nmaintenance 1\n").unwrap();
    });

    let stream_out = fx.run_cli(&[
        "events",
        "--watch",
        "--count",
        "2",
        "--interval-ms",
        "10",
        "--timeout-ms",
        "3000",
        "--json",
    ]);
    writer2.join().unwrap();
    assert!(
        stream_out.status.success(),
        "stderr: {}",
        stderr_str(&stream_out)
    );
    let stream_stdout = stdout_str(&stream_out);
    let lines: Vec<&str> = stream_stdout.lines().collect();
    assert_eq!(lines.len(), 2, "expected 2 NDJSON lines, got {lines:?}");
    assert!(lines[0].contains("\"key\":\"cloned\""));
    assert!(lines[1].contains("\"key\":\"resumed\""));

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

    // `maintenance`
    let maint = fx.run_cli(&["maintenance", "--json"]);
    assert!(maint.status.success());
    assert!(stdout_str(&maint).contains("\"kind\": \"migrate\""));
    assert!(stdout_str(&maint).contains("\"kind\": \"pause\""));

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

    // `snapshot`
    let snap = fx.run_cli(&["snapshot", "--mode", "durable", "--json"]);
    assert!(snap.status.success(), "stderr: {}", stderr_str(&snap));
    let snap_out = stdout_str(&snap);
    assert!(snap_out.contains("\"role\": \"parent\""));
    assert!(snap_out.contains("\"snapshot_id\": \"snap-cli-1\""));
    assert!(
        fs::read_to_string(fx.guest_dir.join("snapshot"))
            .unwrap()
            .contains("action snapshot\nmode durable\n")
    );

    // `fork`
    let fork = fx.run_cli(&["fork"]);
    assert!(fork.status.success(), "stderr: {}", stderr_str(&fork));
    let fork_out = stdout_str(&fork);
    assert!(fork_out.contains("role: clone"));
    assert!(fork_out.contains("manifest_digest: sha256:ccccdddd"));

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

    // `limits` (also works when RVISOR_GUEST_DIR points to a non-existent path!)
    let limits = Command::new(bin_path())
        .env("RVISOR_GUEST_DIR", fx.root.join("no-guest-dir"))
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
        .arg(fx.root.join("missing-rvisor"))
        .arg("info")
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(1));
    assert!(stderr_str(&missing).contains("not inside an rvisor sandbox"));
}
