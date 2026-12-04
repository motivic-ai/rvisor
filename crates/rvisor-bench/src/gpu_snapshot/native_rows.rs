use std::path::Path;
use std::process::Command;

use super::session::{TempDirGuard, run_command_with_timeout, spawn_gpuio_broker};
use super::*;

/// Parsed telemetry emitted by the `live_snapshot_resume` probe.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct LiveSnapshotTelemetry {
    snapshot_pause_ms: f64,
    pub(super) source_kept_running: bool,
    pub(super) checkpoint_count: u64,
}

/// Parsed telemetry emitted by the `uuid_remap_clone` probe.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct UuidRemapCloneTelemetry {
    clone_start_and_serve_ms: f64,
    pub(super) uuid_remapped: bool,
}

/// Parsed telemetry emitted by the `uvm_pre_lock_refusal` probe.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct UvmRefusalTelemetry {
    pub(super) refused: bool,
    refusal_latency_ms: f64,
    pub(super) lock_call_count: u64,
    sandbox_unaffected: bool,
    refusal_reason: String,
}

/// Parsed telemetry emitted by the `zero_checkpoint_handover` probe.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct HandoverTelemetry {
    handover_pause_ms: f64,
    checkpoint_count: u64,
    broker_epoch_before: u64,
    broker_epoch_after: u64,
    uvm_active: bool,
    guest_kept_running: bool,
}

pub(super) fn parse_live_snapshot_telemetry(
    text: &str,
    fallback_elapsed_ms: f64,
) -> Result<LiveSnapshotTelemetry, String> {
    let snapshot_pause_ms = match opt_kv_f64_strict(text, "snapshot_pause_ms")? {
        Some(v) => v,
        None => match opt_kv_f64_strict(text, "snapshot_ms")? {
            Some(v) => v,
            None => fallback_elapsed_ms,
        },
    };
    let source_kept_running = req_kv_bool(text, "source_kept_running")?;
    let checkpoint_count = req_kv_u64(text, "checkpoint_count")?;
    Ok(LiveSnapshotTelemetry {
        snapshot_pause_ms,
        source_kept_running,
        checkpoint_count,
    })
}

pub(super) fn parse_uuid_remap_clone_telemetry(
    text: &str,
    fallback_elapsed_ms: f64,
) -> Result<UuidRemapCloneTelemetry, String> {
    let clone_start_and_serve_ms = match opt_kv_f64_strict(text, "clone_start_and_serve_ms")? {
        Some(v) => v,
        None => match opt_kv_f64_strict(text, "restore_ms")? {
            Some(v) => v,
            None => fallback_elapsed_ms,
        },
    };
    let uuid_remapped = req_kv_bool(text, "uuid_remapped")?;
    Ok(UuidRemapCloneTelemetry {
        clone_start_and_serve_ms,
        uuid_remapped,
    })
}

pub(super) fn parse_uvm_refusal_telemetry(
    text: &str,
    fallback_elapsed_ms: f64,
) -> Result<UvmRefusalTelemetry, String> {
    let refused = req_kv_bool(text, "refused")?;
    let refusal_latency_ms =
        opt_kv_f64_strict(text, "refusal_latency_ms")?.unwrap_or(fallback_elapsed_ms);
    let lock_call_count = req_kv_u64(text, "lock_call_count")?;
    let sandbox_unaffected = req_kv_bool(text, "sandbox_unaffected")?;
    let refusal_reason = req_kv_str(text, "refusal_reason")?;
    Ok(UvmRefusalTelemetry {
        refused,
        refusal_latency_ms,
        lock_call_count,
        sandbox_unaffected,
        refusal_reason,
    })
}

pub(super) fn parse_handover_telemetry(
    text: &str,
    fallback_elapsed_ms: f64,
) -> Result<HandoverTelemetry, String> {
    let handover_pause_ms =
        opt_kv_f64_strict(text, "handover_pause_ms")?.unwrap_or(fallback_elapsed_ms);
    let checkpoint_count = req_kv_u64(text, "checkpoint_count")?;
    let broker_epoch_before = req_kv_u64(text, "broker_epoch_before")?;
    let broker_epoch_after = req_kv_u64(text, "broker_epoch_after")?;
    let uvm_active = req_kv_bool(text, "uvm_active")?;
    let guest_kept_running = req_kv_bool(text, "guest_kept_running")?;
    Ok(HandoverTelemetry {
        handover_pause_ms,
        checkpoint_count,
        broker_epoch_before,
        broker_epoch_after,
        uvm_active,
        guest_kept_running,
    })
}

pub(super) fn run_native_live_snapshot_row(
    warden: &Path,
    broker: &Path,
    cuda_probe: &Path,
    driver_version: &str,
    gpu_spec: &str,
    vram_bytes: u64,
    runs: usize,
) -> LiveSnapshotResumeRow {
    let tmp = match TempDirGuard::new("rvisor-gpu-snap-live") {
        Ok(t) => t,
        Err(e) => {
            return LiveSnapshotResumeRow {
                vram_bytes,
                snapshot_pause_ms: None,
                source_kept_running: false,
                checkpoint_count: 0,
                unavailable_reason: None,
                error: Some(e),
            };
        }
    };
    let sock = tmp.path().join("gpuio.sock");
    let _broker_guard = match spawn_gpuio_broker(broker, &sock) {
        Ok(g) => g,
        Err(e) => {
            return LiveSnapshotResumeRow {
                vram_bytes,
                snapshot_pause_ms: None,
                source_kept_running: false,
                checkpoint_count: 0,
                unavailable_reason: None,
                error: Some(e),
            };
        }
    };

    let mut samples = Vec::with_capacity(runs);
    let mut source_kept_running = true;
    let mut checkpoint_count = 0u64;

    for _run_idx in 0..runs {
        let probe_args = vec![
            "--vram-bytes".to_owned(),
            vram_bytes.to_string(),
            "--live-snapshot".to_owned(),
        ];
        let argv =
            build_warden_gpu_run_args(&sock, driver_version, gpu_spec, cuda_probe, &probe_args);
        let mut cmd = Command::new(warden);
        cmd.args(&argv);
        match run_command_with_timeout(cmd, SCENARIO_TIMEOUT) {
            Ok((stdout, stderr, elapsed)) => {
                let combined = format!("{stdout}\n{stderr}");
                match parse_live_snapshot_telemetry(&combined, elapsed.as_secs_f64() * 1000.0) {
                    Ok(t) => {
                        samples.push(t.snapshot_pause_ms);
                        source_kept_running = source_kept_running && t.source_kept_running;
                        checkpoint_count = checkpoint_count.saturating_add(t.checkpoint_count);
                    }
                    Err(e) => {
                        return LiveSnapshotResumeRow {
                            vram_bytes,
                            snapshot_pause_ms: PercentileSummary::from_samples(&samples),
                            source_kept_running: false,
                            checkpoint_count,
                            unavailable_reason: None,
                            error: Some(e),
                        };
                    }
                }
            }
            Err(e) => {
                return LiveSnapshotResumeRow {
                    vram_bytes,
                    snapshot_pause_ms: PercentileSummary::from_samples(&samples),
                    source_kept_running: false,
                    checkpoint_count,
                    unavailable_reason: None,
                    error: Some(format!("native live_snapshot_resume failed: {e}")),
                };
            }
        }
    }

    LiveSnapshotResumeRow {
        vram_bytes,
        snapshot_pause_ms: PercentileSummary::from_samples(&samples),
        source_kept_running,
        checkpoint_count,
        unavailable_reason: None,
        error: None,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_native_uuid_remap_clone_row(
    warden: &Path,
    broker: &Path,
    cuda_probe: &Path,
    driver_version: &str,
    gpu_spec: &str,
    src_uuid: &str,
    dst_uuid: &str,
    vram_bytes: u64,
    runs: usize,
) -> UuidRemapCloneRow {
    let tmp = match TempDirGuard::new("rvisor-gpu-snap-clone") {
        Ok(t) => t,
        Err(e) => {
            return UuidRemapCloneRow {
                vram_bytes,
                clone_start_and_serve_ms: None,
                source_gpu_uuid: Some(src_uuid.to_owned()),
                target_gpu_uuid: Some(dst_uuid.to_owned()),
                uuid_remapped: false,
                unavailable_reason: None,
                error: Some(e),
            };
        }
    };
    let sock = tmp.path().join("gpuio.sock");
    let _broker_guard = match spawn_gpuio_broker(broker, &sock) {
        Ok(g) => g,
        Err(e) => {
            return UuidRemapCloneRow {
                vram_bytes,
                clone_start_and_serve_ms: None,
                source_gpu_uuid: Some(src_uuid.to_owned()),
                target_gpu_uuid: Some(dst_uuid.to_owned()),
                uuid_remapped: false,
                unavailable_reason: None,
                error: Some(e),
            };
        }
    };

    let mut samples = Vec::with_capacity(runs);
    let mut uuid_remapped = true;

    for _run_idx in 0..runs {
        let probe_args = vec![
            "--vram-bytes".to_owned(),
            vram_bytes.to_string(),
            "--clone-serve".to_owned(),
        ];
        let argv =
            build_warden_gpu_run_args(&sock, driver_version, gpu_spec, cuda_probe, &probe_args);
        let mut cmd = Command::new(warden);
        cmd.args(&argv);
        match run_command_with_timeout(cmd, SCENARIO_TIMEOUT) {
            Ok((stdout, stderr, elapsed)) => {
                let combined = format!("{stdout}\n{stderr}");
                match parse_uuid_remap_clone_telemetry(&combined, elapsed.as_secs_f64() * 1000.0) {
                    Ok(t) => {
                        samples.push(t.clone_start_and_serve_ms);
                        uuid_remapped = uuid_remapped && t.uuid_remapped;
                    }
                    Err(e) => {
                        return UuidRemapCloneRow {
                            vram_bytes,
                            clone_start_and_serve_ms: PercentileSummary::from_samples(&samples),
                            source_gpu_uuid: Some(src_uuid.to_owned()),
                            target_gpu_uuid: Some(dst_uuid.to_owned()),
                            uuid_remapped: false,
                            unavailable_reason: None,
                            error: Some(e),
                        };
                    }
                }
            }
            Err(e) => {
                return UuidRemapCloneRow {
                    vram_bytes,
                    clone_start_and_serve_ms: PercentileSummary::from_samples(&samples),
                    source_gpu_uuid: Some(src_uuid.to_owned()),
                    target_gpu_uuid: Some(dst_uuid.to_owned()),
                    uuid_remapped: false,
                    unavailable_reason: None,
                    error: Some(format!("native uuid_remap_clone failed: {e}")),
                };
            }
        }
    }

    UuidRemapCloneRow {
        vram_bytes,
        clone_start_and_serve_ms: PercentileSummary::from_samples(&samples),
        source_gpu_uuid: Some(src_uuid.to_owned()),
        target_gpu_uuid: Some(dst_uuid.to_owned()),
        uuid_remapped,
        unavailable_reason: None,
        error: None,
    }
}

pub(super) fn run_native_uvm_refusal(
    warden: &Path,
    broker: &Path,
    uvm_probe: &Path,
    driver_version: &str,
    gpu_spec: &str,
) -> UvmPreLockRefusalResult {
    let tmp = match TempDirGuard::new("rvisor-gpu-snap-uvm") {
        Ok(t) => t,
        Err(e) => {
            return UvmPreLockRefusalResult {
                refused: false,
                refusal_latency_ms: None,
                sandbox_unaffected: false,
                refusal_reason: String::new(),
                unavailable_reason: None,
                error: Some(e),
            };
        }
    };
    let sock = tmp.path().join("gpuio.sock");
    let _broker_guard = match spawn_gpuio_broker(broker, &sock) {
        Ok(g) => g,
        Err(e) => {
            return UvmPreLockRefusalResult {
                refused: false,
                refusal_latency_ms: None,
                sandbox_unaffected: false,
                refusal_reason: String::new(),
                unavailable_reason: None,
                error: Some(e),
            };
        }
    };

    let probe_args = vec!["--expect-pre-lock-refusal".to_owned()];
    let argv = build_warden_gpu_run_args(&sock, driver_version, gpu_spec, uvm_probe, &probe_args);
    let mut cmd = Command::new(warden);
    cmd.args(&argv);

    match run_command_with_timeout(cmd, SCENARIO_TIMEOUT) {
        Ok((stdout, stderr, elapsed)) => {
            let combined = format!("{stdout}\n{stderr}");
            match parse_uvm_refusal_telemetry(&combined, elapsed.as_secs_f64() * 1000.0) {
                Ok(t) => {
                    let error = if t.lock_call_count != 0 {
                        Some(format!(
                            "expected 0 cuCheckpointProcessLock calls before refusal, got {}",
                            t.lock_call_count
                        ))
                    } else {
                        None
                    };
                    UvmPreLockRefusalResult {
                        refused: t.refused,
                        refusal_latency_ms: Some(t.refusal_latency_ms),
                        sandbox_unaffected: t.sandbox_unaffected,
                        refusal_reason: t.refusal_reason,
                        unavailable_reason: None,
                        error,
                    }
                }
                Err(e) => UvmPreLockRefusalResult {
                    refused: false,
                    refusal_latency_ms: None,
                    sandbox_unaffected: false,
                    refusal_reason: String::new(),
                    unavailable_reason: None,
                    error: Some(e),
                },
            }
        }
        Err(e) => UvmPreLockRefusalResult {
            refused: false,
            refusal_latency_ms: None,
            sandbox_unaffected: false,
            refusal_reason: String::new(),
            unavailable_reason: None,
            error: Some(format!("native uvm_pre_lock_refusal failed: {e}")),
        },
    }
}

pub(super) fn run_native_zero_checkpoint_handover(
    warden: &Path,
    broker: &Path,
    uvm_probe: &Path,
    driver_version: &str,
    gpu_spec: &str,
    runs: usize,
) -> ZeroCheckpointHandoverResult {
    let tmp = match TempDirGuard::new("rvisor-gpu-snap-handover") {
        Ok(t) => t,
        Err(e) => {
            return ZeroCheckpointHandoverResult {
                handover_pause_ms: None,
                checkpoint_count: 0,
                broker_epoch_before: 0,
                broker_epoch_after: 0,
                uvm_active: false,
                guest_kept_running: false,
                unavailable_reason: None,
                error: Some(e),
            };
        }
    };
    let sock = tmp.path().join("gpuio.sock");
    let _broker_guard = match spawn_gpuio_broker(broker, &sock) {
        Ok(g) => g,
        Err(e) => {
            return ZeroCheckpointHandoverResult {
                handover_pause_ms: None,
                checkpoint_count: 0,
                broker_epoch_before: 0,
                broker_epoch_after: 0,
                uvm_active: false,
                guest_kept_running: false,
                unavailable_reason: None,
                error: Some(e),
            };
        }
    };

    let mut samples = Vec::with_capacity(runs);
    let mut checkpoint_count = 0u64;
    let mut broker_epoch_before = 0u64;
    let mut broker_epoch_after = 0u64;
    let mut uvm_active = true;
    let mut guest_kept_running = true;

    for run_idx in 0..runs {
        let probe_args = vec!["--handover-zero-checkpoint".to_owned()];
        let argv =
            build_warden_gpu_run_args(&sock, driver_version, gpu_spec, uvm_probe, &probe_args);
        let mut cmd = Command::new(warden);
        cmd.args(&argv);
        match run_command_with_timeout(cmd, SCENARIO_TIMEOUT) {
            Ok((stdout, stderr, elapsed)) => {
                let combined = format!("{stdout}\n{stderr}");
                match parse_handover_telemetry(&combined, elapsed.as_secs_f64() * 1000.0) {
                    Ok(t) => {
                        samples.push(t.handover_pause_ms);
                        checkpoint_count = checkpoint_count.saturating_add(t.checkpoint_count);
                        if run_idx == 0 {
                            broker_epoch_before = t.broker_epoch_before;
                        }
                        broker_epoch_after = t.broker_epoch_after;
                        uvm_active = uvm_active && t.uvm_active;
                        guest_kept_running = guest_kept_running && t.guest_kept_running;
                    }
                    Err(e) => {
                        return ZeroCheckpointHandoverResult {
                            handover_pause_ms: PercentileSummary::from_samples(&samples),
                            checkpoint_count,
                            broker_epoch_before,
                            broker_epoch_after,
                            uvm_active: false,
                            guest_kept_running: false,
                            unavailable_reason: None,
                            error: Some(e),
                        };
                    }
                }
            }
            Err(e) => {
                return ZeroCheckpointHandoverResult {
                    handover_pause_ms: PercentileSummary::from_samples(&samples),
                    checkpoint_count,
                    broker_epoch_before,
                    broker_epoch_after,
                    uvm_active: false,
                    guest_kept_running: false,
                    unavailable_reason: None,
                    error: Some(format!("native zero_checkpoint_handover failed: {e}")),
                };
            }
        }
    }

    ZeroCheckpointHandoverResult {
        handover_pause_ms: PercentileSummary::from_samples(&samples),
        checkpoint_count,
        broker_epoch_before,
        broker_epoch_after,
        uvm_active,
        guest_kept_running,
        unavailable_reason: None,
        error: None,
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

pub(super) fn opt_kv_f64_strict(text: &str, key: &str) -> Result<Option<f64>, String> {
    let prefix = format!("{key}=");
    for tok in text.split_whitespace() {
        if let Some(rest) = tok.strip_prefix(&prefix) {
            let num = rest.trim_end_matches([',', ';']);
            return match num.parse::<f64>() {
                Ok(v) if v.is_finite() && v >= 0.0 => Ok(Some(v)),
                _ => Err(format!("missing/invalid probe telemetry key `{key}`")),
            };
        }
    }
    Ok(None)
}

pub(super) fn req_kv_u64(text: &str, key: &str) -> Result<u64, String> {
    let prefix = format!("{key}=");
    for tok in text.split_whitespace() {
        if let Some(rest) = tok.strip_prefix(&prefix) {
            let digits = rest.trim_end_matches([',', ';']);
            return digits
                .parse::<u64>()
                .map_err(|_| format!("missing/invalid probe telemetry key `{key}`"));
        }
    }
    Err(format!("missing/invalid probe telemetry key `{key}`"))
}

pub(super) fn req_kv_bool(text: &str, key: &str) -> Result<bool, String> {
    let prefix = format!("{key}=");
    for tok in text.split_whitespace() {
        if let Some(rest) = tok.strip_prefix(&prefix) {
            let val = rest.trim_end_matches([',', ';']);
            return match val.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => Ok(true),
                "false" | "0" | "no" => Ok(false),
                _ => Err(format!("missing/invalid probe telemetry key `{key}`")),
            };
        }
    }
    Err(format!("missing/invalid probe telemetry key `{key}`"))
}

pub(super) fn req_kv_str(text: &str, key: &str) -> Result<String, String> {
    let prefix = format!("{key}=");
    for line in text.lines() {
        if let Some(idx) = line.find(&prefix) {
            let val = line[idx + prefix.len()..].trim();
            if !val.is_empty() {
                return Ok(val.to_owned());
            }
            return Err(format!("missing/invalid probe telemetry key `{key}`"));
        }
    }
    Err(format!("missing/invalid probe telemetry key `{key}`"))
}
