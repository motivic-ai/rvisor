//! Control-socket supervision mode for `rvisor-warden`.
//!
//! Binds `--control-socket <path>` BEFORE loading blobs or booting any guest,
//! handles `RuntimeControlMessage` lifecycle transitions (`StartColdBoot`,
//! `StartFromManifest`, `Ready`, `Snapshot`, `Terminate`, `QueryStatus`, `Status`,
//! `RenewLease`, `Exited`, `Error`),
//! enforces monotonic `Terminate { grace_ms }` and `LeaseFence` deadlines,
//! atomically writes `--exit-journal <path>`, and guarantees leak-free teardown.

use std::cell::Cell;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::SIGKILL;
use rvisor_kernel_sys::TaskExit;
use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, HostArch, JobId, PlacementEpoch, RECORD_VERSION,
    RuntimeExecResult, RuntimeSnapshot, RuntimeSnapshotCommitted, RuntimeStartColdBoot,
    RuntimeStartFromManifest, SnapshotMode, SnapshotParts, SpawnMode, WorkerId,
};
use rvisor_warden_control::{
    ControlCommand, ControlError, ControlHandle, ExitJournal, LeaseFence, PendingRollback,
    RollbackCommitted, RuntimeTerminate, WARDEN_BINARY_VERSION, WardenControlConfig,
    WardenControlServer, check_minimum_warden_build, error_codes,
};
use rvisor_warden_gpu::sandbox::{InstalledSandboxGpus, SandboxGpus};
use rvisor_warden_guestfs::GuestReadySink;
use rvisor_warden_snapshot::{
    CaptureOptions, CommittedSnapshot, RestoreOptions, SnapshotError, SnapshotManifest,
};

use crate::cgroup::HostCgroupBridge;
use crate::cli::ControlSocketArgs;
use crate::control_wave3::{self, Wave3ControlState};
use crate::error::WardenError;
use crate::exec::{ExecWatch, GuestExecutor, KILL_REAP_WAIT};
use crate::fs_mount::{ConsoleOutputPump, SandboxFsConfig};
use crate::gpu_snapshot::{
    DefaultGpuRollbackHook, GpuActiveContextProbe, GpuRollbackHook,
    validate_control_snapshot_request_with_probe,
};
use crate::image::{ResolvedColdBoot, resolve_cold_boot_from_store};
use crate::runtime::{
    LiveSnapshotter, RunningSandbox, SNAPSHOT_TEARDOWN_TIMEOUT, SandboxCompletion,
    abandon_gpu_broker, ensure_host_initialized, monotonic_nanos, now_unix_ms,
};
use crate::services::NicSource;
use crate::tty::TtySize;
use crate::volume::connect_volume_pager;

/// Upper bound on how long the monitor loop sleeps between checking dynamic
/// `LeaseFence` renewals and host termination signals.
const MAX_MONITOR_SLICE: Duration = Duration::from_millis(50);

/// Grace period applied when the warden process itself receives host `SIGTERM`/`SIGINT`
/// while supervising a live guest in control-socket mode.
const HOST_SIGNAL_GRACE_MS: u32 = 5_000;

/// Maximum time to wait after broadcasting `RuntimeControlMessage::Exited` so
/// connected clients can read the frame cleanly before the listening socket closes.
const EXITED_FLUSH_WAIT: Duration = Duration::from_millis(50);
const EXITED_FLUSH_POLL: Duration = Duration::from_millis(5);

/// Maximum byte length for `RuntimeControlMessage::Error` text so wire encoding
/// (`u16::MAX` limit) can never fail and wedge `WardenControlServer` in `Starting`.
const MAX_WIRE_ERROR_BYTES: usize = 4_096;

/// How long a `Stop`/`Move` snapshot keeps the stopped guest after replying, waiting
/// for the worker's `Terminate`, before the warden ends the sandbox on its own.
const STOP_HOLD: Duration = Duration::from_secs(5);

/// Upper bound on draining buffered console output when a `Stop`/`Move` snapshot ends the sandbox.
const STOP_DRAIN_LIMIT: Duration = Duration::from_secs(2);

/// Warden build number written into captured manifests and checked on restore.
const SNAPSHOT_BUILD: u32 = WARDEN_BINARY_VERSION as u32;

const HOST_ARCH: HostArch = if cfg!(target_arch = "aarch64") {
    HostArch::Arm64
} else {
    HostArch::X86_64
};

/// Summary returned by [`run_control_socket_with_launcher`] for testing and inspection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ControlRunOutcome {
    /// Final [`ExitRecord`] written to `--exit-journal` and broadcast as `Exited`,
    /// or `None` if the warden was terminated while still `Idle` before any guest started.
    pub exit_record: Option<ExitRecord>,
    /// Residual live `ExtentPool` frames reported after guest teardown (`0` on clean exit).
    pub live_frames_after_teardown: usize,
}

/// RAII guard ensuring `WardenControlServer::shutdown()` is always called and
/// the guest completion watcher thread is always joined on normal return, error,
/// or panic.
struct ControlCleanupGuard {
    server: Arc<WardenControlServer>,
    guest_bridge: Option<thread::JoinHandle<()>>,
}

impl ControlCleanupGuard {
    fn new(server: Arc<WardenControlServer>) -> Self {
        Self {
            server,
            guest_bridge: None,
        }
    }

    fn shutdown_and_join(&mut self) {
        self.server.shutdown();
        if let Some(h) = self.guest_bridge.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
#[derive(Default)]
struct ControlTestHooks {
    on_console_resize: Option<Box<dyn Fn() + Send>>,
    on_leaving_loop: Option<Box<dyn Fn() + Send>>,
    on_before_notify_exited: Option<Box<dyn Fn() + Send>>,
}

#[cfg(test)]
impl ControlTestHooks {
    fn none() -> Self {
        Self::default()
    }

    fn on_console_resize(&self) {
        if let Some(f) = &self.on_console_resize {
            f();
        }
    }

    fn on_leaving_loop(&self) {
        if let Some(f) = &self.on_leaving_loop {
            f();
        }
    }

    fn on_before_notify_exited(&self) {
        if let Some(f) = &self.on_before_notify_exited {
            f();
        }
    }
}

#[cfg(not(test))]
struct ControlTestHooks;

#[cfg(not(test))]
impl ControlTestHooks {
    #[inline]
    fn none() -> Self {
        Self
    }

    #[inline]
    fn on_console_resize(&self) {}

    #[inline]
    fn on_leaving_loop(&self) {}

    #[inline]
    fn on_before_notify_exited(&self) {}
}

impl Drop for ControlCleanupGuard {
    fn drop(&mut self) {
        self.shutdown_and_join();
    }
}

/// Optional runtime hooks for [`run_control_socket_with_options`], enabling
/// callers and integration tests to obtain the bound [`ControlHandle`] (for
/// submitting in-place rollback requests) and inject custom GPU probes or
/// rollback hooks without physical GPUs.
pub struct ControlRuntimeOptions {
    /// Invoked once immediately after `WardenControlServer::bind_with_config` succeeds.
    pub on_server_bound: Option<Box<dyn FnOnce(ControlHandle) + Send>>,
    /// Optional override for active-CUDA detection during `gpu=False` snapshot validation.
    pub gpu_active_context_probe: Option<Arc<dyn GpuActiveContextProbe>>,
    /// GPU teardown/restore hook invoked across in-place rollback.
    pub(crate) gpu_rollback_hook: Arc<dyn GpuRollbackHook>,
}

impl Default for ControlRuntimeOptions {
    fn default() -> Self {
        Self {
            on_server_bound: None,
            gpu_active_context_probe: None,
            gpu_rollback_hook: Arc::new(DefaultGpuRollbackHook),
        }
    }
}

/// Run `rvisor-warden` in standard control-socket mode using the host's native
/// guest platform backend.
pub fn run_control_socket(args: &ControlSocketArgs) -> Result<ControlRunOutcome, WardenError> {
    run_control_socket_with_options(args, ControlRuntimeOptions::default())
}

/// Run `rvisor-warden` in standard control-socket mode with explicit [`ControlRuntimeOptions`].
pub fn run_control_socket_with_options(
    args: &ControlSocketArgs,
    runtime_options: ControlRuntimeOptions,
) -> Result<ControlRunOutcome, WardenError> {
    run_control_socket_inner(
        args,
        WardenControlConfig::default(),
        |boot, mut fs| {
            fs.gpus = args.gpus.clone();
            RunningSandbox::launch_with_fs(args.platform, boot, fs)
        },
        runtime_options,
        ControlTestHooks::none(),
    )
}

/// Run `rvisor-warden` in control-socket mode with an injectable sandbox launcher
/// (used by both production native execution and portable in-process lifecycle tests).
pub fn run_control_socket_with_launcher<F>(
    args: &ControlSocketArgs,
    mut launcher: F,
) -> Result<ControlRunOutcome, WardenError>
where
    F: FnMut(ResolvedColdBoot) -> Result<RunningSandbox, WardenError>,
{
    run_control_socket_with_fs_launcher(args, |boot, _fs| launcher(boot))
}

/// [`run_control_socket_with_launcher`] whose launcher also receives the job's
/// [`SandboxFsConfig`] (root source and `/run/rvisor` identity).
pub fn run_control_socket_with_fs_launcher<F>(
    args: &ControlSocketArgs,
    launcher: F,
) -> Result<ControlRunOutcome, WardenError>
where
    F: FnMut(ResolvedColdBoot, SandboxFsConfig) -> Result<RunningSandbox, WardenError>,
{
    run_control_socket_inner(
        args,
        WardenControlConfig::default(),
        launcher,
        ControlRuntimeOptions::default(),
        ControlTestHooks::none(),
    )
}

fn run_control_socket_inner<F>(
    args: &ControlSocketArgs,
    control_config: WardenControlConfig,
    mut launcher: F,
    mut runtime_options: ControlRuntimeOptions,
    hooks: ControlTestHooks,
) -> Result<ControlRunOutcome, WardenError>
where
    F: FnMut(ResolvedColdBoot, SandboxFsConfig) -> Result<RunningSandbox, WardenError>,
{
    // Create the control-socket and exit-journal parent directories first (which also creates
    // `--job-dir D` when `--job-dir D --export-root D/custom.id` is passed), then validate
    // `--export-root` BEFORE binding `--nic-socket` or `--control-socket` so a missing or
    // non-directory explicit export parent never leaves an orphan NIC socket behind.
    if let Some(parent) = args.control_socket.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(ControlError::Io)?;
    }
    if let Some(parent) = args.exit_journal.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(ControlError::Io)?;
    }
    if let Some(ref path) = args.export_root {
        if args.export_root_from_job_dir
            && let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(ControlError::Io)?;
        }
        crate::rootfs::remove_stale_export_file(path)?;
    }
    // Bound before the control socket, so a worker that reached the control socket can
    // already connect here to hand over the NIC.
    let nic = args
        .nic_socket
        .as_deref()
        .map(NicSource::listen)
        .transpose()?;
    // Rule: Bind the listening Unix control socket BEFORE booting any guest.
    // The warden NEVER connects out; the worker connects to it.
    let server = Arc::new(WardenControlServer::bind_with_config(
        &args.control_socket,
        control_config,
    )?);
    if let Some(cb) = runtime_options.on_server_bound.take() {
        cb(server.handle());
    }
    let mut cleanup = ControlCleanupGuard::new(Arc::clone(&server));
    let _ = ensure_host_initialized();

    let host_signals = HostStopSignals::install();

    // Phase 1: Wait in `Idle` until a valid `StartColdBoot` or `StartFromManifest`
    // starts a sandbox, or a `Terminate` / host stop signal ends the idle warden cleanly.
    let (start_req, mut sandbox) = loop {
        if host_signals.is_triggered() {
            cleanup.shutdown_and_join();
            return Ok(ControlRunOutcome {
                exit_record: None,
                live_frames_after_teardown: 0,
            });
        }

        match server.recv_command_timeout(MAX_MONITOR_SLICE) {
            Ok(None) => continue,
            Ok(Some(ControlCommand::StartColdBoot(req))) => {
                match start_sandbox_from_blob_dir(args, &req, &nic, &mut launcher) {
                    Ok(sandbox) => break (StartIdentity::from(&req), sandbox),
                    Err(err) => {
                        eprintln!("rvisor-warden: cold boot failed: {err}");
                        notify_start_failed_bounded(&server, err.error_code(), &err.to_string());
                    }
                }
            }
            Ok(Some(ControlCommand::StartFromManifest(req))) => {
                let cancelled = || {
                    host_signals.is_triggered()
                        || server.terminate_requested()
                        || server.lease_fence().is_some_and(|f| f.is_expired())
                };
                match start_sandbox_from_manifest(args, &req, &nic, &server, &cancelled) {
                    Ok(Some(sandbox)) => break (StartIdentity::from(&req), sandbox),
                    Ok(None) => continue,
                    Err(err) => report_manifest_start_failure(&server, &err, ""),
                }
            }
            Ok(Some(ControlCommand::Terminate(_))) => {
                // Terminated while Idle before any guest started: exit cleanly without
                // writing a fabricated zero-JobId exit journal.
                cleanup.shutdown_and_join();
                return Ok(ControlRunOutcome {
                    exit_record: None,
                    live_frames_after_teardown: 0,
                });
            }
            Ok(Some(ControlCommand::Exec {
                client_id,
                correlation_id,
                ..
            })) => {
                let _ = server.notify_exec_result(
                    client_id,
                    correlation_id,
                    RuntimeExecResult::Failed {
                        code: error_codes::INVALID_STATE,
                        message: "sandbox is not running".into(),
                    },
                );
            }
            Ok(Some(ControlCommand::Snapshot {
                client_id,
                correlation_id,
                ..
            })) => {
                let _ = server.notify_snapshot_result(
                    client_id,
                    correlation_id,
                    Err((error_codes::INVALID_STATE, "sandbox is not running".into())),
                );
            }
            Ok(Some(
                ControlCommand::NotifyMaintenance {
                    client_id,
                    correlation_id,
                    ..
                }
                | ControlCommand::ExecStart {
                    client_id,
                    correlation_id,
                    ..
                }
                | ControlCommand::ExecPoll {
                    client_id,
                    correlation_id,
                    ..
                }
                | ControlCommand::ExecOutput {
                    client_id,
                    correlation_id,
                    ..
                }
                | ControlCommand::ExecKill {
                    client_id,
                    correlation_id,
                    ..
                }
                | ControlCommand::ExecSubscribe {
                    client_id,
                    correlation_id,
                    ..
                }
                | ControlCommand::FsRequest {
                    client_id,
                    correlation_id,
                    ..
                }
                | ControlCommand::FsWriteChunk {
                    client_id,
                    correlation_id,
                    ..
                },
            )) => {
                let _ = server.reply_error(
                    client_id,
                    correlation_id,
                    error_codes::INVALID_STATE,
                    "sandbox is not running",
                );
            }
            Ok(Some(
                ControlCommand::ConsoleResize { .. }
                | ControlCommand::FsWriteAbort { .. }
                | ControlCommand::FsWatchClose { .. },
            )) => continue,
            Err(ControlError::Shutdown) => {
                cleanup.shutdown_and_join();
                return Ok(ControlRunOutcome {
                    exit_record: None,
                    live_frames_after_teardown: 0,
                });
            }
            Err(err) => {
                cleanup.shutdown_and_join();
                return Err(WardenError::Control(err));
            }
        }
    };

    // Spawn the guest completion watcher and install the control command waker BEFORE
    // advertising `Ready` so a thread-spawn failure never falsely reports `Ready` or
    // skips `ExitJournal`. Commands remain in `WardenControlServer`'s bounded queue
    // until this supervisor loop takes them directly via `try_recv_command`.
    let wake = Arc::new(SupervisorWake::default());

    let guest_done_rx = sandbox
        .take_completion_rx()
        .expect("fresh RunningSandbox owns completion receiver");
    let guest_wake = Arc::clone(&wake);
    let ready_wake = Arc::downgrade(&wake);
    match thread::Builder::new()
        .name("warden-guest-watch".into())
        .spawn(move || {
            let comp = guest_done_rx.recv().unwrap_or(SandboxCompletion {
                result: Err(rvisor_kernel_sys::RunLoopError::Platform(
                    rvisor_kernel_core::PlatformError::Backend(-1),
                )),
                stats: None,
                live_frames_after_teardown: 0,
                root_export: None,
                volume_sync_error: None,
            });
            guest_wake.notify_guest_done(comp);
        }) {
        Ok(h) => cleanup.guest_bridge = Some(h),
        Err(err) => {
            let _ = sandbox.send_sigkill();
            drop(sandbox);
            notify_start_failed_bounded(
                &server,
                error_codes::INTERNAL_ERROR,
                &format!("failed to spawn guest watch thread: {err}"),
            );
            cleanup.shutdown_and_join();
            return Err(WardenError::ThreadSpawn(err));
        }
    }

    let cmd_wake = Arc::clone(&wake);
    server.set_command_waker(Some(Arc::new(move || cmd_wake.notify_command())));

    // Phase 2: Transition control server to `Running` and reply `Ready` BEFORE
    // polling guest completion or installing the readiness sink so `Ready` can
    // never be overtaken by `GuestReady` or `Exited`.
    if let Err(err) = server.notify_ready() {
        let _ = sandbox.send_sigkill();
        drop(sandbox);
        cleanup.shutdown_and_join();
        return Err(WardenError::Control(err));
    }

    let mut guest_ready_sent = false;
    let ready_sink = Arc::new(ControlReadySink { wake: ready_wake });
    if sandbox.guestfs().set_ready_sink(Some(ready_sink)) {
        sandbox.guestfs().set_ready_sink(None);
        guest_ready_sent = true;
        let _ = server.notify_guest_ready();
    }

    // Phase 3: Supervise the running guest directly on `WardenControlServer`'s
    // command queue and `SupervisorWake`, driven by guest completion, incoming
    // control commands, `Terminate` grace deadlines, dynamic `LeaseFence`
    // monitoring, and host termination signals.
    let mut term_state = TerminationState::default();
    let mut execs = Vec::new();
    let mut wave3_state = Wave3ControlState::new();
    let mut snapshots = SnapshotRunner {
        server: server.handle(),
        blob_dir: args.blob_dir.clone(),
        identity: start_req,
        snapshotter: sandbox.live_snapshotter(),
        executor: sandbox.executor.clone(),
        gpus: args.gpus.clone(),
        installed_gpus: sandbox.installed_gpus_weak(),
        gpu_probe_override: runtime_options.gpu_active_context_probe.clone(),
        ending: Arc::clone(&term_state.ending),
        wake: Arc::clone(&wake),
        console_output: sandbox.console_output(),
        busy: Arc::new(AtomicBool::new(false)),
        thread: None,
    };
    let mut sandbox_opt = Some(sandbox);
    let mut lease_expired = false;
    let mut host_signal_forwarded = false;

    let completion = loop {
        // Take pending guest/internal events and clear `command_ready` BEFORE
        // polling `server.try_recv_command` so no wakeup is lost.
        let events = wake.take_events();
        if events.forced_terminate
            && let Some(sb) = sandbox_opt.as_ref()
        {
            term_state.apply_terminate(sb, 0);
        }
        if events.guest_ready
            && let Some(sb) = sandbox_opt.as_ref()
        {
            on_guest_ready(&server, sb, &term_state, &mut guest_ready_sent);
        }
        if let Some(comp) = events.guest_done {
            break comp;
        }

        // Drain any already-queued control commands directly from `server`.
        let mut server_shutdown = false;
        loop {
            match server.try_recv_command() {
                Ok(Some(cmd)) => {
                    if let Some(sb) = sandbox_opt.as_ref() {
                        on_running_command(
                            cmd,
                            sb,
                            &mut term_state,
                            &mut snapshots,
                            &mut execs,
                            &mut wave3_state,
                            &hooks,
                        );
                    }
                }
                Ok(None) => break,
                Err(ControlError::Shutdown) => {
                    server_shutdown = true;
                    break;
                }
                Err(_) => break,
            }
        }
        while !server_shutdown {
            match server.try_recv_fs_diff() {
                Ok(Some(cmd)) => {
                    if let Some(sb) = sandbox_opt.as_ref() {
                        crate::fs_diff::handle_wave4_fs_diff_command(cmd, sb);
                    }
                }
                Ok(None) => break,
                Err(ControlError::Shutdown) => {
                    server_shutdown = true;
                    break;
                }
                Err(_) => break,
            }
        }
        if server_shutdown {
            break SandboxCompletion {
                result: Err(rvisor_kernel_sys::RunLoopError::Platform(
                    rvisor_kernel_core::PlatformError::Backend(-1),
                )),
                stats: None,
                live_frames_after_teardown: 0,
                root_export: None,
                volume_sync_error: None,
            };
        }

        // Drain queued in-place rollback requests (`#3163`).
        let mut rollback_fatal: Option<SandboxCompletion> = None;
        while let Ok(Some(pending)) = server.try_recv_rollback() {
            if let Some(fatal) = handle_in_place_rollback(
                pending,
                args,
                start_req,
                &server,
                &mut sandbox_opt,
                &mut cleanup,
                &wake,
                &host_signals,
                &term_state,
                lease_expired,
                &mut snapshots,
                &mut execs,
                &mut wave3_state,
                &mut guest_ready_sent,
                runtime_options.gpu_rollback_hook.as_ref(),
            ) {
                rollback_fatal = Some(fatal);
                break;
            }
        }
        if let Some(comp) = rollback_fatal {
            break comp;
        }

        // Re-check guest completion BEFORE sampling the lease fence so a guest
        // that already finished `exit_group(0)` while commands were draining is
        // never misclassified as lease-expired.
        if let Some((forced, comp)) = wake.take_completion() {
            if forced && let Some(sb) = sandbox_opt.as_ref() {
                term_state.apply_terminate(sb, 0);
            }
            break comp;
        }

        // Check dynamic monotonic lease fence (re-read every tick so `RenewLease`
        // extensions are respected immediately). Skip if already force-killed by
        // `Terminate` so a concurrent lease tick does not overwrite `Killed(9)`.
        if !lease_expired
            && !term_state.forced_kill
            && let Some(fence) = server.lease_fence()
            && fence.is_expired()
        {
            lease_expired = true;
            term_state.ending.request();
            if let Some(sb) = sandbox_opt.as_ref() {
                sb.guestfs().set_ready_sink(None);
                term_state.forced_kill = true;
                sb.discard_console_output();
                let _ = sb.send_sigkill();
            }
        }

        // Check host SIGTERM/SIGINT forwarded to the warden process itself.
        if !host_signal_forwarded && host_signals.is_triggered() {
            host_signal_forwarded = true;
            if let Some(sb) = sandbox_opt.as_ref() {
                term_state.apply_terminate(sb, HOST_SIGNAL_GRACE_MS);
            }
        }

        // Check monotonic grace-period expiration for `Terminate { grace_ms }`.
        if let Some(sb) = sandbox_opt.as_ref() {
            term_state.enforce_deadline(sb);
        }

        let active_fence = if lease_expired || term_state.forced_kill {
            None
        } else {
            server.lease_fence()
        };
        let wait = compute_next_wait(&term_state, active_fence);
        wake.wait_timeout(wait);
    };

    hooks.on_leaving_loop();

    // Stop admitting new `Exec`/`Snapshot`/`Fs` commands, then drain and answer every
    // command admitted before `close_admission` strictly BEFORE `notify_exited`.
    server.close_admission();
    drain_admitted_commands_on_exit(&server);
    wave3_state.shutdown();

    // Ensure the guest runner and helper threads have fully joined (stub processes
    // and extents were already reaped/released inside the runner before sending
    // `SandboxCompletion`).
    snapshots.join();
    for exec in execs {
        let _ = exec.join();
    }
    if let Some(sandbox) = sandbox_opt {
        sandbox.finish_after_completion();
    }
    if let Some(h) = cleanup.guest_bridge.take() {
        let _ = h.join();
    }

    if let Err(err) = &completion.result {
        eprintln!("rvisor-warden: guest run loop error: {err}");
    }

    // Build exact ExitRecord.
    let record = build_exit_record(
        &start_req,
        &completion,
        term_state.forced_kill,
        lease_expired,
        term_state.ending.moved(),
    );

    // Write `--export-root` atomically BEFORE persisting `--exit-journal` or
    // broadcasting `Exited`, so any observer of either can read the exported id.
    if let Some(ref path) = args.export_root {
        match completion.root_export {
            Some(Ok(image_id)) => {
                if let Err(err) = crate::rootfs::write_export_id_atomic(path, &image_id) {
                    eprintln!(
                        "rvisor-warden: failed to write root export {}: {err}",
                        path.display()
                    );
                }
            }
            Some(Err(ref err)) => {
                eprintln!("rvisor-warden: failed to export root filesystem: {err}");
            }
            None => {}
        }
    }

    // Atomically persist exit journal BEFORE emitting `Exited` so any client or
    // restarting worker inspecting `--exit-journal` upon seeing `Exited` never
    // races the rename.
    if let Some(parent) = args.exit_journal.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    let journal_res = ExitJournal::write_atomic(&args.exit_journal, &record);
    if let Err(ref err) = journal_res {
        eprintln!(
            "rvisor-warden: failed to write exit journal {}: {err}",
            args.exit_journal.display()
        );
    }

    hooks.on_before_notify_exited();

    // Broadcast `RuntimeControlMessage::Exited` to all connected clients.
    let _ = server.notify_exited(record);

    // Wait briefly for connected clients to read `Exited` and disconnect (capped
    // so an open client socket never delays warden shutdown).
    let flush_deadline = Instant::now() + EXITED_FLUSH_WAIT;
    while server.connected_clients() > 0 && Instant::now() < flush_deadline {
        thread::sleep(EXITED_FLUSH_POLL);
    }

    // Shut down control server (closes sockets, joins accept/client threads,
    // disconnects `cmd_rx` so `cmd_bridge` wakes immediately, and unlinks socket).
    cleanup.shutdown_and_join();

    journal_res?;

    Ok(ControlRunOutcome {
        exit_record: Some(record),
        live_frames_after_teardown: completion.live_frames_after_teardown,
    })
}

fn notify_start_failed_bounded(server: &WardenControlServer, code: i32, message: &str) {
    let bounded = truncate_wire_error(message, MAX_WIRE_ERROR_BYTES);
    if server.notify_start_failed(code, bounded).is_err() {
        let _ = server.notify_start_failed(code, "cold boot failed");
    }
}

fn truncate_wire_error(msg: &str, max_bytes: usize) -> String {
    if msg.len() <= max_bytes {
        return msg.to_owned();
    }
    let suffix = "...";
    let mut end = max_bytes.saturating_sub(suffix.len());
    while end > 0 && !msg.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + suffix.len());
    out.push_str(&msg[..end]);
    out.push_str(suffix);
    out
}

fn format_gpu_resume_failure(msg: String, fatal_error: Option<&str>) -> WardenError {
    match fatal_error {
        Some(fatal) => WardenError::Gpu(format!("{msg}; kernel fatal_error={fatal}")),
        None => WardenError::Gpu(msg),
    }
}

fn report_manifest_start_failure(server: &WardenControlServer, err: &WardenError, timing: &str) {
    // Whoever reads stderr when the error arrives finds the timing lines there.
    if !timing.is_empty() {
        write_restore_diagnostic(timing.to_owned());
    }
    notify_start_failed_bounded(server, err.error_code(), &err.to_string());
    write_restore_diagnostic(format!(
        "rvisor-warden: start from manifest failed: {err}\n"
    ));
}

fn write_restore_diagnostic(message: String) {
    type Diagnostic = (String, mpsc::Sender<()>);
    static WRITER: Mutex<Option<mpsc::SyncSender<Diagnostic>>> = Mutex::new(None);
    let (done, written) = mpsc::channel();
    {
        let mut writer = WRITER.lock().unwrap_or_else(|e| e.into_inner());
        if writer.is_none() {
            let (tx, rx) = mpsc::sync_channel::<Diagnostic>(16);
            let worker = thread::Builder::new()
                .name("restore-diagnostics".into())
                .spawn(move || {
                    for (message, done) in rx {
                        let _ = std::io::stderr().write_all(message.as_bytes());
                        let _ = done.send(());
                    }
                });
            if worker.is_err() {
                return;
            }
            *writer = Some(tx);
        }
        if writer.as_ref().unwrap().try_send((message, done)).is_err() {
            return;
        }
    }
    let _ = written.recv_timeout(Duration::from_millis(200));
}

fn exit_restore_teardown(message: String) {
    write_restore_diagnostic(message);
    std::process::exit(1);
}

fn start_sandbox_from_manifest(
    args: &ControlSocketArgs,
    req: &RuntimeStartFromManifest,
    nic: &Option<NicSource>,
    server: &WardenControlServer,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<RunningSandbox>, WardenError> {
    if server.lease_fence().is_some_and(|f| f.is_expired()) {
        return Err(WardenError::Internal(
            "lease fence expired before restore".into(),
        ));
    }
    let base_store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&args.blob_dir)?);
    let store = crate::rootfs::layer_export_store(base_store, args.export_blob_dir.as_deref())?;
    let manifest = SnapshotManifest::load(store.as_ref(), &req.manifest)?;
    check_minimum_warden_build(u64::from(manifest.min_build), WARDEN_BINARY_VERSION)?;
    if req.mode == SpawnMode::Clone
        && (!manifest.volume_mounts.is_empty() || !args.volumes.is_empty())
    {
        return Err(WardenError::Snapshot(SnapshotError::InvalidArgument(
            "cloning a sandbox with mounted shared volumes is not supported".into(),
        )));
    }
    crate::volume::check_volume_mounts_match(&manifest.volume_mounts, &args.volumes)
        .map_err(|msg| WardenError::Snapshot(SnapshotError::InvalidArgument(msg)))?;
    let volume_pager = if !manifest.volume_mounts.is_empty() || !args.buckets.is_empty() {
        let Some(ref socket) = args.pager_socket else {
            return Err(WardenError::Volume(
                "--volume/--bucket requires --pager-socket".into(),
            ));
        };
        Some(connect_volume_pager(req.job_id, socket)?)
    } else {
        None
    };
    let gpu_remapping = crate::gpu_snapshot::validate_gpu_manifest_for_restore(
        &manifest,
        args.gpus.as_ref(),
        store.as_ref(),
    )?
    .map(|(_, remapping)| remapping);
    let invalid = |msg: &str| WardenError::Snapshot(SnapshotError::InvalidManifest(msg.into()));
    let mut options = match req.mode {
        SpawnMode::Resume if manifest.job_id == req.job_id => {
            RestoreOptions::resume(SNAPSHOT_BUILD)
        }
        SpawnMode::Clone if manifest.job_id != req.job_id => {
            RestoreOptions::clone_sandbox(SNAPSHOT_BUILD, req.job_id, None)
        }
        SpawnMode::Resume => return Err(invalid("resume must keep the manifest's job id")),
        SpawnMode::Clone => return Err(invalid("clone must name a new job id")),
    };
    if gpu_remapping.is_some() {
        // Dense multi-GiB GPU checkpoint restore: fetch and fault-around in 2 MiB (512-page)
        // guest-aligned units to cut page-in/mmap RPCs ~5-6x and align 1:1 with 2 MiB backing
        // slabs (#2885).
        options.fetch_unit_pages = 512;
        options.blob_aligned_fetch = false;
    }
    let fs = SandboxFsConfig {
        nic: nic.clone(),
        data_socket: args.data_socket.clone(),
        data_worker_socket: args.data_worker_socket.clone(),
        data_namespace: args.data_namespace.clone(),
        guest_cgroup_dir: HostCgroupBridge::discover_guest_dir(args.guest_cgroup.as_deref()),
        gpus: args.gpus.clone(),
        volume_mounts: args.volumes.clone(),
        bucket_mounts: args.buckets.clone(),
        volume_pager,
        volume_placement_epoch: req.epoch,
        defer_restore_event: gpu_remapping.is_some(),
        ..SandboxFsConfig::default()
    };
    let (mut sandbox, _info) = RunningSandbox::restore_on_backend_with_fs(
        args.platform,
        &store,
        &req.manifest,
        options,
        fs,
    )?;
    if let Some(ref remapping) = gpu_remapping {
        let before = sandbox.backing_stats();
        let resume_start = Instant::now();
        let progress_value = |s: rvisor_warden_snapshot::BackingStatsSnapshot| {
            s.page_in_calls
                .wrapping_add(s.pages_faulted)
                .wrapping_add(s.blob_reads)
                .wrapping_add(s.bytes_read)
                .wrapping_add(s.zero_faults)
                .wrapping_add(s.warm_cache_hits)
        };
        let previous = Cell::new(progress_value(before));
        let last_change = Cell::new(resume_start);
        let longest_gap = Cell::new(Duration::ZERO);
        let progress = || {
            let value = progress_value(sandbox.backing_stats());
            if value != previous.replace(value) {
                let now = Instant::now();
                longest_gap.set(longest_gap.get().max(now - last_change.replace(now)));
            }
            value
        };
        let resumed = crate::gpu_snapshot::run_gpu_checkpoint_resume_watched(
            &sandbox.executor,
            remapping,
            &ExecWatch {
                progress: &progress,
                cancelled,
            },
            args.gpu_resume_stall_ms,
        );
        let end = Instant::now();
        let longest_gap = longest_gap.get().max(end - last_change.get());
        let after = sandbox.backing_stats();
        let fatal_error = if resumed.is_err() {
            sandbox.fatal_error()
        } else {
            None
        };
        let fatal_suffix = fatal_error
            .as_deref()
            .map(|f| format!(" fatal_error={f}"))
            .unwrap_or_default();
        let timing = format!(
            concat!(
                "rvisor-warden: GPU checkpoint resume {} {} ms\n",
                "rvisor-warden: GPU checkpoint resume read: backend={:?} page_in_calls={} pages_faulted={} blob_reads={} bytes_read={} zero_faults={} warm_cache_hits={} longest_gap_ms={}{}\n"
            ),
            if resumed.is_ok() {
                "took"
            } else {
                "failed after"
            },
            (end - resume_start).as_millis(),
            args.platform,
            after.page_in_calls - before.page_in_calls,
            after.pages_faulted - before.pages_faulted,
            after.blob_reads - before.blob_reads,
            after.bytes_read - before.bytes_read,
            after.zero_faults - before.zero_faults,
            after.warm_cache_hits - before.warm_cache_hits,
            longest_gap.as_millis(),
            fatal_suffix,
        );
        if let Err(msg) = resumed {
            let err = &format_gpu_resume_failure(msg, fatal_error.as_deref());
            watch_restore_teardown(
                KILL_REAP_WAIT,
                SNAPSHOT_TEARDOWN_TIMEOUT,
                || report_manifest_start_failure(server, err, &timing),
                exit_restore_teardown,
                || {
                    let _ = sandbox.send_sigkill();
                    drop(sandbox);
                },
            );
            return Ok(None);
        }
        sandbox.fire_pending_restore_event();
        write_restore_diagnostic(timing);
    }
    Ok(Some(sandbox))
}

fn watch_restore_teardown(
    reap_wait: Duration,
    teardown_timeout: Duration,
    report: impl Fn() + Sync,
    fail: impl Fn(String) + Sync,
    teardown: impl FnOnce(),
) {
    thread::scope(|scope| {
        let (done, completion) = mpsc::channel::<()>();
        let report = &report;
        let fail = &fail;
        let watch = thread::Builder::new().name("warden-restore-teardown".into());
        if let Err(spawn_err) = watch.spawn_scoped(scope, move || {
            // Give ordinary teardown time to reap the stubs before reporting failure.
            let _ = completion.recv_timeout(reap_wait);
            report();
            if completion.recv_timeout(teardown_timeout) == Err(mpsc::RecvTimeoutError::Timeout) {
                fail(format!("rvisor-warden: GPU restore teardown still blocked {teardown_timeout:?} after start failure\n"));
            }
        }) {
            report();
            fail(format!("rvisor-warden: cannot supervise GPU restore teardown: {spawn_err}\n"));
            return;
        }
        teardown();
        drop(done);
    });
}

fn start_sandbox_from_blob_dir<F>(
    args: &ControlSocketArgs,
    req: &RuntimeStartColdBoot,
    nic: &Option<NicSource>,
    launcher: &mut F,
) -> Result<RunningSandbox, WardenError>
where
    F: FnMut(ResolvedColdBoot, SandboxFsConfig) -> Result<RunningSandbox, WardenError>,
{
    let pager = args
        .pager_socket
        .as_deref()
        .map(|socket| connect_volume_pager(req.job_id, socket))
        .transpose()?;
    let base_store: Arc<dyn BlobStore> = match &pager {
        Some(pager) => pager.clone(),
        None => Arc::new(LocalDirStore::open(&args.blob_dir)?),
    };
    let store = crate::rootfs::layer_export_store(base_store, args.export_blob_dir.as_deref())?;
    let (boot, options) =
        resolve_cold_boot_from_store(&store, &req.spec_blob, args.net_policy_enforced)?;
    if !args.volumes.is_empty() && !options.volume_mounts.is_empty() {
        return Err(WardenError::Cli(
            "the cold-boot spec sets `volume_mounts`, which cannot be combined with `--volume`"
                .into(),
        ));
    }
    if options.export_root && !args.volumes.is_empty() {
        return Err(WardenError::Cli(
            "the cold-boot spec asks for a root export, which cannot be combined with `--volume`"
                .into(),
        ));
    }
    if options.export_root && !args.buckets.is_empty() {
        return Err(WardenError::Cli(
            "the cold-boot spec asks for a root export, which cannot be combined with `--bucket`"
                .into(),
        ));
    }
    if options.export_root && !options.volume_mounts.is_empty() {
        return Err(WardenError::Cli(
            "the cold-boot spec asks for a root export, which cannot be combined with `volume_mounts`"
                .into(),
        ));
    }
    if !options.volume_mounts.is_empty()
        && args.export_root.is_some()
        && !args.export_root_from_job_dir
    {
        return Err(WardenError::Cli(
            "`--export-root` cannot be combined with cold-boot spec `volume_mounts`".into(),
        ));
    }
    if options.export_root && args.export_root.is_none() {
        return Err(WardenError::Cli(
            "the cold-boot spec asks for a root export; start the warden with `--job-dir` or `--export-root <file>`"
                .into(),
        ));
    }
    let volume_mounts = if !options.volume_mounts.is_empty() {
        options.volume_mounts
    } else {
        args.volumes.clone()
    };
    if !args.buckets.is_empty() {
        crate::bucket::validate_bucket_mount_specs(&args.buckets, &volume_mounts)
            .map_err(WardenError::Cli)?;
    }
    let volume_pager = if volume_mounts.is_empty() && args.buckets.is_empty() {
        None
    } else {
        Some(pager.ok_or_else(|| {
            WardenError::Volume(
                "mounting shared volumes or cloud buckets requires `--pager-socket <path>`".into(),
            )
        })?)
    };
    let fs = SandboxFsConfig {
        nic: nic.clone(),
        data_socket: args.data_socket.clone(),
        data_worker_socket: args.data_worker_socket.clone(),
        data_namespace: args.data_namespace.clone(),
        guest_cgroup_dir: HostCgroupBridge::discover_guest_dir(args.guest_cgroup.as_deref()),
        export_root_at_exit: options.export_root,
        cwd: options.cwd,
        user: options.user,
        volume_mounts,
        bucket_mounts: args.buckets.clone(),
        volume_pager,
        volume_placement_epoch: req.epoch,
        ..SandboxFsConfig::for_job(req.job_id).with_tty(boot.tty)
    };
    launcher(boot, fs)
}

/// Identity of the started sandbox, stamped on its [`ExitRecord`].
#[derive(Copy, Clone)]
struct StartIdentity {
    job_id: JobId,
    worker_id: WorkerId,
    attempt: Attempt,
    epoch: PlacementEpoch,
}

impl From<&RuntimeStartColdBoot> for StartIdentity {
    fn from(s: &RuntimeStartColdBoot) -> Self {
        Self {
            job_id: s.job_id,
            worker_id: s.worker_id,
            attempt: s.attempt,
            epoch: s.epoch,
        }
    }
}

impl From<&RuntimeStartFromManifest> for StartIdentity {
    fn from(s: &RuntimeStartFromManifest) -> Self {
        Self {
            job_id: s.job_id,
            worker_id: s.worker_id,
            attempt: s.attempt,
            epoch: s.epoch,
        }
    }
}

fn drain_admitted_commands_on_exit(server: &WardenControlServer) {
    while let Ok(Some(cmd)) = server.try_recv_fs_diff() {
        cmd.reply(Err((
            -Errno::ESRCH.raw(),
            "sandbox has already exited".into(),
        )));
    }
    while let Ok(Some(cmd)) = server.try_recv_command() {
        match cmd {
            ControlCommand::Exec {
                client_id,
                correlation_id,
                ..
            } => {
                let _ = server.notify_exec_result(
                    client_id,
                    correlation_id,
                    RuntimeExecResult::Failed {
                        code: -Errno::ESRCH.raw(),
                        message: "sandbox has already exited".into(),
                    },
                );
            }
            ControlCommand::Snapshot {
                client_id,
                correlation_id,
                ..
            } => {
                let _ = server.notify_snapshot_result(
                    client_id,
                    correlation_id,
                    Err(wire_error(&WardenError::SandboxExited)),
                );
            }
            ControlCommand::NotifyMaintenance {
                client_id,
                correlation_id,
                ..
            }
            | ControlCommand::ExecStart {
                client_id,
                correlation_id,
                ..
            }
            | ControlCommand::ExecPoll {
                client_id,
                correlation_id,
                ..
            }
            | ControlCommand::ExecOutput {
                client_id,
                correlation_id,
                ..
            }
            | ControlCommand::ExecKill {
                client_id,
                correlation_id,
                ..
            }
            | ControlCommand::ExecSubscribe {
                client_id,
                correlation_id,
                ..
            }
            | ControlCommand::FsRequest {
                client_id,
                correlation_id,
                ..
            }
            | ControlCommand::FsWriteChunk {
                client_id,
                correlation_id,
                ..
            } => {
                let _ = server.reply_error(
                    client_id,
                    correlation_id,
                    -Errno::ESRCH.raw(),
                    "sandbox has already exited",
                );
            }
            ControlCommand::Terminate(_)
            | ControlCommand::ConsoleResize { .. }
            | ControlCommand::StartColdBoot(_)
            | ControlCommand::StartFromManifest(_)
            | ControlCommand::FsWriteAbort { .. }
            | ControlCommand::FsWatchClose { .. } => {}
        }
    }
    while let Ok(Some(pending)) = server.try_recv_rollback() {
        pending.respond(Err((
            -Errno::ESRCH.raw(),
            "sandbox has already exited".into(),
        )));
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_in_place_rollback(
    pending: PendingRollback,
    args: &ControlSocketArgs,
    identity: StartIdentity,
    server: &WardenControlServer,
    sandbox_opt: &mut Option<RunningSandbox>,
    cleanup: &mut ControlCleanupGuard,
    wake: &Arc<SupervisorWake>,
    host_signals: &HostStopSignals,
    term_state: &TerminationState,
    lease_expired: bool,
    snapshots: &mut SnapshotRunner,
    execs: &mut Vec<thread::JoinHandle<()>>,
    wave3_state: &mut Wave3ControlState,
    guest_ready_sent: &mut bool,
    gpu_hook: &dyn GpuRollbackHook,
) -> Option<SandboxCompletion> {
    if term_state.ending.is_ending() || term_state.forced_kill || lease_expired {
        pending.respond(Err((-Errno::ESRCH.raw(), "sandbox is terminating".into())));
        return None;
    }
    if snapshots.busy.swap(true, Ordering::AcqRel) {
        pending.respond(Err((
            error_codes::SNAPSHOT_FAILED,
            "snapshot or rollback already in progress".into(),
        )));
        return None;
    }

    // 1. Pre-validate target snapshot manifest BEFORE touching the running guest.
    let prepared = match crate::rollback::prepare_in_place_rollback(
        args,
        identity.job_id,
        identity.epoch,
        pending.request,
        SNAPSHOT_BUILD,
    ) {
        Ok(p) => p,
        Err(err) => {
            snapshots.busy.store(false, Ordering::Release);
            pending.respond(Err(wire_error(&err)));
            return None;
        }
    };

    // 2. Run GPU pre-rollback hook before tearing down the prior guest.
    let installed_gpus = snapshots.installed_gpus.as_ref().and_then(Weak::upgrade);
    if let Err(err) = gpu_hook.before_rollback(installed_gpus.as_deref()) {
        drop(installed_gpus);
        snapshots.busy.store(false, Ordering::Release);
        pending.respond(Err(wire_error(&err)));
        return None;
    }
    drop(installed_gpus);

    // 3. Quiesce and tear down Wave 3 streams/watches, in-flight snapshots, and
    //    the prior guest (preserving `--nic-socket` switch connectivity), then join
    //    in-flight `Exec` threads once SIGKILL has woken/terminated their guest tasks.
    let Some(old_sandbox) = sandbox_opt.take() else {
        snapshots.busy.store(false, Ordering::Release);
        pending.respond(Err((
            error_codes::INVALID_STATE,
            "sandbox is no longer live".into(),
        )));
        return None;
    };
    wave3_state.reset_for_rollback();
    snapshots.join();
    let teardown = old_sandbox.teardown_for_rollback();
    for exec in execs.drain(..) {
        let _ = exec.join();
    }
    if let Some(h) = cleanup.guest_bridge.take() {
        let _ = h.join();
    }
    wake.clear_for_rollback();

    if args.nic_socket.is_some() && teardown.preserved_nic.is_none() {
        snapshots.busy.store(false, Ordering::Release);
        pending.respond(Err((
            error_codes::INTERNAL_ERROR,
            "cannot complete in-place rollback: prior guest exited before switch NIC could be preserved".into(),
        )));
        return Some(SandboxCompletion {
            result: Err(rvisor_kernel_sys::RunLoopError::Platform(
                rvisor_kernel_core::PlatformError::Backend(-1),
            )),
            stats: None,
            live_frames_after_teardown: teardown.live_frames_after_teardown,
            root_export: None,
            volume_sync_error: None,
        });
    }

    // 4. Restore the target snapshot under the exact same job_id, control socket, and NIC.
    let cancelled = || {
        host_signals.is_triggered()
            || server.terminate_requested()
            || server.lease_fence().is_some_and(|f| f.is_expired())
    };
    let (new_sandbox, info, restored_gpu) = match crate::rollback::restore_prepared_rollback(
        args,
        prepared,
        teardown.preserved_nic,
        identity.epoch,
        gpu_hook,
        &cancelled,
    ) {
        Ok(res) => res,
        Err(err) => {
            snapshots.busy.store(false, Ordering::Release);
            pending.respond(Err(wire_error(&err)));
            return Some(SandboxCompletion {
                result: Err(rvisor_kernel_sys::RunLoopError::Platform(
                    rvisor_kernel_core::PlatformError::Backend(-1),
                )),
                stats: None,
                live_frames_after_teardown: teardown.live_frames_after_teardown,
                root_export: None,
                volume_sync_error: None,
            });
        }
    };

    // 5. Re-attach guest completion watcher, guest readiness sink, and snapshot runner.
    let mut new_sandbox = new_sandbox;
    let guest_done_rx = new_sandbox
        .take_completion_rx()
        .expect("fresh restored RunningSandbox owns completion receiver");
    let guest_wake = Arc::clone(wake);
    match thread::Builder::new()
        .name("warden-guest-watch".into())
        .spawn(move || {
            let comp = guest_done_rx.recv().unwrap_or(SandboxCompletion {
                result: Err(rvisor_kernel_sys::RunLoopError::Platform(
                    rvisor_kernel_core::PlatformError::Backend(-1),
                )),
                stats: None,
                live_frames_after_teardown: 0,
                root_export: None,
                volume_sync_error: None,
            });
            guest_wake.notify_guest_done(comp);
        }) {
        Ok(h) => cleanup.guest_bridge = Some(h),
        Err(err) => {
            let _ = new_sandbox.send_sigkill();
            drop(new_sandbox);
            snapshots.busy.store(false, Ordering::Release);
            pending.respond(Err((
                error_codes::INTERNAL_ERROR,
                format!("failed to spawn guest watch thread after rollback: {err}"),
            )));
            return Some(SandboxCompletion {
                result: Err(rvisor_kernel_sys::RunLoopError::Platform(
                    rvisor_kernel_core::PlatformError::Backend(-1),
                )),
                stats: None,
                live_frames_after_teardown: teardown.live_frames_after_teardown,
                root_export: None,
                volume_sync_error: None,
            });
        }
    }

    server.reset_guest_ready_for_rollback();
    *guest_ready_sent = false;
    let ready_sink = Arc::new(ControlReadySink {
        wake: Arc::downgrade(wake),
    });
    if new_sandbox.guestfs().set_ready_sink(Some(ready_sink)) {
        new_sandbox.guestfs().set_ready_sink(None);
        *guest_ready_sent = true;
        let _ = server.notify_guest_ready();
    }

    snapshots.replace_sandbox(&new_sandbox);
    *sandbox_opt = Some(new_sandbox);
    snapshots.busy.store(false, Ordering::Release);

    pending.respond(Ok(RollbackCommitted {
        manifest: info.manifest_id,
        effective_job_id: info.effective_job_id,
        sandbox_epoch: info.sandbox_epoch,
        restored_gpu,
        prior_live_frames_after_teardown: teardown.live_frames_after_teardown,
    }));
    None
}

fn on_running_command(
    cmd: ControlCommand,
    sandbox: &RunningSandbox,
    term_state: &mut TerminationState,
    snapshots: &mut SnapshotRunner,
    execs: &mut Vec<thread::JoinHandle<()>>,
    wave3_state: &mut Wave3ControlState,
    hooks: &ControlTestHooks,
) {
    match cmd {
        ControlCommand::Terminate(RuntimeTerminate { grace_ms }) => {
            term_state.apply_terminate(sandbox, grace_ms);
        }
        ControlCommand::Exec {
            request,
            admitted_at,
            client_id,
            correlation_id,
        } => {
            execs.retain(|task| !task.is_finished());
            let server = snapshots.server.clone();
            let fail = |code, message: &str| {
                let _ = snapshots.server.notify_exec_result(
                    client_id,
                    correlation_id,
                    RuntimeExecResult::Failed {
                        code,
                        message: message.into(),
                    },
                );
            };
            if execs.len() >= 16 {
                fail(-16, "too many concurrent sandbox execs");
                return;
            }
            let executor = sandbox.executor.clone();
            match thread::Builder::new()
                .name("warden-exec".into())
                .spawn(move || {
                    let result = executor.exec_at(request, admitted_at, None);
                    let _ = server.notify_exec_result(client_id, correlation_id, result);
                }) {
                Ok(thread) => execs.push(thread),
                Err(_) => fail(-16, "could not start sandbox exec"),
            }
        }
        ControlCommand::Snapshot {
            request,
            client_id,
            correlation_id,
        } => snapshots.start(request, client_id, correlation_id),
        ControlCommand::ConsoleResize { rows, cols } => {
            if rows > 0 && cols > 0 {
                sandbox.resize_tty(TtySize { rows, cols });
                hooks.on_console_resize();
            }
        }
        ControlCommand::NotifyMaintenance {
            notice,
            client_id,
            correlation_id,
        } => control_wave3::maintenance::handle_notify_maintenance(
            sandbox,
            &snapshots.server,
            notice,
            client_id,
            correlation_id,
        ),
        ControlCommand::ExecStart {
            request,
            admitted_at: _,
            client_id,
            correlation_id,
        } => control_wave3::exec::handle_exec_start(
            sandbox,
            &snapshots.server,
            wave3_state,
            request,
            client_id,
            correlation_id,
        ),
        ControlCommand::ExecPoll {
            exec_id,
            client_id,
            correlation_id,
        } => control_wave3::exec::handle_exec_poll(
            sandbox,
            &snapshots.server,
            exec_id,
            client_id,
            correlation_id,
        ),
        ControlCommand::ExecOutput {
            exec_id,
            stdout_offset,
            stderr_offset,
            max_bytes,
            client_id,
            correlation_id,
        } => control_wave3::exec::handle_exec_output(
            sandbox,
            &snapshots.server,
            exec_id,
            stdout_offset,
            stderr_offset,
            max_bytes,
            control_wave3::ClientReply {
                client_id,
                correlation_id,
            },
        ),
        ControlCommand::ExecKill {
            exec_id,
            signo,
            client_id,
            correlation_id,
        } => control_wave3::exec::handle_exec_kill(
            sandbox,
            &snapshots.server,
            exec_id,
            signo,
            client_id,
            correlation_id,
        ),
        ControlCommand::ExecSubscribe {
            exec_id,
            stdout_offset,
            stderr_offset,
            client_id,
            correlation_id,
        } => control_wave3::exec::handle_exec_subscribe(
            sandbox,
            &snapshots.server,
            wave3_state,
            exec_id,
            stdout_offset,
            stderr_offset,
            control_wave3::ClientReply {
                client_id,
                correlation_id,
            },
        ),
        ControlCommand::FsRequest {
            request,
            client_id,
            correlation_id,
        } => control_wave3::fs::handle_fs_request(
            sandbox,
            &snapshots.server,
            wave3_state,
            request,
            client_id,
            correlation_id,
        ),
        ControlCommand::FsWriteChunk {
            stream_id,
            data,
            finish,
            client_id,
            correlation_id,
        } => control_wave3::fs::handle_fs_write_chunk(
            &snapshots.server,
            wave3_state,
            stream_id,
            data,
            finish,
            client_id,
            correlation_id,
        ),
        ControlCommand::FsWriteAbort {
            stream_id,
            client_id,
            correlation_id: _,
        } => control_wave3::fs::handle_fs_write_abort(wave3_state, stream_id, client_id),
        ControlCommand::FsWatchClose {
            watch_id,
            client_id,
            correlation_id: _,
        } => control_wave3::fs::handle_fs_watch_close(wave3_state, watch_id, client_id),
        ControlCommand::StartColdBoot(_) | ControlCommand::StartFromManifest(_) => {}
    }
}

/// Runs live snapshots one at a time, each on its own thread, so neither the
/// control accept loop nor the supervising loop ever waits on one.
struct SnapshotRunner {
    server: ControlHandle,
    blob_dir: PathBuf,
    identity: StartIdentity,
    snapshotter: LiveSnapshotter,
    executor: GuestExecutor,
    gpus: Option<SandboxGpus>,
    installed_gpus: Option<Weak<InstalledSandboxGpus>>,
    gpu_probe_override: Option<Arc<dyn GpuActiveContextProbe>>,
    ending: Arc<SandboxEnding>,
    wake: Arc<SupervisorWake>,
    console_output: Arc<ConsoleOutputPump>,
    busy: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl SnapshotRunner {
    fn replace_sandbox(&mut self, sandbox: &RunningSandbox) {
        self.snapshotter = sandbox.live_snapshotter();
        self.executor = sandbox.executor.clone();
        self.installed_gpus = sandbox.installed_gpus_weak();
        self.console_output = sandbox.console_output();
    }

    fn start(&mut self, request: RuntimeSnapshot, client_id: u64, correlation_id: u64) {
        let refusal: Option<(i32, String)> = if request.epoch != self.identity.epoch {
            Some((
                error_codes::SNAPSHOT_FAILED,
                "stale placement epoch".to_owned(),
            ))
        } else {
            let installed = self.installed_gpus.as_ref().and_then(Weak::upgrade);
            let probe: Option<&dyn GpuActiveContextProbe> = match self.gpu_probe_override.as_deref()
            {
                Some(custom) => Some(custom),
                None => installed
                    .as_deref()
                    .map(|g| g as &dyn GpuActiveContextProbe),
            };
            let checkpointable = installed
                .as_deref()
                .map(InstalledSandboxGpus::is_checkpointable);
            let check = validate_control_snapshot_request_with_probe(
                self.gpus.is_some() || self.gpu_probe_override.is_some(),
                probe,
                checkpointable,
                request.parts,
            );
            drop(installed);
            if let Err(err) = check {
                Some((err.error_code(), err.message().to_owned()))
            } else if self.busy.swap(true, Ordering::AcqRel) {
                Some((
                    error_codes::SNAPSHOT_FAILED,
                    "snapshot already in progress".to_owned(),
                ))
            } else {
                None
            }
        };
        if let Some((code, msg)) = refusal {
            let err = (code, truncate_wire_error(&msg, MAX_WIRE_ERROR_BYTES));
            let _ = self
                .server
                .notify_snapshot_result(client_id, correlation_id, Err(err));
            return;
        }

        self.join();
        let server = self.server.clone();
        let blob_dir = self.blob_dir.clone();
        let snapshotter = self.snapshotter.clone();
        let executor = self.executor.clone();
        let gpus = self.gpus.clone();
        let installed_gpus = self.installed_gpus.clone();
        let busy = Arc::clone(&self.busy);
        let ending = Arc::clone(&self.ending);
        let wake = Arc::clone(&self.wake);
        let console_output = Arc::clone(&self.console_output);
        let job_id = self.identity.job_id;
        let holds = matches!(request.mode, SnapshotMode::Stop | SnapshotMode::Move);
        let spawned = thread::Builder::new()
            .name("warden-snapshot".into())
            .spawn(move || {
                take_snapshot(
                    &blob_dir,
                    &snapshotter,
                    &executor,
                    gpus.as_ref(),
                    &installed_gpus,
                    job_id,
                    request,
                    &ending,
                    &wake,
                    &console_output,
                    &mut |result| {
                        if !holds || result.is_err() {
                            busy.store(false, Ordering::Release);
                        }
                        let _ = server.notify_snapshot_result(client_id, correlation_id, result);
                    },
                );
                busy.store(false, Ordering::Release);
            });
        match spawned {
            Ok(h) => self.thread = Some(h),
            Err(err) => {
                self.busy.store(false, Ordering::Release);
                let err = (
                    error_codes::INTERNAL_ERROR,
                    format!("failed to spawn snapshot thread: {err}"),
                );
                let _ = self
                    .server
                    .notify_snapshot_result(client_id, correlation_id, Err(err));
            }
        }
    }

    fn join(&mut self) {
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

type SnapshotReply = Result<RuntimeSnapshotCommitted, (i32, String)>;

fn fence_and_terminate_sandbox(
    executor: &GuestExecutor,
    installed_gpus: &Option<Weak<InstalledSandboxGpus>>,
    wake: &SupervisorWake,
) {
    // The monitor must see the forced termination before guest completion.
    wake.request_terminate();
    executor.kill_all();
    abandon_gpu_broker(installed_gpus);
}

/// Take the snapshot `request` asks for and `reply` once. A `Stop`/`Move` snapshot
/// replies with the world still stopped, then holds it until the sandbox is told to
/// end (the worker's `Terminate`) or [`STOP_HOLD`] passes, and kills the guest before
/// it can run past the captured point; its exit is then recorded as `Moved`.
#[allow(clippy::too_many_arguments)]
fn take_snapshot(
    blob_dir: &Path,
    snapshotter: &LiveSnapshotter,
    executor: &GuestExecutor,
    gpus: Option<&SandboxGpus>,
    installed_gpus: &Option<Weak<InstalledSandboxGpus>>,
    job_id: JobId,
    request: RuntimeSnapshot,
    ending: &SandboxEnding,
    wake: &SupervisorWake,
    console_output: &ConsoleOutputPump,
    reply: &mut dyn FnMut(SnapshotReply),
) {
    let store: Arc<dyn BlobStore> = match LocalDirStore::open(blob_dir) {
        Ok(store) => Arc::new(store),
        Err(err) => return reply(Err(wire_error(&WardenError::from(err)))),
    };
    take_snapshot_with_store(
        store,
        snapshotter,
        executor,
        gpus,
        installed_gpus,
        job_id,
        request,
        ending,
        wake,
        console_output,
        reply,
    );
}

#[allow(clippy::too_many_arguments)]
fn take_snapshot_with_store(
    store: Arc<dyn BlobStore>,
    snapshotter: &LiveSnapshotter,
    executor: &GuestExecutor,
    gpus: Option<&SandboxGpus>,
    installed_gpus: &Option<Weak<InstalledSandboxGpus>>,
    job_id: JobId,
    request: RuntimeSnapshot,
    ending: &SandboxEnding,
    wake: &SupervisorWake,
    console_output: &ConsoleOutputPump,
    reply: &mut dyn FnMut(SnapshotReply),
) {
    let mut options = CaptureOptions::durable_full(job_id, HOST_ARCH);
    options.min_build = SNAPSHOT_BUILD;
    options.parts = rvisor_warden_snapshot::SnapshotParts(u32::from(request.parts.0));

    let stops_sandbox = matches!(request.mode, SnapshotMode::Stop | SnapshotMode::Move);
    if request.parts.is_image_only() {
        // Portable rootfs `RVIM` image export: never captures RAM, `RVFS`, `RVPT`,
        // or GPU state, and strips empty mountpoint scaffolds (including volume mounts).
        if stops_sandbox {
            let mut replied = false;
            let result = snapshotter.export_image_live(
                &store,
                true,
                Some(&mut |exported| {
                    let message = RuntimeSnapshotCommitted {
                        manifest: exported.image_id,
                        captured_parts: SnapshotParts::FILESYSTEM,
                        bytes_written: exported.bytes_written,
                    };
                    let moved = ending.claim_moved();
                    reply(Ok(message));
                    replied = true;
                    if moved {
                        ending.wait_requested(STOP_HOLD);
                    }
                    console_output.drain_within(STOP_DRAIN_LIMIT);
                    true
                }),
            );
            if !replied && let Err(err) = result {
                reply(Err(wire_error(&err)));
            }
        } else {
            let result = snapshotter
                .export_image_live(&store, false, None)
                .map(|exported| RuntimeSnapshotCommitted {
                    manifest: exported.image_id,
                    captured_parts: SnapshotParts::FILESYSTEM,
                    bytes_written: exported.bytes_written,
                });
            reply(result.map_err(|err| wire_error(&err)));
        }
        return;
    }

    if snapshotter.has_mounted_volumes()
        && (!stops_sandbox
            || !options
                .parts
                .contains(rvisor_warden_snapshot::SnapshotParts::FILESYSTEM))
    {
        return reply(Err(wire_error(&WardenError::Snapshot(
            SnapshotError::InvalidArgument(
                "live snapshot refused: the sandbox has mounted shared volumes".into(),
            ),
        ))));
    }

    let wants_gpu = request.parts.contains(SnapshotParts::GPU);
    let gpu_quiesced = if wants_gpu && let Some(gpus) = gpus {
        let gpu_image = match crate::gpu_snapshot::build_helper_gpu_snapshot_image(gpus) {
            Ok(img) => img,
            Err(err) => return reply(Err(wire_error(&err))),
        };
        if let Err(err) = crate::gpu_snapshot::run_gpu_checkpoint_quiesce(executor) {
            let out = if err.needs_rollback {
                match crate::gpu_snapshot::run_gpu_checkpoint_resume(executor, None) {
                    Ok(()) => err.message,
                    Err(resume_err) => {
                        fence_and_terminate_sandbox(executor, installed_gpus, wake);
                        format!("{}; rollback {resume_err}", err.message)
                    }
                }
            } else {
                err.message
            };
            return reply(Err((
                error_codes::SNAPSHOT_FAILED,
                truncate_wire_error(&out, MAX_WIRE_ERROR_BYTES),
            )));
        }
        match crate::gpu_snapshot::pack_gpu_snapshot_meta(&gpu_image, store.as_ref()) {
            Ok(meta) => options.gpu_meta = Some(meta),
            Err(err) => {
                let err = WardenError::Snapshot(err);
                let out = match crate::gpu_snapshot::run_gpu_checkpoint_resume(executor, None) {
                    Ok(()) => wire_error(&err),
                    Err(resume_err) => {
                        fence_and_terminate_sandbox(executor, installed_gpus, wake);
                        (
                            error_codes::SNAPSHOT_FAILED,
                            truncate_wire_error(
                                &format!("{err}; rollback {resume_err}"),
                                MAX_WIRE_ERROR_BYTES,
                            ),
                        )
                    }
                };
                return reply(Err(out));
            }
        }
        true
    } else {
        false
    };

    if !stops_sandbox && gpu_quiesced {
        // Live GPU snapshot (`SnapshotMode::Fork`): resume the GPU immediately
        // after Phase 1 CoW freeze, overlapping `cuCheckpointProcessRestore` and
        // subsequent guest execution with Phase 2 blob hashing and disk writes.
        let outcome = snapshotter.snapshot_live_with_after_phase1(
            &store,
            options,
            &mut || crate::gpu_snapshot::run_gpu_checkpoint_resume(executor, None),
            &mut || fence_and_terminate_sandbox(executor, installed_gpus, wake),
        );
        match outcome {
            crate::snapshot::LiveSnapshotWithHookOutcome::Committed(committed) => {
                reply(committed_message(&committed).map_err(|err| wire_error(&err)));
            }
            crate::snapshot::LiveSnapshotWithHookOutcome::Phase2FailedAfterHook(snap_err) => {
                // GPU already resumed cleanly after Phase 1; report the Phase 2
                // error without double-resuming or fencing the running sandbox.
                reply(Err(wire_error(&snap_err)));
            }
            crate::snapshot::LiveSnapshotWithHookOutcome::HookFailed(resume_err) => {
                // `after_phase1` already fenced and terminated the sandbox, and
                // Phase 2 was cancelled/discarded without advancing lineage.
                reply(Err((
                    error_codes::SNAPSHOT_FAILED,
                    truncate_wire_error(&resume_err, MAX_WIRE_ERROR_BYTES),
                )));
            }
            crate::snapshot::LiveSnapshotWithHookOutcome::Phase1Failed(snap_err) => {
                // Phase 1 failed before the post-Phase-1 hook ran; GPU is still
                // quiesced and needs a rollback resume.
                match crate::gpu_snapshot::run_gpu_checkpoint_resume(executor, None) {
                    Ok(()) => reply(Err(wire_error(&snap_err))),
                    Err(resume_err) => {
                        fence_and_terminate_sandbox(executor, installed_gpus, wake);
                        reply(Err((
                            error_codes::SNAPSHOT_FAILED,
                            truncate_wire_error(
                                &format!("{snap_err}; rollback {resume_err}"),
                                MAX_WIRE_ERROR_BYTES,
                            ),
                        )));
                    }
                }
            }
        }
        return;
    }

    let result =
        if stops_sandbox {
            let mut replied = false;
            let mut msg_err: Option<WardenError> = None;
            let result = snapshotter.snapshot_and_end(&store, options, &mut |committed| {
                match committed_message(committed) {
                    Ok(message) => {
                        let moved = ending.claim_moved();
                        reply(Ok(message));
                        replied = true;
                        if moved {
                            ending.wait_requested(STOP_HOLD);
                        }
                        console_output.drain_within(STOP_DRAIN_LIMIT);
                        true
                    }
                    Err(err) => {
                        msg_err = Some(err);
                        false
                    }
                }
            });
            if replied {
                return;
            }
            match msg_err {
                Some(err) => Err(err),
                None => result.and_then(|committed| committed_message(&committed)),
            }
        } else {
            snapshotter
                .snapshot_live(&store, options)
                .and_then(|committed| committed_message(&committed))
        };

    if gpu_quiesced {
        // `stops_sandbox` failed before replying (`replied == false`); roll back
        // the GPU quiesce so the sandbox can continue running or fence on error.
        match result {
            Ok(message) => match crate::gpu_snapshot::run_gpu_checkpoint_resume(executor, None) {
                Ok(()) => reply(Ok(message)),
                Err(resume_err) => {
                    fence_and_terminate_sandbox(executor, installed_gpus, wake);
                    reply(Err((
                        error_codes::SNAPSHOT_FAILED,
                        truncate_wire_error(&resume_err, MAX_WIRE_ERROR_BYTES),
                    )));
                }
            },
            Err(snap_err) => match crate::gpu_snapshot::run_gpu_checkpoint_resume(executor, None) {
                Ok(()) => reply(Err(wire_error(&snap_err))),
                Err(resume_err) => {
                    fence_and_terminate_sandbox(executor, installed_gpus, wake);
                    reply(Err((
                        error_codes::SNAPSHOT_FAILED,
                        truncate_wire_error(
                            &format!("{snap_err}; rollback {resume_err}"),
                            MAX_WIRE_ERROR_BYTES,
                        ),
                    )));
                }
            },
        }
        return;
    }

    reply(result.map_err(|err| wire_error(&err)));
}

fn committed_message(
    committed: &CommittedSnapshot,
) -> Result<RuntimeSnapshotCommitted, WardenError> {
    // The wire requires FILESYSTEM in every committed snapshot. A live snapshot is
    // taken only while the guest filesystem is the one a restore rebuilds, so the
    // manifest not carrying it loses nothing.
    let parts = committed.manifest.parts.0 | rvisor_warden_snapshot::SnapshotParts::FILESYSTEM.0;
    let captured_parts = u8::try_from(parts)
        .map(SnapshotParts)
        .map_err(|_| WardenError::Internal("manifest records unknown parts".into()))?;
    Ok(RuntimeSnapshotCommitted {
        manifest: committed.manifest_id,
        captured_parts,
        bytes_written: committed
            .stats
            .data_bytes_written
            .saturating_add(committed.stats.index_bytes_written),
    })
}

fn wire_error(err: &WardenError) -> (i32, String) {
    (
        err.error_code(),
        truncate_wire_error(&err.to_string(), MAX_WIRE_ERROR_BYTES),
    )
}

/// Whether the sandbox has been told to end (`Terminate`, lease expiry, host signal)
/// and whether a committed `Stop`/`Move` snapshot claimed its exit as `Moved` first.
#[derive(Default)]
struct SandboxEnding {
    state: Mutex<EndingState>,
    changed: Condvar,
}

#[derive(Default)]
struct EndingState {
    requested: bool,
    moved: bool,
}

impl SandboxEnding {
    fn lock(&self) -> MutexGuard<'_, EndingState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn request(&self) {
        self.lock().requested = true;
        self.changed.notify_all();
    }

    fn is_ending(&self) -> bool {
        let st = self.lock();
        st.requested || st.moved
    }

    /// Claim the coming exit for a committed snapshot, unless the sandbox was
    /// already being ended for another reason.
    fn claim_moved(&self) -> bool {
        let mut st = self.lock();
        st.moved = !st.requested;
        st.moved
    }

    fn wait_requested(&self, timeout: Duration) {
        let st = self.lock();
        let _ = self
            .changed
            .wait_timeout_while(st, timeout, |st| !st.requested);
    }

    fn moved(&self) -> bool {
        self.lock().moved
    }
}

#[derive(Default)]
struct SupervisorWake {
    state: Mutex<WakeState>,
    changed: Condvar,
}

#[derive(Default)]
struct WakeState {
    command_ready: bool,
    guest_ready: bool,
    forced_terminate: bool,
    guest_done: Option<SandboxCompletion>,
}

struct TakenEvents {
    guest_done: Option<SandboxCompletion>,
    guest_ready: bool,
    forced_terminate: bool,
}

impl SupervisorWake {
    fn notify_command(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.command_ready = true;
        self.changed.notify_one();
    }

    fn notify_guest_ready(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.guest_ready = true;
        self.changed.notify_one();
    }

    fn request_terminate(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.forced_terminate = true;
        self.changed.notify_one();
    }

    fn notify_guest_done(&self, comp: SandboxCompletion) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.guest_done = Some(comp);
        self.changed.notify_one();
    }

    fn take_events(&self) -> TakenEvents {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.command_ready = false;
        TakenEvents {
            guest_done: st.guest_done.take(),
            guest_ready: std::mem::take(&mut st.guest_ready),
            forced_terminate: std::mem::take(&mut st.forced_terminate),
        }
    }

    fn take_completion(&self) -> Option<(bool, SandboxCompletion)> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let comp = st.guest_done.take()?;
        let forced = std::mem::take(&mut st.forced_terminate);
        Some((forced, comp))
    }

    /// Clear stale completion/readiness signals from the prior guest during an
    /// in-place rollback so the torn-down guest never triggers `Exited`.
    fn clear_for_rollback(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.guest_done = None;
        st.guest_ready = false;
        st.forced_terminate = false;
    }

    fn wait_timeout(&self, timeout: Duration) {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.changed.wait_timeout_while(st, timeout, |st| {
            !st.command_ready && !st.guest_ready && !st.forced_terminate && st.guest_done.is_none()
        });
    }
}

struct ControlReadySink {
    wake: Weak<SupervisorWake>,
}

impl GuestReadySink for ControlReadySink {
    fn on_ready(&self) {
        if let Some(wake) = self.wake.upgrade() {
            wake.notify_guest_ready();
        }
    }
}

fn dispatch_guest_ready(
    server: &WardenControlServer,
    ending: &SandboxEnding,
    guest_ready_sent: &mut bool,
) {
    if *guest_ready_sent || ending.is_ending() {
        return;
    }
    *guest_ready_sent = true;
    let _ = server.notify_guest_ready();
}

fn on_guest_ready(
    server: &WardenControlServer,
    sandbox: &RunningSandbox,
    term_state: &TerminationState,
    guest_ready_sent: &mut bool,
) {
    sandbox.guestfs().set_ready_sink(None);
    dispatch_guest_ready(server, &term_state.ending, guest_ready_sent);
}

#[derive(Default)]
struct TerminationState {
    ending: Arc<SandboxEnding>,
    sigterm_sent: bool,
    kill_deadline_ns: Option<u64>,
    reason: Option<String>,
    forced_kill: bool,
}

impl TerminationState {
    fn apply_terminate(&mut self, sandbox: &RunningSandbox, grace_ms: u32) {
        self.apply_terminate_with_reason(sandbox, grace_ms, None);
    }

    fn apply_terminate_with_reason(
        &mut self,
        sandbox: &RunningSandbox,
        grace_ms: u32,
        reason: Option<&str>,
    ) {
        self.ending.request();
        sandbox.guestfs().set_ready_sink(None);
        if self.forced_kill {
            return;
        }
        if grace_ms == 0 {
            self.forced_kill = true;
            self.kill_deadline_ns = None;
            // On a committed `Stop`/`Move` snapshot, let `take_snapshot`'s bounded drain flush buffered output.
            if !self.ending.moved() {
                sandbox.discard_console_output();
            }
            let _ = sandbox.send_sigkill();
            return;
        }

        let grace_ns = u64::from(grace_ms).saturating_mul(1_000_000);
        let candidate = monotonic_nanos().saturating_add(grace_ns);
        let deadline_ns = match self.kill_deadline_ns {
            Some(existing) => existing.min(candidate),
            None => candidate,
        };
        let deadline_tightened = self.kill_deadline_ns.is_none_or(|prev| deadline_ns < prev);
        self.kill_deadline_ns = Some(deadline_ns);
        let reason_updated = if let Some(new_reason) = reason {
            let changed = self.reason.as_deref() != Some(new_reason);
            self.reason = Some(new_reason.to_owned());
            changed
        } else {
            false
        };

        // Publish the `/run/rvisor/maintenance` termination notice BEFORE sending
        // `SIGTERM` so any guest `on_exit` handler waking on `SIGTERM`, `/run/rvisor/signal`,
        // or `/run/rvisor/events` immediately observes the deadline and reason.
        if !self.sigterm_sent || deadline_tightened || reason_updated {
            let _ = sandbox.publish_maintenance_notice_with_reason(
                "terminate",
                rvisor_warden_guestfs::MaintenanceKind::Terminate,
                deadline_ns,
                self.reason.clone(),
            );
        }

        if !self.sigterm_sent {
            self.sigterm_sent = true;
            let _ = sandbox.send_sigterm();
        }
        // On duplicate non-zero Terminate calls, only tighten `kill_deadline_ns`
        // above without re-delivering SIGTERM (preserving `SA_RESETHAND` handlers).
    }

    fn enforce_deadline(&mut self, sandbox: &RunningSandbox) {
        if self.forced_kill {
            return;
        }
        if let Some(deadline_ns) = self.kill_deadline_ns
            && monotonic_nanos() >= deadline_ns
        {
            self.forced_kill = true;
            self.kill_deadline_ns = None;
            sandbox.discard_console_output();
            let _ = sandbox.send_sigkill();
        }
    }

    fn remaining(&self) -> Option<Duration> {
        if self.forced_kill {
            return None;
        }
        let deadline_ns = self.kill_deadline_ns?;
        let now_ns = monotonic_nanos();
        Some(Duration::from_nanos(deadline_ns.saturating_sub(now_ns)))
    }
}

fn compute_next_wait(term: &TerminationState, lease_fence: Option<LeaseFence>) -> Duration {
    let mut wait = MAX_MONITOR_SLICE;
    if let Some(rem) = term.remaining() {
        wait = wait.min(rem);
    }
    if let Some(fence) = lease_fence {
        wait = wait.min(fence.remaining());
    }
    // Avoid busy-spinning at 0ns when a signal was already sent and we are waiting
    // for the guest runner thread to finish exiting and send `MonitorEvent::GuestDone`.
    if wait.is_zero() {
        Duration::from_millis(2)
    } else {
        wait
    }
}

fn build_exit_record(
    start: &StartIdentity,
    completion: &SandboxCompletion,
    forced_kill: bool,
    lease_expired: bool,
    moved: bool,
) -> ExitRecord {
    let (reason, exit_code) = match completion.result {
        _ if moved => (ExitReason::Moved, 0),
        Ok(TaskExit::Exited(code) | TaskExit::GroupExited(code)) => {
            if completion.volume_sync_error.is_some() {
                (ExitReason::Failed, -1)
            } else {
                (ExitReason::Exited, code)
            }
        }
        Ok(TaskExit::Signaled { signo, .. }) => {
            if lease_expired && signo == SIGKILL {
                (ExitReason::Failed, -1)
            } else if forced_kill && signo == SIGKILL {
                (ExitReason::Killed, SIGKILL)
            } else {
                (ExitReason::Signaled, signo)
            }
        }
        Err(_) => (ExitReason::Failed, -1),
    };

    ExitRecord {
        record_version: RECORD_VERSION,
        job_id: start.job_id,
        reason,
        worker_id: start.worker_id,
        epoch: start.epoch,
        attempt: start.attempt,
        exit_code,
        exited_at_unix_ms: now_unix_ms(),
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    }
}

/// RAII host `SIGTERM`/`SIGINT` watcher backed by `signal-hook` (`#![forbid(unsafe_code)]`).
pub(crate) struct HostStopSignals {
    flag: Arc<AtomicBool>,
    #[cfg(unix)]
    ids: Vec<signal_hook::SigId>,
}

impl HostStopSignals {
    pub(crate) fn install() -> Self {
        let flag = Arc::new(AtomicBool::new(false));
        #[cfg(unix)]
        let mut ids = Vec::with_capacity(2);
        #[cfg(unix)]
        {
            if let Ok(id) =
                signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&flag))
            {
                ids.push(id);
            }
            if let Ok(id) =
                signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&flag))
            {
                ids.push(id);
            }
        }
        Self {
            flag,
            #[cfg(unix)]
            ids,
        }
    }

    pub(crate) fn is_triggered(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }
}

impl Drop for HostStopSignals {
    fn drop(&mut self) {
        #[cfg(unix)]
        for id in self.ids.drain(..) {
            signal_hook::low_level::unregister(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_kernel_abi::signal::SIGTERM;
    use rvisor_kernel_core::PlatformError;
    use rvisor_kernel_sys::RunLoopError;
    use std::sync::atomic::AtomicU64;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("rvisor-ctrl-test-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn gpu_teardown_reports_once_after_completion() {
        let events = Mutex::new(Vec::new());
        watch_restore_teardown(
            Duration::from_millis(250),
            Duration::from_millis(20),
            || events.lock().unwrap().push("reported"),
            |message| panic!("{message}"),
            || events.lock().unwrap().push("done"),
        );
        assert_eq!(events.into_inner().unwrap(), ["done", "reported"]);
    }

    #[test]
    fn gpu_teardown_reports_before_stuck_action() {
        let reap_wait = Duration::from_millis(15);
        let teardown_timeout = Duration::from_millis(30);
        let bound = Duration::from_secs(2);
        let (report, reported) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let start = Instant::now();
        watch_restore_teardown(
            reap_wait,
            teardown_timeout,
            || report.send(Instant::now()).unwrap(),
            |_| release.send(Instant::now()).unwrap(),
            || {
                let reported = reported.recv_timeout(bound).expect("missing start failure");
                assert!(reported.duration_since(start) >= reap_wait);
                let stuck = blocked.recv_timeout(bound).expect("teardown still blocked");
                assert!(
                    stuck.duration_since(reported) >= teardown_timeout,
                    "start failure must precede the second wait"
                );
            },
        );
    }

    #[cfg(unix)]
    #[test]
    fn stuck_restore_exits_with_unwritable_stderr() {
        use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
        use std::io::pipe;
        use std::process::Command;

        const CHILD: &str = "RVISOR_TEST_STUCK_RESTORE";
        if std::env::var_os(CHILD).is_some() {
            watch_restore_teardown(
                Duration::ZERO,
                Duration::from_millis(10),
                || {},
                exit_restore_teardown,
                || {
                    thread::sleep(Duration::from_secs(2));
                    std::process::exit(99);
                },
            );
            unreachable!();
        }

        let statuses = [false, true].map(|full| {
            let (reader, mut writer) = pipe().unwrap();
            let _reader = if full {
                let flags = fcntl_getfl(&writer).unwrap();
                fcntl_setfl(&writer, flags | OFlags::NONBLOCK).unwrap();
                while writer.write(&[0; 4096]).is_ok() {}
                assert_eq!(
                    writer.write(&[0]).unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
                fcntl_setfl(&writer, flags).unwrap();
                Some(reader)
            } else {
                drop(reader);
                None
            };
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "control::tests::stuck_restore_exits_with_unwritable_stderr",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .stderr(writer)
                .status()
                .unwrap()
                .code()
        });
        assert_eq!(statuses, [Some(1), Some(1)], "closed and full stderr");
    }

    fn begin_test_start(
        server: &WardenControlServer,
        client: &mut std::os::unix::net::UnixStream,
    ) -> RuntimeStartColdBoot {
        use rvisor_protocol::{BlobClass, BlobId, BlobTag, HashAlgorithm, RuntimeControlMessage};
        use rvisor_warden_control::write_frame;

        let start = RuntimeStartColdBoot {
            job_id: JobId::new(1, 77),
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob: BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0x22; 32],
            ),
            lease_deadline_ms: 30_000,
        };
        write_frame(client, 1, &RuntimeControlMessage::StartColdBoot(start)).unwrap();
        assert_eq!(
            server.recv_command_timeout(Duration::from_secs(2)).unwrap(),
            Some(ControlCommand::StartColdBoot(start))
        );
        start
    }

    #[cfg(unix)]
    #[test]
    fn healthy_stderr_keeps_queued_restore_diagnostics_in_order() {
        use std::process::Command;

        const CHILD: &str = "RVISOR_TEST_RESTORE_DIAGNOSTICS";
        const TIMING: &str = "resume failed after 3 ms\nresume reads longest_gap_ms=1\n";
        const SECOND: &str = "rvisor-warden: GPU checkpoint resume took 3 ms\n";
        if let Some(log) = std::env::var_os(CHILD) {
            use rvisor_protocol::RuntimeControlMessage;
            use rvisor_warden_control::{DEFAULT_MAX_FRAME_PAYLOAD_LEN, read_frame};
            use std::os::unix::net::UnixStream;

            let tmp = TempDir::new();
            let server = WardenControlServer::bind(tmp.0.join("control.sock")).unwrap();
            let mut client = UnixStream::connect(server.socket_path()).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            begin_test_start(&server, &mut client);
            thread::scope(|scope| {
                scope.spawn(|| {
                    report_manifest_start_failure(
                        &server,
                        &WardenError::Gpu("frame".into()),
                        TIMING,
                    )
                });
                let (hdr, msg) = read_frame(&mut client, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
                    .unwrap()
                    .unwrap();
                assert_eq!(hdr.correlation_id, 1);
                assert!(matches!(msg, RuntimeControlMessage::Error { .. }));
                assert!(
                    std::fs::read(log).unwrap().starts_with(TIMING.as_bytes()),
                    "timing missing at Error"
                );
            });
            let stderr = std::io::stderr().lock();
            // Hold the writer at stderr so both following reports are queued.
            write_restore_diagnostic("prior report\n".into());
            report_manifest_start_failure(&server, &WardenError::Gpu("first".into()), "");
            write_restore_diagnostic(SECOND.into());
            drop(stderr);
            write_restore_diagnostic(String::new());
            return;
        }

        let tmp = TempDir::new();
        let log = tmp.0.join("stderr");
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "control::tests::healthy_stderr_keeps_queued_restore_diagnostics_in_order",
                "--nocapture",
            ])
            .env(CHILD, &log)
            .stdout(std::process::Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .status()
            .unwrap();
        let stderr = std::fs::read_to_string(log).unwrap();
        assert!(status.success(), "{stderr}");
        assert_eq!(
            stderr,
            format!(
                "{TIMING}rvisor-warden: start from manifest failed: GPU setup failed: frame\nprior report\nrvisor-warden: start from manifest failed: GPU setup failed: first\n{SECOND}"
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn gpu_resume_failure_surfaces_kernel_fatal_error() {
        use rvisor_protocol::RuntimeControlMessage;
        use rvisor_warden_control::{DEFAULT_MAX_FRAME_PAYLOAD_LEN, read_frame};
        use std::os::unix::net::UnixStream;

        let without_fatal = format_gpu_resume_failure("GPU resume failed (exit 137)".into(), None);
        assert_eq!(
            without_fatal.to_string(),
            "GPU setup failed: GPU resume failed (exit 137)"
        );

        let with_fatal = format_gpu_resume_failure(
            "GPU resume failed (exit 137)".into(),
            Some("Fault(OutOfMemory)"),
        );
        assert!(
            with_fatal
                .to_string()
                .contains("GPU resume failed (exit 137)")
                && with_fatal
                    .to_string()
                    .contains("kernel fatal_error=Fault(OutOfMemory)"),
            "unexpected formatted GPU resume error: {with_fatal}"
        );

        let tmp = TempDir::new();
        let server = WardenControlServer::bind(tmp.0.join("control.sock")).unwrap();
        let mut client = UnixStream::connect(server.socket_path()).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        begin_test_start(&server, &mut client);
        thread::scope(|scope| {
            scope.spawn(|| {
                report_manifest_start_failure(&server, &with_fatal, "");
            });
            let (hdr, msg) = read_frame(&mut client, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
                .unwrap()
                .unwrap();
            assert_eq!(hdr.correlation_id, 1);
            match msg {
                RuntimeControlMessage::Error { message, .. } => {
                    assert!(
                        message.contains("GPU resume failed (exit 137)")
                            && message.contains("kernel fatal_error=Fault(OutOfMemory)"),
                        "control error message did not surface kernel fatal_error: {message}"
                    );
                }
                other => panic!("expected RuntimeControlMessage::Error, got {other:?}"),
            }
        });
    }

    #[test]
    fn a_failed_volume_publish_turns_a_normal_exit_into_failed_and_changes_nothing_else() {
        use ExitReason::{Exited, Failed, Killed, Moved, Signaled};
        type Outcome = fn() -> Result<TaskExit, RunLoopError>;
        type Want = (ExitReason, i32);
        // Outcome, [forced_kill, lease_expired, moved], clean, with a failed publish.
        struct Case(Outcome, [bool; 3], Want, Want);
        fn signaled(signo: i32) -> TaskExit {
            TaskExit::Signaled {
                signo,
                core_dump: false,
            }
        }
        let exit0: Outcome = || Ok(TaskExit::Exited(0));
        let term: Outcome = || Ok(signaled(SIGTERM));
        let kill: Outcome = || Ok(signaled(SIGKILL));
        let error: Outcome = || Err(RunLoopError::Platform(PlatformError::Backend(-1)));
        let no = [false, false, false];
        let cases = [
            Case(exit0, no, (Exited, 0), (Failed, -1)),
            Case(|| Ok(TaskExit::Exited(7)), no, (Exited, 7), (Failed, -1)),
            Case(
                || Ok(TaskExit::GroupExited(0)),
                no,
                (Exited, 0),
                (Failed, -1),
            ),
            Case(
                || Ok(TaskExit::GroupExited(9)),
                no,
                (Exited, 9),
                (Failed, -1),
            ),
            Case(term, no, (Signaled, SIGTERM), (Signaled, SIGTERM)),
            Case(
                term,
                [true, false, false],
                (Signaled, SIGTERM),
                (Signaled, SIGTERM),
            ),
            Case(
                term,
                [false, true, false],
                (Signaled, SIGTERM),
                (Signaled, SIGTERM),
            ),
            Case(term, [false, false, true], (Moved, 0), (Moved, 0)),
            Case(kill, no, (Signaled, SIGKILL), (Signaled, SIGKILL)),
            Case(
                kill,
                [true, false, false],
                (Killed, SIGKILL),
                (Killed, SIGKILL),
            ),
            Case(kill, [false, true, false], (Failed, -1), (Failed, -1)),
            Case(kill, [true, true, false], (Failed, -1), (Failed, -1)),
            Case(exit0, [true, false, false], (Exited, 0), (Failed, -1)),
            Case(exit0, [false, true, false], (Exited, 0), (Failed, -1)),
            Case(error, no, (Failed, -1), (Failed, -1)),
            Case(exit0, [false, false, true], (Moved, 0), (Moved, 0)),
            Case(kill, [true, false, true], (Moved, 0), (Moved, 0)),
        ];
        let id = StartIdentity {
            job_id: JobId::new(3, 42),
            worker_id: 7,
            attempt: Attempt(2),
            epoch: PlacementEpoch(5),
        };
        for (n, Case(outcome, [forced_kill, lease_expired, moved], clean, failed_publish)) in
            cases.into_iter().enumerate()
        {
            for (volume_sync_error, want) in [
                (None, clean),
                (Some("sync_mount failed".to_owned()), failed_publish),
            ] {
                let completion = SandboxCompletion {
                    result: outcome(),
                    stats: None,
                    live_frames_after_teardown: 0,
                    root_export: None,
                    volume_sync_error,
                };
                let rec = build_exit_record(&id, &completion, forced_kill, lease_expired, moved);
                assert_eq!((rec.reason, rec.exit_code), want, "case {n}");
                assert_eq!(
                    (rec.job_id, rec.worker_id, rec.attempt, rec.epoch),
                    (id.job_id, id.worker_id, id.attempt, id.epoch),
                    "case {n}"
                );
            }
        }
    }

    #[test]
    fn guest_ready_suppressed_after_stop_snapshot_committed() {
        use std::os::unix::net::UnixStream;

        use rvisor_protocol::{
            BlobClass, BlobId, BlobTag, HashAlgorithm, RuntimeControlMessage, RuntimeStatus,
        };
        use rvisor_warden_control::{DEFAULT_MAX_FRAME_PAYLOAD_LEN, read_frame, write_frame};

        let recv = |stream: &mut UnixStream| {
            let (hdr, msg) = read_frame(stream, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
                .expect("read frame")
                .expect("expected frame");
            (hdr.correlation_id, msg)
        };
        let connect = |sock: &Path| {
            let s = UnixStream::connect(sock).expect("connect");
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            s.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
            s
        };

        let tmp = TempDir::new();
        let sock = tmp.0.join("warden.sock");
        let server = WardenControlServer::bind(&sock).expect("bind server");
        let mut client = connect(&sock);

        let start = begin_test_start(&server, &mut client);
        server.notify_ready().unwrap();
        assert_eq!(recv(&mut client), (1, RuntimeControlMessage::Ready));

        let ending = Arc::new(SandboxEnding::default());
        let wake = Arc::new(SupervisorWake::default());
        let sink = ControlReadySink {
            wake: Arc::downgrade(&wake),
        };
        let mut guest_ready_sent = false;

        write_frame(
            &mut client,
            2,
            &RuntimeControlMessage::Snapshot(RuntimeSnapshot {
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Stop,
                parts: SnapshotParts::FS_AND_MEMORY,
            }),
        )
        .unwrap();
        let Some(ControlCommand::Snapshot {
            client_id,
            correlation_id,
            ..
        }) = server.recv_command_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("expected Snapshot command");
        };

        let committed = RuntimeSnapshotCommitted {
            manifest: BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0x33; 32],
            ),
            captured_parts: SnapshotParts::FS_AND_MEMORY,
            bytes_written: 128,
        };
        let hold_ending = Arc::clone(&ending);
        let hold_handle = server.handle();
        let hold_thread = thread::spawn(move || {
            assert!(hold_ending.claim_moved());
            hold_handle
                .notify_snapshot_result(client_id, correlation_id, Ok(committed))
                .unwrap();
            hold_ending.wait_requested(STOP_HOLD);
        });

        assert_eq!(
            recv(&mut client),
            (2, RuntimeControlMessage::SnapshotCommitted(committed))
        );

        sink.on_ready();
        assert!(
            wake.take_events().guest_ready,
            "injected guest_ready notification"
        );
        dispatch_guest_ready(&server, &ending, &mut guest_ready_sent);
        assert!(!guest_ready_sent);

        write_frame(&mut client, 3, &RuntimeControlMessage::QueryStatus).unwrap();
        assert_eq!(
            recv(&mut client),
            (3, RuntimeControlMessage::Status(RuntimeStatus::Running))
        );
        write_frame(&mut client, 4, &RuntimeControlMessage::QueryStatus).unwrap();
        assert_eq!(
            recv(&mut client),
            (4, RuntimeControlMessage::Status(RuntimeStatus::Running))
        );

        let mut late = connect(&sock);
        write_frame(&mut late, 5, &RuntimeControlMessage::QueryStatus).unwrap();
        assert_eq!(
            recv(&mut late),
            (5, RuntimeControlMessage::Status(RuntimeStatus::Running))
        );
        write_frame(&mut late, 6, &RuntimeControlMessage::QueryStatus).unwrap();
        assert_eq!(
            recv(&mut late),
            (6, RuntimeControlMessage::Status(RuntimeStatus::Running))
        );

        write_frame(
            &mut client,
            7,
            &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
        )
        .unwrap();
        assert!(matches!(
            server.recv_command_timeout(Duration::from_secs(2)).unwrap(),
            Some(ControlCommand::Terminate(_))
        ));
        ending.request();
        hold_thread.join().expect("hold thread panicked");

        let rec = build_exit_record(
            &StartIdentity::from(&start),
            &SandboxCompletion {
                result: Ok(TaskExit::Signaled {
                    signo: SIGKILL,
                    core_dump: false,
                }),
                stats: None,
                live_frames_after_teardown: 0,
                root_export: None,
                volume_sync_error: None,
            },
            true,
            false,
            ending.moved(),
        );
        assert_eq!(rec.reason, ExitReason::Moved);
        server.notify_exited(rec).unwrap();
        assert_eq!(recv(&mut client), (7, RuntimeControlMessage::Exited(rec)));
        assert_eq!(recv(&mut late), (7, RuntimeControlMessage::Exited(rec)));
        server.shutdown();
        assert_eq!(
            read_frame(&mut client, DEFAULT_MAX_FRAME_PAYLOAD_LEN).unwrap(),
            None
        );
    }

    struct Gate {
        flag: Mutex<bool>,
        cvar: Condvar,
    }

    impl Gate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                flag: Mutex::new(false),
                cvar: Condvar::new(),
            })
        }

        fn open(&self) {
            *self.flag.lock().unwrap_or_else(|e| e.into_inner()) = true;
            self.cvar.notify_all();
        }

        fn wait(&self, timeout: Duration, label: &str) {
            let guard = self.flag.lock().unwrap_or_else(|e| e.into_inner());
            let (guard, _) = self
                .cvar
                .wait_timeout_while(guard, timeout, |open| !*open)
                .unwrap_or_else(|e| e.into_inner());
            assert!(*guard, "timed out waiting for gate: {label}");
        }
    }

    struct HoldPlatform {
        state: Mutex<(bool, bool)>,
        cvar: Condvar,
    }

    impl HoldPlatform {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new((false, false)),
                cvar: Condvar::new(),
            })
        }

        fn release_exit(&self) {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.0 = true;
            self.cvar.notify_all();
        }
    }

    impl rvisor_kernel_core::Platform for HoldPlatform {
        fn caps(&self) -> rvisor_kernel_core::PlatformCaps {
            #[cfg(target_arch = "x86_64")]
            let (arch, fp_state) = (
                rvisor_kernel_arch::ArchKind::X86_64,
                rvisor_kernel_arch::x86_64::FXSAVE_FP_LAYOUT,
            );
            #[cfg(not(target_arch = "x86_64"))]
            let (arch, fp_state) = (
                rvisor_kernel_arch::ArchKind::Arm64,
                rvisor_kernel_arch::arm64::DEFAULT_FP_LAYOUT,
            );
            rvisor_kernel_core::PlatformCaps {
                arch,
                cpu_feature_masking: false,
                native_dirty_tracking: false,
                precise_fault_access: false,
                device_mapping: false,
                vcpu_thread_movable: false,
                fp_state,
            }
        }

        fn layout(&self) -> rvisor_kernel_arch::AddressSpaceLayout {
            #[cfg(target_arch = "x86_64")]
            {
                rvisor_kernel_arch::x86_64::X86_64_LAYOUT
            }
            #[cfg(not(target_arch = "x86_64"))]
            {
                rvisor_kernel_arch::arm64::ARM64_LAYOUT
            }
        }

        fn new_address_space(&self) -> Result<rvisor_kernel_core::SpaceId, PlatformError> {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            Ok(rvisor_kernel_core::SpaceId(
                NEXT.fetch_add(1, Ordering::Relaxed),
            ))
        }

        fn destroy_address_space(
            &self,
            _: rvisor_kernel_core::SpaceId,
        ) -> Result<(), PlatformError> {
            Ok(())
        }

        fn new_vcpu(
            &self,
            cfg: &rvisor_kernel_core::VcpuConfig,
        ) -> Result<rvisor_kernel_core::VcpuId, PlatformError> {
            Ok(cfg.id)
        }

        fn destroy_vcpu(&self, _: rvisor_kernel_core::VcpuId) -> Result<(), PlatformError> {
            Ok(())
        }

        fn map(
            &self,
            _: rvisor_kernel_core::SpaceId,
            _: rvisor_kernel_core::GuestRange,
            _: rvisor_kernel_core::MapSource,
            _: rvisor_kernel_core::Prot,
        ) -> Result<(), PlatformError> {
            Ok(())
        }

        fn protect(
            &self,
            _: rvisor_kernel_core::SpaceId,
            _: rvisor_kernel_core::GuestRange,
            _: rvisor_kernel_core::Prot,
        ) -> Result<(), PlatformError> {
            Ok(())
        }

        fn unmap(
            &self,
            _: rvisor_kernel_core::SpaceId,
            _: rvisor_kernel_core::GuestRange,
        ) -> Result<(), PlatformError> {
            Ok(())
        }

        fn run(
            &self,
            _: rvisor_kernel_core::VcpuId,
            _: rvisor_kernel_core::SpaceId,
            regs: &mut rvisor_kernel_arch::Regs,
        ) -> Result<rvisor_kernel_core::Exit, PlatformError> {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let (mut guard, _) = self
                .cvar
                .wait_timeout_while(guard, Duration::from_secs(10), |st| !st.0 && !st.1)
                .unwrap_or_else(|e| e.into_inner());
            if guard.1 {
                guard.1 = false;
                return Ok(rvisor_kernel_core::Exit::Kicked);
            }
            #[cfg(target_arch = "x86_64")]
            {
                regs.orig_rax = 231; // SYS_exit_group
                regs.rax = 231;
                regs.rdi = 0;
            }
            #[cfg(not(target_arch = "x86_64"))]
            {
                regs.pt.x[8] = rvisor_kernel_arch::arm64::syscall::SYS_EXIT_GROUP;
                regs.pt.x[0] = 0;
            }
            Ok(rvisor_kernel_core::Exit::Syscall)
        }

        fn get_fp_state(
            &self,
            _: rvisor_kernel_core::VcpuId,
            out: &mut [u8],
        ) -> Result<(), PlatformError> {
            out.fill(0);
            Ok(())
        }

        fn set_fp_state(
            &self,
            _: rvisor_kernel_core::VcpuId,
            _: &[u8],
        ) -> Result<(), PlatformError> {
            Ok(())
        }

        fn kick(&self, _: rvisor_kernel_core::VcpuId) -> Result<(), PlatformError> {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.1 = true;
            self.cvar.notify_all();
            Ok(())
        }

        fn set_dirty_tracking(&self, _: bool) -> Result<(), PlatformError> {
            Err(PlatformError::Unsupported)
        }

        fn take_dirty(&self) -> Option<rvisor_kernel_core::DirtyFrames> {
            None
        }
    }

    fn build_minimal_host_elf() -> Vec<u8> {
        use rvisor_kernel_abi::elf::{
            ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, ET_EXEC, EV_CURRENT, PF_R, PF_X, PT_LOAD,
        };
        use rvisor_kernel_arch::stack::{ELF64_EHDR_SIZE, ELF64_PHDR_SIZE, Elf64Ehdr, Elf64Phdr};
        use rvisor_kernel_frames::PAGE_SIZE;

        let page_u64 = PAGE_SIZE as u64;
        let page_base = 0x0040_0000u64;
        let entry_vaddr = page_base + 0x100;
        let total_len = 0x110usize;
        let mut img = vec![0u8; total_len];

        let mut e_ident = [0u8; 16];
        e_ident[0..4].copy_from_slice(&ELF_MAGIC);
        e_ident[4] = ELFCLASS64;
        e_ident[5] = ELFDATA2LSB;
        e_ident[6] = EV_CURRENT;

        #[cfg(target_arch = "x86_64")]
        let e_machine = rvisor_kernel_abi::elf::EM_X86_64;
        #[cfg(not(target_arch = "x86_64"))]
        let e_machine = rvisor_kernel_abi::elf::EM_AARCH64;

        let ehdr = Elf64Ehdr {
            e_ident,
            e_type: ET_EXEC,
            e_machine,
            e_version: u32::from(EV_CURRENT),
            e_entry: entry_vaddr,
            e_phoff: ELF64_EHDR_SIZE as u64,
            e_shoff: 0,
            e_flags: 0,
            e_ehsize: ELF64_EHDR_SIZE as u16,
            e_phentsize: ELF64_PHDR_SIZE as u16,
            e_phnum: 1,
            e_shentsize: 0,
            e_shnum: 0,
            e_shstrndx: 0,
        };
        img[0..ELF64_EHDR_SIZE].copy_from_slice(&ehdr.to_bytes());

        let phdr = Elf64Phdr {
            p_type: PT_LOAD,
            p_flags: PF_R | PF_X,
            p_offset: 0,
            p_vaddr: page_base,
            p_paddr: page_base,
            p_filesz: total_len as u64,
            p_memsz: total_len as u64,
            p_align: page_u64,
        };
        img[ELF64_EHDR_SIZE..ELF64_EHDR_SIZE + ELF64_PHDR_SIZE].copy_from_slice(&phdr.to_bytes());
        img
    }

    fn prepare_mock_cold_boot(tmp: &TempDir) -> (ControlSocketArgs, rvisor_protocol::BlobId) {
        use rvisor_blob::ColdBootSpec;
        use rvisor_image::{ImageConfig, IngestOptions, ingest_single_binary};

        let blob_dir = tmp.0.join("blobs");
        let store = LocalDirStore::open(&blob_dir).expect("open blob store");
        let elf = build_minimal_host_elf();
        let image = ingest_single_binary(
            &store,
            "/bin/init",
            &elf,
            ImageConfig::default(),
            &IngestOptions::default(),
        )
        .expect("ingest minimal elf")
        .image_id;
        let spec_blob = store
            .put_cold_boot_spec(&ColdBootSpec {
                image,
                argv: vec!["/bin/init".into()],
                env: Vec::new(),
                tty: false,
                options: Default::default(),
            })
            .expect("put cold boot spec")
            .0;

        let args = ControlSocketArgs {
            control_socket: tmp.0.join("control.sock"),
            blob_dir,
            exit_journal: tmp.0.join("exit.journal"),
            pager_socket: None,
            platform: crate::runtime::PlatformBackend::Auto,
            nic_socket: None,
            net_policy_enforced: false,
            data_socket: None,
            data_worker_socket: None,
            data_namespace: None,
            guest_cgroup: None,
            gpus: None,
            gpu_resume_stall_ms: 180_000,
            export_root: None,
            export_root_from_job_dir: false,
            export_blob_dir: None,
            volumes: Vec::new(),
            buckets: Vec::new(),
        };
        (args, spec_blob)
    }

    fn connect_control_with_retry(sock: &Path) -> std::os::unix::net::UnixStream {
        use std::os::unix::net::UnixStream;

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match UnixStream::connect(sock) {
                Ok(stream) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    return stream;
                }
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
                Err(err) => panic!("failed to connect to {}: {err}", sock.display()),
            }
        }
    }

    #[test]
    fn exec_and_snapshot_at_exit_are_answered_or_refused_before_exited() {
        use rvisor_protocol::{RuntimeControlMessage, RuntimeExec, RuntimeStatus};
        use rvisor_warden_control::{
            DEFAULT_MAX_FRAME_PAYLOAD_LEN, error_codes, read_frame, write_frame,
        };

        let tmp = TempDir::new();
        let (args, spec_blob) = prepare_mock_cold_boot(&tmp);
        let sock = args.control_socket.clone();
        let platform = HoldPlatform::new();

        let leaving_hit = Gate::new();
        let leaving_go = Gate::new();
        let before_exit_hit = Gate::new();
        let before_exit_go = Gate::new();

        let hooks = ControlTestHooks {
            on_console_resize: None,
            on_leaving_loop: Some({
                let hit = Arc::clone(&leaving_hit);
                let go = Arc::clone(&leaving_go);
                Box::new(move || {
                    hit.open();
                    go.wait(Duration::from_secs(5), "leaving_go");
                })
            }),
            on_before_notify_exited: Some({
                let hit = Arc::clone(&before_exit_hit);
                let go = Arc::clone(&before_exit_go);
                Box::new(move || {
                    hit.open();
                    go.wait(Duration::from_secs(5), "before_exit_go");
                })
            }),
        };

        let plat_bg = Arc::clone(&platform);
        let server_thread = thread::spawn(move || {
            run_control_socket_inner(
                &args,
                WardenControlConfig::default(),
                move |boot, _fs| RunningSandbox::launch_with_platform(Arc::clone(&plat_bg), boot),
                ControlRuntimeOptions::default(),
                hooks,
            )
        });

        let mut client = connect_control_with_retry(&sock);
        let recv = |stream: &mut std::os::unix::net::UnixStream| {
            let (hdr, msg) = read_frame(stream, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
                .expect("read frame")
                .expect("expected frame");
            (hdr.correlation_id, msg)
        };

        let start = RuntimeStartColdBoot {
            job_id: JobId::new(9, 1),
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob,
            lease_deadline_ms: 30_000,
        };
        write_frame(&mut client, 1, &RuntimeControlMessage::StartColdBoot(start)).unwrap();
        assert_eq!(recv(&mut client), (1, RuntimeControlMessage::Ready));

        // Let the guest exit cleanly; supervisor leaves its running loop and pauses
        // BEFORE `close_admission()`.
        platform.release_exit();
        leaving_hit.wait(Duration::from_secs(5), "leaving_hit");

        // Window 1: Exec and Snapshot admitted right as the guest exits (before close_admission).
        let exec_req = RuntimeExec {
            argv: vec!["/bin/nonexistent".into()],
            env: Vec::new(),
            workdir: None,
            timeout_ms: 5_000,
        };
        let snap_req = RuntimeSnapshot {
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Fork,
            parts: SnapshotParts::FS_AND_MEMORY,
        };
        write_frame(
            &mut client,
            10,
            &RuntimeControlMessage::Exec(exec_req.clone()),
        )
        .unwrap();
        write_frame(&mut client, 11, &RuntimeControlMessage::Snapshot(snap_req)).unwrap();
        // QueryStatus barrier guarantees both frames above were decoded and admitted.
        write_frame(&mut client, 12, &RuntimeControlMessage::QueryStatus).unwrap();
        assert_eq!(
            recv(&mut client),
            (12, RuntimeControlMessage::Status(RuntimeStatus::Running))
        );

        // Resume teardown: supervisor calls close_admission(), drains admitted commands,
        // joins helpers, persists journal, and pauses BEFORE notify_exited().
        leaving_go.open();
        before_exit_hit.wait(Duration::from_secs(5), "before_exit_hit");

        // Both admitted commands MUST already have been answered strictly BEFORE Exited.
        let (c10, m10) = recv(&mut client);
        assert_eq!(c10, 10, "admitted Exec must be answered before Exited");
        assert!(
            matches!(
                m10,
                RuntimeControlMessage::ExecResult(RuntimeExecResult::Failed { .. })
            ),
            "expected failed ExecResult for drained Exec, got {m10:?}"
        );
        let (c11, m11) = recv(&mut client);
        assert_eq!(c11, 11, "admitted Snapshot must be answered before Exited");
        assert!(
            matches!(
                m11,
                RuntimeControlMessage::Error {
                    code: error_codes::SNAPSHOT_FAILED,
                    ..
                }
            ),
            "expected SNAPSHOT_FAILED for drained Snapshot, got {m11:?}"
        );

        // Window 2: After close_admission() and before notify_exited(), new Exec/Snapshot
        // are refused immediately with INVALID_STATE, while ConsoleResize and Terminate
        // still succeed without deadlocking.
        write_frame(&mut client, 20, &RuntimeControlMessage::Exec(exec_req)).unwrap();
        let (c20, m20) = recv(&mut client);
        assert_eq!(c20, 20);
        assert!(
            matches!(
                m20,
                RuntimeControlMessage::Error {
                    code: error_codes::INVALID_STATE,
                    ..
                }
            ),
            "Exec after close_admission must be refused with INVALID_STATE, got {m20:?}"
        );

        write_frame(&mut client, 21, &RuntimeControlMessage::Snapshot(snap_req)).unwrap();
        let (c21, m21) = recv(&mut client);
        assert_eq!(c21, 21);
        assert!(
            matches!(
                m21,
                RuntimeControlMessage::Error {
                    code: error_codes::INVALID_STATE,
                    ..
                }
            ),
            "Snapshot after close_admission must be refused with INVALID_STATE, got {m21:?}"
        );

        write_frame(
            &mut client,
            22,
            &RuntimeControlMessage::ConsoleResize { rows: 24, cols: 80 },
        )
        .unwrap();
        write_frame(
            &mut client,
            23,
            &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
        )
        .unwrap();
        write_frame(&mut client, 24, &RuntimeControlMessage::QueryStatus).unwrap();
        assert_eq!(
            recv(&mut client),
            (24, RuntimeControlMessage::Status(RuntimeStatus::Running))
        );

        // Release notify_exited().
        before_exit_go.open();

        let (ex_corr, ex_msg) = recv(&mut client);
        assert_eq!(ex_corr, 23, "Exited should carry last Terminate corr_id");
        let rec = match ex_msg {
            RuntimeControlMessage::Exited(rec) => rec,
            other => panic!("expected Exited, got {other:?}"),
        };
        assert_eq!(rec.reason, ExitReason::Exited);
        assert_eq!(rec.exit_code, 0);

        // No stray frames after Exited.
        assert_eq!(
            read_frame(&mut client, DEFAULT_MAX_FRAME_PAYLOAD_LEN).unwrap(),
            None
        );
        drop(client);

        let outcome = server_thread
            .join()
            .expect("server thread panicked")
            .unwrap();
        assert_eq!(outcome.exit_record, Some(rec));
        assert_eq!(outcome.live_frames_after_teardown, 0);
    }

    #[test]
    fn command_queue_bound_refuses_pipelined_exec_and_snapshot_while_supervisor_busy() {
        use rvisor_protocol::{RuntimeControlMessage, RuntimeExec, RuntimeStatus};
        use rvisor_warden_control::{
            DEFAULT_MAX_FRAME_PAYLOAD_LEN, error_codes, read_frame, write_frame,
        };

        let tmp = TempDir::new();
        let (args, spec_blob) = prepare_mock_cold_boot(&tmp);
        let sock = args.control_socket.clone();
        let platform = HoldPlatform::new();

        let busy_hit = Gate::new();
        let busy_go = Gate::new();
        let paused_once = Arc::new(AtomicBool::new(false));

        let hooks = ControlTestHooks {
            on_console_resize: Some({
                let hit = Arc::clone(&busy_hit);
                let go = Arc::clone(&busy_go);
                let once = Arc::clone(&paused_once);
                Box::new(move || {
                    if !once.swap(true, Ordering::AcqRel) {
                        hit.open();
                        go.wait(Duration::from_secs(5), "busy_go");
                    }
                })
            }),
            on_leaving_loop: None,
            on_before_notify_exited: None,
        };

        let plat_bg = Arc::clone(&platform);
        let server_thread = thread::spawn(move || {
            run_control_socket_inner(
                &args,
                WardenControlConfig {
                    max_pending_commands: 2,
                    ..WardenControlConfig::default()
                },
                move |boot, _fs| RunningSandbox::launch_with_platform(Arc::clone(&plat_bg), boot),
                ControlRuntimeOptions::default(),
                hooks,
            )
        });

        let mut client = connect_control_with_retry(&sock);
        let recv = |stream: &mut std::os::unix::net::UnixStream| {
            let (hdr, msg) = read_frame(stream, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
                .expect("read frame")
                .expect("expected frame");
            (hdr.correlation_id, msg)
        };

        let start = RuntimeStartColdBoot {
            job_id: JobId::new(9, 2),
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob,
            lease_deadline_ms: 30_000,
        };
        write_frame(&mut client, 1, &RuntimeControlMessage::StartColdBoot(start)).unwrap();
        assert_eq!(recv(&mut client), (1, RuntimeControlMessage::Ready));

        // Pause the supervisor while handling ConsoleResize so it stops taking commands.
        write_frame(
            &mut client,
            10,
            &RuntimeControlMessage::ConsoleResize { rows: 24, cols: 80 },
        )
        .unwrap();
        busy_hit.wait(Duration::from_secs(5), "busy_hit");

        let exec_req = RuntimeExec {
            argv: vec!["/bin/nonexistent".into()],
            env: Vec::new(),
            workdir: None,
            timeout_ms: 5_000,
        };
        let snap_req = RuntimeSnapshot {
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Fork,
            parts: SnapshotParts::FS_AND_MEMORY,
        };

        // Pipeline 2 Execs (filling max_pending_commands = 2), then a 3rd Exec and a Snapshot.
        write_frame(
            &mut client,
            11,
            &RuntimeControlMessage::Exec(exec_req.clone()),
        )
        .unwrap();
        write_frame(
            &mut client,
            12,
            &RuntimeControlMessage::Exec(exec_req.clone()),
        )
        .unwrap();
        write_frame(
            &mut client,
            13,
            &RuntimeControlMessage::Exec(exec_req.clone()),
        )
        .unwrap();
        write_frame(&mut client, 14, &RuntimeControlMessage::Snapshot(snap_req)).unwrap();
        write_frame(&mut client, 15, &RuntimeControlMessage::QueryStatus).unwrap();

        let (c13, m13) = recv(&mut client);
        assert_eq!(c13, 13, "3rd pipelined Exec must be refused immediately");
        assert!(
            matches!(
                m13,
                RuntimeControlMessage::Error {
                    code: error_codes::COMMAND_QUEUE_FULL,
                    ..
                }
            ),
            "expected COMMAND_QUEUE_FULL for corr 13, got {m13:?}"
        );

        let (c14, m14) = recv(&mut client);
        assert_eq!(c14, 14, "pipelined Snapshot past limit must be refused");
        assert!(
            matches!(
                m14,
                RuntimeControlMessage::Error {
                    code: error_codes::COMMAND_QUEUE_FULL,
                    ..
                }
            ),
            "expected COMMAND_QUEUE_FULL for corr 14, got {m14:?}"
        );

        assert_eq!(
            recv(&mut client),
            (15, RuntimeControlMessage::Status(RuntimeStatus::Running))
        );

        // Resume the supervisor: the 2 queued Execs are taken, releasing both slots.
        busy_go.open();

        let mut answered = Vec::new();
        for _ in 0..2 {
            let (corr, msg) = recv(&mut client);
            assert!(
                matches!(msg, RuntimeControlMessage::ExecResult(_)),
                "expected ExecResult for queued exec {corr}, got {msg:?}"
            );
            answered.push(corr);
        }
        answered.sort_unstable();
        assert_eq!(answered, vec![11, 12]);

        // Slots are released: another Exec is admitted and answered with ExecResult.
        write_frame(&mut client, 16, &RuntimeControlMessage::Exec(exec_req)).unwrap();
        let (c16, m16) = recv(&mut client);
        assert_eq!(c16, 16);
        assert!(
            matches!(m16, RuntimeControlMessage::ExecResult(_)),
            "expected ExecResult after slots released, got {m16:?}"
        );

        // Clean shutdown.
        platform.release_exit();
        let (_, ex_msg) = recv(&mut client);
        assert!(matches!(ex_msg, RuntimeControlMessage::Exited(_)));
        drop(client);

        let outcome = server_thread
            .join()
            .expect("server thread panicked")
            .unwrap();
        assert_eq!(outcome.live_frames_after_teardown, 0);
    }
}

#[cfg(all(
    test,
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[path = "gpu_fence_tests.rs"]
mod gpu_fence_tests;
