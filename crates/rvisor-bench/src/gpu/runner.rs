use crate::runtime::probe_runsc_version;
use crate::runtime::resolve_runsc_bin;
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::exec::{ScoreboardColumn, rotated_columns, run_cmd_capture_both, run_workload_row};
use super::guest_image::{
    CKPT_CYCLE_DEFAULT_MIB, SignalStopGuard, TempDirGuard, assemble_guest_image, find_in_path,
    find_nvcc, read_kernel_release, read_nvidia_driver_version, resolve_ckpt_helper_bin,
};
use super::*;

/// Run the 3-column GPU scoreboard (or deterministic offline `--self-test`).
pub fn run_gpu_scoreboard(config: &GpuBenchConfig) -> Result<GpuScoreboardReport, String> {
    config.validate()?;
    if config.self_test {
        return run_self_test(config);
    }
    run_live_gpu_scoreboard(config)
}

pub(super) fn run_self_test(config: &GpuBenchConfig) -> Result<GpuScoreboardReport, String> {
    let host_uuid = "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let guest_uuid = config.guest_uuid.as_deref().unwrap_or(DEFAULT_GUEST_UUID);
    let guest_pci = config.guest_pci.as_deref().unwrap_or(DEFAULT_GUEST_PCI);

    // 1. Verify nvidia-smi positive + leak-detection negative tests.
    let good_smi = format!("{guest_uuid}, {guest_pci}\n");
    verify_nvidia_smi_output(&good_smi, Some(guest_uuid), Some(host_uuid), true)
        .map_err(|e| format!("self-test nvidia-smi pass check failed: {e}"))?;

    let leaked_smi = format!("{host_uuid}, 0000:01:00.0\n");
    if verify_nvidia_smi_output(&leaked_smi, Some(guest_uuid), Some(host_uuid), true).is_ok() {
        return Err("self-test nvidia-smi leak detector failed to reject host UUID".to_owned());
    }

    let multi_smi = format!(
        "{guest_uuid}, {guest_pci}\nGPU-99999999-8888-7777-6666-555555555555, 0000:00:01.0\n"
    );
    if verify_nvidia_smi_output(&multi_smi, Some(guest_uuid), Some(host_uuid), true).is_ok() {
        return Err("self-test nvidia-smi failed to reject multi-GPU output".to_owned());
    }

    // 2. Verify CUDA and PyTorch output parsers.
    verify_cuda_probe_output("cuda_plain: OK n=4194304 mismatches=0\n")
        .map_err(|e| format!("self-test cuda_plain check failed: {e}"))?;
    verify_cuda_probe_output(
        "cuda_uvm: OK n=4194304 mismatches=0 device=\"Synthetic GPU\" sm_120\n",
    )
    .map_err(|e| format!("self-test cuda_uvm check failed: {e}"))?;
    if verify_cuda_probe_output("cuda_plain: FAIL n=4194304 mismatches=3\n").is_ok() {
        return Err("self-test cuda_plain failed to reject non-zero mismatches".to_owned());
    }
    verify_torch_output(
        "torch_work: OK matmuls=300 threads=4 matmul_maxrel=1.20e-05 conv_maxrel=2.10e-05 threads_maxrel=1.30e-05 torch=2.11.0+cu128\n",
    )
    .map_err(|e| format!("self-test torch_work check failed: {e}"))?;

    verify_ckpt_cycle_output(
        "step=spawn_target ok pid=2 mib=64 ms=12.34\n\
         step=verify exit=0 sig=0 timeout=0 mismatches=0 ms=9.50 out=\"VERIFY ok mismatches=0\"\n\
         ckpt_cycle: OK quiesce_ms=41.20 resume_ms=33.10 mismatches=0\n",
    )
    .map_err(|e| format!("self-test ckpt_cycle pass check failed: {e}"))?;
    if verify_ckpt_cycle_output("ckpt_cycle: FAIL step=quiesce exit=1 out=\"failed\"\n").is_ok() {
        return Err("self-test ckpt_cycle failed to reject FAIL line".to_owned());
    }
    if verify_ckpt_cycle_output("ckpt_cycle: OK quiesce_ms=41.20 resume_ms=33.10 mismatches=2\n")
        .is_ok()
    {
        return Err("self-test ckpt_cycle failed to reject non-zero mismatches".to_owned());
    }
    if verify_ckpt_cycle_output(
        "ckpt_cycle: OK quiesce_ms=41.20 resume_ms=33.10 mismatches=0 mismatches=5\n",
    )
    .is_ok()
    {
        return Err("self-test ckpt_cycle failed to reject duplicate mismatches token".to_owned());
    }
    if verify_ckpt_cycle_output("step=spawn_target ok pid=2 mib=64 ms=12.34\n").is_ok() {
        return Err("self-test ckpt_cycle failed to reject missing OK line".to_owned());
    }
    if verify_ckpt_cycle_output("ckpt_cycle: OKx quiesce_ms=41.20 resume_ms=33.10 mismatches=0\n")
        .is_ok()
    {
        return Err("self-test ckpt_cycle failed to reject malformed OK prefix".to_owned());
    }

    use ScoreboardColumn::{Native, Runsc, Rvisor};
    let three = [Native, Runsc, Rvisor];
    for (round, want) in [
        three,
        [Runsc, Rvisor, Native],
        [Rvisor, Native, Runsc],
        three,
    ]
    .into_iter()
    .enumerate()
    {
        if rotated_columns(&three, round) != want {
            return Err("self-test 3-column rotation mismatch".to_owned());
        }
    }
    let two = [Native, Rvisor];
    for (round, want) in [two, [Rvisor, Native]].into_iter().enumerate() {
        if rotated_columns(&two, round) != want {
            return Err("self-test 2-column rotation mismatch".to_owned());
        }
    }
    if rotated_columns(&[Native], 5) != [Native] || !rotated_columns(&[], 0).is_empty() {
        return Err("self-test edge-case rotation mismatch".to_owned());
    }

    // 3. Verify NVTRACE_STATS / RVISOR_NV_STATS parser.
    let sample_stats =
        "nvstat 1 pid=42 mode=native ioctls=413 ioctl_ns=100500000 samples=413 dropped=0\n";
    let parsed_ms = parse_device_ioctl_ms(sample_stats)
        .ok_or_else(|| "self-test parse_device_ioctl_ms returned None".to_owned())?;
    if (parsed_ms - 100.5).abs() > 1e-6 {
        return Err(format!(
            "self-test parse_device_ioctl_ms expected 100.5, got {parsed_ms}"
        ));
    }

    // 4. Build deterministic synthetic 3-column report covering all 4 workloads.
    let mk = |wall: &[f64], ioctl: Option<&[f64]>, iso: Option<bool>| -> ColumnStatus {
        ColumnStatus::Measured(ColumnMetrics {
            runs: wall.len(),
            passed: wall.len(),
            wall_ms: LatencySummary::from_samples(wall),
            device_ioctl_ms: ioctl.and_then(LatencySummary::from_samples),
            isolation_ok: iso,
            verdict: "PASS".to_owned(),
        })
    };

    let rows = vec![
        WorkloadRow {
            workload: GpuWorkload::NvidiaSmi,
            native: mk(&[12.1, 12.4, 12.9], Some(&[6.0, 6.2, 6.5]), None),
            runsc: mk(&[36.2, 36.8, 37.5], Some(&[14.1, 14.5, 15.0]), None),
            rvisor: mk(&[31.0, 31.5, 32.2], Some(&[11.0, 11.4, 11.8]), Some(true)),
        },
        WorkloadRow {
            workload: GpuWorkload::CudaPlain,
            native: mk(&[178.0, 180.0, 182.0], Some(&[100.2, 100.5, 101.1]), None),
            runsc: mk(&[226.0, 229.0, 231.0], Some(&[121.0, 122.5, 124.0]), None),
            rvisor: mk(&[215.0, 218.0, 221.0], Some(&[113.0, 114.0, 115.2]), None),
        },
        WorkloadRow {
            workload: GpuWorkload::CudaUvm,
            native: mk(&[179.0, 180.5, 182.0], Some(&[98.0, 99.1, 100.4]), None),
            runsc: mk(&[223.0, 225.0, 228.0], Some(&[118.0, 119.5, 121.0]), None),
            rvisor: mk(&[212.0, 214.5, 217.0], Some(&[110.5, 111.8, 113.0]), None),
        },
        WorkloadRow {
            workload: GpuWorkload::Torch,
            native: mk(&[999.0, 1004.0, 1009.0], Some(&[210.0, 212.0, 215.0]), None),
            runsc: mk(
                &[1539.0, 1563.0, 1585.0],
                Some(&[310.0, 315.0, 321.0]),
                None,
            ),
            rvisor: mk(
                &[1120.0, 1135.0, 1150.0],
                Some(&[235.0, 240.0, 244.0]),
                None,
            ),
        },
    ];
    let all_measured_passed = GpuScoreboardReport::compute_all_measured_passed(&rows);
    let report = GpuScoreboardReport {
        binary_version: rvisor_protocol::BINARY_VERSION_TAG.to_owned(),
        host_os: env::consts::OS.to_owned(),
        host_arch: env::consts::ARCH.to_owned(),
        kernel: read_kernel_release(),
        driver_version: Some("self-test-580.95.05".to_owned()),
        runsc_version: Some("self-test-runsc".to_owned()),
        runsc_platform: config.runsc_platform.clone(),
        rvisor_platform: config.rvisor_platform.clone(),
        image_source: Some("self-test synthetic".to_owned()),
        guest_env: Some(
            "empty (runsc & rvisor-warden); native: host env + CUDA_CACHE_DISABLE=1".to_owned(),
        ),
        timed_intervals: Some(
            "native = spawn..exit; runsc = sudo -n + timeout + runsc run (excl. runsc delete); rvisor-warden = broker spawn + socket ready + warden start..exit (excl. broker teardown)".to_owned(),
        ),
        runsc_wrapper_ms: LatencySummary::from_samples(&[4.1, 4.3, 4.6]),
        iters: config.iters,
        warmup: config.warmup,
        column_order: ColumnOrder::Rotated,
        rows,
        all_measured_passed,
    };

    // 5. Verify table rendering, JSON round-trip, and baseline comparison.
    let table = report.render_table();
    if !table.contains(&format!(
        "| Workload | Native Linux | runsc --nvproxy ({}) | rvisor-warden ({}) |",
        config.runsc_platform, config.rvisor_platform
    )) || !table.contains("nvidia-smi")
        || !table.contains("iso=ok")
        || !table.contains("runsc wrapper")
        || !table.contains("timed intervals:")
        || !table.contains("guest env:")
        || !table.contains(" order=rotated\n")
    {
        return Err("self-test render_table missing expected content".to_owned());
    }
    let json = report.to_json();
    let parsed = GpuScoreboardReport::from_json(&json)
        .map_err(|e| format!("self-test JSON round-trip parse failed: {e}"))?;
    if parsed.rows.len() != report.rows.len()
        || parsed.all_measured_passed != report.all_measured_passed
        || parsed.runsc_wrapper_ms != report.runsc_wrapper_ms
        || parsed.guest_env != report.guest_env
        || parsed.timed_intervals != report.timed_intervals
        || parsed.column_order != report.column_order
    {
        return Err("self-test JSON round-trip mismatch".to_owned());
    }
    let diff = compare_gpu_reports(&report, &parsed);
    if !diff.contains("nvidia-smi") {
        return Err("self-test compare_gpu_reports missing expected rows".to_owned());
    }

    Ok(report)
}

// ---------------------------------------------------------------------------
// Live host discovery & execution
// ---------------------------------------------------------------------------

pub(super) fn run_live_gpu_scoreboard(
    config: &GpuBenchConfig,
) -> Result<GpuScoreboardReport, String> {
    let workloads = config.effective_workloads();
    let kernel = read_kernel_release();
    let driver_version = read_nvidia_driver_version();
    let has_nvidiactl = Path::new("/dev/nvidiactl").exists();

    let runsc_bin = if config.skip_runsc {
        None
    } else {
        resolve_runsc_bin(config.runsc_bin.as_deref())
    };
    let runsc_version = runsc_bin.as_deref().and_then(probe_runsc_version);

    if !has_nvidiactl || driver_version.is_none() {
        let reason = "no /dev/nvidiactl or nvidia kernel module on this host";
        if config.require_gpu {
            return Err(format!("{reason} (--require-gpu set)"));
        }
        let rows: Vec<WorkloadRow> = workloads
            .into_iter()
            .map(|workload| WorkloadRow {
                workload,
                native: ColumnStatus::empty(reason),
                runsc: ColumnStatus::empty(reason),
                rvisor: ColumnStatus::empty(reason),
            })
            .collect();
        return Ok(GpuScoreboardReport {
            binary_version: rvisor_protocol::BINARY_VERSION_TAG.to_owned(),
            host_os: env::consts::OS.to_owned(),
            host_arch: env::consts::ARCH.to_owned(),
            kernel,
            driver_version,
            runsc_version,
            runsc_platform: config.runsc_platform.clone(),
            rvisor_platform: config.rvisor_platform.clone(),
            image_source: None,
            guest_env: None,
            timed_intervals: None,
            runsc_wrapper_ms: None,
            iters: config.iters,
            warmup: config.warmup,
            column_order: ColumnOrder::Rotated,
            rows,
            all_measured_passed: true,
        });
    }

    let sig_guard = SignalStopGuard::install()?;
    let stop = sig_guard.flag();

    let driver = driver_version.clone().expect("checked is_some above");
    let gpu0 = discover_host_gpu0()?;
    let tmp = TempDirGuard::new("rvisor-gpu-bench")?;

    let _gpu_holder: Option<fs::File> = if config.cold {
        None
    } else {
        fs::File::open(format!("/dev/nvidia{}", gpu0.minor)).ok()
    };

    let mut built_probes: BTreeMap<&'static str, Result<PathBuf, String>> = BTreeMap::new();
    let probe_src_dir = resolve_probe_src_dir();
    for w in &workloads {
        if stop.load(Ordering::Acquire) {
            return Err("interrupted by signal".to_owned());
        }
        match w {
            GpuWorkload::CudaPlain | GpuWorkload::CudaUvm => {
                let name = w.as_str();
                let src = probe_src_dir.join(format!("{name}.cu"));
                let out = tmp.path().join(name);
                let res = if !src.is_file() {
                    Err(format!("probe source not found at {}", src.display()))
                } else if let Some(nvcc) = find_nvcc() {
                    let mut cmd = Command::new(nvcc);
                    cmd.args(["-O2", "-o"]).arg(&out).arg(&src);
                    match run_cmd_capture_both(cmd, Duration::from_secs(180), stop, false, || {}) {
                        Ok(_) if out.is_file() => Ok(out),
                        Ok(_) => Err(format!("nvcc did not produce {}", out.display())),
                        Err(e) if stop.load(Ordering::Acquire) => return Err(e),
                        Err(e) => Err(format!("nvcc {name}.cu failed: {e}")),
                    }
                } else {
                    Err("nvcc not found in PATH or CUDA_HOME".to_owned())
                };
                built_probes.insert(name, res);
            }
            GpuWorkload::CkptCycle => {
                let ckpt_res = build_ckpt_probe(&probe_src_dir, &tmp.path().join("ckpt"), stop);
                if stop.load(Ordering::Acquire) {
                    return Err("interrupted by signal".to_owned());
                }
                built_probes.insert("ckpt", ckpt_res);
                built_probes.insert("rvisor-gpu-checkpoint", resolve_ckpt_helper_bin(config));
            }
            GpuWorkload::NvidiaSmi | GpuWorkload::Torch => {}
        }
    }

    let mut host_argvs: BTreeMap<GpuWorkload, Result<Vec<String>, String>> = BTreeMap::new();
    for &w in &workloads {
        host_argvs.insert(w, workload_argv(w, config, &built_probes));
    }

    if stop.load(Ordering::Acquire) {
        return Err("interrupted by signal".to_owned());
    }

    let assembled: Option<Result<AssembledGuestImage, String>> =
        if config.image.is_none() && config.rootfs.is_none() {
            let res = assemble_guest_image(tmp.path(), &driver, &workloads, &host_argvs, stop);
            if stop.load(Ordering::Acquire) {
                return Err("interrupted by signal".to_owned());
            }
            Some(res)
        } else {
            None
        };
    let assembled_ok = assembled.as_ref().and_then(|r| r.as_ref().ok());

    let runsc_ctx: Result<RunscContext, String> = if config.skip_runsc {
        Err("skipped via --skip-runsc".to_owned())
    } else if let Some(bin) = runsc_bin {
        validate_confined_dir(&env::temp_dir(), tmp.path())
            .map_err(|e| format!("unsafe temp dir for privileged runsc cleanup: {e}"))
            .and_then(|(canon_base, canon_tmp)| {
                let (use_sudo, timeout_bin) = if is_effective_root() {
                    (false, None)
                } else if !sudo_noninteractive_ok() {
                    return Err(
                        "runsc requires root or passwordless sudo (sudo -n true failed)".to_owned(),
                    );
                } else if let Some(tb) = find_in_path("timeout") {
                    (true, Some(tb))
                } else {
                    return Err("runsc with sudo requires `timeout` in PATH".to_owned());
                };
                let bin = fs::canonicalize(&bin).unwrap_or(bin);
                let root = canon_tmp.join("runsc-root");
                fs::create_dir(&root).map_err(|e| {
                    format!("failed to create runsc root `{}`: {e}", root.display())
                })?;
                set_dir_mode_0755(&root)?;
                let (_, canon_root) = validate_confined_dir(&canon_base, &root)
                    .map_err(|e| format!("unsafe runsc root: {e}"))?;
                let allow_unsupported = !runsc_supports_driver(&bin, &driver);
                let devices = discover_nvidia_oci_devices(gpu0.minor);
                let root_guard = RunscRootGuard {
                    canon_base,
                    root: canon_root.clone(),
                    use_sudo,
                };
                Ok(RunscContext {
                    bin,
                    root: canon_root,
                    platform: config.runsc_platform.clone(),
                    allow_unsupported,
                    use_sudo,
                    timeout_bin,
                    devices,
                    _root_guard: root_guard,
                })
            })
    } else {
        Err("runsc not found in PATH".to_owned())
    };

    let rvisor_ctx: Result<RvisorContext, String> =
        resolve_rvisor_context(config, &driver, &gpu0, assembled.as_ref());

    let image_source = if let Some(ref res) = assembled {
        match res {
            Ok(img) => Some(format_assembled_image_source(
                img.file_count,
                img.driver_entries,
                runsc_ctx.is_ok(),
                rvisor_ctx.is_ok(),
            )),
            Err(e) => Some(format!("auto-assembly failed: {e}")),
        }
    } else if let Some(ref id) = config.image {
        Some(format!("explicit --image {id}"))
    } else {
        config
            .rootfs
            .as_ref()
            .map(|r| format!("explicit --rootfs {}", r.display()))
    };

    let guest_env = Some(format_guest_env(
        assembled.as_ref().map(|r| r.is_ok()),
        config.rootfs.is_some(),
        runsc_ctx.is_ok(),
        rvisor_ctx.is_ok(),
    ));
    let timed_intervals = Some(format_timed_intervals(
        runsc_ctx
            .as_ref()
            .map(|c| c.use_sudo)
            .map_err(String::as_str),
        rvisor_ctx.as_ref().map(|_| ()).map_err(String::as_str),
    ));

    let mut wrapper_samples: Vec<f64> = Vec::new();
    let mut wrapper_measured = false;
    let mut rows = Vec::with_capacity(workloads.len());
    for &workload in &workloads {
        if stop.load(Ordering::Acquire) {
            return Err("interrupted by signal".to_owned());
        }
        let host_argv = host_argvs
            .get(&workload)
            .cloned()
            .unwrap_or_else(|| Err(format!("missing argv for {}", workload.as_str())));
        let row = run_workload_row(
            workload,
            config,
            &gpu0,
            tmp.path(),
            host_argv,
            assembled_ok,
            &runsc_ctx,
            &rvisor_ctx,
            stop,
            &mut wrapper_samples,
            &mut wrapper_measured,
        )?;
        rows.push(row);
    }

    let runsc_wrapper_ms = LatencySummary::from_samples(&wrapper_samples);
    let all_measured_passed = GpuScoreboardReport::compute_all_measured_passed(&rows);
    Ok(GpuScoreboardReport {
        binary_version: rvisor_protocol::BINARY_VERSION_TAG.to_owned(),
        host_os: env::consts::OS.to_owned(),
        host_arch: env::consts::ARCH.to_owned(),
        kernel,
        driver_version,
        runsc_version,
        runsc_platform: config.runsc_platform.clone(),
        rvisor_platform: config.rvisor_platform.clone(),
        image_source,
        guest_env,
        timed_intervals,
        runsc_wrapper_ms,
        iters: config.iters,
        warmup: config.warmup,
        column_order: ColumnOrder::Rotated,
        rows,
        all_measured_passed,
    })
}

pub(super) fn format_runsc_header(
    runsc_version: Option<&str>,
    runsc_platform: &str,
    rows: &[WorkloadRow],
) -> String {
    if let [first, rest @ ..] = rows
        && let ColumnStatus::Empty { reason } = &first.runsc
        && rest.iter().all(|r| r.runsc == first.runsc)
    {
        return format!("not run ({reason})");
    }
    format!(
        "{} (--platform={runsc_platform})",
        runsc_version.unwrap_or("not available")
    )
}

pub(super) fn format_assembled_image_source(
    file_count: usize,
    driver_entries: usize,
    runsc_available: bool,
    rvisor_available: bool,
) -> String {
    let users = match (runsc_available, rvisor_available) {
        (true, true) => "shared by runsc and rvisor-warden",
        (false, true) => "used by rvisor-warden",
        (true, false) => "used by runsc",
        (false, false) => "unused",
    };
    format!(
        "assembled by benchmark ({file_count} files, {driver_entries} driver-layer entries, imported via rvisor-image; {users})"
    )
}

pub(super) fn format_guest_env(
    assembled_ok: Option<bool>,
    has_rootfs: bool,
    runsc_available: bool,
    rvisor_available: bool,
) -> String {
    let native = "native: host env + CUDA_CACHE_DISABLE=1";
    let std_env = format!("PATH={STANDARD_GUEST_PATH}, CUDA_CACHE_DISABLE=1");
    if runsc_available && rvisor_available {
        if assembled_ok == Some(true) {
            return format!(
                "empty (runsc & rvisor-warden; rvisor-warden --image has no --env flag and rvisor-image import --format dir writes empty ImageConfig.env); {native}"
            );
        }
        if assembled_ok.is_none() && has_rootfs {
            return format!("{std_env} (runsc & rvisor-warden); {native}");
        }
    }
    let rvisor = match assembled_ok {
        Some(false) => "not run (guest image assembly failed)",
        _ if !rvisor_available => "not run",
        Some(true) => "empty (rvisor-image import --format dir writes empty ImageConfig.env)",
        None if has_rootfs => std_env.as_str(),
        None => "from explicit --image config",
    };
    let runsc = match assembled_ok {
        _ if !runsc_available => "not run".to_owned(),
        Some(true) => "empty (assembled guest rootfs)".to_owned(),
        Some(false) => format!("host / fallback with {std_env}"),
        None => std_env.clone(),
    };
    format!("rvisor-warden: {rvisor}; runsc: {runsc}; {native}")
}

pub(super) fn format_timed_intervals(
    runsc: Result<bool, &str>,
    rvisor: Result<(), &str>,
) -> String {
    let runsc_part = match runsc {
        Ok(true) => "sudo -n + timeout + runsc run (excl. runsc delete)".to_owned(),
        Ok(false) => "runsc run (excl. runsc delete)".to_owned(),
        Err(reason) => format!("not run ({reason})"),
    };
    let rvisor_part = match rvisor {
        Ok(()) => {
            "broker spawn + socket ready + warden start..exit (excl. broker teardown)".to_owned()
        }
        Err(reason) => format!("not run ({reason})"),
    };
    format!("native = spawn..exit; runsc = {runsc_part}; rvisor-warden = {rvisor_part}")
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct OciCharDevice {
    pub(super) path: String,
    pub(super) major: u32,
    pub(super) minor: u32,
}

pub(crate) fn discover_nvidia_oci_devices(gpu_minor: u32) -> Vec<OciCharDevice> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let candidates = [
            "/dev/nvidiactl".to_owned(),
            format!("/dev/nvidia{gpu_minor}"),
            "/dev/nvidia-uvm".to_owned(),
            "/dev/nvidia-uvm-tools".to_owned(),
        ];
        let mut out = Vec::new();
        for path in candidates {
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if !meta.file_type().is_char_device() {
                continue;
            }
            let rdev = meta.rdev();
            let major = (((rdev >> 8) & 0xfff) | ((rdev >> 32) & !0xfff)) as u32;
            let minor = ((rdev & 0xff) | ((rdev >> 12) & !0xff)) as u32;
            out.push(OciCharDevice { path, major, minor });
        }
        out
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = gpu_minor;
        Vec::new()
    }
}

pub(super) struct RunscContext {
    pub(super) bin: PathBuf,
    pub(super) root: PathBuf,
    pub(super) platform: String,
    pub(super) allow_unsupported: bool,
    pub(super) use_sudo: bool,
    pub(super) timeout_bin: Option<PathBuf>,
    pub(super) devices: Vec<OciCharDevice>,
    pub(super) _root_guard: RunscRootGuard,
}

pub(super) enum RvisorRoot {
    Image {
        id: String,
        blob_dir: PathBuf,
        assembled: bool,
    },
    Rootfs(PathBuf),
}

pub(super) struct RvisorContext {
    pub(super) warden_bin: PathBuf,
    pub(super) broker_bin: PathBuf,
    pub(super) driver: String,
    pub(super) gpu_spec: String,
    pub(super) platform: String,
    pub(super) root: RvisorRoot,
}

impl RvisorContext {
    pub(super) fn uses_assembled_image(&self) -> bool {
        matches!(
            self.root,
            RvisorRoot::Image {
                assembled: true,
                ..
            }
        )
    }
}

pub(super) fn resolve_rvisor_context(
    config: &GpuBenchConfig,
    driver: &str,
    gpu0: &DiscoveredGpu,
    assembled: Option<&Result<AssembledGuestImage, String>>,
) -> Result<RvisorContext, String> {
    let warden_bin = resolve_sibling_bin(config.warden_bin.as_deref(), "rvisor-warden")
        .ok_or_else(|| "rvisor-warden binary not found (pass --warden-bin)".to_owned())?;
    let broker_bin = resolve_sibling_bin(config.broker_bin.as_deref(), "rvisor-warden-gpuio")
        .ok_or_else(|| "rvisor-warden-gpuio binary not found (pass --broker-bin)".to_owned())?;

    let root = if let (Some(id), Some(blob_dir)) = (&config.image, &config.blob_dir) {
        RvisorRoot::Image {
            id: id.clone(),
            blob_dir: blob_dir.clone(),
            assembled: false,
        }
    } else if let Some(ref r) = config.rootfs {
        RvisorRoot::Rootfs(r.clone())
    } else {
        let img = assembled
            .expect("assembled image is prepared when --image and --rootfs are unset")
            .as_ref()
            .map_err(|e| format!("guest image assembly failed: {e}"))?;
        RvisorRoot::Image {
            id: img.image_id.clone(),
            blob_dir: img.blob_dir.clone(),
            assembled: true,
        }
    };

    let mut spec = format!(
        "minor={},id={:#x},uuid={},pci={}",
        gpu0.minor, gpu0.host_gpu_id, gpu0.host_uuid, gpu0.pci
    );
    if let (Some(v), Some(d)) = (gpu0.pci_vendor_id, gpu0.pci_device_id)
        && d != 0
    {
        spec.push_str(&format!(",pci-id={v:04x}:{d:04x}"));
    }
    if !gpu0.model.is_empty() {
        spec.push_str(&format!(",model={}", gpu0.model.replace(',', " ")));
    }
    if let Some(ref guuid) = config.guest_uuid {
        spec.push_str(&format!(",guest-uuid={guuid}"));
    }
    if let Some(ref gpci) = config.guest_pci {
        spec.push_str(&format!(",guest-pci={gpci}"));
    }
    Ok(RvisorContext {
        warden_bin,
        broker_bin,
        driver: driver.to_owned(),
        gpu_spec: spec,
        platform: config.rvisor_platform.clone(),
        root,
    })
}

pub(crate) fn runsc_supports_driver(runsc_bin: &Path, driver: &str) -> bool {
    let Ok(out) = Command::new(runsc_bin)
        .args(["nvproxy", "list-supported-drivers"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    else {
        return false;
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .any(|l| l.trim() == driver)
}

#[derive(Default)]
pub(super) struct ColumnAccum {
    pub(super) runs: usize,
    pub(super) passed: usize,
    pub(super) wall_ms: Vec<f64>,
    pub(super) ioctl_ms: Vec<f64>,
    pub(super) isolation_ok: Option<bool>,
    pub(super) first_error: Option<String>,
}

impl ColumnAccum {
    pub(super) fn record(
        &mut self,
        wall_ms: Option<f64>,
        ioctl_ms: Option<f64>,
        verdict: Result<(), String>,
        iso_ok: Option<bool>,
    ) {
        self.runs += 1;
        if let Some(iso) = iso_ok {
            self.isolation_ok = Some(self.isolation_ok.unwrap_or(true) && iso);
        }
        match verdict {
            Ok(()) => {
                self.passed += 1;
                if let Some(w) = wall_ms {
                    self.wall_ms.push(w);
                }
                if let Some(io) = ioctl_ms {
                    self.ioctl_ms.push(io);
                }
            }
            Err(e) => {
                if self.first_error.is_none() {
                    self.first_error = Some(e);
                }
            }
        }
    }

    pub(super) fn finish(self) -> ColumnStatus {
        if self.runs == 0 {
            return ColumnStatus::empty(
                self.first_error
                    .unwrap_or_else(|| "no measured samples".to_owned()),
            );
        }
        let wall_ms = LatencySummary::from_samples(&self.wall_ms);
        let device_ioctl_ms = LatencySummary::from_samples(&self.ioctl_ms);
        let verdict = if self.passed == self.runs && self.isolation_ok.unwrap_or(true) {
            "PASS".to_owned()
        } else {
            let detail = self
                .first_error
                .unwrap_or_else(|| format!("{}/{} passed", self.passed, self.runs));
            format!("FAIL ({detail})")
        };
        ColumnStatus::Measured(ColumnMetrics {
            runs: self.runs,
            passed: self.passed,
            wall_ms,
            device_ioctl_ms,
            isolation_ok: self.isolation_ok,
            verdict,
        })
    }
}

pub(super) fn resolve_torch_work_script() -> Result<PathBuf, String> {
    let cand = resolve_probe_src_dir().join("torch_work.py");
    if cand.is_file() {
        return fs::canonicalize(&cand).map_err(|e| {
            format!(
                "failed to canonicalize torch script `{}`: {e}",
                cand.display()
            )
        });
    }
    Err(format!("torch script not found at {}", cand.display()))
}

pub(super) fn workload_argv(
    workload: GpuWorkload,
    config: &GpuBenchConfig,
    built_probes: &BTreeMap<&'static str, Result<PathBuf, String>>,
) -> Result<Vec<String>, String> {
    match workload {
        GpuWorkload::NvidiaSmi => {
            let smi = find_in_path("nvidia-smi")
                .ok_or_else(|| "nvidia-smi not found in PATH".to_owned())?;
            Ok(vec![
                smi.display().to_string(),
                "--query-gpu=uuid,pci.bus_id".to_owned(),
                "--format=csv,noheader".to_owned(),
            ])
        }
        GpuWorkload::CudaPlain | GpuWorkload::CudaUvm => {
            match built_probes.get(workload.as_str()) {
                Some(Ok(path)) => Ok(vec![path.display().to_string()]),
                Some(Err(reason)) => Err(reason.clone()),
                None => Err(format!("{} probe not prepared", workload.as_str())),
            }
        }
        GpuWorkload::Torch => {
            let py = config
                .torch_python
                .as_ref()
                .ok_or_else(|| "no --torch-python or TORCH_PYTHON supplied".to_owned())?;
            let script = resolve_torch_work_script()?;
            Ok(vec![
                py.display().to_string(),
                "-B".to_owned(),
                "-W".to_owned(),
                "ignore".to_owned(),
                script.display().to_string(),
            ])
        }
        GpuWorkload::CkptCycle => {
            let ckpt = match built_probes.get("ckpt") {
                Some(Ok(path)) => path.display().to_string(),
                Some(Err(reason)) => return Err(reason.clone()),
                None => return Err("ckpt probe not prepared".to_owned()),
            };
            let helper = match built_probes.get("rvisor-gpu-checkpoint") {
                Some(Ok(path)) => path.display().to_string(),
                Some(Err(reason)) => return Err(reason.clone()),
                None => return Err("rvisor-gpu-checkpoint not prepared".to_owned()),
            };
            Ok(vec![
                ckpt,
                "cycle".to_owned(),
                helper,
                CKPT_CYCLE_DEFAULT_MIB.to_owned(),
            ])
        }
    }
}

pub(super) fn verify_workload_output(
    workload: GpuWorkload,
    stdout: &str,
    expected_guest_uuid: Option<&str>,
    forbidden_host_uuid: Option<&str>,
    expect_single_gpu: bool,
) -> (Result<(), String>, Option<bool>) {
    match workload {
        GpuWorkload::NvidiaSmi => {
            let res = verify_nvidia_smi_output(
                stdout,
                expected_guest_uuid,
                forbidden_host_uuid,
                expect_single_gpu,
            );
            let has_host_uuid = forbidden_host_uuid.is_some_and(|s| !s.trim().is_empty());
            let has_guest_uuid = expected_guest_uuid.is_some_and(|s| !s.trim().is_empty());
            let iso = match (&res, has_host_uuid) {
                (Ok(()), true) => Some(true),
                (Ok(()), false) => None,
                (Err(_), true) => Some(false),
                (Err(_), false) if has_guest_uuid => Some(false),
                (Err(_), false) => None,
            };
            (res, iso)
        }
        GpuWorkload::CudaPlain | GpuWorkload::CudaUvm => (verify_cuda_probe_output(stdout), None),
        GpuWorkload::Torch => (verify_torch_output(stdout), None),
        GpuWorkload::CkptCycle => (verify_ckpt_cycle_output(stdout), None),
    }
}
