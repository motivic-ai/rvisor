//! Control-socket supervision mode for `rvisor-warden`.
//!
//! Binds `--control-socket <path>` BEFORE loading blobs or booting any guest,
//! handles `WardenControlMessage` lifecycle transitions (`StartColdBoot`, `Ready`,
//! `Terminate`, `QueryStatus`, `Status`, `RenewLease`, `Exited`, `Error`),
//! enforces monotonic `Terminate { grace_ms }` and `LeaseFence` deadlines,
//! atomically writes `--exit-journal <path>`, and guarantees leak-free teardown.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::LocalDirStore;
use rvisor_kernel_abi::signal::SIGKILL;
use rvisor_kernel_sys::TaskExit;
use rvisor_protocol::{ExitReason, ExitRecord, RECORD_VERSION, WardenStartColdBoot};
use rvisor_warden_control::{
    ControlCommand, ControlError, ExitJournal, WardenControlServer, WardenTerminate,
};

use crate::cli::ControlSocketArgs;
use crate::error::{WardenError, warden_error_codes};
use crate::fs_mount::SandboxFsConfig;
use crate::image::{ResolvedColdBoot, resolve_cold_boot_from_store};
use crate::runtime::{
    RunningSandbox, SandboxCompletion, ensure_host_initialized, monotonic_nanos, now_unix_ms,
};
use crate::tty::HostTerminal;

/// Upper bound on how long the monitor loop sleeps between checking dynamic
/// `LeaseFence` renewals and host termination signals.
const MAX_MONITOR_SLICE: Duration = Duration::from_millis(50);

/// Grace period applied when the warden process itself receives host `SIGTERM`/`SIGINT`
/// while supervising a live guest in control-socket mode.
const HOST_SIGNAL_GRACE_MS: u32 = 5_000;

/// Maximum time to wait after broadcasting `WardenControlMessage::Exited` so
/// connected clients can read the frame cleanly before the listening socket closes.
const EXITED_FLUSH_WAIT: Duration = Duration::from_millis(50);
const EXITED_FLUSH_POLL: Duration = Duration::from_millis(5);

/// Maximum byte length for `WardenControlMessage::Error` text so wire encoding
/// (`u16::MAX` limit) can never fail and wedge `WardenControlServer` in `Starting`.
const MAX_WIRE_ERROR_BYTES: usize = 4_096;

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
/// spawned bridge threads are always joined on normal return, error, or panic
/// (preventing `Arc` refcount cycles from leaking `cmd_bridge` or the socket).
struct ControlCleanupGuard {
    server: Arc<WardenControlServer>,
    guest_bridge: Option<thread::JoinHandle<()>>,
    cmd_bridge: Option<thread::JoinHandle<()>>,
}

impl ControlCleanupGuard {
    fn new(server: Arc<WardenControlServer>) -> Self {
        Self {
            server,
            guest_bridge: None,
            cmd_bridge: None,
        }
    }

    fn shutdown_and_join(&mut self) {
        self.server.shutdown();
        if let Some(h) = self.cmd_bridge.take() {
            let _ = h.join();
        }
        if let Some(h) = self.guest_bridge.take() {
            let _ = h.join();
        }
    }
}

impl Drop for ControlCleanupGuard {
    fn drop(&mut self) {
        self.shutdown_and_join();
    }
}

/// Run `rvisor-warden` in standard control-socket mode using the host's native
/// guest platform backend.
pub fn run_control_socket(args: &ControlSocketArgs) -> Result<ControlRunOutcome, WardenError> {
    run_control_socket_with_fs_launcher(args, |boot, fs| {
        RunningSandbox::launch_with_fs(args.platform, boot, fs)
    })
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
    mut launcher: F,
) -> Result<ControlRunOutcome, WardenError>
where
    F: FnMut(ResolvedColdBoot, SandboxFsConfig) -> Result<RunningSandbox, WardenError>,
{
    // Rule: Bind the listening Unix control socket BEFORE booting any guest.
    // The warden NEVER connects out; the worker connects to it.
    let server = Arc::new(WardenControlServer::bind(&args.control_socket)?);
    let mut cleanup = ControlCleanupGuard::new(Arc::clone(&server));
    let _ = ensure_host_initialized();

    let host_signals = HostStopSignals::install();
    let host_tty = args.tty.and_then(|_| HostTerminal::enter());
    let tty = host_tty.as_ref().and_then(HostTerminal::size).or(args.tty);
    let mut launcher = |boot: ResolvedColdBoot, fs: SandboxFsConfig| {
        launcher(boot, SandboxFsConfig { tty, ..fs })
    };

    // Phase 1: Wait in `Idle` until a valid `StartColdBoot` boots a sandbox,
    // or a `Terminate` / host stop signal ends the idle warden cleanly.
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
                match start_sandbox_from_blob_dir(&args.blob_dir, &req, &mut launcher) {
                    Ok(sandbox) => break (req, sandbox),
                    Err(err) => {
                        eprintln!("rvisor-warden: cold boot failed: {err}");
                        notify_start_failed_bounded(&server, err.error_code(), &err.to_string());
                    }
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
            Ok(Some(_)) => {
                // Ignore future non-exhaustive control commands while Idle.
                continue;
            }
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

    // Spawn supervision bridge threads BEFORE advertising `Ready` so a thread-spawn
    // failure never falsely reports `Ready` or skips `ExitJournal`.
    let (event_tx, event_rx) = mpsc::channel::<MonitorEvent>();

    let guest_done_rx = sandbox
        .take_completion_rx()
        .expect("fresh RunningSandbox owns completion receiver");
    let guest_tx = event_tx.clone();
    match thread::Builder::new()
        .name("warden-guest-watch".into())
        .spawn(move || {
            let comp = guest_done_rx.recv().unwrap_or(SandboxCompletion {
                result: Err(rvisor_kernel_sys::RunLoopError::Platform(
                    rvisor_kernel_core::PlatformError::Backend(-1),
                )),
                stats: None,
                live_frames_after_teardown: 0,
            });
            let _ = guest_tx.send(MonitorEvent::GuestDone(comp));
        }) {
        Ok(h) => cleanup.guest_bridge = Some(h),
        Err(err) => {
            let _ = sandbox.send_sigkill();
            drop(sandbox);
            notify_start_failed_bounded(
                &server,
                warden_error_codes::INTERNAL_ERROR,
                &format!("failed to spawn guest watch thread: {err}"),
            );
            cleanup.shutdown_and_join();
            return Err(WardenError::ThreadSpawn(err));
        }
    }

    let cmd_server = Arc::clone(&server);
    let cmd_tx = event_tx;
    match thread::Builder::new()
        .name("warden-cmd-watch".into())
        .spawn(move || {
            while let Ok(cmd) = cmd_server.recv_command() {
                if cmd_tx.send(MonitorEvent::Command(cmd)).is_err() {
                    break;
                }
            }
        }) {
        Ok(h) => cleanup.cmd_bridge = Some(h),
        Err(err) => {
            let _ = sandbox.send_sigkill();
            drop(sandbox);
            notify_start_failed_bounded(
                &server,
                warden_error_codes::INTERNAL_ERROR,
                &format!("failed to spawn command watch thread: {err}"),
            );
            cleanup.shutdown_and_join();
            return Err(WardenError::ThreadSpawn(err));
        }
    }

    // Phase 2: Transition control server to `Running` and reply `Ready` BEFORE
    // polling guest completion so `Ready` can never be overtaken by `Exited` even
    // for an instantaneous guest binary.
    if let Err(err) = server.notify_ready() {
        let _ = sandbox.send_sigkill();
        drop(sandbox);
        cleanup.shutdown_and_join();
        return Err(WardenError::Control(err));
    }

    // Phase 3: Supervise the running guest on a unified event channel driven by
    // guest completion, incoming control commands, `Terminate` grace deadlines,
    // dynamic `LeaseFence` monitoring, and host termination signals.
    let mut term_state = TerminationState::default();
    let mut lease_expired = false;
    let mut host_signal_forwarded = false;

    let completion = loop {
        // Drain any already-queued completion or commands BEFORE sampling the
        // lease fence so a guest that already finished `exit_group(0)` is never
        // misclassified as lease-expired.
        let mut drained_done = None;
        while let Ok(ev) = event_rx.try_recv() {
            match ev {
                MonitorEvent::GuestDone(comp) => {
                    drained_done = Some(comp);
                    break;
                }
                MonitorEvent::Command(ControlCommand::Terminate(WardenTerminate { grace_ms })) => {
                    term_state.apply_terminate(&sandbox, grace_ms);
                }
                MonitorEvent::Command(_) => {}
            }
        }
        if let Some(comp) = drained_done {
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
            term_state.forced_kill = true;
            let _ = sandbox.send_sigkill();
        }

        // Check host SIGTERM/SIGINT forwarded to the warden process itself.
        if !host_signal_forwarded && host_signals.is_triggered() {
            host_signal_forwarded = true;
            term_state.apply_terminate(&sandbox, HOST_SIGNAL_GRACE_MS);
        }

        if let Some(size) = host_tty.as_ref().and_then(HostTerminal::take_resize) {
            sandbox.resize_tty(size);
        }

        // Check monotonic grace-period expiration for `Terminate { grace_ms }`.
        term_state.enforce_deadline(&sandbox);

        let active_fence = if lease_expired || term_state.forced_kill {
            None
        } else {
            server.lease_fence()
        };
        let wait = compute_next_wait(&term_state, active_fence);
        match event_rx.recv_timeout(wait) {
            Ok(MonitorEvent::GuestDone(comp)) => break comp,
            Ok(MonitorEvent::Command(ControlCommand::Terminate(WardenTerminate { grace_ms }))) => {
                term_state.apply_terminate(&sandbox, grace_ms);
            }
            Ok(MonitorEvent::Command(_)) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break SandboxCompletion {
                    result: Err(rvisor_kernel_sys::RunLoopError::Platform(
                        rvisor_kernel_core::PlatformError::Backend(-1),
                    )),
                    stats: None,
                    live_frames_after_teardown: 0,
                };
            }
        }
    };

    // Ensure the guest runner and bridge thread have fully joined (stub processes
    // and extents were already reaped/released inside the runner before sending
    // `SandboxCompletion`).
    sandbox.finish_after_completion();
    if let Some(h) = cleanup.guest_bridge.take() {
        let _ = h.join();
    }

    // Build exact ExitRecord.
    let record = build_exit_record(
        &start_req,
        &completion,
        term_state.forced_kill,
        lease_expired,
    );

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

    // Broadcast `WardenControlMessage::Exited` to all connected clients.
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

fn start_sandbox_from_blob_dir<F>(
    blob_dir: &std::path::Path,
    req: &WardenStartColdBoot,
    launcher: &mut F,
) -> Result<RunningSandbox, WardenError>
where
    F: FnMut(ResolvedColdBoot, SandboxFsConfig) -> Result<RunningSandbox, WardenError>,
{
    let store = LocalDirStore::open(blob_dir)?;
    let boot = resolve_cold_boot_from_store(&store, &req.spec_blob)?;
    launcher(boot, SandboxFsConfig::for_job(req.job_id))
}

enum MonitorEvent {
    GuestDone(SandboxCompletion),
    Command(ControlCommand),
}

#[derive(Default)]
struct TerminationState {
    sigterm_sent: bool,
    kill_deadline_ns: Option<u64>,
    forced_kill: bool,
}

impl TerminationState {
    fn apply_terminate(&mut self, sandbox: &RunningSandbox, grace_ms: u32) {
        if self.forced_kill {
            return;
        }
        if grace_ms == 0 {
            self.forced_kill = true;
            self.kill_deadline_ns = None;
            let _ = sandbox.send_sigkill();
            return;
        }

        if !self.sigterm_sent {
            self.sigterm_sent = true;
            let _ = sandbox.send_sigterm();
        }
        // On duplicate non-zero Terminate calls, only tighten `kill_deadline_ns`
        // below without re-delivering SIGTERM (preserving `SA_RESETHAND` handlers).

        let grace_ns = u64::from(grace_ms).saturating_mul(1_000_000);
        let candidate = monotonic_nanos().saturating_add(grace_ns);
        self.kill_deadline_ns = Some(match self.kill_deadline_ns {
            Some(existing) => existing.min(candidate),
            None => candidate,
        });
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

fn compute_next_wait(
    term: &TerminationState,
    lease_fence: Option<rvisor_warden_control::LeaseFence>,
) -> Duration {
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
    start: &WardenStartColdBoot,
    completion: &SandboxCompletion,
    forced_kill: bool,
    lease_expired: bool,
) -> ExitRecord {
    let (reason, exit_code) = match completion.result {
        Ok(TaskExit::Exited(code) | TaskExit::GroupExited(code)) => (ExitReason::Exited, code),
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
