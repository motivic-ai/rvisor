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
    DrainConfig, DrainReport, JoinReport, JoinTarget, MetricCell, PhaseStatus, RuntimeBenchConfig,
    RuntimeBenchReport, RuntimeColumn, run_drain_scoreboard, run_runtime_scoreboard,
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
        ..DrainConfig::default()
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
        rvisor_platforms: Vec::new(),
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
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        assert!(
            report.workload_kind.contains("freestanding-static-elf"),
            "expected freestanding probe on Linux x86_64/aarch64, got: {}",
            report.workload_kind
        );
        assert!(matches!(
            report.native.syscall_ns,
            MetricCell::Measured { .. }
        ));
        assert!(matches!(
            report.native.syscall_libc_ns,
            MetricCell::Measured { .. }
        ));
        assert!(matches!(
            report.native.page_fault_us,
            MetricCell::Measured {
                detail: Some(ref d),
                ..
            } if d.contains("mmap+fault=")
        ));
        assert!(matches!(
            report.native.memory_kib,
            MetricCell::Measured { .. }
        ));
        assert!(matches!(
            report.native.tcp_rtt_us,
            MetricCell::Measured { unit: "us", detail: Some(ref d), .. } if d.contains("p99=")
        ));
        assert!(matches!(
            report.native.tcp_bulk_mbps,
            MetricCell::Measured { value, unit: "Mbps", .. } if value > 0.0
        ));
    }
    assert!(matches!(report.runsc.startup_ms, MetricCell::Empty { .. }));
    assert!(matches!(
        report.rvisor[0].startup_ms,
        MetricCell::Empty { .. }
    ));

    let table = report.format_table();
    assert!(table.contains("| Metric | native (host) |"));
    assert!(table.contains("rvisor-warden not supplied"));

    report.save_json(&baseline).expect("save runtime baseline");
    let diff = report
        .compare_baseline_file(&baseline)
        .expect("compare runtime baseline");
    assert!(diff.contains("native.startup_ms"));
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    assert!(diff.contains("native.syscall_libc_ns"), "{diff}");
    assert!(diff.contains("native.tcp_rtt_us") && diff.contains("native.tcp_bulk_mbps"));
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
        rvisor_platforms: Vec::new(),
        probe_bin: None,
        skip_runsc: true,
    };
    let report = run_runtime_scoreboard(&cfg).expect("run runtime with mock warden");
    assert!(matches!(
        report.rvisor[0].startup_ms,
        MetricCell::Measured { .. }
    ));
    assert!(matches!(
        report.rvisor[0].snapshot_ms,
        MetricCell::Empty { .. }
    ));
    assert!(matches!(
        report.rvisor[0].restore_ms,
        MetricCell::Empty { .. }
    ));
}

#[cfg(unix)]
#[test]
fn runtime_scoreboard_measures_mock_warden_snapshot_roundtrip_and_compares_baseline() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new("runtime-warden-snap");
    let baseline = tmp.path().join("runtime-snap.json");
    let mock_warden = tmp.path().join("mock-warden-snap");
    fs::write(
        &mock_warden,
        concat!(
            "#!/bin/sh\n",
            "set -eu\n",
            "if [ \"$1\" != \"--run\" ]; then exit 2; fi\n",
            "BIN=\"$2\"\n",
            "shift 2\n",
            "if [ \"${1:-}\" = \"--snapshot-roundtrip\" ]; then\n",
            "  shift 2\n",
            "  echo 'snapshot_ms=4.25 stw_ms=0.75 restore_ms=1.80 data_bytes=262144'\n",
            "  exit 0\n",
            "fi\n",
            "if [ \"${1:-}\" = \"--\" ]; then shift; fi\n",
            "exec \"$BIN\" \"$@\"\n",
        ),
    )
    .expect("write mock snapshot warden");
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
        rvisor_platforms: Vec::new(),
        probe_bin: None,
        skip_runsc: true,
    };
    let report = run_runtime_scoreboard(&cfg).expect("run runtime with snapshot mock warden");
    assert!(matches!(
        report.rvisor[0].snapshot_ms,
        MetricCell::Measured { value, detail: Some(ref d), .. }
            if (value - 4.25).abs() < 1e-6 && d.contains("stw=0.75 ms") && d.contains("data=256 KiB")
    ));
    assert!(matches!(
        report.rvisor[0].restore_ms,
        MetricCell::Measured { value, detail: Some(ref d), .. }
            if (value - 1.80).abs() < 1e-6 && d.contains("lazy")
    ));

    report.save_json(&baseline).expect("save snapshot baseline");
    let diff = report
        .compare_baseline_file(&baseline)
        .expect("compare snapshot baseline");
    assert!(diff.contains("rvisor.snapshot_ms"));
    assert!(diff.contains("rvisor.restore_ms"));
}

#[test]
fn drain_grace_ms_zero_counts_hard_kills_and_rejects_pending_baseline() {
    let tmp = TempDir::new("drain-hard-kill");
    let pending_path = tmp.path().join("pending.json");

    let cfg = DrainConfig {
        sim: true,
        jobs: 15,
        notice_window_ms: 30_000,
        grace_ms: 0,
        ..DrainConfig::default()
    };
    let report = run_drain_scoreboard(&cfg).expect("run grace_ms=0 drain");
    assert!(report.is_complete());
    assert_eq!(report.total_jobs, 15);
    assert_eq!(report.hard_kills, 15);
    assert_eq!(report.graceful_moves, 0);
    assert_eq!(report.graceful_stops, 0);
    assert_eq!(report.graceful_terminates, 0);
    assert_eq!(report.unaccounted_jobs, 0);

    let pending = DrainReport::unimplemented_skeleton(30_000);
    pending
        .save_json(&pending_path)
        .expect("save pending drain baseline");
    let err = report
        .compare_baseline_file(&pending_path)
        .expect_err("comparing against pending drain baseline must fail");
    assert!(err.contains("not measured"));
}

#[test]
fn compare_baseline_never_borrows_values_across_columns_or_pending_fields() {
    let tmp = TempDir::new("compare-isolation");

    // 1. Runtime baseline where `native.syscall_ns` is empty while `runsc.syscall_ns` is measured.
    let runtime_baseline_path = tmp.path().join("runtime-partial.json");
    let mut native_base = RuntimeColumn::unavailable("native", None, None, "partial");
    native_base.startup_ms = MetricCell::measured(0.40, "ms", None);
    let mut runsc_base = RuntimeColumn::unavailable("runsc", None, Some("systrap".into()), "p");
    runsc_base.syscall_ns = MetricCell::measured(2500.0, "ns/call", None);
    let base_runtime = RuntimeBenchReport {
        binary_version: rvisor_protocol::BINARY_VERSION_TAG.to_owned(),
        host_os: "linux",
        host_arch: "x86_64",
        host_cpus: 4,
        workload_kind: "test".to_owned(),
        startup_iters: 3,
        syscall_iters: 1000,
        pagefault_pages: 16,
        native: native_base,
        runsc: runsc_base,
        rvisor: vec![RuntimeColumn::unavailable("rvisor", None, None, "pending")],
    };
    base_runtime
        .save_json(&runtime_baseline_path)
        .expect("save partial runtime baseline");

    let mut native_cur = RuntimeColumn::unavailable("native", None, None, "partial");
    native_cur.startup_ms = MetricCell::measured(0.35, "ms", None);
    native_cur.syscall_ns = MetricCell::measured(90.0, "ns/call", None);
    let cur_runtime = RuntimeBenchReport {
        native: native_cur,
        ..base_runtime.clone()
    };
    let diff = cur_runtime
        .compare_baseline_file(&runtime_baseline_path)
        .expect("compare partial runtime baseline");
    assert!(diff.contains("native.startup_ms"));
    assert!(
        !diff.contains("native.syscall_ns"),
        "native.syscall_ns must NOT borrow runsc's 2500.0 value: {diff}"
    );
    assert!(diff.contains("runsc.syscall_ns"));

    // 2. Join baseline where `shell_to_first_accept` is pending while a phase has a measured ms value.
    let join_baseline_path = tmp.path().join("join-pending.json");
    let mut pending_join = JoinReport::unimplemented_skeleton(JoinTarget::Local);
    pending_join.phases[1].status = PhaseStatus::Measured(std::time::Duration::from_millis(7));
    pending_join
        .save_json(&join_baseline_path)
        .expect("save pending join baseline");

    let mut measured_join = JoinReport::unimplemented_skeleton(JoinTarget::Local);
    measured_join.shell_to_first_accept =
        PhaseStatus::Measured(std::time::Duration::from_millis(1));
    let err = measured_join
        .compare_baseline_file(&join_baseline_path)
        .expect_err("must reject pending shell_to_first_accept instead of borrowing phase ms");
    assert!(err.contains("unmeasured"));
}

#[test]
fn join_live_fails_fast_when_invoked_from_non_bench_binary_without_hanging() {
    // `current_exe()` here is the `scoreboards` test binary, which rejects `null-worker`
    // immediately. Verify `measure_local_null_worker()` returns an error quickly instead
    // of deadlocking on `accept()`.
    let start = std::time::Instant::now();
    let res = JoinReport::measure_local_null_worker();
    assert!(res.is_err());
    assert!(
        start.elapsed() < std::time::Duration::from_secs(5),
        "measure_local_null_worker took too long on early child exit: {:?}",
        start.elapsed()
    );
}

#[test]
fn cli_rejects_live_with_ssh_and_emits_compare_with_json_on_stderr() {
    let tmp = TempDir::new("cli-flags");
    let baseline = tmp.path().join("drain.json");
    let bin = env!("CARGO_BIN_EXE_rvisor-bench");

    let bad = Command::new(bin)
        .args(["join", "--live", "--ssh", "example-host"])
        .output()
        .expect("run join --live --ssh");
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("cannot combine with `--ssh`"));

    let save_out = Command::new(bin)
        .args([
            "drain",
            "--sim",
            "--jobs",
            "12",
            "--save",
            baseline.to_str().unwrap(),
        ])
        .output()
        .expect("run drain --sim --save");
    assert!(save_out.status.success());

    let cmp_json = Command::new(bin)
        .args([
            "drain",
            "--sim",
            "--jobs",
            "12",
            "--json",
            "--compare",
            baseline.to_str().unwrap(),
        ])
        .output()
        .expect("run drain --sim --json --compare");
    assert!(cmp_json.status.success());
    let stdout = String::from_utf8_lossy(&cmp_json.stdout);
    let stderr = String::from_utf8_lossy(&cmp_json.stderr);
    assert!(stdout.trim().starts_with('{') && stdout.trim().ends_with('}'));
    assert!(stderr.contains("Drain Comparison vs Baseline"));
}

#[test]
fn runtime_platform_matrix_gets_one_keyed_column_per_platform() {
    let tmp = TempDir::new("platform-matrix");
    let path = tmp.path().join("matrix.json");
    let mut systrap = RuntimeColumn::unavailable("rvisor", None, Some("systrap".into()), "p");
    systrap.syscall_ns = MetricCell::measured(2000.0, "ns/call", None);
    let mut kvm = RuntimeColumn::unavailable("rvisor", None, Some("kvm".into()), "p");
    kvm.syscall_ns = MetricCell::measured(900.0, "ns/call", None);
    let report = RuntimeBenchReport {
        binary_version: rvisor_protocol::BINARY_VERSION_TAG.to_owned(),
        host_os: "linux",
        host_arch: "x86_64",
        host_cpus: 4,
        workload_kind: "test".to_owned(),
        startup_iters: 1,
        syscall_iters: 1,
        pagefault_pages: 1,
        native: RuntimeColumn::unavailable("native", None, None, "p"),
        runsc: RuntimeColumn::unavailable("runsc", None, Some("systrap".into()), "p"),
        rvisor: vec![systrap, kvm],
    };
    let table = report.format_table();
    assert!(table.contains("rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) |"));
    assert!(table.contains("|---|---|---|---|---|"));
    let json = report.format_json();
    assert!(json.contains("\"rvisor-systrap\":") && json.contains("\"rvisor-kvm\":"));
    assert!(!json.contains("\"rvisor\":"));
    report.save_json(&path).expect("save matrix baseline");
    let diff = report.compare_baseline_file(&path).expect("compare matrix");
    assert!(diff.contains("rvisor-systrap.syscall_ns") && diff.contains("rvisor-kvm.syscall_ns"));

    let auto = RuntimeColumn::unavailable("rvisor", None, Some("auto".into()), "p");
    assert_eq!(auto.key(), "rvisor");
}

#[cfg(unix)]
#[test]
fn runtime_platform_matrix_passes_rvisor_platform_to_each_warden_run() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new("platform-env");
    let mock_warden = tmp.path().join("mock-warden");
    fs::write(
        &mock_warden,
        "#!/bin/sh\nset -e\n[ \"${RVISOR_PLATFORM:-}\" = kvm ] || exit 1\nBIN=\"$2\"\nshift 2\nif [ \"${1:-}\" = \"--\" ]; then shift; fi\nexec \"$BIN\" \"$@\"\n",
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
        rvisor_platforms: vec!["kvm".to_owned(), "systrap".to_owned()],
        probe_bin: None,
        skip_runsc: true,
    };
    let report = run_runtime_scoreboard(&cfg).expect("run runtime platform matrix");
    assert_eq!(report.rvisor.len(), 2);
    assert_eq!(report.rvisor[0].key(), "rvisor-kvm");
    assert!(matches!(
        report.rvisor[0].startup_ms,
        MetricCell::Measured { .. }
    ));
    assert_eq!(report.rvisor[1].key(), "rvisor-systrap");
    assert!(matches!(
        report.rvisor[1].startup_ms,
        MetricCell::Empty { .. }
    ));
}

#[test]
fn drain_live_null_worker_completes_with_zero_unaccounted_jobs_and_cordon_refusal() {
    let tmp = TempDir::new("drain-live-null");
    let baseline = tmp.path().join("drain-live-null.json");
    let bin = env!("CARGO_BIN_EXE_rvisor-bench");

    let out = Command::new(bin)
        .args([
            "drain",
            "--live",
            "--worker",
            "null",
            "--jobs",
            "40",
            "--save",
            baseline.to_str().unwrap(),
        ])
        .output()
        .expect("run drain --live --worker null");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("mode: live-null"), "stdout: {stdout}");
    assert!(
        stdout.contains("total_jobs          : 40"),
        "stdout: {stdout}"
    );
    assert!(
        stdout.contains("unaccounted_jobs    : 0"),
        "stdout: {stdout}"
    );
    assert!(
        stdout.contains("graceful_terminates : 40"),
        "stdout: {stdout}"
    );
    assert!(
        stdout.contains("completeness        : PASS"),
        "stdout: {stdout}"
    );
    assert!(baseline.is_file());

    let cmp = Command::new(bin)
        .args([
            "drain",
            "--live",
            "--worker",
            "null",
            "--jobs",
            "40",
            "--grace-ms",
            "0",
            "--json",
            "--compare",
            baseline.to_str().unwrap(),
        ])
        .output()
        .expect("run drain --live --worker null --grace-ms 0 --json --compare");
    assert!(
        cmp.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&cmp.stderr)
    );
    let json_out = String::from_utf8_lossy(&cmp.stdout);
    assert!(
        json_out.contains("\"mode\":\"live-null\""),
        "json: {json_out}"
    );
    assert!(json_out.contains("\"hard_kills\":40"), "json: {json_out}");
    assert!(
        json_out.contains("\"unaccounted_jobs\":0"),
        "json: {json_out}"
    );
    let stderr = String::from_utf8_lossy(&cmp.stderr);
    assert!(stderr.contains("Drain Comparison vs Baseline"));
}

#[test]
fn drain_cli_rejects_sim_and_live_together() {
    let bin = env!("CARGO_BIN_EXE_rvisor-bench");
    let out = Command::new(bin)
        .args(["drain", "--sim", "--live"])
        .output()
        .expect("run drain --sim --live");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("cannot combine `--sim` and `--live`"),
        "stderr: {stderr}"
    );
}

#[test]
fn cli_version_flags_print_monotonic_binary_version() {
    let bin = env!("CARGO_BIN_EXE_rvisor-bench");
    let expected = format!("rvisor-bench {}\n", rvisor_protocol::BINARY_VERSION_TAG);
    for flag in ["-V", "--version"] {
        let out = Command::new(bin)
            .arg(flag)
            .output()
            .expect("run rvisor-bench version flag");
        assert!(
            out.status.success(),
            "flag {flag} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            expected,
            "unexpected stdout for {flag}"
        );
    }
}
