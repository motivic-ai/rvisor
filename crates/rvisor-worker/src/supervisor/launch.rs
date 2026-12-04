//! Fresh and re-attached sandbox supervisor threads and warden launch sequence.

use std::fs;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    ExitRecord, JobRuntime, ReadyOutcome, SpawnItem, SpawnReadyEvent, SpawnSource, WorkerId,
    WorkerMessage,
};
use rvisor_warden_control::{WardenControlMessage, WardenStartColdBoot, WardenStartFromManifest};

use crate::console::{self, Console};
use crate::hooks::{JobSpawnContext, current_process_uid};
use crate::journal::{ActiveSandboxRecord, now_unix_ms};
use crate::net;
use crate::pool::PrestartedWarden;
use crate::stage_trace;
use crate::wire::{FrameRead, FrameWriter, WardenFrameReader, write_warden_frame_with_version};
use crate::worker::WorkerShared;

use super::control::SandboxControl;
use super::recovery::ReattachedWarden;
use super::spec_io::load_job_net_policy;
use super::{
    CHILD_EXIT_GRACE_AFTER_MSG, CREATE_DEADLINE_PASSED, MONITOR_TERMINATING_POLL, SPEC_LOAD_FAILED,
    WARDEN_CONNECT_TIMEOUT, WARDEN_WRITE_TIMEOUT, format_premature_exit, kill_supervised,
    monitor_warden_until_exit, process_start_ticks, wait_child_with_grace,
};

/// Parameters required to launch and supervise a newly admitted sandbox.
pub struct FreshLaunchSpec {
    /// Spawn item; its `source` and `mode` pick `StartColdBoot` or `StartFromManifest`.
    pub item: SpawnItem,
    pub worker_id: WorkerId,
    pub warden_protocol_version: u16,
    /// Upper bound for optional post-`Ready` `Hello` negotiation with the warden.
    pub max_warden_protocol_version: u16,
    pub socket_path: PathBuf,
    pub exit_journal_path: PathBuf,
    /// What supervises the job: `Bare` for a self-supervised job (`bare` or `image-build`),
    /// where `warden_bin` is this binary run under `--personality`; `Vivid` for a monitor,
    /// where `warden_bin` is the monitor.
    pub runtime: JobRuntime,
    pub warden_bin: PathBuf,
    /// Job directory of a self-supervised job, or of a Vivid job once its supervisor has made
    /// it; removed when the job ends.
    pub job_dir: Option<PathBuf>,
    pub inherit_warden_stdout: bool,
    pub blob_dir: PathBuf,
    pub correlation_id: u64,
    pub reply_writer: Arc<FrameWriter>,
    pub control: Arc<SandboxControl>,
    /// Optional pre-started idle warden acquired from [`crate::pool::WardenPool`].
    pub prestarted: Option<PrestartedWarden>,
    /// The job's console, already bound to the pipes of `prestarted` if there is one.
    pub console: Option<Arc<Console>>,
}

/// Spawn a dedicated supervisor thread for a newly admitted sandbox.
///
/// On thread-spawn failure, rolls back in-memory capacity and `active_jobs`,
/// marks the request failed, and emits `SpawnReadyEvent(ReadyOutcome::Failed)`
/// so capacity never leaks and callers never hang.
pub fn spawn_fresh_supervisor(
    shared: Arc<WorkerShared>,
    spec: FreshLaunchSpec,
) -> io::Result<thread::JoinHandle<()>> {
    let job_id = spec.item.job_id;
    let request_id = spec.item.request_id;
    let attempt = spec.item.attempt;
    let epoch = spec.item.epoch;
    let deadline_unix_ms = spec.item.deadline_unix_ms;
    let correlation_id = spec.correlation_id;
    let reply_writer = Arc::clone(&spec.reply_writer);
    let control = Arc::clone(&spec.control);
    let shared_rollback = Arc::clone(&shared);

    let name = format!("warden-{}-{}", job_id.shard, job_id.sequence);
    let supervisor_guard = shared.enter_active_supervisor();
    match thread::Builder::new().name(name).spawn(move || {
        let _supervisor_guard = supervisor_guard;
        run_fresh_supervisor(shared, spec);
    }) {
        Ok(handle) => Ok(handle),
        Err(err) => {
            rollback_fresh_supervisor_spawn_failure(
                &shared_rollback,
                &control,
                &reply_writer,
                correlation_id,
                job_id,
                request_id,
                attempt,
                epoch,
                deadline_unix_ms,
                format!("failed to spawn supervisor thread: {err}"),
            );
            Err(err)
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn rollback_fresh_supervisor_spawn_failure(
    shared: &WorkerShared,
    control: &SandboxControl,
    reply_writer: &FrameWriter,
    correlation_id: u64,
    job_id: rvisor_protocol::JobId,
    request_id: rvisor_protocol::RequestId,
    attempt: rvisor_protocol::Attempt,
    epoch: rvisor_protocol::PlacementEpoch,
    deadline_unix_ms: u64,
    message: String,
) {
    control.mark_closed();
    shared.record_startup_failure(
        reply_writer,
        correlation_id,
        job_id,
        request_id,
        attempt,
        epoch,
        deadline_unix_ms,
        -1,
        message,
    );
}

/// Spawn a dedicated supervisor thread for a live warden re-attached on restart.
///
/// On thread-spawn failure, rolls back in-memory capacity and `sandboxes` entry
/// cleanly before returning the error.
pub fn spawn_reattached_supervisor(
    shared: Arc<WorkerShared>,
    reattached: ReattachedWarden,
) -> io::Result<thread::JoinHandle<()>> {
    let job_id = reattached.record.job_id;
    let attempt = reattached.record.attempt;
    let control = Arc::clone(&reattached.control);
    let shared_rollback = Arc::clone(&shared);
    let name = format!("reattach-{}-{}", job_id.shard, job_id.sequence);
    shared.register_reattached_job_series(&reattached.record);
    let supervisor_guard = shared.enter_active_supervisor();
    match thread::Builder::new().name(name).spawn(move || {
        let _supervisor_guard = supervisor_guard;
        monitor_warden_until_exit(
            shared,
            reattached.record,
            None,
            reattached.read_stream,
            reattached.reader,
            reattached.control,
        );
    }) {
        Ok(handle) => Ok(handle),
        Err(err) => {
            control.mark_closed();
            shared_rollback.rollback_reattached_in_memory(job_id);
            shared_rollback.discard_job_series(job_id, attempt);
            Err(err)
        }
    }
}

pub(super) enum LaunchAttemptOutcome {
    Ready {
        child: Child,
        stream: UnixStream,
        reader: WardenFrameReader,
    },
    RetryableFailure {
        child: Option<Child>,
        code: i32,
        message: String,
        after_spawn_ran: bool,
    },
    TerminalFailure {
        child: Option<Child>,
        code: i32,
        message: String,
    },
    ExitedBeforeReady {
        child: Child,
        record: ExitRecord,
    },
}

fn run_fresh_supervisor(shared: Arc<WorkerShared>, mut spec: FreshLaunchSpec) {
    // The create deadline, read once and kept on the monotonic clock: it bounds start-up.
    let start_deadline = Instant::now()
        + Duration::from_millis(spec.item.deadline_unix_ms.saturating_sub(now_unix_ms()));
    let runtime = spec.runtime;
    let data_warden_args: Vec<String> = if runtime == JobRuntime::Rvisor {
        shared.warden_data_args(spec.item.tenant_id)
    } else {
        Vec::new()
    };
    // GPU jobs and data-scoped jobs must never use a pre-started warden from the idle pool.
    if spec.item.gpu_count > 0 || !data_warden_args.is_empty() {
        drop(spec.prestarted.take());
    }
    // Fence check #1: abort immediately before launching or handing off a pre-started warden
    // if the worker self-fenced while this supervisor thread was being scheduled.
    if spec.control.was_force_fence_killed() {
        drop(spec.prestarted.take());
        fail_startup(
            &shared,
            &spec,
            None,
            -1,
            "worker self-fenced before warden launch".into(),
        );
        return;
    }
    if runtime == JobRuntime::Rvisor
        && matches!(spec.item.source, SpawnSource::ColdBoot { spec: s } if s.is_zero())
    {
        drop(spec.prestarted.take());
        fail_startup(
            &shared,
            &spec,
            None,
            SPEC_LOAD_FAILED,
            "cold boot needs a spec: the create carried no `spec_digest`".into(),
        );
        return;
    }

    // Read cold-boot options once per launch attempt sequence for `rvisor` jobs, before
    // spawning or attaching a NIC. Bare jobs leave spec reading to their own supervisor.
    let net_policy = if runtime == JobRuntime::Rvisor {
        match load_job_net_policy(
            &spec.blob_dir,
            spec.item.source,
            job_net(&shared, &spec).is_some(),
        ) {
            Ok(policy) => policy,
            Err(message) => {
                drop(spec.prestarted.take());
                fail_startup(&shared, &spec, None, SPEC_LOAD_FAILED, message);
                return;
            }
        }
    } else {
        None
    };

    // For GPU sandboxes with a configured `GpuBrokerManager`, acquire clean GPU slot(s),
    // spawn the confined `gpuio` broker, propagate checkpointability and initial GPU
    // exposure, and prepare the exact warden CLI GPU flags.
    let mut gpu_slots = None;
    let mut gpu_warden_args: Vec<String> = Vec::new();
    if spec.item.gpu_count > 0
        && runtime == JobRuntime::Rvisor
        && let Some(broker_mgr) = shared.gpu_broker()
    {
        let slots = match shared.hooks().gpu_cleanup.acquire_clean_slots(
            spec.item.job_id,
            spec.item.gpu_count,
            spec.item.gpu_kind,
        ) {
            Ok(slots) => slots,
            Err(msg) => {
                fail_startup(
                    &shared,
                    &spec,
                    None,
                    -1,
                    format!("failed to acquire clean GPU slots: {msg}"),
                );
                return;
            }
        };
        let handle = match broker_mgr.spawn_for_job(spec.item.job_id, &slots) {
            Ok(handle) => handle,
            Err(err) => {
                fail_startup(
                    &shared,
                    &spec,
                    None,
                    -1,
                    format!("failed to spawn confined gpuio broker: {err}"),
                );
                return;
            }
        };
        shared
            .hooks()
            .gpu_cleanup
            .register_gpuio_broker(spec.item.job_id, handle.socket_path.clone());
        shared.set_job_checkpointable(spec.item.job_id, handle.is_checkpointable);
        shared.set_job_gpu_vram_mib(spec.item.job_id, handle.total_gpu_vram_mib);
        shared.update_job_gpu_bytes(spec.item.job_id, handle.initial_gpu_bytes);
        gpu_warden_args = handle.warden_flags.to_args();
        gpu_slots = Some(slots);
    }

    let mut gpu_retries_left: u8 = u8::from(gpu_slots.is_some());
    let (child, stream, reader) = loop {
        match try_launch_warden_until_ready(
            &shared,
            &mut spec,
            runtime,
            net_policy.as_deref(),
            &gpu_warden_args,
            &data_warden_args,
            start_deadline,
            gpu_retries_left > 0,
        ) {
            LaunchAttemptOutcome::Ready {
                child,
                stream,
                reader,
            } => break (child, stream, reader),
            LaunchAttemptOutcome::RetryableFailure {
                child,
                code,
                message,
                after_spawn_ran,
            } => {
                if gpu_retries_left > 0
                    && let Some(ref slots) = gpu_slots
                    && let Some(broker_mgr) = shared.gpu_broker()
                    && !spec.control.was_force_fence_killed()
                    && !spec.control.was_terminated()
                    && Instant::now() < start_deadline
                {
                    gpu_retries_left -= 1;
                    kill_supervised(&spec.control, runtime, child);
                    spec.control.detach_stream();
                    shared.detach_net(spec.item.job_id);
                    let _ = fs::remove_file(&spec.socket_path);
                    let _ = fs::remove_file(net::nic_socket_path(&spec.socket_path));
                    let _ = fs::remove_file(&spec.exit_journal_path);
                    if after_spawn_ran {
                        shared.discard_job_series(spec.item.job_id, spec.item.attempt);
                        shared.run_on_exit_committed_hooks(
                            spec.item.job_id,
                            spec.item.attempt.0,
                            spec.item.epoch,
                        );
                    }
                    match broker_mgr.restart_for_job(spec.item.job_id, slots) {
                        Ok(new_handle) => {
                            shared.hooks().gpu_cleanup.register_gpuio_broker(
                                spec.item.job_id,
                                new_handle.socket_path.clone(),
                            );
                            shared.set_job_checkpointable(
                                spec.item.job_id,
                                new_handle.is_checkpointable,
                            );
                            shared.set_job_gpu_vram_mib(
                                spec.item.job_id,
                                new_handle.total_gpu_vram_mib,
                            );
                            shared.update_job_gpu_bytes(
                                spec.item.job_id,
                                new_handle.initial_gpu_bytes,
                            );
                            gpu_warden_args = new_handle.warden_flags.to_args();
                            continue;
                        }
                        Err(err) => {
                            fail_startup(
                                &shared,
                                &spec,
                                None,
                                -1,
                                format!(
                                    "failed to restart confined gpuio broker before warden retry: {err}"
                                ),
                            );
                            return;
                        }
                    }
                }
                fail_startup(&shared, &spec, child, code, message);
                return;
            }
            LaunchAttemptOutcome::TerminalFailure {
                child,
                code,
                message,
            } => {
                fail_startup(&shared, &spec, child, code, message);
                return;
            }
            LaunchAttemptOutcome::ExitedBeforeReady { child, record } => {
                let _ = wait_child_with_grace(Some(child), CHILD_EXIT_GRACE_AFTER_MSG);
                spec.control.mark_closed();
                let failed_event = WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
                    request_id: spec.item.request_id,
                    job_id: spec.item.job_id,
                    attempt: spec.item.attempt,
                    epoch: spec.item.epoch,
                    outcome: ReadyOutcome::Failed {
                        code: record.exit_code,
                        message: format!("warden exited before ready ({:?})", record.reason),
                    },
                });
                let _ = spec.reply_writer.send(&failed_event, spec.correlation_id);
                shared.record_sandbox_exit(
                    &spec.control,
                    record,
                    &spec.socket_path,
                    &spec.exit_journal_path,
                );
                return;
            }
        }
    };

    let child_pid = child.id();
    let child_start_ticks = process_start_ticks(child_pid).unwrap_or(0);
    let active_rec = ActiveSandboxRecord {
        job_id: spec.item.job_id,
        request_id: spec.item.request_id,
        attempt: spec.item.attempt,
        epoch: spec.item.epoch,
        worker_id: spec.worker_id,
        limits: spec.item.limits,
        deadline_unix_ms: spec.item.deadline_unix_ms,
        control_socket_path: spec.socket_path,
        exit_journal_path: spec.exit_journal_path,
        runtime,
        is_image_build: matches!(spec.item.source, SpawnSource::ImageBuild { .. }),
        process_pid: child_pid,
        process_start_ticks: child_start_ticks,
    };

    // Negotiate up to max_warden_protocol_version via Hello when above the initial
    // session frame version.
    if active_rec.runtime == JobRuntime::Rvisor
        && spec.max_warden_protocol_version > spec.warden_protocol_version
    {
        spec.control
            .send_hello_negotiate(spec.max_warden_protocol_version);
    }

    monitor_warden_until_exit(
        shared,
        active_rec,
        Some(child),
        stream,
        reader,
        spec.control,
    );
}

#[allow(clippy::too_many_arguments)]
pub(super) fn try_launch_warden_until_ready(
    shared: &WorkerShared,
    spec: &mut FreshLaunchSpec,
    runtime: JobRuntime,
    net_policy: Option<&[u8]>,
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
    if let Err(err) = shared.run_after_spawn_hooks(&spawn_ctx) {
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

    // Wait for `Ready` (or `Error` / premature exit / termination / self-fence).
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
                stage_trace::emit("warden_ready", spec.item.job_id);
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
                return LaunchAttemptOutcome::Ready {
                    child,
                    stream,
                    reader,
                };
            }
            Ok(FrameRead::Frame(_, WardenControlMessage::Error { code, message })) => {
                return LaunchAttemptOutcome::RetryableFailure {
                    child: Some(child),
                    code,
                    message,
                    after_spawn_ran: true,
                };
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

/// The worker's switch, for a job that gets a NIC: every warden job and no other.
fn job_net<'a>(shared: &'a WorkerShared, spec: &FreshLaunchSpec) -> Option<&'a net::WorkerNet> {
    shared.net().filter(|_| spec.runtime == JobRuntime::Rvisor)
}

fn fail_startup(
    shared: &WorkerShared,
    spec: &FreshLaunchSpec,
    child: Option<Child>,
    code: i32,
    message: String,
) {
    kill_supervised(&spec.control, spec.runtime, child);
    spec.control.mark_closed();
    let _ = fs::remove_file(&spec.socket_path);
    let _ = fs::remove_file(net::nic_socket_path(&spec.socket_path));
    let _ = fs::remove_file(&spec.exit_journal_path);
    if let Some(ref dir) = spec.job_dir {
        crate::worker::remove_job_dir(dir);
    }

    shared.record_startup_failure(
        &spec.reply_writer,
        spec.correlation_id,
        spec.item.job_id,
        spec.item.request_id,
        spec.item.attempt,
        spec.item.epoch,
        spec.item.deadline_unix_ms,
        code,
        message,
    );
}
