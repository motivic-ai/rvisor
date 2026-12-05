use crate::gpu::DiscoveredGpu;
use rvisor_blob::{BlobStore, IndexKind};
use rvisor_protocol::RuntimeSnapshotCommitted;
use rvisor_protocol::SnapshotParts as ProtoParts;
use rvisor_warden_gpu::snapshot::GpuSnapshotImage;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use super::control_rows::*;
use super::native_rows::*;
use super::probe::*;
use super::report::*;
use super::session::*;
use super::*;

#[test]
fn a_line_that_arrives_after_the_call_is_found_and_a_missing_one_times_out() {
    let lines = Arc::new(Mutex::new(vec!["noise".to_owned()]));
    let late = Arc::clone(&lines);
    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        late.lock().unwrap().push("  key: value".to_owned());
    });
    assert_eq!(
        wait_for_line(&lines, "key: ", Duration::from_secs(10)).as_deref(),
        Some("value")
    );
    writer.join().unwrap();
    let start = Instant::now();
    assert_eq!(
        wait_for_line(&lines, "absent", Duration::from_millis(30)),
        None
    );
    assert!(start.elapsed() >= Duration::from_millis(30));
}

#[test]
fn config_validation_and_vram_size_parsing() {
    let cfg = GpuSnapshotConfig::default();
    assert_eq!(cfg.runs, 3);
    assert_eq!(cfg.vram_sizes, DEFAULT_VRAM_SIZES_BYTES);
    assert!(cfg.validate().is_ok());

    let parsed = GpuSnapshotConfig::parse_vram_sizes("64MiB, 256MiB, 1GiB").unwrap();
    assert_eq!(parsed, DEFAULT_VRAM_SIZES_BYTES);
    assert!(GpuSnapshotConfig::parse_vram_sizes("").is_err());
    assert!(GpuSnapshotConfig::parse_vram_sizes("0MiB").is_err());
    assert!(GpuSnapshotConfig::parse_vram_sizes("500B").is_err());

    let bad = GpuSnapshotConfig {
        runs: 0,
        ..GpuSnapshotConfig::default()
    };
    assert!(bad.validate().is_err());
}

#[test]
fn parse_nvidia_smi_csv_and_identical_pair_detection() {
    let csv = "\
0, NVIDIA H100 80GB HBM3, GPU-11111111-2222-3333-4444-555555555555, 00000000:00:04.0, 81559, 580.95.05
1, NVIDIA H100 80GB HBM3, GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee, 00000000:00:05.0, 81559, 580.95.05
";
    let gpus = parse_nvidia_smi_csv(csv);
    assert_eq!(gpus.len(), 2);
    assert_eq!(gpus[0].index, 0);
    assert_eq!(gpus[0].name, "NVIDIA H100 80GB HBM3");
    assert_eq!(gpus[0].pci_bus_id, "0000:00:04.0");
    assert_eq!(gpus[0].memory_total_mib, 81559);
    assert_eq!(parse_driver_major(&gpus[0].driver_version), Some(580));
    assert_eq!(gpus[1].pci_bus_id, "0000:00:05.0");

    let probe = HostGpuProbe {
        gpus,
        driver_version: Some("580.95.05".to_owned()),
        driver_major: Some(580),
        cuda_checkpoint_bin: None,
        libcuda_present: true,
        warden_bin: None,
        gpuio_broker_bin: None,
        missing_prerequisites: Vec::new(),
    };
    assert!(probe.supports_cuda_checkpoint());
    let pair = probe.identical_gpu_pair(&[]).unwrap();
    assert_eq!(pair.0, "GPU-11111111-2222-3333-4444-555555555555");
    assert_eq!(pair.1, "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee");

    let unknown = "GPU-00000000-0000-0000-0000-000000000000".to_owned();
    assert_eq!(probe.check_requested(&[]), Ok(()));
    assert_eq!(
        probe.check_requested(&[pair.0.clone(), pair.1.clone()]),
        Ok(())
    );
    let second = probe
        .check_requested(&[pair.0.clone(), unknown.clone()])
        .unwrap_err();
    assert!(
        second.contains(&unknown) && second.contains(&pair.1),
        "{second}"
    );
    assert!(probe.check_requested(&[unknown.clone(), pair.0]).is_err());
    let no_card = HostGpuProbe {
        gpus: Vec::new(),
        ..probe
    };
    assert_eq!(no_card.check_requested(&[unknown]), Ok(()));
}

#[test]
fn warden_cli_argv_matches_warden_contract_and_never_combines_snapshot_roundtrip() {
    let gpu0 = ProbedNvidiaGpu {
        index: 0,
        name: "NVIDIA H100 80GB HBM3".to_owned(),
        uuid: "GPU-11111111-2222-3333-4444-555555555555".to_owned(),
        pci_bus_id: "00000000:01:04.0".to_owned(),
        memory_total_mib: 81559,
        driver_version: "580.95.05".to_owned(),
    };
    let gpu1 = ProbedNvidiaGpu {
        index: 1,
        name: "NVIDIA H100 80GB HBM3".to_owned(),
        uuid: "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_owned(),
        pci_bus_id: "0000:02:05.0".to_owned(),
        memory_total_mib: 81559,
        driver_version: "580.95.05".to_owned(),
    };

    let live_spec =
        format_nvidia_gpu_spec(&gpu0, &gpu0.uuid, DEFAULT_GUEST_PCI).expect("live spec");
    assert_eq!(
        live_spec,
        "minor=0,id=0x104,uuid=GPU-11111111-2222-3333-4444-555555555555,pci=0000:01:04.0,guest-uuid=GPU-11111111-2222-3333-4444-555555555555,guest-pci=0000:00:00.0"
    );

    let clone_spec =
        format_nvidia_gpu_spec(&gpu1, &gpu0.uuid, DEFAULT_GUEST_PCI).expect("clone spec");
    assert_eq!(
        clone_spec,
        "minor=1,id=0x205,uuid=GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee,pci=0000:02:05.0,guest-uuid=GPU-11111111-2222-3333-4444-555555555555,guest-pci=0000:00:00.0"
    );

    let argv = build_warden_gpu_run_args(
        Path::new("/tmp/gpuio.sock"),
        "580.95.05",
        &clone_spec,
        Path::new("/opt/cuda_probe"),
        &[
            "--vram-bytes".to_owned(),
            "67108864".to_owned(),
            "--clone-serve".to_owned(),
        ],
    );
    assert_eq!(
        argv,
        vec![
            "--gpu-broker",
            "/tmp/gpuio.sock",
            "--nvidia-driver",
            "580.95.05",
            "--nvidia-gpu",
            clone_spec.as_str(),
            "--run",
            "/opt/cuda_probe",
            "--",
            "--vram-bytes",
            "67108864",
            "--clone-serve",
        ]
    );
    assert!(!argv.iter().any(|a| a.starts_with("--snapshot-roundtrip")));
}

#[test]
fn missing_or_invalid_probe_telemetry_keys_error_and_fail_invariants() {
    // Scenario 1: live_snapshot_resume
    assert!(
        parse_live_snapshot_telemetry("snapshot_pause_ms=12.5 checkpoint_count=1", 10.0)
            .unwrap_err()
            .contains("source_kept_running")
    );
    assert!(
        parse_live_snapshot_telemetry("source_kept_running=true", 10.0)
            .unwrap_err()
            .contains("checkpoint_count")
    );
    assert!(
        parse_live_snapshot_telemetry("source_kept_running=maybe checkpoint_count=1", 10.0)
            .unwrap_err()
            .contains("source_kept_running")
    );
    let ok_live = parse_live_snapshot_telemetry(
        "snapshot_pause_ms=14.2 source_kept_running=true checkpoint_count=1",
        10.0,
    )
    .expect("valid live telemetry");
    assert!(ok_live.source_kept_running);
    assert_eq!(ok_live.checkpoint_count, 1);

    // Scenario 2: uuid_remap_clone
    assert!(
        parse_uuid_remap_clone_telemetry("clone_start_and_serve_ms=20.0", 10.0)
            .unwrap_err()
            .contains("uuid_remapped")
    );
    assert!(
        parse_uuid_remap_clone_telemetry("uuid_remapped=notabool", 10.0)
            .unwrap_err()
            .contains("uuid_remapped")
    );
    let ok_clone =
        parse_uuid_remap_clone_telemetry("clone_start_and_serve_ms=18.5 uuid_remapped=true", 10.0)
            .expect("valid clone telemetry");
    assert!(ok_clone.uuid_remapped);

    // Scenario 3: uvm_pre_lock_refusal
    assert!(
        parse_uvm_refusal_telemetry(
            "refused=true sandbox_unaffected=true refusal_reason=UVM active",
            1.0
        )
        .unwrap_err()
        .contains("lock_call_count")
    );
    assert!(
        parse_uvm_refusal_telemetry(
            "refused=true lock_call_count=0 sandbox_unaffected=true",
            1.0
        )
        .unwrap_err()
        .contains("refusal_reason")
    );
    let ok_uvm = parse_uvm_refusal_telemetry(
        "refused=true refusal_latency_ms=0.12 lock_call_count=0 sandbox_unaffected=true\nrefusal_reason=UVM memory active",
        1.0,
    )
    .expect("valid uvm telemetry");
    assert!(ok_uvm.refused);
    assert_eq!(ok_uvm.lock_call_count, 0);

    // Scenario 4: zero_checkpoint_handover
    for (missing_key, sample) in [
        (
            "checkpoint_count",
            "broker_epoch_before=1 broker_epoch_after=2 uvm_active=true guest_kept_running=true",
        ),
        (
            "broker_epoch_before",
            "checkpoint_count=0 broker_epoch_after=2 uvm_active=true guest_kept_running=true",
        ),
        (
            "broker_epoch_after",
            "checkpoint_count=0 broker_epoch_before=1 uvm_active=true guest_kept_running=true",
        ),
        (
            "uvm_active",
            "checkpoint_count=0 broker_epoch_before=1 broker_epoch_after=2 guest_kept_running=true",
        ),
        (
            "guest_kept_running",
            "checkpoint_count=0 broker_epoch_before=1 broker_epoch_after=2 uvm_active=true",
        ),
    ] {
        let err = parse_handover_telemetry(sample, 1.0).unwrap_err();
        assert!(
            err.contains(missing_key),
            "expected error mentioning `{missing_key}`, got `{err}`"
        );
    }

    // Verify a report carrying a telemetry error fails `validate_invariants()`.
    let cfg = GpuSnapshotConfig {
        self_test: true,
        vram_sizes: vec![64 * 1024 * 1024],
        runs: 1,
        ..GpuSnapshotConfig::default()
    };
    let mut report = run_gpu_snapshot_scoreboard(&cfg).expect("self-test");
    report.live_snapshot_resume[0].error =
        Some("missing/invalid probe telemetry key `source_kept_running`".to_owned());
    assert!(report.has_errors());
    let errs = report.validate_invariants().unwrap_err();
    assert!(errs.iter().any(|e| e.contains("runtime error")));
    let table = report.render_table();
    assert!(table.contains("ERROR: missing/invalid probe telemetry key `source_kept_running`"));
    let roundtrip = GpuSnapshotReport::from_json(&report.to_json()).expect("roundtrip error");
    assert_eq!(
        roundtrip.live_snapshot_resume[0].error.as_deref(),
        Some("missing/invalid probe telemetry key `source_kept_running`")
    );
}

#[test]
fn compare_handles_zero_baseline_and_non_finite_floats() {
    let cfg = GpuSnapshotConfig {
        self_test: true,
        vram_sizes: vec![64 * 1024 * 1024],
        runs: 2,
        ..GpuSnapshotConfig::default()
    };
    let mut baseline = run_gpu_snapshot_scoreboard(&cfg).expect("baseline");
    let mut current = baseline.clone();

    // base_ms == 0.0 -> cur_ms > 0.0 must be flagged as a regression.
    baseline.live_snapshot_resume[0]
        .snapshot_pause_ms
        .as_mut()
        .unwrap()
        .p50 = 0.0;
    current.live_snapshot_resume[0]
        .snapshot_pause_ms
        .as_mut()
        .unwrap()
        .p50 = 5.0;
    let cmp = compare_gpu_snapshot_reports(&current, &baseline, 15.0);
    assert!(!cmp.passed());
    assert!(cmp.regressions.iter().any(|r| r.contains("+inf%")));

    // Non-finite latency must be rejected as a regression.
    let mut nan_cur = baseline.clone();
    nan_cur
        .zero_checkpoint_handover
        .handover_pause_ms
        .as_mut()
        .unwrap()
        .p50 = f64::NAN;
    let cmp_nan = compare_gpu_snapshot_reports(&nan_cur, &baseline, 15.0);
    assert!(!cmp_nan.passed());
    assert!(cmp_nan.regressions.iter().any(|r| r.contains("non-finite")));

    // Non-finite JSON literal (1e400 -> overflows f64) must fail parsing.
    let bad_json = baseline.to_json().replace("0.085", "1e400");
    let parse_err = GpuSnapshotReport::from_json(&bad_json).unwrap_err();
    assert!(
        parse_err.contains("non-finite") || parse_err.contains("number out of range"),
        "got: {parse_err}"
    );
}

#[test]
fn self_test_runs_and_roundtrips_json_and_comparison() {
    let cfg = GpuSnapshotConfig {
        self_test: true,
        runs: 3,
        ..GpuSnapshotConfig::default()
    };
    let report = run_gpu_snapshot_scoreboard(&cfg).expect("self-test should pass");
    assert_eq!(report.mode, "self-test");
    assert!(report.invariants_passed);
    assert!(!report.has_unavailable());
    assert_eq!(report.live_snapshot_resume.len(), 3);
    assert_eq!(report.uuid_remap_clone.len(), 3);
    assert!(report.uvm_pre_lock_refusal.refused);
    assert!(report.uvm_pre_lock_refusal.sandbox_unaffected);
    assert_eq!(report.zero_checkpoint_handover.checkpoint_count, 0);
    assert!(
        report.zero_checkpoint_handover.broker_epoch_after
            > report.zero_checkpoint_handover.broker_epoch_before
    );

    let json = report.to_json();
    let parsed = GpuSnapshotReport::from_json(&json).expect("parse json");
    assert_eq!(parsed.live_snapshot_resume.len(), 3);
    assert_eq!(parsed.uuid_remap_clone.len(), 3);
    assert!(parsed.uvm_pre_lock_refusal.refused);
    assert_eq!(parsed.zero_checkpoint_handover.checkpoint_count, 0);

    let cmp = compare_gpu_snapshot_reports(&report, &parsed, 15.0);
    assert!(cmp.passed());
    assert_eq!(cmp.compared_metrics, 16); // 3 live + 9 stop/restore/helper + 3 clone + 1 handover
}

#[test]
fn baseline_comparison_detects_pause_stop_restore_and_clone_regressions() {
    let cfg = GpuSnapshotConfig {
        self_test: true,
        vram_sizes: vec![64 * 1024 * 1024],
        runs: 3,
        ..GpuSnapshotConfig::default()
    };
    let baseline = run_gpu_snapshot_scoreboard(&cfg).expect("baseline");
    let mut current = baseline.clone();
    current.live_snapshot_resume[0]
        .snapshot_pause_ms
        .as_mut()
        .unwrap()
        .p50 *= 1.30;
    current.stop_and_restore[0]
        .stop_snapshot_ms
        .as_mut()
        .unwrap()
        .p50 *= 1.30;
    current.stop_and_restore[0].restore_ms.as_mut().unwrap().p50 *= 1.30;
    current.uuid_remap_clone[0]
        .clone_start_and_serve_ms
        .as_mut()
        .unwrap()
        .p50 *= 1.25;

    let cmp = compare_gpu_snapshot_reports(&current, &baseline, 15.0);
    assert!(!cmp.passed());
    assert_eq!(cmp.regressions.len(), 4);
    assert!(cmp.summary.contains("[REGRESSION]"));
}

#[test]
fn assembled_ctx_error_distinguishes_unavailable_from_build_error() {
    let cfg = GpuSnapshotConfig {
        self_test: true,
        vram_sizes: vec![64 * 1024 * 1024],
        runs: 1,
        ..GpuSnapshotConfig::default()
    };
    let base = run_gpu_snapshot_scoreboard(&cfg).expect("self-test report");

    let unavail = AssembledCtxError::Unavailable("no helper binary".to_owned());
    let mut unavail_report = base.clone();
    unavail_report.live_snapshot_resume = vec![assembled_ctx_live_row(64 * 1024 * 1024, &unavail)];
    unavail_report.stop_and_restore =
        vec![assembled_ctx_stop_restore_row(64 * 1024 * 1024, &unavail)];
    unavail_report.uvm_pre_lock_refusal = assembled_ctx_uvm_result(&unavail);
    assert!(unavail_report.has_unavailable());
    assert!(!unavail_report.has_errors());
    assert!(unavail_report.validate_invariants().is_ok());

    let build_err = AssembledCtxError::BuildError("cc ckpt.c failed".to_owned());
    let mut build_err_report = base;
    build_err_report.live_snapshot_resume =
        vec![assembled_ctx_live_row(64 * 1024 * 1024, &build_err)];
    build_err_report.stop_and_restore =
        vec![assembled_ctx_stop_restore_row(64 * 1024 * 1024, &build_err)];
    build_err_report.uvm_pre_lock_refusal = assembled_ctx_uvm_result(&build_err);
    assert!(!build_err_report.has_unavailable());
    assert!(build_err_report.has_errors());
    let errs = build_err_report
        .validate_invariants()
        .expect_err("build errors must fail invariants even with --allow-unavailable");
    assert!(errs.len() >= 3, "expected errors on all 3 rows: {errs:?}");
}

#[test]
fn control_uvm_refusal_requires_warden_not_checkpointable_prefix() {
    assert!(
        validate_control_uvm_refusal_message("NotCheckpointable: sandbox has active UVM memory")
            .is_ok()
    );
    let err = validate_control_uvm_refusal_message(
        "rvisor-gpu-checkpoint quiesce failed: process is not checkpointable",
    )
    .expect_err("helper-side refusal must fail");
    assert!(err.contains("NotCheckpointable:"), "got: {err}");
}

#[test]
fn native_mode_without_prerequisites_marks_unavailable_truthfully() {
    let cfg = GpuSnapshotConfig {
        vram_sizes: vec![64 * 1024 * 1024],
        runs: 2,
        warden: Some(PathBuf::from("/nonexistent/rvisor-warden")),
        gpuio_broker: Some(PathBuf::from("/nonexistent/rvisor-warden-gpuio")),
        cuda_probe: Some(PathBuf::from("/nonexistent/cuda_probe")),
        uvm_probe: Some(PathBuf::from("/nonexistent/uvm_probe")),
        allow_unavailable: true,
        self_test: false,
        ..GpuSnapshotConfig::default()
    };
    let report = run_gpu_snapshot_scoreboard(&cfg).expect("native unavailable report");
    assert_eq!(report.mode, "native");
    assert!(report.has_unavailable());
    assert!(report.live_snapshot_resume[0].snapshot_pause_ms.is_none());
    assert!(report.live_snapshot_resume[0].unavailable_reason.is_some());
    assert!(report.uuid_remap_clone[0].unavailable_reason.is_some());
    assert!(report.uvm_pre_lock_refusal.unavailable_reason.is_some());
    assert!(report.zero_checkpoint_handover.unavailable_reason.is_some());

    let table = report.render_table();
    assert!(table.contains("N/A"));
    let json = report.to_json();
    let roundtrip = GpuSnapshotReport::from_json(&json).expect("roundtrip unavailable json");
    assert!(roundtrip.has_unavailable());
}

#[test]
fn helper_resume_line_is_parsed_once_and_strictly() {
    let l = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<String>>();
    let good = "rvisor-warden: GPU checkpoint resume took 1234 ms";
    assert_eq!(parse_helper_resume_ms(&l(&["noise", good])), Ok(1234.0));
    assert!(
        parse_helper_resume_ms(&l(&["noise"]))
            .unwrap_err()
            .starts_with("missing")
    );
    assert!(
        parse_helper_resume_ms(&l(&[good, good]))
            .unwrap_err()
            .contains("found multiple")
    );
    for bad in [
        "rvisor-warden: GPU checkpoint resume took 12.5 ms",
        "rvisor-warden: GPU checkpoint resume took  ms",
        "rvisor-warden: GPU checkpoint resume took 12 s",
    ] {
        assert!(parse_helper_resume_ms(&l(&[bad])).is_err(), "{bad}");
    }
}

#[test]
fn helper_resume_is_required_bounded_by_restore_and_in_the_json() {
    let cfg = GpuSnapshotConfig {
        self_test: true,
        vram_sizes: vec![64 * 1024 * 1024],
        runs: 1,
        ..GpuSnapshotConfig::default()
    };
    let base = run_gpu_snapshot_scoreboard(&cfg).expect("self-test report");
    base.validate_invariants().expect("self-test invariants");
    assert!(
        base.render_table()
            .contains("helper_resume_ms (p50 / p95 / max)")
    );
    let stop_row = |r: &GpuSnapshotReport| -> String {
        r.render_table()
            .lines()
            .find(|l| l.starts_with("| 64 MiB |") && l.matches('|').count() == 8)
            .expect("stop_and_restore 64 MiB row")
            .to_owned()
    };
    let has_err = |r: &GpuSnapshotReport, what: &str| {
        r.validate_invariants()
            .unwrap_err()
            .iter()
            .any(|e| e.contains(what))
    };
    assert!(stop_row(&base).ends_with("| PASS |"));

    let mut missing = base.clone();
    missing.stop_and_restore[0].helper_resume_ms = None;
    assert!(has_err(&missing, "missing helper_resume_ms"));
    assert!(!stop_row(&missing).ends_with("| PASS |"));

    let mut above = base.clone();
    let restore_p50 = above.stop_and_restore[0].restore_ms.as_ref().unwrap().p50;
    above.stop_and_restore[0].helper_resume_ms =
        PercentileSummary::from_samples(&[restore_p50 + 1.0]);
    assert!(has_err(&above, "exceeds restore_ms"));
    assert!(!stop_row(&above).ends_with("| PASS |"));

    let json = base.to_json();
    assert!(GpuSnapshotReport::from_json(&json).is_ok());
    let without = json.replacen("\"helper_resume_ms\":", "\"helper_resume_gone\":", 1);
    assert_ne!(without, json);
    assert!(GpuSnapshotReport::from_json(&without).is_err());
}

#[test]
fn stop_restore_ptx_and_timing_invariants_and_ptx_build_error() {
    let ptx_err = build_ckpt_probe_and_ptx(
        || Ok(PathBuf::from("/tmp/ckpt")),
        || Err("nvcc not found".to_owned()),
    )
    .unwrap_err();
    assert_eq!(
        ptx_err,
        AssembledCtxError::BuildError("nvcc not found".to_owned())
    );

    let cfg = GpuSnapshotConfig {
        self_test: true,
        vram_sizes: vec![64 * 1024 * 1024],
        runs: 1,
        ..GpuSnapshotConfig::default()
    };
    let base = run_gpu_snapshot_scoreboard(&cfg).expect("self-test report");

    let stop_row_line = |report: &GpuSnapshotReport| -> String {
        report
            .render_table()
            .lines()
            .find(|l| l.starts_with("| 64 MiB |") && l.matches('|').count() == 8)
            .expect("stop_and_restore 64 MiB row")
            .to_owned()
    };
    assert!(stop_row_line(&base).ends_with("| PASS |"));

    let mut no_ptx = base.clone();
    no_ptx.stop_and_restore[0].ptx_kernel_verified = false;
    let errs = no_ptx.validate_invariants().unwrap_err();
    assert!(
        errs.iter().any(|e| e.contains("ptx_kernel_verified")),
        "got: {errs:?}"
    );
    let line = stop_row_line(&no_ptx);
    assert!(!line.contains("PASS"), "row must not render PASS: {line}");
    assert!(line.ends_with("| FAIL |"), "row must render FAIL: {line}");

    let mut no_stop_ms = base.clone();
    no_stop_ms.stop_and_restore[0].stop_snapshot_ms = None;
    let errs = no_stop_ms.validate_invariants().unwrap_err();
    assert!(
        errs.iter().any(|e| e.contains("stop_snapshot_ms")),
        "got: {errs:?}"
    );
    let line = stop_row_line(&no_stop_ms);
    assert!(!line.contains("PASS"), "row must not render PASS: {line}");

    let mut no_restore_ms = base;
    no_restore_ms.stop_and_restore[0].restore_ms = None;
    let errs = no_restore_ms.validate_invariants().unwrap_err();
    assert!(
        errs.iter().any(|e| e.contains("restore_ms")),
        "got: {errs:?}"
    );
    let line = stop_row_line(&no_restore_ms);
    assert!(!line.contains("PASS"), "row must not render PASS: {line}");
}

#[test]
fn verify_committed_gpu_manifest_checks_gpu_image_and_bytes_written() {
    use rvisor_blob::{IndexEnvelope, MemoryStore};
    use rvisor_warden_gpu::nvidia::GpuUuid;
    use rvisor_warden_gpu::object_tree::RmObjectTreeSnapshot;
    use rvisor_warden_gpu::snapshot::{CheckpointStorageMode, GpuHardwareSpec, GpuSnapshotState};

    let store = MemoryStore::new();
    let image = GpuSnapshotImage {
        hardware: GpuHardwareSpec {
            model_name: "NVIDIA L40S".to_owned(),
            pci_vendor_id: 0x10DE,
            pci_device_id: 0x26B9,
            driver_version: "580.95.05".to_owned(),
            slice_profile: None,
            gpu_uuids: vec![GpuUuid([0x11; 16])],
        },
        state: GpuSnapshotState {
            headroom_bytes: 0,
            tracked_vram_bytes: 0,
            guest_ram_checkpoint_bytes: 0,
            spilled_bytes: 0,
            spill_window_bytes: None,
            storage_mode: CheckpointStorageMode::GuestRam,
            gate_armed: false,
            parked_tasks: Vec::new(),
            object_tree: RmObjectTreeSnapshot::default(),
        },
        cuda_processes: Vec::new(),
        pinned_extents: Vec::new(),
        custom_storage_extents: Vec::new(),
    };
    let (gpu_blob, _) = store.put_data(&image.to_bytes()).unwrap();
    let (manifest_id, _) = store
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![gpu_blob],
            b"manifest-payload".to_vec(),
        ))
        .unwrap();

    let gpu_parts = ProtoParts(ProtoParts::FS_AND_MEMORY.0 | ProtoParts::GPU.0);
    let ok_committed = RuntimeSnapshotCommitted {
        manifest: manifest_id,
        captured_parts: gpu_parts,
        bytes_written: 4096,
    };
    let host = "minor=0,id=0x100,uuid=GPU-22222222-2222-2222-2222-222222222222,pci=0000:00:1e.0";
    let spec = format!(
        "{host},guest-uuid=GPU-11111111-1111-1111-1111-111111111111,guest-pci=0000:00:04.0"
    );
    let spec = spec.as_str();
    verify_committed_gpu_manifest(&store, &ok_committed, spec).unwrap();
    let unmapped =
        "minor=0,id=0x100,uuid=GPU-11111111-1111-1111-1111-111111111111,pci=0000:00:1e.0";
    verify_committed_gpu_manifest(&store, &ok_committed, unmapped).unwrap();

    // The image carries the UUID the guest sees: the host card's own UUID is not it.
    for other in [
        host.to_owned(),
        format!("{unmapped},guest-uuid=GPU-33333333-3333-3333-3333-333333333333"),
    ] {
        let err = verify_committed_gpu_manifest(&store, &ok_committed, &other).unwrap_err();
        assert!(
            err.contains("not for the UUID this run's guest sees"),
            "{err}"
        );
    }

    // Manifest without a GPU snapshot image blob must fail.
    let (other_blob, _) = store.put_data(b"not-a-gpu-image").unwrap();
    let (no_gpu_manifest, _) = store
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![other_blob],
            b"manifest-payload".to_vec(),
        ))
        .unwrap();
    let err = verify_committed_gpu_manifest(
        &store,
        &RuntimeSnapshotCommitted {
            manifest: no_gpu_manifest,
            captured_parts: gpu_parts,
            bytes_written: 4096,
        },
        spec,
    )
    .unwrap_err();
    assert!(err.contains("no GPU snapshot image"), "got: {err}");

    // bytes_written == 0 must fail.
    let err = verify_committed_gpu_manifest(
        &store,
        &RuntimeSnapshotCommitted {
            manifest: manifest_id,
            captured_parts: gpu_parts,
            bytes_written: 0,
        },
        spec,
    )
    .unwrap_err();
    assert!(err.contains("bytes_written == 0"), "got: {err}");

    // Missing SnapshotParts::GPU must fail.
    let err = verify_committed_gpu_manifest(
        &store,
        &RuntimeSnapshotCommitted {
            manifest: manifest_id,
            captured_parts: ProtoParts::FS_AND_MEMORY,
            bytes_written: 4096,
        },
        spec,
    )
    .unwrap_err();
    assert!(err.contains("SnapshotParts::GPU"), "got: {err}");

    // Non-Manifest index kind must fail.
    let (spec_id, _) = store
        .put_index(&IndexEnvelope::new(
            IndexKind::Spec,
            vec![gpu_blob],
            b"spec".to_vec(),
        ))
        .unwrap();
    let err = verify_committed_gpu_manifest(
        &store,
        &RuntimeSnapshotCommitted {
            manifest: spec_id,
            captured_parts: gpu_parts,
            bytes_written: 4096,
        },
        spec,
    )
    .unwrap_err();
    assert!(err.contains("IndexKind::Manifest"), "got: {err}");

    // Corrupt RVGS blob must fail.
    let (corrupt_blob, _) = store.put_data(b"RVGS\xff\xff").unwrap();
    let (corrupt_manifest, _) = store
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![corrupt_blob],
            b"manifest".to_vec(),
        ))
        .unwrap();
    let err = verify_committed_gpu_manifest(
        &store,
        &RuntimeSnapshotCommitted {
            manifest: corrupt_manifest,
            captured_parts: gpu_parts,
            bytes_written: 4096,
        },
        spec,
    )
    .unwrap_err();
    assert!(err.contains("corrupt GPU snapshot image"), "got: {err}");
}

#[test]
fn compare_fails_on_missing_row_na_row_and_zero_overlap() {
    let cfg = GpuSnapshotConfig {
        self_test: true,
        vram_sizes: vec![64 * 1024 * 1024, 256 * 1024 * 1024],
        runs: 2,
        ..GpuSnapshotConfig::default()
    };
    let baseline = run_gpu_snapshot_scoreboard(&cfg).expect("baseline");

    // 1. Missing row in current report must fail.
    let mut missing_row = baseline.clone();
    missing_row.stop_and_restore.pop();
    let cmp_missing = compare_gpu_snapshot_reports(&missing_row, &baseline, 15.0);
    assert!(!cmp_missing.passed());
    assert!(
        cmp_missing
            .regressions
            .iter()
            .any(|r| r.contains("stop_and_restore[256 MiB]") && r.contains("missing")),
        "got: {:?}",
        cmp_missing.regressions
    );

    // 2. N/A row in current report where baseline was measured must fail.
    let mut na_row = baseline.clone();
    na_row.live_snapshot_resume[1].snapshot_pause_ms = None;
    na_row.live_snapshot_resume[1].unavailable_reason = Some("unavailable".to_owned());
    let cmp_na = compare_gpu_snapshot_reports(&na_row, &baseline, 15.0);
    assert!(!cmp_na.passed());
    assert!(
        cmp_na
            .regressions
            .iter()
            .any(|r| r.contains("live_snapshot_resume[256 MiB]") && r.contains("N/A")),
        "got: {:?}",
        cmp_na.regressions
    );

    // 3. Zero overlap between non-empty baseline and current must fail.
    let cfg_64 = GpuSnapshotConfig {
        self_test: true,
        vram_sizes: vec![64 * 1024 * 1024],
        runs: 2,
        ..GpuSnapshotConfig::default()
    };
    let cfg_256 = GpuSnapshotConfig {
        self_test: true,
        vram_sizes: vec![256 * 1024 * 1024],
        runs: 2,
        ..GpuSnapshotConfig::default()
    };
    let mut base_64 = run_gpu_snapshot_scoreboard(&cfg_64).expect("base 64");
    base_64.zero_checkpoint_handover.handover_pause_ms = None;
    let mut cur_256 = run_gpu_snapshot_scoreboard(&cfg_256).expect("cur 256");
    cur_256.zero_checkpoint_handover.handover_pause_ms = None;
    let cmp_zero = compare_gpu_snapshot_reports(&cur_256, &base_64, 15.0);
    assert_eq!(cmp_zero.compared_metrics, 0);
    assert!(!cmp_zero.passed());
    assert!(
        cmp_zero
            .regressions
            .iter()
            .any(|r| r.contains("no overlapping")),
        "got: {:?}",
        cmp_zero.regressions
    );

    // 4. All-N/A non-empty baseline vs all-N/A current must also fail (no vacuous pass).
    let mut all_na = base_64;
    all_na.live_snapshot_resume[0].snapshot_pause_ms = None;
    all_na.stop_and_restore[0].stop_snapshot_ms = None;
    all_na.stop_and_restore[0].restore_ms = None;
    all_na.stop_and_restore[0].helper_resume_ms = None;
    all_na.uuid_remap_clone[0].clone_start_and_serve_ms = None;
    let cmp_all_na = compare_gpu_snapshot_reports(&all_na, &all_na, 15.0);
    assert_eq!(cmp_all_na.compared_metrics, 0);
    assert!(!cmp_all_na.passed());
}

#[test]
fn from_json_rejects_legacy_lock_call_count_and_missing_stop_and_restore() {
    let cfg = GpuSnapshotConfig {
        self_test: true,
        vram_sizes: vec![64 * 1024 * 1024],
        runs: 1,
        ..GpuSnapshotConfig::default()
    };
    let json = run_gpu_snapshot_scoreboard(&cfg)
        .expect("self-test")
        .to_json();

    // Legacy `lock_call_count` inside `uvm_pre_lock_refusal` must be rejected.
    let with_lock_count = json.replacen(
        "\"uvm_pre_lock_refusal\":{",
        "\"uvm_pre_lock_refusal\":{\"lock_call_count\":0,",
        1,
    );
    assert_ne!(with_lock_count, json);
    let err = GpuSnapshotReport::from_json(&with_lock_count).unwrap_err();
    assert!(err.contains("lock_call_count"), "got: {err}");

    // Legacy baseline omitting `stop_and_restore` must be rejected.
    let start = json.find("\"stop_and_restore\":").unwrap();
    let next = json[start..].find(",\"uuid_remap_clone\":").unwrap() + start + 1;
    let without_stop = format!("{}{}", &json[..start], &json[next..]);
    let err = GpuSnapshotReport::from_json(&without_stop).unwrap_err();
    assert!(err.contains("stop_and_restore"), "got: {err}");
}

#[test]
fn select_host_gpu_defaults_to_first_selects_named_and_errors_on_unknown_uuid() {
    let gpus = vec![
        DiscoveredGpu {
            minor: 0,
            host_gpu_id: 0x100,
            host_uuid: "GPU-11111111-2222-3333-4444-555555555555".to_owned(),
            pci: "0000:01:00.0".to_owned(),
            pci_vendor_id: Some(0x10de),
            pci_device_id: Some(0x2330),
            model: "NVIDIA H100 80GB HBM3".to_owned(),
        },
        DiscoveredGpu {
            minor: 1,
            host_gpu_id: 0x200,
            host_uuid: "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_owned(),
            pci: "0000:02:00.0".to_owned(),
            pci_vendor_id: Some(0x10de),
            pci_device_id: Some(0x26b9),
            model: "NVIDIA L40S".to_owned(),
        },
    ];

    // Default selects first GPU with its pci-id.
    let first = select_host_gpu(&gpus, None).expect("default gpu");
    assert_eq!(first.minor, 0);
    let first_spec = first.to_warden_gpu_spec();
    assert!(first_spec.contains("uuid=GPU-11111111-2222-3333-4444-555555555555"));
    assert!(first_spec.contains("pci-id=10de:2330"));

    // Named UUID selects the matching GPU with its pci-id.
    let second = select_host_gpu(&gpus, Some("GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee")).unwrap();
    assert_eq!(second.minor, 1);
    let second_spec = second.to_warden_gpu_spec();
    assert!(second_spec.contains("uuid=GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"));
    assert!(second_spec.contains("pci-id=10de:26b9"));

    // Unknown UUID returns an error naming the requested UUID and every discovered UUID.
    let err = select_host_gpu(&gpus, Some("GPU-deadbeef-0000-0000-0000-000000000000")).unwrap_err();
    assert!(err.contains("GPU-deadbeef-0000-0000-0000-000000000000"));
    assert!(err.contains("GPU-11111111-2222-3333-4444-555555555555"));
    assert!(err.contains("GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"));
}
