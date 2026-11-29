#![forbid(unsafe_code)]

//! Integration tests for `rvisor-bench` scoreboards (`join --live`, `drain --sim`,
//! and 3-column `runtime` comparator with baseline `--save`/`--compare`).
//!
//! Shared-machine isolation: ephemeral ports (`127.0.0.1:0`), unique PID+counter temp
//! directories cleaned on drop, and zero dependency on `runsc` being installed.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_bench::{
    DrainConfig, MetricCell, RuntimeBenchConfig, run_drain_scoreboard, run_runtime_scoreboard,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "rvisor-bench-sb-{label}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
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

#[test]
fn drain_scoreboard_sim_achieves_zero_unaccounted_and_saves_compares_baseline() {
    let tmp = TempDir::new("drain");
    let baseline_path = tmp.path().join("drain-baseline.json");

    let cfg = DrainConfig {
        sim: true,
        jobs: 60,
        notice_window_ms: 30_000,
        grace_ms: 5_000,
    };
    let report = run_drain_scoreboard(&cfg).expect("run simulated drain");
    assert!(report.is_complete());
    assert!(report.within_notice_budget());
    assert_eq!(report.total_jobs, 60);
    assert_eq!(report.unaccounted_jobs, 0);
    assert_eq!(report.graceful_moves, 20);
    assert_eq!(report.graceful_stops, 20);
    assert_eq!(report.graceful_terminates, 20);
    assert_eq!(report.hard_kills, 0);

    let table = report.format_table();
    assert!(table.contains("completeness        : PASS"));
    let json = report.format_json();
    assert!(json.contains("\"scoreboard\":\"drain\""));
    assert!(json.contains("\"unaccounted_jobs\":0"));

    report
        .save_json(&baseline_path)
        .expect("save drain baseline");
    let diff = report
        .compare_baseline_file(&baseline_path)
        .expect("compare drain baseline");
    assert!(diff.contains("unaccounted_jobs : 0 vs 0"));
}

#[test]
fn join_live_cli_measures_null_worker_join_and_supports_save_compare() {
    let tmp = TempDir::new("join-live");
    let baseline = tmp.path().join("join.json");
    let bin = env!("CARGO_BIN_EXE_rvisor-bench");

    let out1 = Command::new(bin)
        .args(["join", "--live", "--save", baseline.to_str().unwrap()])
        .output()
        .expect("run join --live");
    assert!(
        out1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    assert!(stdout1.contains("shell_to_first_accept"));
    assert!(!stdout1.contains("shell_to_first_accept       : pending"));
    assert!(baseline.is_file());

    let out2 = Command::new(bin)
        .args(["join", "--live", "--compare", baseline.to_str().unwrap()])
        .output()
        .expect("run join --live --compare");
    assert!(
        out2.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    assert!(stdout2.contains("Join Comparison vs Baseline"));
}

#[test]
fn runtime_scoreboard_measures_native_and_handles_missing_runsc_and_warden_truthfully() {
    let tmp = TempDir::new("runtime");
    let baseline = tmp.path().join("runtime.json");

    let cfg = RuntimeBenchConfig {
        startup_iters: 3,
        syscall_iters: 10_000,
        pagefault_pages: 128,
        runsc_bin: None,
        runsc_platform: "systrap".to_owned(),
        warden_bin: None,
        probe_bin: None,
        skip_runsc: true,
    };
    let report = run_runtime_scoreboard(&cfg).expect("run runtime scoreboard");
    assert!(matches!(
        report.native.startup_ms,
        MetricCell::Measured { .. }
    ));
    assert!(matches!(
        report.native.snapshot_ms,
        MetricCell::Empty { .. }
    ));
    assert!(matches!(report.runsc.startup_ms, MetricCell::Empty { .. }));
    assert!(matches!(report.rvisor.startup_ms, MetricCell::Empty { .. }));

    let table = report.format_table();
    assert!(table.contains("| Metric | native (host) |"));
    assert!(table.contains("rvisor-warden not supplied"));

    report.save_json(&baseline).expect("save runtime baseline");
    let diff = report
        .compare_baseline_file(&baseline)
        .expect("compare runtime baseline");
    assert!(diff.contains("native.startup_ms"));
}

#[cfg(unix)]
#[test]
fn runtime_scoreboard_invokes_mock_warden_direct_flag() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new("runtime-warden");
    let mock_warden = tmp.path().join("mock-warden");
    fs::write(
        &mock_warden,
        "#!/bin/sh\nset -e\nif [ \"$1\" != \"--run\" ]; then exit 2; fi\nBIN=\"$2\"\nshift 2\nif [ \"${1:-}\" = \"--\" ]; then shift; fi\nexec \"$BIN\" \"$@\"\n",
    )
    .expect("write mock warden");
    let mut perms = fs::metadata(&mock_warden).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&mock_warden, perms).unwrap();

    let cfg = RuntimeBenchConfig {
        startup_iters: 2,
        syscall_iters: 5_000,
        pagefault_pages: 64,
        runsc_bin: None,
        runsc_platform: "systrap".to_owned(),
        warden_bin: Some(mock_warden),
        probe_bin: None,
        skip_runsc: true,
    };
    let report = run_runtime_scoreboard(&cfg).expect("run runtime with mock warden");
    assert!(matches!(
        report.rvisor.startup_ms,
        MetricCell::Measured { .. }
    ));
}
