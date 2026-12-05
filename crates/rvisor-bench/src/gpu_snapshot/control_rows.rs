use crate::gpu::AssembledGuestImage;
use rvisor_blob::BlobId;
use rvisor_blob::BlobStore;
use rvisor_blob::ColdBootSpec;
use rvisor_blob::LocalDirStore;
use rvisor_protocol::Attempt;
use rvisor_protocol::ExitReason;
use rvisor_protocol::JobId;
use rvisor_protocol::PlacementEpoch;
use rvisor_protocol::RuntimeControlMessage;
use rvisor_protocol::RuntimeSnapshot;
use rvisor_protocol::RuntimeStartColdBoot;
use rvisor_protocol::RuntimeStartFromManifest;
use rvisor_protocol::RuntimeTerminate;
use rvisor_protocol::SnapshotMode;
use rvisor_protocol::SnapshotParts as ProtoParts;
use rvisor_protocol::SpawnMode;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;

use super::session::{
    ControlWardenSession, check_guest_state_running, new_temp_dir, parse_blob_id_hex,
    parse_ready_pid, spawn_gpuio_broker, verify_committed_gpu_manifest,
};
use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn run_control_live_snapshot_row(
    warden: &Path,
    broker: &Path,
    image: &AssembledGuestImage,
    driver_version: &str,
    gpu_spec: &str,
    vram_bytes: u64,
    runs: usize,
) -> LiveSnapshotResumeRow {
    #[cfg(not(unix))]
    {
        let _ = (warden, broker, image, driver_version, gpu_spec, runs);
        return LiveSnapshotResumeRow {
            vram_bytes,
            snapshot_pause_ms: None,
            source_kept_running: false,
            checkpoint_count: 0,
            unavailable_reason: Some("control-socket GPU snapshot requires Unix".to_owned()),
            error: None,
        };
    }

    #[cfg(unix)]
    {
        let mib = (vram_bytes / (1024 * 1024)).max(1);
        let mut samples = Vec::with_capacity(runs);
        let mut checkpoint_count = 0u64;

        let image_blob = match parse_blob_id_hex(&image.image_id) {
            Ok(id) => id,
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

        for run_idx in 0..runs {
            let res: Result<f64, String> = (|| {
                let tmp = new_temp_dir("rvisor-gpu-snap-live")?;
                let broker_sock = tmp.path().join("gpuio.sock");
                let control_sock = tmp.path().join("control.sock");
                let journal = tmp.path().join("exit.journal");
                let mut broker_guard = spawn_gpuio_broker(broker, &broker_sock)?;

                let store = LocalDirStore::open(&image.blob_dir)
                    .map_err(|e| format!("open blob dir: {e}"))?;
                let env_vars = vec![
                    "PATH=/bench:/usr/local/bin:/usr/bin:/bin".to_owned(),
                    "CKPT_PTX=/bench/ckpt_kernel.ptx".to_owned(),
                ];
                let (spec_blob, _) = store
                    .put_cold_boot_spec(&ColdBootSpec {
                        image: image_blob,
                        argv: vec!["/bench/ckpt".into(), "hold".into(), mib.to_string()],
                        env: env_vars,
                        tty: false,
                        options: Default::default(),
                    })
                    .map_err(|e| format!("put cold boot spec: {e}"))?;

                let mut session = ControlWardenSession::spawn(
                    warden,
                    &control_sock,
                    &image.blob_dir,
                    &journal,
                    &broker_sock,
                    driver_version,
                    gpu_spec,
                )?;

                session.send(
                    &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
                        job_id: JobId::new(20, 100 + run_idx as u64),
                        worker_id: 1,
                        attempt: Attempt(1),
                        epoch: PlacementEpoch(1),
                        spec_blob,
                        lease_deadline_ms: 120_000,
                    }),
                    1,
                )?;
                match session.recv()? {
                    RuntimeControlMessage::Ready => {}
                    other => {
                        return Err(format!(
                            "StartColdBoot expected Ready, got {other:?} (stderr: {})",
                            session.stderr_summary()
                        ));
                    }
                }

                let (ready_line, _) = session
                    .wait_stdout_line(|l| l.starts_with("READY "), Duration::from_secs(60))?;
                let target_pid = parse_ready_pid(&ready_line)
                    .ok_or_else(|| format!("unparseable READY line: `{ready_line}`"))?;

                let t0 = Instant::now();
                session.send(
                    &RuntimeControlMessage::Snapshot(RuntimeSnapshot {
                        epoch: PlacementEpoch(1),
                        mode: SnapshotMode::Fork,
                        parts: ProtoParts(ProtoParts::FS_AND_MEMORY.0 | ProtoParts::GPU.0),
                    }),
                    2,
                )?;
                let committed = match session.recv()? {
                    RuntimeControlMessage::SnapshotCommitted(c) => c,
                    RuntimeControlMessage::Error { code, message } => {
                        let rollback_state = check_guest_state_running(&mut session, 3, target_pid)
                            .unwrap_or_else(|e| format!("state-check-err: {e}"));
                        let rollback_verify = session
                            .write_stdin_line()
                            .and_then(|()| {
                                session.wait_stdout_line(
                                    |l| l.starts_with("VERIFY "),
                                    Duration::from_secs(30),
                                )
                            })
                            .map(|(line, _)| line)
                            .unwrap_or_else(|e| format!("verify-err: {e}"));
                        eprintln!(
                            "gpu-snapshot [live {mib}MiB run={run_idx}]: {ready_line} | snapshot refused ({code}): {message} | post-rollback: {rollback_state} | {rollback_verify}"
                        );
                        return Err(format!(
                            "live GPU snapshot failed ({code}): {message} (stderr: {})",
                            session.stderr_summary()
                        ));
                    }
                    other => return Err(format!("unexpected snapshot reply: {other:?}")),
                };
                let pause_ms = t0.elapsed().as_secs_f64() * 1000.0;
                verify_committed_gpu_manifest(&store, &committed, gpu_spec)?;

                let state_line = check_guest_state_running(&mut session, 3, target_pid)?;
                session.write_stdin_line()?;
                let (verify_line, verify_prior) = session
                    .wait_stdout_line(|l| l.starts_with("VERIFY "), Duration::from_secs(60))?;
                if !verify_line.starts_with("VERIFY ok mismatches=0") {
                    return Err(format!(
                        "device memory verification failed: `{verify_line}` (prior: {verify_prior:?})"
                    ));
                }
                let exit = session.wait_exited()?;
                if exit.reason != ExitReason::Exited || exit.exit_code != 0 {
                    return Err(format!(
                        "expected clean Exited(0), got {:?} ({})",
                        exit.reason, exit.exit_code
                    ));
                }
                session.finish()?;
                broker_guard.kill_and_wait();
                eprintln!(
                    "gpu-snapshot [live {mib}MiB run={run_idx}]: {ready_line} | committed={}B pause_ms={pause_ms:.2} | {state_line} | {verify_line}",
                    committed.bytes_written
                );
                Ok(pause_ms)
            })();

            match res {
                Ok(ms) => {
                    samples.push(ms);
                    checkpoint_count += 1;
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

        LiveSnapshotResumeRow {
            vram_bytes,
            snapshot_pause_ms: PercentileSummary::from_samples(&samples),
            source_kept_running: true,
            checkpoint_count,
            unavailable_reason: None,
            error: None,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_control_stop_restore_row(
    warden: &Path,
    broker: &Path,
    image: &AssembledGuestImage,
    driver_version: &str,
    gpu_spec: &str,
    vram_bytes: u64,
    runs: usize,
) -> StopRestoreRow {
    #[cfg(not(unix))]
    {
        let _ = (warden, broker, image, driver_version, gpu_spec, runs);
        return StopRestoreRow {
            vram_bytes,
            stop_snapshot_ms: None,
            restore_ms: None,
            helper_resume_ms: None,
            verified_mismatches_zero: false,
            ptx_kernel_verified: false,
            unavailable_reason: Some("control-socket GPU restore requires Unix".to_owned()),
            error: None,
        };
    }

    #[cfg(unix)]
    {
        let mib = (vram_bytes / (1024 * 1024)).max(1);
        let mut stop_samples = Vec::with_capacity(runs);
        let mut restore_samples = Vec::with_capacity(runs);
        let mut helper_samples = Vec::with_capacity(runs);

        let image_blob = match parse_blob_id_hex(&image.image_id) {
            Ok(id) => id,
            Err(e) => {
                return StopRestoreRow {
                    vram_bytes,
                    stop_snapshot_ms: None,
                    restore_ms: None,
                    helper_resume_ms: None,
                    verified_mismatches_zero: false,
                    ptx_kernel_verified: false,
                    unavailable_reason: None,
                    error: Some(e),
                };
            }
        };

        for run_idx in 0..runs {
            let res: Result<(f64, f64, f64), String> = (|| {
                let tmp = new_temp_dir("rvisor-gpu-snap-stop")?;
                let broker1_sock = tmp.path().join("gpuio-1.sock");
                let control1_sock = tmp.path().join("control-1.sock");
                let journal1 = tmp.path().join("exit-1.journal");
                let job_id = JobId::new(21, 100 + run_idx as u64);

                let store = LocalDirStore::open(&image.blob_dir)
                    .map_err(|e| format!("open blob dir: {e}"))?;
                let env_vars = vec![
                    "PATH=/bench:/usr/local/bin:/usr/bin:/bin".to_owned(),
                    "CKPT_PTX=/bench/ckpt_kernel.ptx".to_owned(),
                ];
                let (spec_blob, _) = store
                    .put_cold_boot_spec(&ColdBootSpec {
                        image: image_blob,
                        argv: vec!["/bench/ckpt".into(), "hold".into(), mib.to_string()],
                        env: env_vars,
                        tty: false,
                        options: Default::default(),
                    })
                    .map_err(|e| format!("put cold boot spec: {e}"))?;

                let (manifest_id, target_pid, stop_ms) = {
                    let mut broker1 = spawn_gpuio_broker(broker, &broker1_sock)?;
                    let mut s1 = ControlWardenSession::spawn(
                        warden,
                        &control1_sock,
                        &image.blob_dir,
                        &journal1,
                        &broker1_sock,
                        driver_version,
                        gpu_spec,
                    )?;
                    s1.send(
                        &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
                            job_id,
                            worker_id: 1,
                            attempt: Attempt(1),
                            epoch: PlacementEpoch(1),
                            spec_blob,
                            lease_deadline_ms: 120_000,
                        }),
                        1,
                    )?;
                    match s1.recv()? {
                        RuntimeControlMessage::Ready => {}
                        other => {
                            return Err(format!(
                                "source StartColdBoot expected Ready, got {other:?} (stderr: {})",
                                s1.stderr_summary()
                            ));
                        }
                    }
                    let (ready_line, _) =
                        s1.wait_stdout_line(|l| l.starts_with("READY "), Duration::from_secs(60))?;
                    let target_pid = parse_ready_pid(&ready_line)
                        .ok_or_else(|| format!("unparseable READY line: `{ready_line}`"))?;

                    let t0 = Instant::now();
                    s1.send(
                        &RuntimeControlMessage::Snapshot(RuntimeSnapshot {
                            epoch: PlacementEpoch(1),
                            mode: SnapshotMode::Stop,
                            parts: ProtoParts(ProtoParts::FS_AND_MEMORY.0 | ProtoParts::GPU.0),
                        }),
                        2,
                    )?;
                    let committed = match s1.recv()? {
                        RuntimeControlMessage::SnapshotCommitted(c) => c,
                        RuntimeControlMessage::Error { code, message } => {
                            return Err(format!(
                                "Stop GPU snapshot failed ({code}): {message} (stderr: {})",
                                s1.stderr_summary()
                            ));
                        }
                        other => return Err(format!("unexpected Stop snapshot reply: {other:?}")),
                    };
                    let stop_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    verify_committed_gpu_manifest(&store, &committed, gpu_spec)?;

                    s1.send(
                        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
                        3,
                    )?;
                    let exit1 = s1.wait_exited()?;
                    if exit1.reason != ExitReason::Moved {
                        return Err(format!(
                            "source warden after Stop snapshot expected Moved, got {:?}",
                            exit1.reason
                        ));
                    }
                    s1.finish()?;
                    broker1.kill_and_wait();
                    eprintln!(
                        "gpu-snapshot [stop {mib}MiB run={run_idx}]: {ready_line} | committed={}B stop_ms={stop_ms:.2} | source exited Moved",
                        committed.bytes_written
                    );
                    (committed.manifest, target_pid, stop_ms)
                };

                // Restore into a brand-new warden with a brand-new broker on the same card.
                let broker2_sock = tmp.path().join("gpuio-2.sock");
                let control2_sock = tmp.path().join("control-2.sock");
                let journal2 = tmp.path().join("exit-2.journal");
                let mut broker2 = spawn_gpuio_broker(broker, &broker2_sock)?;
                let mut s2 = ControlWardenSession::spawn(
                    warden,
                    &control2_sock,
                    &image.blob_dir,
                    &journal2,
                    &broker2_sock,
                    driver_version,
                    gpu_spec,
                )?;

                let t1 = Instant::now();
                s2.send(
                    &RuntimeControlMessage::StartFromManifest(RuntimeStartFromManifest {
                        job_id,
                        worker_id: 2,
                        attempt: Attempt(2),
                        epoch: PlacementEpoch(2),
                        manifest: manifest_id,
                        spec_blob: BlobId::ZERO,
                        mode: SpawnMode::Resume,
                        lease_deadline_ms: 120_000,
                    }),
                    1,
                )?;
                match s2.recv()? {
                    RuntimeControlMessage::Ready => {}
                    RuntimeControlMessage::Error { code, message } => {
                        let reply_ms = t1.elapsed().as_millis();
                        s2.wait_resume_failure_lines();
                        return Err(format!(
                            "StartFromManifest restore failed ({code}): {message}, {reply_ms} ms after the request (stderr: {})",
                            s2.stderr_summary()
                        ));
                    }
                    other => {
                        return Err(format!(
                            "StartFromManifest expected Ready, got {other:?} (stderr: {})",
                            s2.stderr_summary()
                        ));
                    }
                }
                let restore_ms = t1.elapsed().as_secs_f64() * 1000.0;
                let helper_ms = s2.wait_helper_resume_ms(Duration::from_secs(2))?;
                let resume_read = s2.resume_read_line(Duration::from_millis(500));

                let state_line = check_guest_state_running(&mut s2, 2, target_pid)?;
                s2.write_stdin_line()?;
                let (verify_line, verify_prior) =
                    s2.wait_stdout_line(|l| l.starts_with("VERIFY "), Duration::from_secs(60))?;
                if !verify_line.starts_with("VERIFY ok mismatches=0") {
                    return Err(format!(
                        "restored target verification failed: `{verify_line}` (prior: {verify_prior:?})"
                    ));
                }
                let exit2 = s2.wait_exited()?;
                if exit2.reason != ExitReason::Exited || exit2.exit_code != 0 {
                    return Err(format!(
                        "restored warden expected Exited(0), got {:?} ({})",
                        exit2.reason, exit2.exit_code
                    ));
                }
                s2.finish()?;
                broker2.kill_and_wait();
                eprintln!(
                    "gpu-snapshot [restore {mib}MiB run={run_idx}]: restore_ms={restore_ms:.2} helper_resume_ms={helper_ms:.0} | {resume_read} | {state_line} | ptx=true | {verify_line}"
                );
                Ok((stop_ms, restore_ms, helper_ms))
            })();

            match res {
                Ok((stop_ms, restore_ms, helper_ms)) => {
                    stop_samples.push(stop_ms);
                    restore_samples.push(restore_ms);
                    helper_samples.push(helper_ms);
                }
                Err(e) => {
                    return StopRestoreRow {
                        vram_bytes,
                        stop_snapshot_ms: PercentileSummary::from_samples(&stop_samples),
                        restore_ms: PercentileSummary::from_samples(&restore_samples),
                        helper_resume_ms: PercentileSummary::from_samples(&helper_samples),
                        verified_mismatches_zero: false,
                        ptx_kernel_verified: false,
                        unavailable_reason: None,
                        error: Some(e),
                    };
                }
            }
        }

        StopRestoreRow {
            vram_bytes,
            stop_snapshot_ms: PercentileSummary::from_samples(&stop_samples),
            restore_ms: PercentileSummary::from_samples(&restore_samples),
            helper_resume_ms: PercentileSummary::from_samples(&helper_samples),
            verified_mismatches_zero: true,
            ptx_kernel_verified: true,
            unavailable_reason: None,
            error: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum AssembledCtxError {
    Unavailable(String),
    BuildError(String),
}

pub(super) fn assembled_ctx_live_row(
    vram_bytes: u64,
    err: &AssembledCtxError,
) -> LiveSnapshotResumeRow {
    let (unavailable_reason, error) = match err {
        AssembledCtxError::Unavailable(r) => (Some(r.clone()), None),
        AssembledCtxError::BuildError(e) => (None, Some(e.clone())),
    };
    LiveSnapshotResumeRow {
        vram_bytes,
        snapshot_pause_ms: None,
        source_kept_running: false,
        checkpoint_count: 0,
        unavailable_reason,
        error,
    }
}

pub(super) fn assembled_ctx_stop_restore_row(
    vram_bytes: u64,
    err: &AssembledCtxError,
) -> StopRestoreRow {
    let (unavailable_reason, error) = match err {
        AssembledCtxError::Unavailable(r) => (Some(r.clone()), None),
        AssembledCtxError::BuildError(e) => (None, Some(e.clone())),
    };
    StopRestoreRow {
        vram_bytes,
        stop_snapshot_ms: None,
        restore_ms: None,
        helper_resume_ms: None,
        verified_mismatches_zero: false,
        ptx_kernel_verified: false,
        unavailable_reason,
        error,
    }
}

pub(super) fn assembled_ctx_uvm_result(err: &AssembledCtxError) -> UvmPreLockRefusalResult {
    let (unavailable_reason, error) = match err {
        AssembledCtxError::Unavailable(r) => (Some(r.clone()), None),
        AssembledCtxError::BuildError(e) => (None, Some(e.clone())),
    };
    UvmPreLockRefusalResult {
        refused: false,
        refusal_latency_ms: None,
        sandbox_unaffected: false,
        refusal_reason: String::new(),
        unavailable_reason,
        error,
    }
}

pub(super) fn validate_control_uvm_refusal_message(message: &str) -> Result<(), String> {
    if message.starts_with("NotCheckpointable:") {
        Ok(())
    } else {
        Err(format!(
            "managed snapshot expected warden NotCheckpointable: refusal, got: `{message}`"
        ))
    }
}

pub(super) fn run_control_uvm_refusal(
    warden: &Path,
    broker: &Path,
    image: &AssembledGuestImage,
    driver_version: &str,
    gpu_spec: &str,
) -> UvmPreLockRefusalResult {
    #[cfg(not(unix))]
    {
        let _ = (warden, broker, image, driver_version, gpu_spec);
        return UvmPreLockRefusalResult {
            refused: false,
            refusal_latency_ms: None,
            sandbox_unaffected: false,
            refusal_reason: String::new(),
            unavailable_reason: Some("control-socket UVM refusal requires Unix".to_owned()),
            error: None,
        };
    }

    #[cfg(unix)]
    {
        let res: Result<(f64, String), String> = (|| {
            let image_blob = parse_blob_id_hex(&image.image_id)?;
            let tmp = new_temp_dir("rvisor-gpu-snap-uvm")?;
            let broker_sock = tmp.path().join("gpuio.sock");
            let control_sock = tmp.path().join("control.sock");
            let journal = tmp.path().join("exit.journal");
            let mut broker_guard = spawn_gpuio_broker(broker, &broker_sock)?;

            let store =
                LocalDirStore::open(&image.blob_dir).map_err(|e| format!("open blob dir: {e}"))?;
            let (spec_blob, _) = store
                .put_cold_boot_spec(&ColdBootSpec {
                    image: image_blob,
                    argv: vec![
                        "/bench/ckpt".into(),
                        "hold".into(),
                        "64".into(),
                        "managed".into(),
                    ],
                    env: vec!["PATH=/bench:/usr/local/bin:/usr/bin:/bin".to_owned()],
                    tty: false,
                    options: Default::default(),
                })
                .map_err(|e| format!("put cold boot spec: {e}"))?;

            let mut session = ControlWardenSession::spawn(
                warden,
                &control_sock,
                &image.blob_dir,
                &journal,
                &broker_sock,
                driver_version,
                gpu_spec,
            )?;

            session.send(
                &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
                    job_id: JobId::new(22, 1),
                    worker_id: 1,
                    attempt: Attempt(1),
                    epoch: PlacementEpoch(1),
                    spec_blob,
                    lease_deadline_ms: 120_000,
                }),
                1,
            )?;
            match session.recv()? {
                RuntimeControlMessage::Ready => {}
                other => {
                    return Err(format!(
                        "managed StartColdBoot expected Ready, got {other:?} (stderr: {})",
                        session.stderr_summary()
                    ));
                }
            }
            let (ready_line, _) =
                session.wait_stdout_line(|l| l.starts_with("READY "), Duration::from_secs(60))?;
            let target_pid = parse_ready_pid(&ready_line)
                .ok_or_else(|| format!("unparseable READY line: `{ready_line}`"))?;

            let t0 = Instant::now();
            session.send(
                &RuntimeControlMessage::Snapshot(RuntimeSnapshot {
                    epoch: PlacementEpoch(1),
                    mode: SnapshotMode::Fork,
                    parts: ProtoParts(ProtoParts::FS_AND_MEMORY.0 | ProtoParts::GPU.0),
                }),
                2,
            )?;
            let refusal_reason = match session.recv()? {
                RuntimeControlMessage::Error { message, .. } => {
                    validate_control_uvm_refusal_message(&message)?;
                    message
                }
                RuntimeControlMessage::SnapshotCommitted(c) => {
                    return Err(format!(
                        "managed-memory snapshot unexpectedly committed ({c:?})"
                    ));
                }
                other => return Err(format!("unexpected reply to managed snapshot: {other:?}")),
            };
            let refusal_ms = t0.elapsed().as_secs_f64() * 1000.0;

            let state_line = check_guest_state_running(&mut session, 3, target_pid)?;
            session.write_stdin_line()?;
            let (verify_line, verify_prior) =
                session.wait_stdout_line(|l| l.starts_with("VERIFY "), Duration::from_secs(60))?;
            if !verify_line.starts_with("VERIFY ok mismatches=0") {
                return Err(format!(
                    "managed target verification failed after refusal (refusal={refusal_reason:?}, state={state_line:?}): `{verify_line}` (prior: {verify_prior:?})"
                ));
            }
            let exit = session.wait_exited()?;
            if exit.reason != ExitReason::Exited || exit.exit_code != 0 {
                return Err(format!(
                    "managed target expected Exited(0) after refusal, got {:?} ({})",
                    exit.reason, exit.exit_code
                ));
            }
            session.finish()?;
            broker_guard.kill_and_wait();
            eprintln!(
                "gpu-snapshot [managed]: {ready_line} | refused ({refusal_ms:.2}ms): {refusal_reason} | {state_line} | {verify_line}"
            );
            Ok((refusal_ms, refusal_reason))
        })();

        match res {
            Ok((ms, reason)) => UvmPreLockRefusalResult {
                refused: true,
                refusal_latency_ms: Some(ms),
                sandbox_unaffected: true,
                refusal_reason: reason,
                unavailable_reason: None,
                error: None,
            },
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
}
