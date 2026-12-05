//! Single warden launch attempt: process spawn, socket connect, hooks, and Ready handshake.

use std::fs;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{JobRuntime, ReadyOutcome, SpawnReadyEvent, SpawnSource, WorkerMessage};
use rvisor_warden_control::{
    WardenControlMessage, WardenStartColdBoot, WardenStartFromManifest, error_codes,
};

use crate::console;
use crate::hooks::{JobSpawnContext, current_process_uid};
use crate::net;
use crate::stage_trace;
use crate::wire::{FrameRead, WardenFrameReader, write_warden_frame_with_version};
use crate::worker::WorkerShared;

use super::super::control::SandboxControl;
use super::super::{
    CREATE_DEADLINE_PASSED, MONITOR_TERMINATING_POLL, WARDEN_CONNECT_TIMEOUT, WARDEN_WRITE_TIMEOUT,
    format_premature_exit, process_start_ticks,
};
use super::{FreshLaunchSpec, LaunchAttemptOutcome, job_net};

#[allow(clippy::too_many_arguments)]
pub(in crate::supervisor) fn try_launch_warden_until_ready(
    shared: &WorkerShared,
    spec: &mut FreshLaunchSpec,
    runtime: JobRuntime,
    net_policy: Option<&[u8]>,
    volume_allowlist: &[u64],
    gpu_warden_args: &[String],
    data_warden_args: &[String],
    start_deadline: Instant,
    can_retry_gpu: bool,
) -> LaunchAttemptOutcome {
    let (mut child, mut stream, is_prestarted_pool) =
        if let Some(prestarted) = spec.prestarted.take() {
            let (child, stream, _sock, _ej) = prestarted.into_parts();
            let child_pid = child.id();
            shared.record_sandbox_process_identity(
                spec.item.job_id,
                spec.item.attempt,
                spec.item.epoch,
                child_pid,
                process_start_ticks(child_pid).unwrap_or(0),
            );
            (child, stream, true)
        } else {
            let _ = fs::remove_file(&spec.socket_path);
            let _ = fs::remove_file(&spec.exit_journal_path);

            let mut cmd = Command::new(&spec.warden_bin);
            match (runtime, shared.vivid()) {
                (JobRuntime::Vivid, Some(vivid)) => {
                    let dir = crate::bare::job_dir(&spec.exit_journal_path);
                    if let Err(err) = fs::create_dir(&dir) {
                        let message =
                            format!("failed to create job directory {}: {err}", dir.display());
                        return LaunchAttemptOutcome::TerminalFailure {
                            child: None,
                            code: -1,
                            message,
                        };
                    }
                    // Made by this launch, and from here its to remove.
                    let dir = &*spec.job_dir.insert(dir);
                    let disks = match vivid.prepare_disks(spec.item.source, &spec.blob_dir, dir) {
                        Ok(disks) => disks,
                        Err(message) => {
                            return LaunchAttemptOutcome::TerminalFailure {
                                child: None,
                                code: -1,
                                message,
                            };
                        }
                    };
                    if disks.is_some() && Instant::now() >= start_deadline {
                        return LaunchAttemptOutcome::TerminalFailure {
                            child: None,
                            code: -1,
                            message: CREATE_DEADLINE_PASSED.into(),
                        };
                    }
                    cmd.args(crate::vivid::monitor_args(
                        vivid,
                        dir,
                        &spec.socket_path,
                        &spec.exit_journal_path,
                        disks,
                    ));
                }
                (JobRuntime::Vivid, None) => {
                    return LaunchAttemptOutcome::TerminalFailure {
                        child: None,
                        code: -1,
                        message: "this worker has no vivid monitor".into(),
                    };
                }
                (JobRuntime::Bare | JobRuntime::Rvisor, _) => {
                    if let Some(ref dir) = spec.job_dir {
                        let personality =
                            if matches!(spec.item.source, SpawnSource::ImageBuild { .. }) {
                                "image-build"
                            } else {
                                "bare"
                            };
                        cmd.args(["--personality", personality, "--job-dir"])
                            .arg(dir);
                    }
                    if runtime == JobRuntime::Rvisor
                        && let Some(ref pager_sock) = spec.pager_sock
                    {
                        cmd.arg("--pager-socket").arg(pager_sock);
                    }
                    cmd.args(net::warden_nic_args(
                        job_net(shared, spec).is_some(),
                        &spec.socket_path,
                    ))
                    .args(gpu_warden_args)
                    .args(data_warden_args)
                    .arg("--control-socket")
                    .arg(&spec.socket_path)
                    .arg("--blob-dir")
                    .arg(&spec.blob_dir)
                    .arg("--exit-journal")
                    .arg(&spec.exit_journal_path);
                }
            }
            let console_hub = shared.consoles().filter(|_| spec.console.is_some());
            let mut child = match cmd
                .stdin(console::warden_stdin(console_hub))
                .stdout(console::warden_stdout(
                    console_hub,
                    spec.inherit_warden_stdout,
                ))
                .stderr(Stdio::inherit())
                .spawn()
            {
                Ok(mut c) => {
                    if let (Some(hub), Some(console)) = (console_hub, &spec.console) {
                        hub.adopt(&mut c, console);
                    }
                    let child_pid = c.id();
                    shared.record_sandbox_process_identity(
                        spec.item.job_id,
                        spec.item.attempt,
                        spec.item.epoch,
                        child_pid,
                        process_start_ticks(child_pid).unwrap_or(0),
                    );
                    c
                }
                Err(err) => {
                    return LaunchAttemptOutcome::RetryableFailure {
                        child: None,
                        code: -1,
                        message: format!(
                            "failed to spawn warden `{}`: {err}",
                            spec.warden_bin.display()
                        ),
                        after_spawn_ran: false,
                    };
                }
            };

            let stream = match connect_warden_socket(&spec.socket_path, &mut child, &spec.control) {
                Ok(s) => s,
                Err((code, msg)) => {
                    return LaunchAttemptOutcome::RetryableFailure {
                        child: Some(child),
                        code,
                        message: msg,
                        after_spawn_ran: false,
                    };
                }
            };
            (child, stream, false)
        };
    let _ = stream.set_write_timeout(Some(WARDEN_WRITE_TIMEOUT));

    // Fence check #2: abort before sending the start message, and read the worker's lease
    // as it stands now: a renewal since admission counts, startup delay never inflates it.
    if spec.control.was_force_fence_killed() {
        return LaunchAttemptOutcome::TerminalFailure {
            child: Some(child),
            code: -1,
            message: "worker self-fenced before StartColdBoot".into(),
        };
    }
    let effective_lease_ms = shared.remaining_fenced_lease_ms();
    if effective_lease_ms == 0 {
        return LaunchAttemptOutcome::TerminalFailure {
            child: Some(child),
            code: -1,
            message: "lease fence expired before StartColdBoot".into(),
        };
    }
    if let Some(net) = job_net(shared, spec) {
        let lease = Instant::now() + Duration::from_millis(effective_lease_ms);
        let nic_socket = net::nic_socket_path(&spec.socket_path);
        stage_trace::emit("nic_attach", spec.item.job_id);
        if let Err(msg) = net.attach(
            spec.item.job_id,
            shared.pushed_tenant(&spec.item),
            spec.item.environment_id,
            spec.item.mesh_ids,
            spec.item.epoch,
            lease,
            &nic_socket,
            child.id(),
            net_policy,
        ) {
            return LaunchAttemptOutcome::TerminalFailure {
                child: Some(child),
                code: -1,
                message: msg,
            };
        }
        stage_trace::emit("nic_attached", spec.item.job_id);
    }

    // Run composable per-job lifecycle hooks (cgroup v2, pager registration, gpuio)
    // strictly after the process exists with a known PID/UID and BEFORE sending
    // `StartColdBoot` / `StartFromManifest`. Any hook error aborts startup cleanly so
    // an uncapped or unregistered warden never starts guest code.
    let spawn_ctx = JobSpawnContext {
        job_id: spec.item.job_id,
        tenant_id: spec.item.tenant_id,
        attempt: spec.item.attempt,
        epoch: spec.item.epoch,
        pid: child.id(),
        uid: current_process_uid(),
        cpu_millis: spec.item.limits.cpu_millis,
        memory_mib: spec.item.limits.memory_mib,
        runtime,
        is_prestarted_pool,
    };
    if !volume_allowlist.is_empty() {
        shared.stage_job_volume_allowlist(spec.item.job_id, volume_allowlist.to_vec());
    }
    if let Err(err) = shared.run_after_spawn_hooks(&spawn_ctx) {
        shared.clear_job_volume_allowlist(spec.item.job_id);
        return LaunchAttemptOutcome::TerminalFailure {
            child: Some(child),
            code: -1,
            message: format!("job lifecycle hook after_spawn failed: {err}"),
        };
    }

    let start_msg = match spec.item.source {
        SpawnSource::ColdBoot { spec: spec_blob }
        | SpawnSource::Bare { spec: spec_blob }
        | SpawnSource::ImageBuild { spec: spec_blob } => {
            WardenControlMessage::StartColdBoot(WardenStartColdBoot {
                job_id: spec.item.job_id,
                worker_id: spec.worker_id,
                attempt: spec.item.attempt,
                epoch: spec.item.epoch,
                spec_blob,
                lease_deadline_ms: effective_lease_ms,
            })
        }
        SpawnSource::Manifest {
            manifest,
            spec: spec_blob,
        } => WardenControlMessage::StartFromManifest(WardenStartFromManifest {
            job_id: spec.item.job_id,
            worker_id: spec.worker_id,
            attempt: spec.item.attempt,
            epoch: spec.item.epoch,
            manifest,
            spec_blob,
            mode: spec.item.mode,
            lease_deadline_ms: effective_lease_ms,
        }),
    };
    if let Err(err) =
        write_warden_frame_with_version(&mut stream, spec.warden_protocol_version, &start_msg, 1)
    {
        return LaunchAttemptOutcome::RetryableFailure {
            child: Some(child),
            code: -1,
            message: format!("failed to send start to warden: {err}"),
            after_spawn_ran: true,
        };
    }
    stage_trace::emit("boot_sent", spec.item.job_id);

    let write_half = match stream.try_clone() {
        Ok(s) => s,
        Err(err) => {
            return LaunchAttemptOutcome::RetryableFailure {
                child: Some(child),
                code: -1,
                message: format!("failed to clone warden socket: {err}"),
                after_spawn_ran: true,
            };
        }
    };
    let _ = write_half.set_write_timeout(Some(WARDEN_WRITE_TIMEOUT));
    if let Err(err) = spec.control.attach_stream(write_half) {
        return LaunchAttemptOutcome::RetryableFailure {
            child: Some(child),
            code: -1,
            message: format!("failed to attach warden control stream: {err}"),
            after_spawn_ran: true,
        };
    }

    let _ = stream.set_read_timeout(Some(MONITOR_TERMINATING_POLL));
    let mut reader = WardenFrameReader::new();
    let mut seen_ready = false;
    let mut seen_guest_ready = false;

    // Wait for `Ready` (and `GuestReady` when `spec.wait_for_guest_ready` is set),
    // or `Error` / premature exit / termination / self-fence.
    loop {
        if spec.control.was_force_fence_killed() {
            return LaunchAttemptOutcome::TerminalFailure {
                child: Some(child),
                code: -1,
                message: "worker self-fenced before warden became Ready".into(),
            };
        }
        // Checked on every pass, not only when the socket is quiet: a warden that keeps
        // answering lease renewals has not become ready.
        let now = Instant::now();
        if spec.control.terminate_deadline().is_some_and(|d| now >= d) {
            return LaunchAttemptOutcome::TerminalFailure {
                child: Some(child),
                code: -1,
                message: "terminated before warden became ready".into(),
            };
        }
        if now >= start_deadline {
            return LaunchAttemptOutcome::TerminalFailure {
                child: Some(child),
                code: -1,
                message: CREATE_DEADLINE_PASSED.into(),
            };
        }
        match reader.read_once(&mut stream) {
            Ok(FrameRead::Frame(_, WardenControlMessage::Ready)) => {
                seen_ready = true;
                stage_trace::emit("warden_ready", spec.item.job_id);
                if !spec.wait_for_guest_ready || seen_guest_ready {
                    return finalize_ready(shared, spec, child, stream, reader, start_deadline);
                }
                continue;
            }
            Ok(FrameRead::Frame(_, WardenControlMessage::GuestReady)) => {
                seen_guest_ready = true;
                spec.control.mark_guest_ready();
                stage_trace::emit("guest_ready", spec.item.job_id);
                if spec.wait_for_guest_ready && seen_ready {
                    return finalize_ready(shared, spec, child, stream, reader, start_deadline);
                }
                continue;
            }
            Ok(FrameRead::Frame(_, WardenControlMessage::Error { code, message })) => {
                return classify_warden_start_error(Some(child), code, message);
            }
            Ok(FrameRead::Frame(_, WardenControlMessage::Exited(rec)))
                if rec.job_id == spec.item.job_id
                    && rec.attempt == spec.item.attempt
                    && rec.epoch == spec.item.epoch =>
            {
                if can_retry_gpu {
                    return LaunchAttemptOutcome::RetryableFailure {
                        child: Some(child),
                        code: rec.exit_code,
                        message: format!("warden exited before ready ({:?})", rec.reason),
                        after_spawn_ran: true,
                    };
                }
                return LaunchAttemptOutcome::ExitedBeforeReady { child, record: rec };
            }
            Ok(FrameRead::Frame(_, WardenControlMessage::Exited(_))) => {
                return LaunchAttemptOutcome::RetryableFailure {
                    child: Some(child),
                    code: -1,
                    message: "warden reported Exited for mismatched placement before Ready".into(),
                    after_spawn_ran: true,
                };
            }
            Ok(FrameRead::Frame(_, WardenControlMessage::RenewLeaseAck)) => {
                spec.control.record_renew_ack();
                continue;
            }
            Ok(FrameRead::Frame(_, WardenControlMessage::NotifyMaintenanceAck)) => {
                spec.control.note_maintenance_ack();
                continue;
            }
            Ok(FrameRead::Frame(_, _)) => continue,
            Ok(FrameRead::Timeout) => {
                if let Ok(Some(status)) = child.try_wait() {
                    let (code, msg) = format_premature_exit(status);
                    return LaunchAttemptOutcome::RetryableFailure {
                        child: None,
                        code,
                        message: msg,
                        after_spawn_ran: true,
                    };
                }
            }
            Ok(FrameRead::Eof) => {
                return LaunchAttemptOutcome::RetryableFailure {
                    child: Some(child),
                    code: -1,
                    message: "warden closed control socket before Ready".into(),
                    after_spawn_ran: true,
                };
            }
            Err(err) => {
                return LaunchAttemptOutcome::RetryableFailure {
                    child: Some(child),
                    code: -1,
                    message: format!("warden control socket read error before Ready: {err}"),
                    after_spawn_ran: true,
                };
            }
        }
    }
}

fn finalize_ready(
    shared: &WorkerShared,
    spec: &FreshLaunchSpec,
    child: Child,
    stream: UnixStream,
    reader: WardenFrameReader,
    start_deadline: Instant,
) -> LaunchAttemptOutcome {
    let now = Instant::now();
    if spec.control.terminate_deadline().is_some_and(|d| now >= d) {
        return LaunchAttemptOutcome::TerminalFailure {
            child: Some(child),
            code: -1,
            message: "terminated before warden became ready".into(),
        };
    }
    if now >= start_deadline {
        return LaunchAttemptOutcome::TerminalFailure {
            child: Some(child),
            code: -1,
            message: CREATE_DEADLINE_PASSED.into(),
        };
    }
    // Fence check #3: never emit `Ready` if self-fenced concurrently!
    if spec.control.was_force_fence_killed() {
        return LaunchAttemptOutcome::TerminalFailure {
            child: Some(child),
            code: -1,
            message: "worker self-fenced before emitting Ready".into(),
        };
    }
    let endpoint = spec.socket_path.to_string_lossy().into_owned();
    spec.control.mark_ready();
    if !shared.mark_sandbox_running_if_unfenced(
        spec.item.job_id,
        spec.item.request_id,
        spec.item.attempt,
        spec.item.epoch,
        endpoint.clone(),
    ) {
        return LaunchAttemptOutcome::TerminalFailure {
            child: Some(child),
            code: -1,
            message: "worker self-fenced while marking sandbox Running".into(),
        };
    }
    let ready_event = WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
        request_id: spec.item.request_id,
        job_id: spec.item.job_id,
        attempt: spec.item.attempt,
        epoch: spec.item.epoch,
        outcome: ReadyOutcome::Ready {
            control_endpoint: endpoint,
        },
    });
    let _ = spec.reply_writer.send(&ready_event, spec.correlation_id);
    LaunchAttemptOutcome::Ready {
        child,
        stream,
        reader,
    }
}

fn connect_warden_socket(
    socket_path: &Path,
    child: &mut Child,
    control: &SandboxControl,
) -> Result<UnixStream, (i32, String)> {
    let start = Instant::now();
    let mut backoff = Duration::from_millis(1);
    loop {
        match UnixStream::connect(socket_path) {
            Ok(stream) => return Ok(stream),
            Err(err) => {
                if let Ok(Some(status)) = child.try_wait() {
                    return Err(format_premature_exit(status));
                }
                if control.was_force_fence_killed() {
                    return Err((
                        -1,
                        "worker self-fenced before warden bound control socket".into(),
                    ));
                }
                if let Some(term_deadline) = control.terminate_deadline()
                    && Instant::now() >= term_deadline
                {
                    return Err((-1, "terminated before warden bound control socket".into()));
                }
                if start.elapsed() >= WARDEN_CONNECT_TIMEOUT {
                    return Err((
                        -1,
                        format!(
                            "timed out connecting to warden socket {}: {err}",
                            socket_path.display()
                        ),
                    ));
                }
                thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_millis(20));
            }
        }
    }
}

/// Classify a `WardenControlMessage::Error` received before `Ready` (#1778).
///
/// `GPU_HARDWARE_MISMATCH` (`-17`) is a deterministic host/snapshot incompatibility that cannot
/// succeed by restarting the gpuio broker on the same worker, so it fails terminally with a
/// structured `gpu_hardware_mismatch` reason prefix so the scheduler and API can distinguish it
/// from generic start failures (e.g. `RUNTIME_INIT_FAILED = -14`).
pub(in crate::supervisor) fn classify_warden_start_error(
    child: Option<Child>,
    code: i32,
    message: String,
) -> LaunchAttemptOutcome {
    if code == error_codes::GPU_HARDWARE_MISMATCH {
        let formatted = if message.is_empty() {
            "gpu_hardware_mismatch: host GPU hardware/driver does not match snapshot".to_owned()
        } else if message.starts_with("gpu_hardware_mismatch:") {
            message
        } else {
            format!("gpu_hardware_mismatch: {message}")
        };
        LaunchAttemptOutcome::TerminalFailure {
            child,
            code,
            message: formatted,
        }
    } else {
        LaunchAttemptOutcome::RetryableFailure {
            child,
            code,
            message,
            after_spawn_ran: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_hardware_mismatch_error_is_terminal_and_classified() {
        let out = classify_warden_start_error(
            None,
            error_codes::GPU_HARDWARE_MISMATCH,
            "driver 550.54 != 560.35".to_owned(),
        );
        match out {
            LaunchAttemptOutcome::TerminalFailure {
                code,
                message,
                child,
            } => {
                assert!(child.is_none());
                assert_eq!(code, error_codes::GPU_HARDWARE_MISMATCH);
                assert_eq!(message, "gpu_hardware_mismatch: driver 550.54 != 560.35");
            }
            other => panic!(
                "expected TerminalFailure for GPU_HARDWARE_MISMATCH, got {:?}",
                std::mem::discriminant(&other)
            ),
        }

        // Already-prefixed messages are not double-prefixed.
        let out_prefixed = classify_warden_start_error(
            None,
            error_codes::GPU_HARDWARE_MISMATCH,
            "gpu_hardware_mismatch: device mismatch".to_owned(),
        );
        match out_prefixed {
            LaunchAttemptOutcome::TerminalFailure { code, message, .. } => {
                assert_eq!(code, error_codes::GPU_HARDWARE_MISMATCH);
                assert_eq!(message, "gpu_hardware_mismatch: device mismatch");
            }
            _ => panic!("expected TerminalFailure for already-prefixed GPU_HARDWARE_MISMATCH"),
        }
    }

    #[test]
    fn generic_runtime_init_error_remains_retryable() {
        let out = classify_warden_start_error(
            None,
            error_codes::RUNTIME_INIT_FAILED,
            "gpuio broker init timeout".to_owned(),
        );
        match out {
            LaunchAttemptOutcome::RetryableFailure {
                code,
                message,
                after_spawn_ran,
                ..
            } => {
                assert_eq!(code, error_codes::RUNTIME_INIT_FAILED);
                assert_eq!(message, "gpuio broker init timeout");
                assert!(after_spawn_ran);
            }
            _ => panic!("expected RetryableFailure for RUNTIME_INIT_FAILED"),
        }
    }
}
