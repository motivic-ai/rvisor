//! Fresh and re-attached sandbox supervisor threads and warden launch sequence.

mod attempt;

use std::fs;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::Child;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    ExitRecord, JobRuntime, ReadyOutcome, SpawnItem, SpawnReadyEvent, SpawnSource, WorkerId,
    WorkerMessage,
};

use crate::console::Console;
use crate::hooks::prepare_sealed_spawn_secrets;
use crate::journal::{ActiveSandboxRecord, now_unix_ms};
use crate::net;
use crate::pool::PrestartedWarden;
use crate::wire::{FrameWriter, WardenFrameReader};
use crate::worker::WorkerShared;

use super::control::SandboxControl;
use super::recovery::ReattachedWarden;
use super::spec_io::{JobSpecOptions, load_job_spec_options};
use super::{
    CHILD_EXIT_GRACE_AFTER_MSG, SPEC_LOAD_FAILED, kill_supervised, monitor_warden_until_exit,
    process_start_ticks, wait_child_with_grace,
};

pub(super) use attempt::try_launch_warden_until_ready;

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
    /// Optional pager sandbox Unix socket forwarded via `--pager-socket <path>` to
    /// `JobRuntime::Warden` wardens.
    pub pager_sock: Option<PathBuf>,
    pub correlation_id: u64,
    pub reply_writer: Arc<FrameWriter>,
    pub control: Arc<SandboxControl>,
    /// Optional pre-started idle warden acquired from [`crate::pool::WardenPool`].
    pub prestarted: Option<PrestartedWarden>,
    /// The job's console, already bound to the pipes of `prestarted` if there is one.
    pub console: Option<Arc<Console>>,
    /// When `true`, defer `SpawnReadyEvent::Ready` until both `Ready` and `GuestReady`
    /// have arrived on the warden control socket (#338). Defaults to `false`.
    pub wait_for_guest_ready: bool,
    /// Effective Vivid `--cpu-tag` passed to `rvisor-vivid-monitor` (`#2156`), if any.
    pub vivid_cpu_tag: Option<String>,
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
    shared.clear_job_volume_allowlist(job_id);
    shared.clear_job_bucket_grants(job_id);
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
    let data_warden_args: Vec<String> = if runtime == JobRuntime::Warden {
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
    if runtime == JobRuntime::Warden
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

    // Option B: unseal `SpawnItem::sealed_secrets` (zero-tax when empty) and register
    // switch-hosted MITM egress proxy rules + stage ephemeral CA PEM only when
    // `egress_secrets` are present.
    if !spec.item.sealed_secrets.is_empty()
        && let Err(err) = prepare_sealed_spawn_secrets(
            &spec.item,
            shared.secrets_seal_key(),
            shared.egress_secret_hook(),
        )
    {
        drop(spec.prestarted.take());
        fail_startup(&shared, &spec, None, SPEC_LOAD_FAILED, err.to_string());
        return;
    }

    // Read cold-boot options once per launch attempt sequence for `rvisor` jobs, before
    // spawning or attaching a NIC. Bare jobs leave spec reading to their own supervisor.
    let spec_options = if runtime == JobRuntime::Warden {
        match load_job_spec_options(
            &spec.blob_dir,
            spec.item.source,
            job_net(&shared, &spec).is_some(),
        ) {
            Ok(options) => options,
            Err(message) => {
                drop(spec.prestarted.take());
                fail_startup(&shared, &spec, None, SPEC_LOAD_FAILED, message);
                return;
            }
        }
    } else {
        JobSpecOptions::default()
    };

    // Resolve credential-free cloud bucket mounts into signed `BucketMountGrant`s out-of-guest
    // before spawning/registering the sandbox, failing closed on missing or invalid mounts (#2898).
    let bucket_grants = if runtime == JobRuntime::Warden && !spec_options.bucket_mounts.is_empty() {
        match shared.resolve_job_bucket_grants(spec.item.tenant_id, &spec_options.bucket_mounts) {
            Ok(grants) => grants,
            Err(message) => {
                drop(spec.prestarted.take());
                fail_startup(&shared, &spec, None, SPEC_LOAD_FAILED, message);
                return;
            }
        }
    } else {
        Vec::new()
    };

    // For GPU sandboxes with a configured `GpuBrokerManager`, acquire clean GPU slot(s),
    // spawn the confined `gpuio` broker, propagate checkpointability and initial GPU
    // exposure, and prepare the exact warden CLI GPU flags.
    let mut gpu_slots = None;
    let mut gpu_warden_args: Vec<String> = Vec::new();
    if spec.item.gpu_count > 0
        && runtime == JobRuntime::Warden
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
            spec_options.net_policy.as_deref(),
            &spec_options.volume_allowlist,
            &bucket_grants,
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
    if active_rec.runtime == JobRuntime::Warden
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

/// The worker's switch, for a job that gets a NIC: every warden job and no other.
fn job_net<'a>(shared: &'a WorkerShared, spec: &FreshLaunchSpec) -> Option<&'a net::WorkerNet> {
    shared.net().filter(|_| spec.runtime == JobRuntime::Warden)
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

    shared.clear_job_volume_allowlist(spec.item.job_id);
    if let Some(hook) = shared.egress_secret_hook() {
        hook.teardown_sandbox(spec.item.job_id, spec.item.attempt.0, spec.item.epoch);
    }
    shared.clear_job_bucket_grants(spec.item.job_id);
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
