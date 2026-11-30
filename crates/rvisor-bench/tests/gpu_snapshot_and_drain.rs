#![forbid(unsafe_code)]

//! Integration tests for Step 13 `rvisor-bench gpu-snapshot` and GPU sandbox drain
//! modeling in `rvisor-bench drain`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_bench::{
    DrainConfig, GpuSnapshotConfig, GpuSnapshotReport, compare_gpu_snapshot_reports,
    run_drain_scoreboard, run_gpu_snapshot_scoreboard,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "rvisor-bench-gpu13-{label}-{}-{id}",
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
fn gpu_snapshot_cli_self_test_json_save_and_compare() {
    let tmp = TempDir::new("self-test");
    let json_path = tmp.path().join("gpu-snapshot.json");
    let bin = env!("CARGO_BIN_EXE_rvisor-bench");

    let out = Command::new(bin)
        .args([
            "gpu-snapshot",
            "--self-test",
            "--vram-sizes",
            "64MiB,256MiB",
            "--runs",
            "3",
            "--json",
            json_path.to_str().unwrap(),
        ])
        .output()
        .expect("run gpu-snapshot --self-test");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("live_snapshot_resume"));
    assert!(stdout.contains("uuid_remap_clone"));
    assert!(stdout.contains("uvm_pre_lock_refusal"));
    assert!(stdout.contains("zero_checkpoint_handover"));
    assert!(stdout.contains("invariants_passed: true"));
    assert!(json_path.is_file());

    let saved = fs::read_to_string(&json_path).expect("read saved json");
    let parsed = GpuSnapshotReport::from_json(&saved).expect("parse saved json");
    assert_eq!(parsed.live_snapshot_resume.len(), 2);
    assert_eq!(parsed.uuid_remap_clone.len(), 2);
    assert_eq!(parsed.uvm_pre_lock_refusal.lock_call_count, 0);
    assert_eq!(parsed.zero_checkpoint_handover.checkpoint_count, 0);

    // Compare against the saved baseline: must pass with 0 regressions.
    let cmp_out = Command::new(bin)
        .args([
            "gpu-snapshot",
            "--self-test",
            "--vram-sizes",
            "64MiB,256MiB",
            "--runs",
            "3",
            "--compare",
            json_path.to_str().unwrap(),
        ])
        .output()
        .expect("run gpu-snapshot --compare");
    assert!(
        cmp_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&cmp_out.stderr)
    );
    let cmp_stdout = String::from_utf8_lossy(&cmp_out.stdout);
    assert!(cmp_stdout.contains("GPU Snapshot Comparison vs Baseline"));

    // Write a faster synthetic baseline so the current run triggers a regression exit.
    let mut faster = parsed.clone();
    faster.live_snapshot_resume[0]
        .snapshot_pause_ms
        .as_mut()
        .unwrap()
        .p50 = 10.0;
    let fast_path = tmp.path().join("faster-baseline.json");
    faster.save_json(&fast_path).expect("save faster baseline");
    let reg_out = Command::new(bin)
        .args([
            "gpu-snapshot",
            "--self-test",
            "--vram-sizes",
            "64MiB,256MiB",
            "--runs",
            "3",
            "--compare",
            fast_path.to_str().unwrap(),
        ])
        .output()
        .expect("run gpu-snapshot regression check");
    assert!(
        !reg_out.status.success(),
        "expected regression check to exit non-zero"
    );
    assert!(String::from_utf8_lossy(&reg_out.stderr).contains("regression"));
}

#[test]
fn gpu_snapshot_cli_unavailable_handling_strict_vs_allow() {
    let tmp = TempDir::new("unavail");
    let json_path = tmp.path().join("unavail.json");
    let bin = env!("CARGO_BIN_EXE_rvisor-bench");

    // Without --allow-unavailable, missing binaries/probes must exit non-zero.
    let strict = Command::new(bin)
        .args([
            "gpu-snapshot",
            "--vram-sizes",
            "64MiB",
            "--runs",
            "1",
            "--warden",
            "/nonexistent/rvisor-warden",
            "--gpuio-broker",
            "/nonexistent/rvisor-warden-gpuio",
            "--cuda-probe",
            "/nonexistent/cuda_probe",
            "--uvm-probe",
            "/nonexistent/uvm_probe",
        ])
        .output()
        .expect("run strict native gpu-snapshot");
    assert!(!strict.status.success());

    // With --allow-unavailable, it writes truthful N/A cells and exits 0.
    let allowed = Command::new(bin)
        .args([
            "gpu-snapshot",
            "--vram-sizes",
            "64MiB",
            "--runs",
            "1",
            "--warden",
            "/nonexistent/rvisor-warden",
            "--gpuio-broker",
            "/nonexistent/rvisor-warden-gpuio",
            "--cuda-probe",
            "/nonexistent/cuda_probe",
            "--uvm-probe",
            "/nonexistent/uvm_probe",
            "--allow-unavailable",
            "--json",
            json_path.to_str().unwrap(),
        ])
        .output()
        .expect("run --allow-unavailable gpu-snapshot");
    assert!(
        allowed.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&allowed.stderr)
    );
    let stdout = String::from_utf8_lossy(&allowed.stdout);
    assert!(stdout.contains("N/A"));
    let parsed =
        GpuSnapshotReport::from_json(&fs::read_to_string(&json_path).unwrap()).expect("parse json");
    assert!(parsed.has_unavailable());
}

#[test]
fn gpu_snapshot_all_four_invariants_enforced() {
    let cfg = GpuSnapshotConfig {
        self_test: true,
        vram_sizes: vec![64 * 1024 * 1024],
        runs: 2,
        ..GpuSnapshotConfig::default()
    };
    let report = run_gpu_snapshot_scoreboard(&cfg).expect("self-test report");
    assert!(report.validate_invariants().is_ok());

    let mut bad_lock = report.clone();
    bad_lock.uvm_pre_lock_refusal.lock_call_count = 1;
    assert!(bad_lock.validate_invariants().is_err());

    let mut bad_ckpt = report.clone();
    bad_ckpt.zero_checkpoint_handover.checkpoint_count = 1;
    assert!(bad_ckpt.validate_invariants().is_err());

    let mut bad_epoch = report.clone();
    bad_epoch.zero_checkpoint_handover.broker_epoch_after =
        bad_epoch.zero_checkpoint_handover.broker_epoch_before;
    assert!(bad_epoch.validate_invariants().is_err());

    let mut bad_source = report.clone();
    bad_source.live_snapshot_resume[0].source_kept_running = false;
    assert!(bad_source.validate_invariants().is_err());

    let mut bad_remap = report.clone();
    bad_remap.uuid_remap_clone[0].uuid_remapped = false;
    assert!(bad_remap.validate_invariants().is_err());

    let cmp = compare_gpu_snapshot_reports(&report, &report, 15.0);
    assert!(cmp.passed());
}

#[test]
fn drain_sim_with_gpu_reports_checkpointable_and_pre_lock_refusals() {
    let cfg = DrainConfig {
        sim: true,
        jobs: 10,
        gpu_checkpointable_jobs: 3,
        gpu_non_checkpointable_jobs: 2,
        gpu_vram_mib: 256,
        gpu_checkpoint_bw_mib_s: 2048,
        notice_window_ms: 30_000,
        ..DrainConfig::default()
    };
    let report = run_drain_scoreboard(&cfg).expect("run drain with gpu");
    assert!(report.is_complete());
    assert!(report.within_notice_budget());
    assert_eq!(report.total_jobs, 15);
    assert_eq!(report.unaccounted_jobs, 0);
    assert_eq!(report.hard_kills, 0);

    let gpu = report.gpu_drain.as_ref().expect("gpu_drain present");
    assert_eq!(gpu.checkpointable_jobs, 3);
    assert_eq!(gpu.checkpointable_moved, 3);
    assert_eq!(gpu.checkpointable_hard_killed, 0);
    assert_eq!(gpu.non_checkpointable_jobs, 2);
    assert_eq!(gpu.non_checkpointable_terminated, 2);
    assert_eq!(gpu.pre_lock_refusals, 2);
    assert_eq!(gpu.gpu_vram_mib_per_job, 256);
    assert!(gpu.checkpointable_p50_ms >= 150.0);
    assert!(gpu.non_checkpointable_max_ms < gpu.checkpointable_p50_ms);

    let table = report.format_table();
    assert!(table.contains("GPU Sandbox Drain"));
    assert!(table.contains("pre_lock_refusals=2"));
    let json = report.format_json();
    assert!(json.contains("\"gpu_drain\":{"));
    assert!(json.contains("\"pre_lock_refusals\":2"));
}

#[test]
fn drain_sim_gpu_notice_window_overrun_records_hard_kills_and_fails_notice_sla() {
    // 4096 MiB at 1024 MiB/s -> 4000 ms + 25 ms = 4025 ms > 1000 ms notice window.
    let cfg = DrainConfig {
        sim: true,
        jobs: 4,
        gpu_checkpointable_jobs: 2,
        gpu_non_checkpointable_jobs: 1,
        gpu_vram_mib: 4096,
        gpu_checkpoint_bw_mib_s: 1024,
        notice_window_ms: 1_000,
        ..DrainConfig::default()
    };
    let report = run_drain_scoreboard(&cfg).expect("run drain overrun");
    assert_eq!(report.unaccounted_jobs, 0);
    assert!(report.is_complete());
    assert!(!report.within_notice_budget());
    assert_eq!(report.hard_kills, 2);

    let gpu = report.gpu_drain.as_ref().expect("gpu_drain present");
    assert_eq!(gpu.checkpointable_moved, 0);
    assert_eq!(gpu.checkpointable_hard_killed, 2);
    assert_eq!(gpu.non_checkpointable_terminated, 1);
    assert_eq!(gpu.pre_lock_refusals, 1);
}

#[test]
fn drain_sim_without_gpu_flags_is_unchanged() {
    let cfg = DrainConfig {
        sim: true,
        jobs: 12,
        ..DrainConfig::default()
    };
    let report = run_drain_scoreboard(&cfg).expect("default drain sim");
    assert!(report.gpu_drain.is_none());
    assert_eq!(report.total_jobs, 12);
    assert_eq!(report.unaccounted_jobs, 0);
    assert!(!report.format_table().contains("GPU Sandbox Drain"));
    assert!(!report.format_json().contains("\"gpu_drain\""));
}

#[test]
fn drain_cli_with_gpu_flag_prints_gpu_row() {
    let bin = env!("CARGO_BIN_EXE_rvisor-bench");
    let out = Command::new(bin)
        .args(["drain", "--sim", "--jobs", "10", "--with-gpu"])
        .output()
        .expect("run drain --sim --jobs 10 --with-gpu");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("total_jobs          : 14"));
    assert!(stdout.contains("unaccounted_jobs    : 0"));
    assert!(stdout.contains("GPU Sandbox Drain"));
    assert!(stdout.contains("pre_lock_refusals=2"));
}

#[test]
fn drain_sim_zero_notice_window_accounts_non_checkpointable_hard_kills_and_overflow_errors() {
    let cfg = DrainConfig {
        sim: true,
        jobs: 2,
        gpu_checkpointable_jobs: 1,
        gpu_non_checkpointable_jobs: 2,
        gpu_vram_mib: 64,
        gpu_checkpoint_bw_mib_s: 2048,
        notice_window_ms: 0,
        ..DrainConfig::default()
    };
    let report = run_drain_scoreboard(&cfg).expect("zero notice window drain");
    assert!(report.is_complete());
    assert!(!report.within_notice_budget());
    assert_eq!(report.hard_kills, 3);

    let gpu = report.gpu_drain.as_ref().expect("gpu_drain present");
    assert_eq!(gpu.checkpointable_moved, 0);
    assert_eq!(gpu.checkpointable_hard_killed, 1);
    assert_eq!(gpu.non_checkpointable_terminated, 0);
    assert_eq!(gpu.non_checkpointable_hard_killed, 2);
    assert_eq!(gpu.pre_lock_refusals, 2);

    let table = report.format_table();
    assert!(table.contains("hard_killed=2, pre_lock_refusals=2"));
    let json = report.format_json();
    assert!(json.contains("\"non_checkpointable_hard_killed\":2"));

    let overflow_cfg = DrainConfig {
        sim: true,
        jobs: 1,
        gpu_checkpointable_jobs: usize::MAX,
        gpu_non_checkpointable_jobs: 1,
        ..DrainConfig::default()
    };
    let err = run_drain_scoreboard(&overflow_cfg).unwrap_err();
    assert!(err.contains("overflows"), "got: {err}");
}

#[test]
fn gpu_snapshot_runtime_error_fails_invariants_and_renders_distinct_from_unavailable() {
    let cfg = GpuSnapshotConfig {
        self_test: true,
        vram_sizes: vec![64 * 1024 * 1024],
        runs: 1,
        allow_unavailable: true,
        ..GpuSnapshotConfig::default()
    };
    let mut report = run_gpu_snapshot_scoreboard(&cfg).expect("self-test report");
    report.live_snapshot_resume[0].unavailable_reason = Some("no NVIDIA GPU detected".to_owned());
    report.zero_checkpoint_handover.error =
        Some("missing/invalid probe telemetry key `broker_epoch_after`".to_owned());

    assert!(report.has_unavailable());
    assert!(report.has_errors());
    let errs = report.validate_invariants().unwrap_err();
    assert!(
        errs.iter()
            .any(|e| e.contains("zero_checkpoint_handover: runtime error"))
    );

    let table = report.render_table();
    assert!(table.contains("N/A (unavailable): no NVIDIA GPU detected"));
    assert!(table.contains("ERROR: missing/invalid probe telemetry key `broker_epoch_after`"));

    let roundtrip = GpuSnapshotReport::from_json(&report.to_json()).expect("roundtrip json");
    assert!(roundtrip.has_errors());
    assert!(roundtrip.validate_invariants().is_err());
}
