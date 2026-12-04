use rvisor_warden_gpu::driver_layer::DriverLayerEntry;
use rvisor_warden_gpu::passthrough::CapabilityMask;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::exec::*;
use super::guest_image::*;
use super::report::*;
use super::runner::*;
use super::verify::*;
use super::*;

#[test]
fn config_defaults_and_validation() {
    let mut cfg = GpuBenchConfig::default();
    assert_eq!(cfg.iters, 3);
    assert_eq!(cfg.warmup, 1);
    assert_eq!(cfg.guest_uuid.as_deref(), Some(DEFAULT_GUEST_UUID));
    assert_eq!(cfg.guest_pci.as_deref(), Some(DEFAULT_GUEST_PCI));
    assert_eq!(
        cfg.effective_workloads(),
        vec![
            GpuWorkload::NvidiaSmi,
            GpuWorkload::CudaPlain,
            GpuWorkload::CudaUvm,
        ]
    );
    assert!(cfg.validate().is_ok());

    cfg.guest_uuid = Some("   ".to_owned());
    assert!(cfg.validate().is_err());
    cfg.guest_uuid = Some(DEFAULT_GUEST_UUID.to_owned());
    assert!(cfg.validate().is_ok());

    cfg.torch_python = Some(PathBuf::from("/venv/bin/python"));
    assert!(cfg.effective_workloads().contains(&GpuWorkload::Torch));

    cfg.iters = 0;
    assert!(cfg.validate().is_err());

    cfg.iters = 1;
    cfg.driver_layer = Some(PathBuf::from("/layer"));
    assert!(cfg.validate().is_err()); // driver_layer incompatible with auto-assembly
    cfg.image = Some("deadbeef".to_owned());
    assert!(cfg.validate().is_err()); // missing blob_dir
    cfg.blob_dir = Some(PathBuf::from("/blobs"));
    assert!(cfg.validate().is_ok());
    cfg.rootfs = Some(PathBuf::from("/rootfs"));
    assert!(cfg.validate().is_err()); // cannot combine image and rootfs
    cfg.image = None;
    cfg.blob_dir = None;
    assert!(cfg.validate().is_ok());
}

#[test]
fn workload_parse_variants() {
    assert_eq!(
        GpuWorkload::parse("nvidia-smi").unwrap(),
        GpuWorkload::NvidiaSmi
    );
    assert_eq!(
        GpuWorkload::parse("cuda_plain").unwrap(),
        GpuWorkload::CudaPlain
    );
    assert_eq!(
        GpuWorkload::parse("cuda-uvm").unwrap(),
        GpuWorkload::CudaUvm
    );
    assert_eq!(GpuWorkload::parse("torch").unwrap(), GpuWorkload::Torch);
    assert_eq!(
        GpuWorkload::parse("torch_work").unwrap(),
        GpuWorkload::Torch
    );
    assert_eq!(
        GpuWorkload::parse("ckpt_cycle").unwrap(),
        GpuWorkload::CkptCycle
    );
    assert_eq!(
        GpuWorkload::parse("ckpt-cycle").unwrap(),
        GpuWorkload::CkptCycle
    );
    assert_eq!(GpuWorkload::CkptCycle.as_str(), "ckpt_cycle");
    assert!(
        !GpuBenchConfig::default()
            .workloads
            .contains(&GpuWorkload::CkptCycle)
    );
    assert!(GpuWorkload::parse("bogus").is_err());
}

#[test]
fn verify_nvidia_smi_virtual_uuid_and_leak_detection() {
    let guest = DEFAULT_GUEST_UUID;
    let host = "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

    // Valid CSV output with guest UUID
    let csv = format!("{guest}, 0000:00:00.0\n");
    assert!(verify_nvidia_smi_output(&csv, Some(guest), Some(host), true).is_ok());

    // Valid `nvidia-smi -L` output with guest UUID
    let list = format!("GPU 0: NVIDIA GeForce RTX 5090 (UUID: {guest})\n");
    assert!(verify_nvidia_smi_output(&list, Some(guest), Some(host), true).is_ok());

    // Leaked host UUID must fail closed (even in mixed case)
    let leaked = format!("{}, 0000:01:00.0\n", host.to_ascii_uppercase());
    let err = verify_nvidia_smi_output(&leaked, Some(guest), Some(host), true).unwrap_err();
    assert!(err.contains("leaked"), "{err}");

    // Multiple GPUs rejected when expect_single_gpu is true
    let multi =
        format!("{guest}, 0000:00:00.0\nGPU-22222222-3333-4444-5555-666666666666, 0000:00:01.0\n");
    let err = verify_nvidia_smi_output(&multi, Some(guest), Some(host), true).unwrap_err();
    assert!(err.contains("expected exactly 1 GPU"), "{err}");

    // Missing expected guest UUID rejected
    let wrong_uuid = "GPU-99999999-8888-7777-6666-555555555555, 0000:00:00.0\n";
    let err = verify_nvidia_smi_output(wrong_uuid, Some(guest), Some(host), true).unwrap_err();
    assert!(err.contains("not found"), "{err}");

    // Empty output rejected
    assert!(verify_nvidia_smi_output("   \n\n", None, None, false).is_err());
}

#[test]
fn verify_cuda_and_torch_parsers() {
    assert!(verify_cuda_probe_output("cuda_plain: OK n=4194304 mismatches=0\n").is_ok());
    assert!(
        verify_cuda_probe_output(
            "cuda_uvm: OK n=4194304 mismatches=0 device=\"RTX 5090\" sm_120\n"
        )
        .is_ok()
    );
    assert!(verify_cuda_probe_output("PASS\n").is_ok());
    assert!(verify_cuda_probe_output("cuda_plain: FAIL cudaMalloc: 2 out of memory\n").is_err());
    assert!(verify_cuda_probe_output("cuda_plain: OK n=4194304 mismatches=5\n").is_err());
    assert!(verify_cuda_probe_output("").is_err());

    assert!(
        verify_torch_output(
            "torch_work: OK matmuls=300 threads=4 matmul_maxrel=1.00e-05 torch=2.11.0\n"
        )
        .is_ok()
    );
    assert!(verify_torch_output("ok=1\n").is_ok());
    assert!(verify_torch_output("mismatches=0\n").is_ok());
    assert!(verify_torch_output("torch_work: FAIL cuda not available\n").is_err());
    assert!(verify_torch_output("mismatches=2\n").is_err());
    assert!(verify_torch_output("random noise\n").is_err());

    assert!(
        verify_ckpt_cycle_output(
            "step=spawn_target ok pid=2 mib=64 ms=10.50\n\
             step=quiesce exit=0 sig=0 timeout=0 ms=42.10 out=\"ok: quiesce 1 processes (pids=2)\"\n\
             step=verify exit=0 sig=0 timeout=0 mismatches=0 ms=8.40 out=\"VERIFY ok mismatches=0\"\n\
             ckpt_cycle: OK quiesce_ms=42.10 resume_ms=31.25 mismatches=0\n"
        )
        .is_ok()
    );
    let fail_err = verify_ckpt_cycle_output(
        "step=spawn_target ok pid=2 mib=64 ms=10.50\n\
         ckpt_cycle: FAIL step=quiesce exit=1 sig=0 timeout=0 ms=5.00 out=\"failed: pid 2 lock\"\n",
    )
    .unwrap_err();
    assert!(fail_err.contains("step=quiesce"), "{fail_err}");
    assert!(
        verify_ckpt_cycle_output("ckpt_cycle: OK quiesce_ms=42.10 resume_ms=31.25 mismatches=4\n")
            .is_err()
    );
    assert!(
        verify_ckpt_cycle_output(
            "ckpt_cycle: OK quiesce_ms=42.10 resume_ms=31.25 mismatches=0 mismatches=5\n"
        )
        .is_err()
    );
    assert!(
        verify_ckpt_cycle_output(
            "ckpt_cycle: OK quiesce_ms=42.10 resume_ms=31.25 mismatches=0 mismatches=0\n"
        )
        .is_err()
    );
    assert!(
        verify_ckpt_cycle_output(
            "ckpt_cycle: OK quiesce_ms=42.10 resume_ms=31.25 mismatches=0abc\n"
        )
        .is_err()
    );
    assert!(verify_ckpt_cycle_output("step=spawn_target ok pid=2 mib=64 ms=10.50\n").is_err());
    assert!(verify_ckpt_cycle_output("ckpt_cycle: OK quiesce_ms=42.10 mismatches=0\n").is_err());
    assert!(
        verify_ckpt_cycle_output("ckpt_cycle: OKx quiesce_ms=42.10 resume_ms=31.25 mismatches=0\n")
            .is_err()
    );
    assert!(verify_ckpt_cycle_output("").is_err());
}

#[test]
fn parse_device_ioctl_ms_formats() {
    let multi_nvstat = "\
nvstat 1 pid=100 mode=native ioctls=200 ioctl_ns=40500000 samples=200 dropped=0
K ctl 0x2a 0x20800101 count=10 total_ns=500000 p50_ns=50000 p99_ns=60000 max_ns=70000
nvstat 1 pid=101 mode=interposed ioctls=213 ioctl_ns=60000000 samples=213 dropped=0
";
    let ms = parse_device_ioctl_ms(multi_nvstat).unwrap();
    assert!((ms - 100.5).abs() < 1e-6, "got {ms}");

    assert!((parse_device_ioctl_ms("C column=native ioctl_us=12500").unwrap() - 12.5).abs() < 1e-6);
    assert!((parse_device_ioctl_ms("device_ioctl_ms=42.75").unwrap() - 42.75).abs() < 1e-6);
    assert_eq!(parse_device_ioctl_ms("no telemetry here"), None);
}

#[test]
fn latency_summary_math() {
    assert_eq!(LatencySummary::from_samples(&[]), None);
    let odd = LatencySummary::from_samples(&[30.0, 10.0, 20.0]).unwrap();
    assert_eq!(odd.min, 10.0);
    assert_eq!(odd.median, 20.0);
    assert_eq!(odd.max, 30.0);

    let even = LatencySummary::from_samples(&[40.0, 10.0, 30.0, 20.0]).unwrap();
    assert_eq!(even.min, 10.0);
    assert_eq!(even.median, 25.0);
    assert_eq!(even.max, 40.0);
}

#[test]
fn self_test_table_json_roundtrip_and_compare() {
    let cfg = GpuBenchConfig {
        self_test: true,
        ..GpuBenchConfig::default()
    };
    let report = run_gpu_scoreboard(&cfg).unwrap();
    assert!(report.all_measured_passed);
    assert_eq!(report.rows.len(), 4);

    let table = report.render_table();
    assert!(table.contains("| Workload | Native Linux | runsc --nvproxy (systrap) |"));
    assert!(table.contains("`nvidia-smi`"));
    assert!(table.contains("`cuda_plain`"));
    assert!(table.contains("`cuda_uvm`"));
    assert!(table.contains("`torch_work`"));
    assert!(table.contains("iso=ok"));

    let json = report.to_json();
    let parsed = GpuScoreboardReport::from_json(&json).unwrap();
    assert_eq!(parsed.host_os, report.host_os);
    assert_eq!(parsed.host_arch, report.host_arch);
    assert_eq!(parsed.driver_version, report.driver_version);
    assert_eq!(parsed.rows.len(), report.rows.len());
    assert_eq!(parsed.all_measured_passed, report.all_measured_passed);

    let mut modified = parsed.clone();
    if let ColumnStatus::Measured(ref mut m) = modified.rows[0].rvisor
        && let Some(ref mut w) = m.wall_ms
    {
        w.median += 5.0;
    }
    let diff = compare_gpu_reports(&modified, &report);
    assert!(diff.contains("nvidia-smi"), "{diff}");
    assert!(diff.contains("+5.00 ms"), "{diff}");

    let mut with_ckpt = report.clone();
    with_ckpt.rows.push(WorkloadRow {
        workload: GpuWorkload::CkptCycle,
        native: ColumnStatus::Measured(ColumnMetrics {
            runs: 3,
            passed: 3,
            wall_ms: LatencySummary::from_samples(&[500.0, 510.0, 520.0]),
            device_ioctl_ms: None,
            isolation_ok: None,
            verdict: "PASS".to_owned(),
        }),
        runsc: ColumnStatus::Measured(ColumnMetrics {
            runs: 3,
            passed: 0,
            wall_ms: None,
            device_ioctl_ms: None,
            isolation_ok: None,
            verdict: "FAIL (ckpt_cycle: FAIL step=quiesce exit=1 out=\"failed\")".to_owned(),
        }),
        rvisor: ColumnStatus::empty("skipped"),
    });
    with_ckpt.all_measured_passed =
        GpuScoreboardReport::compute_all_measured_passed(&with_ckpt.rows);
    assert!(!with_ckpt.all_measured_passed);
    let ckpt_table = with_ckpt.render_table();
    assert!(ckpt_table.contains("`ckpt_cycle`"), "{ckpt_table}");
    assert!(ckpt_table.contains("step=quiesce"), "{ckpt_table}");
    let ckpt_parsed = GpuScoreboardReport::from_json(&with_ckpt.to_json()).unwrap();
    assert_eq!(
        ckpt_parsed.rows.last().unwrap().workload,
        GpuWorkload::CkptCycle
    );
    assert!(!ckpt_parsed.all_measured_passed);
}

#[test]
fn write_gpu_oci_bundle_emits_devices_and_permissions() {
    let tmp = TempDirGuard::new("rvisor-gpu-oci-test").unwrap();
    let bundle = tmp.path().join("bundle");
    let argv = vec!["/usr/bin/nvidia-smi".to_owned(), "-L".to_owned()];
    let devices = vec![
        OciCharDevice {
            path: "/dev/nvidiactl".to_owned(),
            major: 195,
            minor: 255,
        },
        OciCharDevice {
            path: "/dev/nvidia0".to_owned(),
            major: 195,
            minor: 0,
        },
        OciCharDevice {
            path: "/dev/nvidia-uvm".to_owned(),
            major: 511,
            minor: 0,
        },
    ];

    let rootfs = tmp.path().join("guest-rootfs");
    write_gpu_oci_bundle(&bundle, &rootfs, &argv, &[], &devices).unwrap();
    let raw = fs::read_to_string(bundle.join("config.json")).unwrap();
    let val = JsonParser::new(&raw).parse_root().unwrap();
    let root = val.as_object("oci config").unwrap();
    let proc_obj = root
        .req_value("process")
        .unwrap()
        .as_object("process")
        .unwrap();
    assert!(proc_obj.req_array("env").unwrap().is_empty());
    let root_obj = root.req_value("root").unwrap().as_object("root").unwrap();
    assert_eq!(
        root_obj.req_string("path").unwrap(),
        rootfs.display().to_string()
    );
    assert!(root_obj.req_bool("readonly").unwrap());
    let linux = root.req_value("linux").unwrap().as_object("linux").unwrap();
    let dev_arr = linux.req_array("devices").unwrap();
    assert_eq!(dev_arr.len(), 3);

    let bundle_env = tmp.path().join("bundle-env");
    write_gpu_oci_bundle(
        &bundle_env,
        Path::new("/"),
        &argv,
        STANDARD_GUEST_ENV,
        &devices,
    )
    .unwrap();
    let raw_env = fs::read_to_string(bundle_env.join("config.json")).unwrap();
    let val_env = JsonParser::new(&raw_env).parse_root().unwrap();
    let proc_env = val_env
        .as_object("oci config")
        .unwrap()
        .req_value("process")
        .unwrap()
        .as_object("process")
        .unwrap()
        .req_array("env")
        .unwrap();
    assert_eq!(proc_env.len(), 2);

    let d0 = dev_arr[0].as_object("dev0").unwrap();
    assert_eq!(d0.req_string("path").unwrap(), "/dev/nvidiactl");
    assert_eq!(d0.req_string("type").unwrap(), "c");
    assert_eq!(d0.req_usize("major").unwrap(), 195);
    assert_eq!(d0.req_usize("minor").unwrap(), 255);
    assert_eq!(d0.req_string("access").unwrap(), "rwm");

    let d2 = dev_arr[2].as_object("dev2").unwrap();
    assert_eq!(d2.req_string("path").unwrap(), "/dev/nvidia-uvm");
    assert_eq!(d2.req_usize("major").unwrap(), 511);
    assert_eq!(d2.req_usize("minor").unwrap(), 0);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let tmp_mode = fs::metadata(tmp.path()).unwrap().permissions().mode() & 0o777;
        let bundle_mode = fs::metadata(&bundle).unwrap().permissions().mode() & 0o777;
        assert_eq!(tmp_mode, 0o755);
        assert_eq!(bundle_mode, 0o755);
    }
}

#[test]
fn failed_runs_never_fabricate_zero_wall_ms() {
    let mut acc = ColumnAccum::default();
    acc.record(None, None, Err("timed out after 120s".to_owned()), None);
    acc.record(
        None,
        None,
        Err("exited with status 1: boom".to_owned()),
        None,
    );
    acc.record(
        Some(42.0),
        Some(10.0),
        Err("CUDA probe reported mismatches=3".to_owned()),
        None,
    );
    let status = acc.finish();
    let ColumnStatus::Measured(ref m) = status else {
        panic!("expected Measured failure, got {status:?}");
    };
    assert_eq!(m.runs, 3);
    assert_eq!(m.passed, 0);
    assert_eq!(m.wall_ms, None);
    assert_eq!(m.device_ioctl_ms, None);
    assert!(m.verdict.starts_with("FAIL ("), "{}", m.verdict);
    assert_eq!(status.is_measured_pass(), Some(false));

    let cell = status.render_cell();
    assert!(cell.starts_with("n/a; "), "got: {cell}");
    assert!(!cell.contains("0.00 ms"), "got: {cell}");

    let report = GpuScoreboardReport {
        binary_version: rvisor_protocol::BINARY_VERSION_TAG.to_owned(),
        host_os: "linux".to_owned(),
        host_arch: "x86_64".to_owned(),
        kernel: "6.8.0".to_owned(),
        driver_version: Some("580.95.05".to_owned()),
        runsc_version: None,
        runsc_platform: "systrap".to_owned(),
        rvisor_platform: "systrap".to_owned(),
        image_source: None,
        guest_env: None,
        timed_intervals: None,
        runsc_wrapper_ms: None,
        iters: 3,
        warmup: 1,
        column_order: ColumnOrder::Rotated,
        rows: vec![WorkloadRow {
            workload: GpuWorkload::CudaPlain,
            native: status.clone(),
            runsc: ColumnStatus::empty("skipped"),
            rvisor: ColumnStatus::empty("no rootfs"),
        }],
        all_measured_passed: false,
    };
    let json = report.to_json();
    assert!(json.contains("\"wall_ms\":null"), "{json}");
    let parsed = GpuScoreboardReport::from_json(&json).unwrap();
    assert_eq!(parsed.rows[0].native, status);

    let diff = compare_gpu_reports(&parsed, &report);
    assert!(diff.contains("wall n/a vs n/a"), "{diff}");
    assert!(!diff.contains("column order"), "{diff}");
}

#[test]
fn report_names_its_column_order_and_compare_flags_a_difference() {
    let rotated = run_self_test(&GpuBenchConfig::default()).unwrap();
    assert_eq!(rotated.column_order, ColumnOrder::Rotated);
    let header = rotated.render_table();
    let host_line = header.lines().find(|l| l.starts_with("host: ")).unwrap();
    assert!(host_line.ends_with(" order=rotated"), "{host_line}");
    let json = rotated.to_json();
    assert!(json.contains("\"column_order\":\"rotated\""), "{json}");
    assert_eq!(GpuScoreboardReport::from_json(&json).unwrap(), rotated);

    let saved_before = json.replace("\"column_order\":\"rotated\",", "");
    let fixed = GpuScoreboardReport::from_json(&saved_before).unwrap();
    assert_eq!(fixed.column_order, ColumnOrder::Fixed);
    assert!(fixed.render_table().contains(" order=fixed\n"));

    let line = "  column order differs: current rotated, baseline fixed\n";
    assert!(compare_gpu_reports(&rotated, &fixed).contains(line));
    assert!(!compare_gpu_reports(&rotated, &rotated).contains("column order"));
    assert!(!compare_gpu_reports(&fixed, &fixed).contains("column order"));

    let unknown = json.replace(
        "\"column_order\":\"rotated\"",
        "\"column_order\":\"random\"",
    );
    let err = GpuScoreboardReport::from_json(&unknown).unwrap_err();
    assert!(err.contains("column_order"), "{err}");
}

#[test]
fn resolve_torch_work_script_is_absolute() {
    let path = resolve_torch_work_script().unwrap();
    assert!(
        path.is_absolute(),
        "expected absolute path, got {}",
        path.display()
    );
    assert!(path.is_file(), "expected file at {}", path.display());
    assert!(path.ends_with("torch_work.py"));
}

#[test]
fn parse_pci_rm_id_multi_domain() {
    assert_eq!(parse_pci_rm_id("0000:00:07.0"), Some(0x0000_0007));
    assert_eq!(parse_pci_rm_id("0000:18:00.0"), Some(0x0000_1800));
    assert_eq!(parse_pci_rm_id("0001:02:03.0"), Some(0x0001_0203));
    assert_eq!(parse_pci_rm_id("0001:3b:0a.2"), Some(0x0001_3b0a));
    assert_eq!(parse_pci_rm_id("not-a-pci"), None);
    assert_eq!(parse_pci_rm_id("0000:100:00.0"), None);
    assert_eq!(parse_pci_rm_id("0000:00:20.0"), None);
    assert_eq!(parse_pci_rm_id("0000:00:00.8"), None);
}

#[test]
fn isolation_ok_requires_non_empty_host_uuid() {
    let guest = DEFAULT_GUEST_UUID;
    let host = "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let good_smi = format!("{guest}, 0000:00:00.0\n");
    let leaked_smi = format!("{host}, 0000:01:00.0\n");
    let wrong_guest_smi = "GPU-99999999-8888-7777-6666-555555555555, 0000:00:00.0\n";

    // Non-empty host UUID absent + guest UUID present => Some(true)
    let (res, iso) = verify_workload_output(
        GpuWorkload::NvidiaSmi,
        &good_smi,
        Some(guest),
        Some(host),
        true,
    );
    assert!(res.is_ok());
    assert_eq!(iso, Some(true));

    // Missing or empty host UUID => NEVER claim Some(true)
    let (res, iso) =
        verify_workload_output(GpuWorkload::NvidiaSmi, &good_smi, Some(guest), None, true);
    assert!(res.is_ok());
    assert_eq!(iso, None);

    let (res, iso) = verify_workload_output(
        GpuWorkload::NvidiaSmi,
        &good_smi,
        Some(guest),
        Some(""),
        true,
    );
    assert!(res.is_ok());
    assert_eq!(iso, None);

    let (res, iso) = verify_workload_output(
        GpuWorkload::NvidiaSmi,
        &good_smi,
        Some(guest),
        Some("   "),
        true,
    );
    assert!(res.is_ok());
    assert_eq!(iso, None);

    // Leaked host UUID => Some(false)
    let (res, iso) = verify_workload_output(
        GpuWorkload::NvidiaSmi,
        &leaked_smi,
        Some(guest),
        Some(host),
        true,
    );
    assert!(res.is_err());
    assert_eq!(iso, Some(false));

    // Wrong guest UUID even without host UUID => Some(false)
    let (res, iso) = verify_workload_output(
        GpuWorkload::NvidiaSmi,
        wrong_guest_smi,
        Some(guest),
        None,
        true,
    );
    assert!(res.is_err());
    assert_eq!(iso, Some(false));
}

#[test]
fn json_parser_depth_cap_and_linear_strings() {
    let deep_arr = format!(
        "{}{}",
        "[".repeat(MAX_JSON_DEPTH + 10),
        "]".repeat(MAX_JSON_DEPTH + 10)
    );
    let err = JsonParser::new(&deep_arr).parse_root().unwrap_err();
    assert!(err.contains("depth"), "{err}");

    let deep_obj = format!(
        "{}1{}",
        "{\"a\":".repeat(MAX_JSON_DEPTH + 10),
        "}".repeat(MAX_JSON_DEPTH + 10)
    );
    let err = JsonParser::new(&deep_obj).parse_root().unwrap_err();
    assert!(err.contains("depth"), "{err}");

    let payload = "café—ok\\n".repeat(4096);
    let json = format!("\"{payload}\"");
    let parsed = JsonParser::new(&json).parse_root().unwrap();
    let JsonVal::Str(s) = parsed else {
        panic!("expected string");
    };
    assert_eq!(s, "café—ok\n".repeat(4096));
}

#[test]
fn parse_ldd_output_extracts_paths_and_rejects_missing() {
    let sample = "\
\tlinux-vdso.so.1 (0x00007cf298589000)
\tlibpthread.so.0 => /lib/x86_64-linux-gnu/libpthread.so.0 (0x00007cf298573000)
\tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x00007cf298200000)
\tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x00007cf298200000)
\tlibfoo.so.1 => /opt/my cuda/lib/libfoo.so.1 (0x00007cf298210000)
\t/lib64/ld-linux-x86-64.so.2 (0x00007cf29858b000)
\t/opt/my loader/ld-linux.so.2 (0x00007cf29858c000)
";
    let libs = parse_ldd_output(sample, true).unwrap();
    assert_eq!(
        libs,
        vec![
            PathBuf::from("/lib/x86_64-linux-gnu/libpthread.so.0"),
            PathBuf::from("/lib/x86_64-linux-gnu/libc.so.6"),
            PathBuf::from("/opt/my cuda/lib/libfoo.so.1"),
            PathBuf::from("/lib64/ld-linux-x86-64.so.2"),
            PathBuf::from("/opt/my loader/ld-linux.so.2"),
        ]
    );
    assert!(
        parse_ldd_output("\tstatically linked\n", true)
            .unwrap()
            .is_empty()
    );
    let req_err = parse_ldd_for_lib(
        Path::new("/usr/lib/x86_64-linux-gnu/libcuda.so.615.71.09"),
        "\tlibmissing.so.1 => not found\n",
        true,
    )
    .unwrap_err();
    assert!(req_err.contains("libcuda.so.615.71.09"), "{req_err}");
    assert!(req_err.contains("libmissing.so.1"), "{req_err}");
    let lenient = parse_ldd_for_lib(
        Path::new("/usr/lib/x86_64-linux-gnu/libnvidia-pkcs11.so.615.71.09"),
        "\tlibcrypto.so.1.1 => not found\n\tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x0)\n",
        false,
    )
    .unwrap();
    assert_eq!(
        lenient,
        vec![PathBuf::from("/lib/x86_64-linux-gnu/libc.so.6")]
    );
}

#[test]
fn guest_argv_mapping_and_lib_destinations() {
    let smi = map_host_argv_to_guest(
        GpuWorkload::NvidiaSmi,
        &[
            "/usr/bin/nvidia-smi".to_owned(),
            "--query-gpu=uuid".to_owned(),
        ],
    )
    .unwrap();
    assert_eq!(smi, vec!["/bench/nvidia-smi", "--query-gpu=uuid"]);
    assert_eq!(
        map_host_argv_to_guest(GpuWorkload::CudaPlain, &["/tmp/x/cuda_plain".to_owned()]),
        Some(vec!["/bench/cuda_plain".to_owned()])
    );
    assert_eq!(
        map_host_argv_to_guest(GpuWorkload::CudaUvm, &["/tmp/x/cuda_uvm".to_owned()]),
        Some(vec!["/bench/cuda_uvm".to_owned()])
    );
    assert_eq!(
        map_host_argv_to_guest(GpuWorkload::Torch, &["/venv/bin/python".to_owned()]),
        None
    );
    assert_eq!(
        map_host_argv_to_guest(
            GpuWorkload::CkptCycle,
            &[
                "/tmp/x/ckpt".to_owned(),
                "cycle".to_owned(),
                "/target/release/rvisor-gpu-checkpoint".to_owned(),
                "64".to_owned(),
            ]
        ),
        Some(vec![
            "/bench/ckpt".to_owned(),
            "cycle".to_owned(),
            "/bench/rvisor-gpu-checkpoint".to_owned(),
            "64".to_owned(),
        ])
    );

    let gdir = Path::new("/usr/lib/x86_64-linux-gnu");
    assert_eq!(
        guest_lib_dest_path(Path::new("/lib/x86_64-linux-gnu/libc.so.6"), gdir).unwrap(),
        PathBuf::from("/lib/x86_64-linux-gnu/libc.so.6")
    );
    assert_eq!(
        guest_lib_dest_path(Path::new("/lib64/ld-linux-x86-64.so.2"), gdir).unwrap(),
        PathBuf::from("/lib64/ld-linux-x86-64.so.2")
    );
    assert_eq!(
        guest_lib_dest_path(Path::new("/usr/lib/x86_64-linux-gnu/libcuda.so.1"), gdir).unwrap(),
        PathBuf::from("/usr/lib/x86_64-linux-gnu/libcuda.so.1")
    );
    assert_eq!(
        guest_lib_dest_path(
            Path::new("/usr/lib/x86_64-linux-gnu/nvidia/current/libfoo.so.1"),
            gdir
        )
        .unwrap(),
        PathBuf::from("/usr/lib/x86_64-linux-gnu/libfoo.so.1")
    );
    assert_eq!(
        guest_lib_dest_path(Path::new("/usr/lib/cuda/libbar.so"), gdir).unwrap(),
        PathBuf::from("/usr/lib/x86_64-linux-gnu/libbar.so")
    );
    assert_eq!(
        guest_lib_dest_path(Path::new("/opt/cuda/lib/libcudart.so.13"), gdir).unwrap(),
        PathBuf::from("/usr/lib/x86_64-linux-gnu/libcudart.so.13")
    );
}

#[test]
fn record_lib_dest_detects_basename_collision_and_dedups_same_file() {
    let mut placed = BTreeMap::new();
    let dest = Path::new("/usr/lib/x86_64-linux-gnu/libfoo.so.1");
    assert!(record_lib_dest(&mut placed, dest, Path::new("/opt/a/libfoo.so.1")).unwrap());
    assert!(!record_lib_dest(&mut placed, dest, Path::new("/opt/a/libfoo.so.1")).unwrap());
    let err = record_lib_dest(&mut placed, dest, Path::new("/opt/b/libfoo.so.1")).unwrap_err();
    assert!(err.contains("/opt/a/libfoo.so.1"), "{err}");
    assert!(err.contains("/opt/b/libfoo.so.1"), "{err}");
}

#[test]
fn parse_image_id_ldconfig_and_privileged_cmd() {
    let id = "01".repeat(33);
    let out = format!("image_id={id}\nimage_digest={}\n", "ab".repeat(32));
    assert_eq!(parse_rvisor_image_id(&out).as_deref(), Some(id.as_str()));
    assert_eq!(parse_rvisor_image_id("image_id=short\n"), None);

    let ldcfg = "\
\tlibcuda.so.1 (libc6,x86-64) => /usr/lib/x86_64-linux-gnu/libcuda.so.1
\tlibc.so.6 (libc6,x86-64) => /lib/x86_64-linux-gnu/libc.so.6
";
    assert_eq!(
        parse_ldconfig_lib_dir(ldcfg, "libcuda.so.1"),
        Some(PathBuf::from("/usr/lib/x86_64-linux-gnu"))
    );
    assert_eq!(parse_ldconfig_lib_dir(ldcfg, "libnope.so.1"), None);

    let sudo_cmd = privileged_cmd(true, "/opt/runsc");
    assert_eq!(sudo_cmd.get_program(), OsStr::new("sudo"));
    let sudo_args: Vec<&OsStr> = sudo_cmd.get_args().collect();
    assert_eq!(
        sudo_args,
        vec![OsStr::new("-n"), OsStr::new("--"), OsStr::new("/opt/runsc")]
    );
    let direct_cmd = privileged_cmd(false, "/opt/runsc");
    assert_eq!(direct_cmd.get_program(), OsStr::new("/opt/runsc"));
    assert_eq!(direct_cmd.get_args().count(), 0);
}

#[test]
fn validate_confined_dir_rejects_symlinks_root_and_relative() {
    let tmp = TempDirGuard::new("rvisor-gpu-confine-test").unwrap();
    let child = tmp.path().join("sub");
    fs::create_dir(&child).unwrap();
    let (canon_base, canon_child) = validate_confined_dir(tmp.path(), &child).unwrap();
    assert_eq!(canon_child, canon_base.join("sub"));

    assert!(validate_confined_dir(Path::new("relative/tmp"), &child).is_err());
    assert!(validate_confined_dir(Path::new("/"), &child).is_err());
    assert!(validate_confined_dir(tmp.path(), tmp.path()).is_err());

    let outside = TempDirGuard::new("rvisor-gpu-outside-test").unwrap();
    let outside_nested = outside.path().join("nested");
    fs::create_dir(&outside_nested).unwrap();
    assert!(validate_confined_dir(tmp.path(), outside.path()).is_err());
    assert!(validate_confined_dir(tmp.path(), &outside_nested).is_err());

    #[cfg(unix)]
    {
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&child, &link).unwrap();
        assert!(validate_confined_dir(tmp.path(), &link).is_err());

        let link_out = tmp.path().join("link-out");
        std::os::unix::fs::symlink(outside.path(), &link_out).unwrap();
        assert!(validate_confined_dir(tmp.path(), &link_out).is_err());
        assert!(validate_confined_dir(tmp.path(), &link_out.join("nested")).is_err());
    }
}

#[test]
fn driver_layer_required_flag_reaches_ldd_closure() {
    use rvisor_warden_gpu::driver_layer::DriverFileKind;

    let req_host = PathBuf::from("/usr/lib/x86_64-linux-gnu/libcuda.so.615.71.09");
    let opt_host = PathBuf::from("/usr/lib/x86_64-linux-gnu/libnvidia-pkcs11.so.615.71.09");
    let entries = vec![
        DriverLayerEntry {
            name: "libcuda.so".to_owned(),
            kind: DriverFileKind::Library,
            capability: CapabilityMask::COMPUTE,
            required: true,
            host_path: req_host.clone(),
            guest_path: req_host.clone(),
            symlinks: Vec::new(),
            size_bytes: 0,
            executable: false,
        },
        DriverLayerEntry {
            name: "libnvidia-pkcs11.so".to_owned(),
            kind: DriverFileKind::Library,
            capability: CapabilityMask::NONE,
            required: false,
            host_path: opt_host.clone(),
            guest_path: opt_host.clone(),
            symlinks: Vec::new(),
            size_bytes: 0,
            executable: false,
        },
    ];

    let gdir = Path::new("/usr/lib/x86_64-linux-gnu");
    let stop = AtomicBool::new(false);

    let mut placed = BTreeMap::new();
    let mut ldd_inputs = Vec::new();
    register_driver_layer_entries(&entries, &mut placed, &mut ldd_inputs).unwrap();
    let to_copy = resolve_ldd_closure(&ldd_inputs, gdir, &mut placed, &stop, |path, strict| {
        let out = if path == opt_host {
            "\tlibcrypto.so.1.1 => not found\n\tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x0)\n"
        } else {
            "\tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x0)\n"
        };
        parse_ldd_for_lib(path, out, strict)
    })
    .unwrap();
    assert_eq!(
        to_copy,
        vec![(
            PathBuf::from("/lib/x86_64-linux-gnu/libc.so.6"),
            PathBuf::from("/lib/x86_64-linux-gnu/libc.so.6"),
        )]
    );

    let mut placed_fail = BTreeMap::new();
    let mut ldd_inputs_fail = Vec::new();
    register_driver_layer_entries(&entries, &mut placed_fail, &mut ldd_inputs_fail).unwrap();
    let err = resolve_ldd_closure(
        &ldd_inputs_fail,
        gdir,
        &mut placed_fail,
        &stop,
        |path, strict| {
            let out = if path == req_host {
                "\tlibmissing.so.1 => not found\n"
            } else {
                "\tlibcrypto.so.1.1 => not found\n"
            };
            parse_ldd_for_lib(path, out, strict)
        },
    )
    .unwrap_err();
    assert!(err.contains("libcuda.so.615.71.09"), "{err}");
    assert!(err.contains("libmissing.so.1"), "{err}");
}

#[test]
fn mountinfo_parser_handles_escapes_and_submounts() {
    let mi = "\
22 1 0:21 / /proc rw,nosuid - proc proc rw
99 22 0:45 / /tmp/rvisor-gpu-bench-1-0/runsc-root/null-netns rw - nsfs nsfs rw
100 22 0:46 / /tmp/with\\040space/runsc-root/null-netns rw - nsfs nsfs rw
";
    assert_eq!(
        unescape_mountinfo_field("/tmp/with\\040space/a\\134b"),
        "/tmp/with space/a\\b"
    );
    assert_eq!(unescape_mountinfo_field("\\000\\303\\251"), "\0é");
    assert_eq!(unescape_mountinfo_field("\\377"), "\u{FFFD}");
    assert_eq!(unescape_mountinfo_field("\\400\\777"), "\\400\\777");
    assert_eq!(unescape_mountinfo_field("\\080\\04\\"), "\\080\\04\\");
    assert!(mountinfo_has_mount_under(
        mi,
        Path::new("/tmp/rvisor-gpu-bench-1-0/runsc-root/null-netns")
    ));
    assert!(mountinfo_has_mount_under(
        mi,
        Path::new("/tmp/rvisor-gpu-bench-1-0/runsc-root")
    ));
    assert!(!mountinfo_has_mount_under(
        mi,
        Path::new("/tmp/rvisor-gpu-bench-1-0/runsc")
    ));
    assert!(mountinfo_has_mount_under(
        mi,
        Path::new("/tmp/with space/runsc-root")
    ));
}

#[test]
fn legacy_json_without_image_source_still_loads() {
    let legacy = r#"{"scoreboard":"gpu","binary_version":"v1","host_os":"linux","host_arch":"x86_64","kernel":"6.8.0","driver_version":"580.95.05","runsc_version":"runsc version release-20260101","runsc_platform":"systrap","rvisor_platform":"systrap","iters":3,"warmup":1,"all_measured_passed":true,"rows":[{"workload":"nvidia-smi","native":{"status":"measured","runs":3,"passed":3,"wall_ms":{"median":10.0,"min":9.5,"max":10.5},"device_ioctl_ms":null,"isolation_ok":null,"verdict":"PASS"},"runsc":{"status":"empty","reason":"skipped"},"rvisor":{"status":"empty","reason":"no rootfs"}}]}"#;
    let parsed = GpuScoreboardReport::from_json(legacy).unwrap();
    assert_eq!(parsed.image_source, None);
    assert_eq!(parsed.guest_env, None);
    assert_eq!(parsed.timed_intervals, None);
    assert_eq!(parsed.runsc_wrapper_ms, None);
    assert_eq!(parsed.column_order, ColumnOrder::Fixed);
    assert_eq!(parsed.rows.len(), 1);
    assert!(parsed.all_measured_passed);
}

#[test]
fn run_cmd_capture_both_honors_stop_and_timeout_abort() {
    let stop = AtomicBool::new(true);
    let err = run_cmd_capture_both(
        Command::new("true"),
        Duration::from_secs(5),
        &stop,
        false,
        || {},
    )
    .unwrap_err();
    assert!(err.contains("interrupted"), "{err}");

    let stop_false = AtomicBool::new(false);
    let mut aborted = false;
    let mut cmd = Command::new("sleep");
    cmd.arg("10");
    let err = run_cmd_capture_both(cmd, Duration::from_millis(50), &stop_false, false, || {
        aborted = true;
    })
    .unwrap_err();
    assert!(aborted);
    assert!(err.contains("timed out"), "{err}");

    let tmp = TempDirGuard::new("rvisor-gpu-stop-midrun-test").unwrap();
    let marker = tmp.path().join("started");
    let stop_mid = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop_mid);
    let marker_bg = marker.clone();
    let flipper = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_millis(1500);
        while !marker_bg.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        stop_bg.store(true, Ordering::Release);
    });

    let mut cmd_mid = Command::new("sh");
    cmd_mid
        .args(["-c", "touch \"$1\"; exec sleep 10", "_"])
        .arg(&marker);
    let mut aborted_mid = false;
    let err = run_cmd_capture_both(cmd_mid, Duration::from_secs(2), &stop_mid, false, || {
        aborted_mid = true;
    })
    .unwrap_err();
    flipper.join().unwrap();
    assert!(marker.exists(), "child never started before stop was set");
    assert!(aborted_mid, "on_abort did not run on mid-run stop");
    assert!(err.contains("interrupted"), "{err}");
}

#[cfg(unix)]
#[test]
fn runsc_container_guard_stays_active_across_early_abort() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDirGuard::new("rvisor-gpu-guard-test").unwrap();
    let log = tmp.path().join("calls.log");
    let stub = tmp.path().join("fake-runsc");
    fs::write(
        &stub,
        format!("#!/bin/sh\necho \"$*\" >> \"{}\"\n", log.display()),
    )
    .unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();

    let root = tmp.path().join("runsc-root");
    let mut guard = RunscContainerGuard::new(stub, root, "cid-42".to_owned(), false);
    guard.delete_container();
    assert!(guard.active);
    guard.cleanup();
    assert!(!guard.active);
    drop(guard);

    let lines: Vec<String> = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        lines.len(),
        2,
        "expected abort + post-exit delete: {lines:?}"
    );
    assert!(lines[0].contains("delete -force cid-42"), "{}", lines[0]);
    assert!(lines[1].contains("delete -force cid-42"), "{}", lines[1]);
}

#[test]
fn format_cmd_failure_reports_timeout_exit_124_and_137() {
    let stop = AtomicBool::new(false);
    let mut c124 = Command::new("sh");
    c124.args(["-c", "exit 124"]);
    let o124 = run_cmd_capture_raw(c124, Duration::from_secs(5), &stop, false, || {}).unwrap();

    let mut c137 = Command::new("sh");
    c137.args(["-c", "exit 137"]);
    let o137 = run_cmd_capture_raw(c137, Duration::from_secs(5), &stop, false, || {}).unwrap();

    let m124 = format_cmd_failure(Some(GpuWorkload::CudaPlain), &o124, true);
    assert!(m124.contains("timed out") && m124.contains("124"), "{m124}");

    let m137 = format_cmd_failure(Some(GpuWorkload::CudaPlain), &o137, true);
    assert!(m137.contains("timed out") && m137.contains("137"), "{m137}");

    let m137_helper = format_cmd_failure(None, &o137, true);
    assert!(
        m137_helper.contains("timed out") && m137_helper.contains("137"),
        "{m137_helper}"
    );

    let m137_nosudo = format_cmd_failure(Some(GpuWorkload::CudaPlain), &o137, false);
    assert!(
        m137_nosudo.contains("exited with") && !m137_nosudo.contains("timed out"),
        "{m137_nosudo}"
    );
}

#[test]
fn fallback_header_lines_describe_actual_columns() {
    let both_sudo = format_timed_intervals(Ok(true), Ok(()));
    assert!(both_sudo.contains("runsc = sudo -n + timeout + runsc run (excl. runsc delete)"));
    assert!(both_sudo.contains("rvisor-warden = broker spawn"));

    let no_runsc = format_timed_intervals(
        Err("runsc requires root or passwordless sudo (sudo -n true failed)"),
        Ok(()),
    );
    assert!(
        no_runsc.contains("runsc = not run (runsc requires root"),
        "{no_runsc}"
    );
    assert!(!no_runsc.contains("runsc = runsc run"), "{no_runsc}");

    let no_rvisor =
        format_timed_intervals(Ok(false), Err("guest image assembly failed: missing ldd"));
    assert!(no_rvisor.contains("runsc = runsc run (excl. runsc delete)"));
    assert!(
        no_rvisor.contains("rvisor-warden = not run (guest image assembly failed"),
        "{no_rvisor}"
    );

    let env_ok = format_guest_env(Some(true), false, true, true);
    assert!(
        env_ok.starts_with("empty (runsc & rvisor-warden;"),
        "{env_ok}"
    );

    let env_asm_fail = format_guest_env(Some(false), false, true, false);
    assert!(
        env_asm_fail.contains("rvisor-warden: not run (guest image assembly failed)"),
        "{env_asm_fail}"
    );
    assert!(
        env_asm_fail.contains("runsc: host / fallback with PATH="),
        "{env_asm_fail}"
    );
    assert!(!env_asm_fail.contains("empty (runsc"), "{env_asm_fail}");

    let env_asm_fail_no_runsc = format_guest_env(Some(false), false, false, false);
    assert!(
        env_asm_fail_no_runsc.contains("runsc: not run"),
        "{env_asm_fail_no_runsc}"
    );

    assert_eq!(
        format_runsc_header(
            None,
            "systrap",
            &[WorkloadRow {
                workload: GpuWorkload::NvidiaSmi,
                native: ColumnStatus::empty("n/a"),
                runsc: ColumnStatus::empty("skipped via --skip-runsc"),
                rvisor: ColumnStatus::empty("n/a"),
            }],
        ),
        "not run (skipped via --skip-runsc)"
    );
    assert_eq!(
        format_runsc_header(
            Some("runsc version release-20261123.2"),
            "systrap",
            &[
                WorkloadRow {
                    workload: GpuWorkload::CudaPlain,
                    native: ColumnStatus::empty("nvcc not found in PATH or CUDA_HOME"),
                    runsc: ColumnStatus::empty("nvcc not found in PATH or CUDA_HOME"),
                    rvisor: ColumnStatus::empty("nvcc not found in PATH or CUDA_HOME"),
                },
                WorkloadRow {
                    workload: GpuWorkload::Torch,
                    native: ColumnStatus::empty("no --torch-python or TORCH_PYTHON supplied"),
                    runsc: ColumnStatus::empty("no --torch-python or TORCH_PYTHON supplied"),
                    rvisor: ColumnStatus::empty("no --torch-python or TORCH_PYTHON supplied"),
                },
            ],
        ),
        "runsc version release-20261123.2 (--platform=systrap)"
    );
    let img_no_runsc = format_assembled_image_source(25, 14, false, true);
    assert!(
        img_no_runsc.ends_with("; used by rvisor-warden)") && !img_no_runsc.contains("runsc"),
        "{img_no_runsc}"
    );
}
