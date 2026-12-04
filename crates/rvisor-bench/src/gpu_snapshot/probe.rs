use crate::gpu::AssembledGuestImage;
use crate::gpu::DiscoveredGpu;
use crate::gpu::assemble_ckpt_guest_image;
use crate::gpu::build_ckpt_probe;
use crate::gpu::build_ckpt_ptx;
use crate::gpu::discover_host_gpus;
use crate::gpu::resolve_probe_src_dir;
use std::env;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::atomic::AtomicBool;

use super::control_rows::{
    AssembledCtxError, assembled_ctx_live_row, assembled_ctx_stop_restore_row,
    assembled_ctx_uvm_result, run_control_live_snapshot_row, run_control_stop_restore_row,
    run_control_uvm_refusal,
};
use super::native_rows::{
    run_native_live_snapshot_row, run_native_uuid_remap_clone_row, run_native_uvm_refusal,
    run_native_zero_checkpoint_handover,
};
use super::session::TempDirGuard;
use super::*;

/// Run the Step 13 `gpu-snapshot` scoreboard (or deterministic offline `--self-test`).
pub fn run_gpu_snapshot_scoreboard(
    config: &GpuSnapshotConfig,
) -> Result<GpuSnapshotReport, String> {
    config.validate()?;
    if config.self_test {
        return run_self_test(config);
    }
    run_native_gpu_snapshot(config)
}

pub(super) fn run_self_test(config: &GpuSnapshotConfig) -> Result<GpuSnapshotReport, String> {
    // 1. Validate CLI/config error paths.
    let bad_runs = GpuSnapshotConfig {
        runs: 0,
        ..GpuSnapshotConfig::default()
    };
    if bad_runs.validate().is_ok() {
        return Err("self-test: expected runs=0 validation to fail".to_owned());
    }
    if GpuSnapshotConfig::parse_vram_sizes("0MiB").is_ok() {
        return Err("self-test: expected 0MiB vram size to fail".to_owned());
    }
    if GpuSnapshotConfig::parse_vram_sizes("123B").is_ok() {
        return Err("self-test: expected unaligned byte size to fail".to_owned());
    }

    // 2. Build deterministic synthetic Step 13 report across requested VRAM sizes.
    let src_uuid = config
        .gpu_uuids
        .first()
        .cloned()
        .unwrap_or_else(|| "GPU-11111111-2222-3333-4444-555555555555".to_owned());
    let dst_uuid = config
        .gpu_uuids
        .get(1)
        .cloned()
        .filter(|u| u != &src_uuid)
        .unwrap_or_else(|| "GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_owned());

    let mut live_rows = Vec::with_capacity(config.vram_sizes.len());
    let mut stop_rows = Vec::with_capacity(config.vram_sizes.len());
    let mut clone_rows = Vec::with_capacity(config.vram_sizes.len());
    for &vram_bytes in &config.vram_sizes {
        let vram_mib = vram_bytes as f64 / (1024.0 * 1024.0);
        // Realistic linear VRAM scaling (lock overhead + copy bandwidth).
        let base_pause = 210.0 + vram_mib * 0.22;
        let base_clone = 140.0 + vram_mib * 0.18;
        let base_helper_resume = 100.0 + vram_mib * 0.14;
        let pause_samples: Vec<f64> = (0..config.runs)
            .map(|i| base_pause + (i as f64) * 1.5)
            .collect();
        let clone_samples: Vec<f64> = (0..config.runs)
            .map(|i| base_clone + (i as f64) * 1.2)
            .collect();
        let helper_resume_samples: Vec<f64> = (0..config.runs)
            .map(|i| (base_helper_resume + (i as f64)).round())
            .collect();

        live_rows.push(LiveSnapshotResumeRow {
            vram_bytes,
            snapshot_pause_ms: PercentileSummary::from_samples(&pause_samples),
            source_kept_running: true,
            checkpoint_count: config.runs as u64,
            unavailable_reason: None,
            error: None,
        });
        stop_rows.push(StopRestoreRow {
            vram_bytes,
            stop_snapshot_ms: PercentileSummary::from_samples(&pause_samples),
            restore_ms: PercentileSummary::from_samples(&clone_samples),
            helper_resume_ms: PercentileSummary::from_samples(&helper_resume_samples),
            verified_mismatches_zero: true,
            ptx_kernel_verified: true,
            unavailable_reason: None,
            error: None,
        });
        clone_rows.push(UuidRemapCloneRow {
            vram_bytes,
            clone_start_and_serve_ms: PercentileSummary::from_samples(&clone_samples),
            source_gpu_uuid: Some(src_uuid.clone()),
            target_gpu_uuid: Some(dst_uuid.clone()),
            uuid_remapped: true,
            unavailable_reason: None,
            error: None,
        });
    }

    let handover_samples: Vec<f64> = (0..config.runs).map(|i| 0.26 + (i as f64) * 0.02).collect();

    let mut report = GpuSnapshotReport {
        mode: "self-test".to_owned(),
        host_os: env::consts::OS.to_owned(),
        host_arch: env::consts::ARCH.to_owned(),
        kernel: read_kernel_release(),
        driver_version: Some("self-test-580.95.05".to_owned()),
        gpu_count: 2,
        runs: config.runs,
        live_snapshot_resume: live_rows,
        stop_and_restore: stop_rows,
        uuid_remap_clone: clone_rows,
        uvm_pre_lock_refusal: UvmPreLockRefusalResult {
            refused: true,
            refusal_latency_ms: Some(0.085),
            sandbox_unaffected: true,
            refusal_reason: "NotCheckpointable: UVM memory active".to_owned(),
            unavailable_reason: None,
            error: None,
        },
        zero_checkpoint_handover: ZeroCheckpointHandoverResult {
            handover_pause_ms: PercentileSummary::from_samples(&handover_samples),
            checkpoint_count: 0,
            broker_epoch_before: 1,
            broker_epoch_after: 2,
            uvm_active: true,
            guest_kept_running: true,
            unavailable_reason: None,
            error: None,
        },
        missing_prerequisites: Vec::new(),
        invariants_passed: false,
    };

    // 3. Verify all 4 Step 13 invariants pass on valid report.
    report
        .validate_invariants()
        .map_err(|errs| format!("self-test invariants failed: {}", errs.join("; ")))?;
    report.invariants_passed = true;

    // 4. Verify negative invariant checks catch every violation.
    let mut bad_uvm = report.clone();
    bad_uvm.uvm_pre_lock_refusal.refused = false;
    if bad_uvm.validate_invariants().is_ok() {
        return Err("self-test: UVM refused=false was not rejected".to_owned());
    }

    let mut bad_ho = report.clone();
    bad_ho.zero_checkpoint_handover.checkpoint_count = 1;
    if bad_ho.validate_invariants().is_ok() {
        return Err("self-test: handover checkpoint_count=1 was not rejected".to_owned());
    }

    let mut bad_epoch = report.clone();
    bad_epoch.zero_checkpoint_handover.broker_epoch_after =
        bad_epoch.zero_checkpoint_handover.broker_epoch_before;
    if bad_epoch.validate_invariants().is_ok() {
        return Err("self-test: non-advancing broker epoch was not rejected".to_owned());
    }

    let mut bad_live = report.clone();
    bad_live.live_snapshot_resume[0].source_kept_running = false;
    if bad_live.validate_invariants().is_ok() {
        return Err("self-test: source_kept_running=false was not rejected".to_owned());
    }

    let mut bad_clone = report.clone();
    bad_clone.uuid_remap_clone[0].uuid_remapped = false;
    if bad_clone.validate_invariants().is_ok() {
        return Err("self-test: uuid_remapped=false was not rejected".to_owned());
    }

    // 5. Verify Markdown table rendering and JSON round-trip parsing.
    let table = report.render_table();
    for needle in [
        "live_snapshot_resume",
        "uuid_remap_clone",
        "uvm_pre_lock_refusal",
        "zero_checkpoint_handover",
        "invariants_passed: true",
    ] {
        if !table.contains(needle) {
            return Err(format!("self-test: render_table missing `{needle}`"));
        }
    }
    let json = report.to_json();
    let parsed = GpuSnapshotReport::from_json(&json)
        .map_err(|e| format!("self-test JSON round-trip parse failed: {e}"))?;
    if parsed.live_snapshot_resume.len() != report.live_snapshot_resume.len()
        || parsed.uuid_remap_clone.len() != report.uuid_remap_clone.len()
        || !parsed.uvm_pre_lock_refusal.refused
        || parsed.zero_checkpoint_handover.checkpoint_count != 0
    {
        return Err("self-test JSON round-trip content mismatch".to_owned());
    }

    // 6. Verify baseline comparison (clean pass + regression detection).
    let cmp_ok = compare_gpu_snapshot_reports(&report, &parsed, config.max_regression_pct);
    if !cmp_ok.passed() || cmp_ok.compared_metrics == 0 {
        return Err("self-test baseline comparison against self failed".to_owned());
    }
    let mut regressed = report.clone();
    if let Some(ref mut p) = regressed.live_snapshot_resume[0].snapshot_pause_ms {
        p.p50 *= 1.5;
    }
    let cmp_bad = compare_gpu_snapshot_reports(&regressed, &parsed, config.max_regression_pct);
    if cmp_bad.passed() || cmp_bad.regressions.is_empty() {
        return Err("self-test baseline comparison failed to detect regression".to_owned());
    }

    Ok(report)
}

// ---------------------------------------------------------------------------
// Host probing & native execution
// ---------------------------------------------------------------------------

/// Normalize a PCI bus ID from `nvidia-smi` (e.g. `00000000:00:04.0` or `0000:00:04.0`)
/// into canonical `dddd:bb:ss.f` lowercase hex matching `rvisor-warden-gpu`.
pub fn normalize_pci_bus_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let (domain_s, rest) = trimmed.split_once(':')?;
    let (bus_s, rest) = rest.split_once(':')?;
    let (slot_s, func_s) = rest.split_once('.')?;
    let domain = u32::from_str_radix(domain_s, 16).ok()?;
    let bus = u8::from_str_radix(bus_s, 16).ok()?;
    let slot = u8::from_str_radix(slot_s, 16).ok()?;
    let func = u8::from_str_radix(func_s, 16).ok()?;
    if domain > 0xffff || slot > 0x1f || func > 0x7 {
        return None;
    }
    Some(format!("{domain:04x}:{bus:02x}:{slot:02x}.{func:x}"))
}

/// Derive NVIDIA RM `gpu_id` from a PCI bus address `dddd:bb:ss.f`, matching
/// `rvisor-warden-gpuio` and `crates/rvisor-bench/src/gpu.rs`.
pub fn parse_pci_rm_id(pci: &str) -> Option<u32> {
    let (domain_s, rest) = pci.trim().split_once(':')?;
    let (bus_s, rest) = rest.split_once(':')?;
    let (slot_s, func_s) = rest.split_once('.')?;
    let domain = u32::from_str_radix(domain_s, 16).ok()?;
    let bus = u32::from_str_radix(bus_s, 16).ok()?;
    let slot = u32::from_str_radix(slot_s, 16).ok()?;
    let func = u32::from_str_radix(func_s, 16).ok()?;
    if domain > 0xffff || bus > 0xff || slot > 0x1f || func > 0x7 {
        return None;
    }
    Some(((domain & 0xffff) << 16) | ((bus & 0xff) << 8) | (slot & 0xff))
}

/// Format a `--nvidia-gpu` specification matching `crates/rvisor-warden-gpu/src/sandbox.rs`:
/// `minor=<index>,id=<rm_id>,uuid=<host_uuid>,pci=<pci_bus_id>,guest-uuid=<guest_uuid>,guest-pci=<guest_pci>`.
pub fn format_nvidia_gpu_spec(
    gpu: &ProbedNvidiaGpu,
    guest_uuid: &str,
    guest_pci: &str,
) -> Result<String, String> {
    let pci = normalize_pci_bus_id(&gpu.pci_bus_id).ok_or_else(|| {
        format!(
            "invalid or missing PCI bus ID `{}` for GPU {}",
            gpu.pci_bus_id, gpu.uuid
        )
    })?;
    let rm_id = parse_pci_rm_id(&pci)
        .ok_or_else(|| format!("cannot derive RM GPU ID from PCI bus ID `{pci}`"))?;
    Ok(format!(
        "minor={},id={rm_id:#x},uuid={},pci={},guest-uuid={},guest-pci={}",
        gpu.index, gpu.uuid, pci, guest_uuid, guest_pci
    ))
}

/// Build the exact `rvisor-warden` CLI argument list for direct GPU probe execution,
/// conforming to `crates/rvisor-warden/src/cli.rs` and `crates/rvisor-warden-gpu/src/sandbox.rs`.
///
/// Never passes `--snapshot-roundtrip` alongside `--gpu-broker`, which `rvisor-warden`
/// explicitly rejects.
pub fn build_warden_gpu_run_args(
    broker_sock: &Path,
    driver_version: &str,
    gpu_spec: &str,
    probe_bin: &Path,
    probe_args: &[String],
) -> Vec<String> {
    let mut args = vec![
        "--gpu-broker".to_owned(),
        broker_sock.display().to_string(),
        "--nvidia-driver".to_owned(),
        driver_version.to_owned(),
        "--nvidia-gpu".to_owned(),
        gpu_spec.to_owned(),
        "--run".to_owned(),
        probe_bin.display().to_string(),
        "--".to_owned(),
    ];
    args.extend(probe_args.iter().cloned());
    args
}

/// Parse CSV output from:
/// `nvidia-smi --query-gpu=index,name,uuid,pci.bus_id,memory.total,driver_version --format=csv,noheader,nounits`
pub fn parse_nvidia_smi_csv(stdout: &str) -> Vec<ProbedNvidiaGpu> {
    let mut gpus = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parts: Vec<&str> = trimmed.split(',').map(str::trim).collect();
        if parts.len() < 6 {
            continue;
        }
        let Ok(index) = parts[0].parse::<u32>() else {
            continue;
        };
        let name = parts[1].to_owned();
        let uuid = parts[2].to_owned();
        let pci_bus_id = normalize_pci_bus_id(parts[3]).unwrap_or_else(|| parts[3].to_owned());
        let memory_total_mib = parts[4].parse::<u64>().unwrap_or(0);
        let driver_version = parts[5].to_owned();
        if uuid.is_empty() {
            continue;
        }
        gpus.push(ProbedNvidiaGpu {
            index,
            name,
            uuid,
            pci_bus_id,
            memory_total_mib,
            driver_version,
        });
    }
    gpus
}

/// Parse the major driver branch from a version string such as `"580.95.05"`.
pub fn parse_driver_major(version: &str) -> Option<u32> {
    let first = version.trim().split('.').next()?;
    first.parse::<u32>().ok()
}

/// Probe the current host for NVIDIA GPUs, R550+ checkpoint tooling, and rvisor binaries.
pub fn probe_host_gpu_prerequisites(config: &GpuSnapshotConfig) -> HostGpuProbe {
    let mut gpus = Vec::new();
    let mut driver_version = read_nvidia_driver_version();
    let mut missing = Vec::new();

    if let Some(smi) = find_in_path("nvidia-smi")
        && let Ok(out) = Command::new(smi)
            .args([
                "--query-gpu=index,name,uuid,pci.bus_id,memory.total,driver_version",
                "--format=csv,noheader,nounits",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
        && out.status.success()
    {
        gpus = parse_nvidia_smi_csv(&String::from_utf8_lossy(&out.stdout));
        if driver_version.is_none()
            && let Some(first) = gpus.first()
            && !first.driver_version.is_empty()
        {
            driver_version = Some(first.driver_version.clone());
        }
    }

    if gpus.is_empty() && config.gpu_uuids.is_empty() {
        missing.push("no NVIDIA GPUs detected via `nvidia-smi`".to_owned());
    }

    let driver_major = driver_version.as_deref().and_then(parse_driver_major);
    let cuda_checkpoint_bin = find_in_path("cuda-checkpoint");
    let libcuda_present = detect_libcuda_so_1();

    match driver_major {
        None => missing.push("NVIDIA kernel driver not detected (requires R550+)".to_owned()),
        Some(m) if m < MIN_CHECKPOINT_DRIVER_MAJOR => missing.push(format!(
            "NVIDIA driver R{m} is older than R{MIN_CHECKPOINT_DRIVER_MAJOR} required for cuda-checkpoint"
        )),
        Some(_) => {}
    }

    if cuda_checkpoint_bin.is_none() && !libcuda_present {
        missing.push("neither `cuda-checkpoint` nor `libcuda.so.1` found on host".to_owned());
    }

    let warden_bin = resolve_sibling_bin(config.warden.as_deref(), "rvisor-warden");
    if warden_bin.is_none() {
        missing.push("`rvisor-warden` binary not found (pass --warden <path>)".to_owned());
    }

    let gpuio_broker_bin =
        resolve_sibling_bin(config.gpuio_broker.as_deref(), "rvisor-warden-gpuio");
    if gpuio_broker_bin.is_none() {
        missing
            .push("`rvisor-warden-gpuio` binary not found (pass --gpuio-broker <path>)".to_owned());
    }

    let probe = HostGpuProbe {
        gpus,
        driver_version,
        driver_major,
        cuda_checkpoint_bin,
        libcuda_present,
        warden_bin,
        gpuio_broker_bin,
        missing_prerequisites: Vec::new(),
    };

    if probe.identical_gpu_pair(&config.gpu_uuids).is_none() {
        missing.push(format!(
            "cross-GPU UUID-remap clone requires >= 2 identical GPUs (found {})",
            probe.gpus.len()
        ));
    }

    HostGpuProbe {
        missing_prerequisites: missing,
        ..probe
    }
}

pub(crate) fn select_host_gpu<'a>(
    gpus: &'a [DiscoveredGpu],
    requested_uuid: Option<&str>,
) -> Result<&'a DiscoveredGpu, String> {
    if gpus.is_empty() {
        return Err("no NVIDIA GPUs discovered on host".to_owned());
    }
    match requested_uuid {
        None => Ok(&gpus[0]),
        Some(uuid) => gpus.iter().find(|g| g.host_uuid == uuid).ok_or_else(|| {
            let found: Vec<&str> = gpus
                .iter()
                .map(|g| g.host_uuid.as_str())
                .filter(|u| !u.is_empty())
                .collect();
            let found_str = if found.is_empty() {
                "(none)".to_owned()
            } else {
                found.join(", ")
            };
            format!("requested GPU UUID `{uuid}` not found among host GPUs (found: {found_str})")
        }),
    }
}

pub(super) fn build_ckpt_probe_and_ptx<F1, F2>(
    build_probe: F1,
    build_ptx: F2,
) -> Result<(PathBuf, PathBuf), AssembledCtxError>
where
    F1: FnOnce() -> Result<PathBuf, String>,
    F2: FnOnce() -> Result<PathBuf, String>,
{
    let ckpt_bin = build_probe().map_err(AssembledCtxError::BuildError)?;
    let ptx_bin = build_ptx().map_err(AssembledCtxError::BuildError)?;
    Ok((ckpt_bin, ptx_bin))
}

pub(super) fn run_native_gpu_snapshot(
    config: &GpuSnapshotConfig,
) -> Result<GpuSnapshotReport, String> {
    let probe = probe_host_gpu_prerequisites(config);
    let kernel = read_kernel_release();

    probe.check_requested(&config.gpu_uuids)?;

    let primary_gpu = probe.primary_gpu(&config.gpu_uuids);
    let clone_pair = probe.identical_gpu_pair_probed(&config.gpu_uuids);
    let driver_version = probe.driver_version.as_deref();

    // Determine per-scenario pre-flight readiness truthfully (`unavailable_reason` ONLY).
    let base_gpu_err = if primary_gpu.is_none() {
        Some("no NVIDIA GPU detected on host".to_owned())
    } else if driver_version.is_none() {
        Some("NVIDIA driver version not detected on host".to_owned())
    } else if probe.warden_bin.is_none() {
        Some("rvisor-warden binary not found (pass --warden)".to_owned())
    } else if probe.gpuio_broker_bin.is_none() {
        Some("rvisor-warden-gpuio binary not found (pass --gpuio-broker)".to_owned())
    } else {
        None
    };

    let primary_gpu_spec = match (&base_gpu_err, primary_gpu) {
        (None, Some(gpu)) => Some(format_nvidia_gpu_spec(gpu, &gpu.uuid, DEFAULT_GUEST_PCI)),
        _ => None,
    };
    let base_gpu_err = match (base_gpu_err, &primary_gpu_spec) {
        (Some(e), _) => Some(e),
        (None, Some(Err(e))) => Some(format!("host GPU metadata incomplete: {e}")),
        _ => None,
    };

    let checkpoint_err = if let Some(ref e) = base_gpu_err {
        Some(e.clone())
    } else if !probe.supports_cuda_checkpoint() {
        Some("requires NVIDIA driver R550+ with libcuda.so.1 or cuda-checkpoint binary".to_owned())
    } else {
        None
    };

    let helper_bin = resolve_sibling_bin(None, "rvisor-gpu-checkpoint").or_else(|| {
        probe
            .gpuio_broker_bin
            .as_deref()
            .and_then(Path::parent)
            .map(|d| d.join("rvisor-gpu-checkpoint"))
            .filter(|p| p.is_file())
    });

    // Assemble the ckpt + rvisor-gpu-checkpoint guest image once (reusing gpu.rs)
    // whenever the host can run CUDA checkpoint scenarios.
    let mut assembled_tmp: Option<TempDirGuard> = None;
    let assembled_ctx: Result<(AssembledGuestImage, String), AssembledCtxError> =
        if let Some(ref reason) = checkpoint_err {
            Err(AssembledCtxError::Unavailable(reason.clone()))
        } else if let Some(ref helper) = helper_bin {
            let driver = driver_version.expect("checked above");
            let requested_uuid = config.gpu_uuids.first().map(String::as_str);
            match TempDirGuard::new("rvisor-gpu-snap-img") {
                Ok(tmp) => {
                    let stop = AtomicBool::new(false);
                    let src_dir = resolve_probe_src_dir();
                    let ckpt_host = tmp.path().join("ckpt");
                    let ptx_host = tmp.path().join("ckpt_kernel.ptx");
                    let gpu_spec = discover_host_gpus().and_then(|gpus| {
                        select_host_gpu(&gpus, requested_uuid).map(|g| g.to_warden_gpu_spec())
                    });
                    let res = match (
                        build_ckpt_probe_and_ptx(
                            || build_ckpt_probe(&src_dir, &ckpt_host, &stop),
                            || build_ckpt_ptx(&src_dir, &ptx_host, &stop),
                        ),
                        gpu_spec,
                    ) {
                        (Ok((ckpt_bin, ptx_bin)), Ok(spec)) => assemble_ckpt_guest_image(
                            tmp.path(),
                            driver,
                            &ckpt_bin,
                            helper,
                            Some(&ptx_bin),
                            &stop,
                        )
                        .map(|img| (img, spec))
                        .map_err(AssembledCtxError::BuildError),
                        (Err(e), _) => Err(e),
                        (_, Err(e)) => Err(AssembledCtxError::BuildError(e)),
                    };
                    assembled_tmp = Some(tmp);
                    res
                }
                Err(e) => Err(AssembledCtxError::BuildError(e)),
            }
        } else {
            Err(AssembledCtxError::Unavailable(
                "rvisor-gpu-checkpoint binary not found beside rvisor-bench".to_owned(),
            ))
        };
    let _keep_assembled_tmp = assembled_tmp;

    let clone_gpu_spec = match (&checkpoint_err, clone_pair) {
        (None, Some((src, dst))) => Some(format_nvidia_gpu_spec(dst, &src.uuid, DEFAULT_GUEST_PCI)),
        _ => None,
    };
    let clone_err = if let Some(ref e) = checkpoint_err {
        Some(e.clone())
    } else if clone_pair.is_none() {
        Some(format!(
            "cross-GPU UUID-remap clone requires >= 2 identical GPUs on this host (found {})",
            probe.gpus.len()
        ))
    } else if config.cuda_probe.as_ref().is_none_or(|p| !p.is_file()) {
        Some("CUDA probe binary not supplied or missing (pass --cuda-probe <path>)".to_owned())
    } else if let Some(Err(ref e)) = clone_gpu_spec {
        Some(format!("target GPU metadata incomplete: {e}"))
    } else {
        None
    };

    let handover_err = if let Some(ref e) = base_gpu_err {
        Some(e.clone())
    } else if config.uvm_probe.as_ref().is_none_or(|p| !p.is_file()) {
        Some("UVM probe binary not supplied or missing (pass --uvm-probe <path>)".to_owned())
    } else {
        None
    };

    let mut live_snapshot_resume = Vec::with_capacity(config.vram_sizes.len());
    let mut stop_and_restore = Vec::with_capacity(config.vram_sizes.len());
    let mut uuid_remap_clone = Vec::with_capacity(config.vram_sizes.len());

    // 1. live_snapshot_resume + 1b. stop_and_restore
    if let Some(ref reason) = checkpoint_err {
        for &vram_bytes in &config.vram_sizes {
            live_snapshot_resume.push(LiveSnapshotResumeRow {
                vram_bytes,
                snapshot_pause_ms: None,
                source_kept_running: false,
                checkpoint_count: 0,
                unavailable_reason: Some(reason.clone()),
                error: None,
            });
            stop_and_restore.push(StopRestoreRow {
                vram_bytes,
                stop_snapshot_ms: None,
                restore_ms: None,
                helper_resume_ms: None,
                verified_mismatches_zero: false,
                ptx_kernel_verified: false,
                unavailable_reason: Some(reason.clone()),
                error: None,
            });
        }
    } else if let Some(cuda_probe) = config.cuda_probe.as_deref().filter(|p| p.is_file()) {
        let warden = probe.warden_bin.as_deref().expect("checked above");
        let broker = probe.gpuio_broker_bin.as_deref().expect("checked above");
        let driver = driver_version.expect("checked above");
        let gpu_spec = primary_gpu_spec
            .as_ref()
            .expect("checked above")
            .as_ref()
            .expect("checked above");
        for &vram_bytes in &config.vram_sizes {
            let row = run_native_live_snapshot_row(
                warden,
                broker,
                cuda_probe,
                driver,
                gpu_spec,
                vram_bytes,
                config.runs,
            );
            live_snapshot_resume.push(row);
            stop_and_restore.push(StopRestoreRow {
                vram_bytes,
                stop_snapshot_ms: None,
                restore_ms: None,
                helper_resume_ms: None,
                verified_mismatches_zero: false,
                ptx_kernel_verified: false,
                unavailable_reason: Some("skipped when custom --cuda-probe is set".to_owned()),
                error: None,
            });
        }
    } else {
        match &assembled_ctx {
            Ok((image, gpu_spec)) => {
                let warden = probe.warden_bin.as_deref().expect("checked above");
                let broker = probe.gpuio_broker_bin.as_deref().expect("checked above");
                let driver = driver_version.expect("checked above");
                for &vram_bytes in &config.vram_sizes {
                    live_snapshot_resume.push(run_control_live_snapshot_row(
                        warden,
                        broker,
                        image,
                        driver,
                        gpu_spec,
                        vram_bytes,
                        config.runs,
                    ));
                    stop_and_restore.push(run_control_stop_restore_row(
                        warden,
                        broker,
                        image,
                        driver,
                        gpu_spec,
                        vram_bytes,
                        config.runs,
                    ));
                }
            }
            Err(ctx_err) => {
                for &vram_bytes in &config.vram_sizes {
                    live_snapshot_resume.push(assembled_ctx_live_row(vram_bytes, ctx_err));
                    stop_and_restore.push(assembled_ctx_stop_restore_row(vram_bytes, ctx_err));
                }
            }
        }
    }

    // 2. uuid_remap_clone
    if let Some(ref reason) = clone_err {
        for &vram_bytes in &config.vram_sizes {
            uuid_remap_clone.push(UuidRemapCloneRow {
                vram_bytes,
                clone_start_and_serve_ms: None,
                source_gpu_uuid: clone_pair.map(|(s, _)| s.uuid.clone()),
                target_gpu_uuid: clone_pair.map(|(_, d)| d.uuid.clone()),
                uuid_remapped: false,
                unavailable_reason: Some(reason.clone()),
                error: None,
            });
        }
    } else {
        let warden = probe.warden_bin.as_deref().expect("checked above");
        let broker = probe.gpuio_broker_bin.as_deref().expect("checked above");
        let cuda_probe = config.cuda_probe.as_deref().expect("checked above");
        let driver = driver_version.expect("checked above");
        let (src_gpu, dst_gpu) = clone_pair.expect("checked above");
        let gpu_spec = clone_gpu_spec
            .as_ref()
            .expect("checked above")
            .as_ref()
            .expect("checked above");
        for &vram_bytes in &config.vram_sizes {
            let row = run_native_uuid_remap_clone_row(
                warden,
                broker,
                cuda_probe,
                driver,
                gpu_spec,
                &src_gpu.uuid,
                &dst_gpu.uuid,
                vram_bytes,
                config.runs,
            );
            uuid_remap_clone.push(row);
        }
    }

    // 3. uvm_pre_lock_refusal
    let uvm_pre_lock_refusal = if let Some(uvm_probe) =
        config.uvm_probe.as_deref().filter(|p| p.is_file())
        && base_gpu_err.is_none()
    {
        let warden = probe.warden_bin.as_deref().expect("checked above");
        let broker = probe.gpuio_broker_bin.as_deref().expect("checked above");
        let driver = driver_version.expect("checked above");
        let gpu_spec = primary_gpu_spec
            .as_ref()
            .expect("checked above")
            .as_ref()
            .expect("checked above");
        run_native_uvm_refusal(warden, broker, uvm_probe, driver, gpu_spec)
    } else {
        match &assembled_ctx {
            Ok((image, gpu_spec)) => {
                let warden = probe.warden_bin.as_deref().expect("checked above");
                let broker = probe.gpuio_broker_bin.as_deref().expect("checked above");
                let driver = driver_version.expect("checked above");
                run_control_uvm_refusal(warden, broker, image, driver, gpu_spec)
            }
            Err(ctx_err) => assembled_ctx_uvm_result(ctx_err),
        }
    };

    // 4. zero_checkpoint_handover
    let zero_checkpoint_handover = if let Some(ref reason) = handover_err {
        ZeroCheckpointHandoverResult {
            handover_pause_ms: None,
            checkpoint_count: 0,
            broker_epoch_before: 0,
            broker_epoch_after: 0,
            uvm_active: false,
            guest_kept_running: false,
            unavailable_reason: Some(reason.clone()),
            error: None,
        }
    } else {
        let warden = probe.warden_bin.as_deref().expect("checked above");
        let broker = probe.gpuio_broker_bin.as_deref().expect("checked above");
        let uvm_probe = config.uvm_probe.as_deref().expect("checked above");
        let driver = driver_version.expect("checked above");
        let gpu_spec = primary_gpu_spec
            .as_ref()
            .expect("checked above")
            .as_ref()
            .expect("checked above");
        run_native_zero_checkpoint_handover(
            warden,
            broker,
            uvm_probe,
            driver,
            gpu_spec,
            config.runs,
        )
    };

    let mut report = GpuSnapshotReport {
        mode: "native".to_owned(),
        host_os: env::consts::OS.to_owned(),
        host_arch: env::consts::ARCH.to_owned(),
        kernel,
        driver_version: probe.driver_version,
        gpu_count: probe.gpus.len(),
        runs: config.runs,
        live_snapshot_resume,
        stop_and_restore,
        uuid_remap_clone,
        uvm_pre_lock_refusal,
        zero_checkpoint_handover,
        missing_prerequisites: probe.missing_prerequisites,
        invariants_passed: false,
    };
    report.invariants_passed = report.validate_invariants().is_ok();
    Ok(report)
}

pub(crate) fn read_kernel_release() -> String {
    if let Ok(s) = fs::read_to_string("/proc/sys/kernel/osrelease") {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    "unknown".to_owned()
}

pub(crate) fn read_nvidia_driver_version() -> Option<String> {
    let raw = fs::read_to_string("/sys/module/nvidia/version").ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

pub(crate) fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

pub(crate) fn resolve_sibling_bin(explicit: Option<&Path>, name: &str) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return p.is_file().then(|| p.to_path_buf());
    }
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
        if let Some(parent) = dir.parent() {
            let cand2 = parent.join(name);
            if cand2.is_file() {
                return Some(cand2);
            }
        }
    }
    None
}

pub(super) fn detect_libcuda_so_1() -> bool {
    const CANDIDATES: &[&str] = &[
        "/usr/lib/x86_64-linux-gnu/libcuda.so.1",
        "/usr/lib/aarch64-linux-gnu/libcuda.so.1",
        "/usr/lib64/libcuda.so.1",
        "/usr/lib/libcuda.so.1",
    ];
    if CANDIDATES.iter().any(|p| Path::new(p).is_file()) {
        return true;
    }
    if let Ok(out) = Command::new("ldconfig")
        .arg("-p")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        && out.status.success()
    {
        return String::from_utf8_lossy(&out.stdout).contains("libcuda.so.1");
    }
    false
}
