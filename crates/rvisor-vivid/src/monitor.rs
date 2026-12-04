//! Warden-control lifecycle supervisor for a Vivid virtual machine.
//!
//! Binds one Unix control socket (`WardenControlServer`), starts a host-architecture Vivid
//! machine on `StartColdBoot`, enforces the monotonic `LeaseFence`, writes an
//! atomic `ExitJournal` before broadcasting `Exited`, and refuses unsupported
//! requests without ending a running machine.

mod agent;

use agent::{Agent, Answers, Destination};
use core::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_kernel_core::PlatformError;
use rvisor_protocol::{
    ExitReason, ExitRecord, RECORD_VERSION, WardenExecResult, WardenStartColdBoot,
};
use rvisor_warden_control::{
    ControlCommand, ControlError, ControlHandle, ExitJournal, WardenControlConfig,
    WardenControlServer,
};

use crate::block::{Block, BlockBackend, FileBlockBackend};
use crate::console;
use crate::error::Error;
use crate::machine::{ConsoleConfig, ExtraDevices, MachineConfig, MachineExit, UnbootedMachine};

#[cfg(target_arch = "aarch64")]
use crate::arm64::{Arm64Machine as HostMachine, layout::MIN_RAM_BYTES};
#[cfg(target_arch = "x86_64")]
use crate::x86_64::{X86_64Machine as HostMachine, layout::MIN_RAM_BYTES};
#[cfg(target_arch = "aarch64")]
use rvisor_kernel_platform::kvm::arm64::Arm64 as HostArch;
#[cfg(target_arch = "x86_64")]
use rvisor_kernel_platform::kvm::x86_64::X86_64 as HostArch;

/// Default vCPU count when `--vcpus` is omitted.
pub const DEFAULT_VCPUS: u8 = 1;

/// Default guest RAM size in MiB when `--memory-mib` is omitted.
pub const DEFAULT_MEMORY_MIB: u64 = 256;

const BLOCK_QUEUE_SIZE: u16 = 256;
const CONSOLE_OUTPUT_RING_BYTES: usize = 64 * 1024;
const CONSOLE_INPUT_RING_BYTES: usize = 4096;
const CAPTURED_OUTPUT_BYTES: usize = 4096;
// Requested `SO_SNDBUF` for accepted control sockets; Linux doubles this to 212,992 bytes,
// bounding per-client kernel buffering independently of host `net.core.wmem_default`.
const CONTROL_SEND_BUFFER_BYTES: usize = 106_496;

const IDLE_RECV_TIMEOUT: Duration = Duration::from_millis(50);
const SUPERVISE_SLICE: Duration = Duration::from_millis(10);
const START_FAILED_FLUSH_WAIT: Duration = Duration::from_millis(50);
const EXITED_FLUSH_WAIT: Duration = Duration::from_millis(500);
const ANSWER_FLUSH_WAIT: Duration = Duration::from_millis(100);
// Bounds a turn so a busy client cannot starve the fence, the agent or the exit.
const COMMAND_BATCH: usize = 64;
const FLUSH_POLL: Duration = Duration::from_millis(2);
const SIGKILL: i32 = 9;
const O_NONBLOCK: i32 = 0o4000;

/// Structured negative error codes reported on the warden control protocol.
///
/// Reuses `rvisor-warden`'s `-11..=-16` codes (disjoint from
/// `rvisor_warden_control::error_codes` `-1..=-7`) and Linux `-EOPNOTSUPP` (`-95`).
///
/// TODO(#2907): re-export `-11..=-16` and `-95` from `rvisor_warden_control::error_codes`
/// once the shared warden/Vivid error-code unification lands there.
pub mod error_codes {
    /// Kernel, initial RAM disk, or block disk image could not be opened.
    pub const IMAGE_RESOLVE_FAILED: i32 = -11;
    /// Host KVM backend is unavailable.
    pub const UNSUPPORTED_PLATFORM: i32 = -12;
    /// Kernel image, load bounds, or command line was invalid.
    pub const ELF_LOAD_FAILED: i32 = -13;
    /// KVM, guest RAM, vCPU, or virtio device initialization failed.
    pub const RUNTIME_INIT_FAILED: i32 = -14;
    /// Internal monitor or thread-spawn failure.
    pub const INTERNAL_ERROR: i32 = -15;
    /// Snapshot or restore operation failed.
    pub const SNAPSHOT_FAILED: i32 = -16;
    /// Operation is not supported (`-EOPNOTSUPP`).
    pub const EOPNOTSUPP: i32 = -95;
}

/// Configuration for [`run_monitor`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MonitorConfig {
    /// Listening Unix control socket path.
    pub control_socket: PathBuf,
    /// Atomic exit-journal output path.
    pub exit_journal: PathBuf,
    /// Path to the uncompressed Linux kernel (ELF on x86-64, flat `Image` on arm64).
    pub kernel: PathBuf,
    /// Optional uncompressed cpio archive to load at boot.
    pub initrd: Option<PathBuf>,
    /// Optional path to a writable root disk image (never created or copied).
    pub root_disk: Option<PathBuf>,
    /// Optional disks for the initial RAM disk's init to mount as an overlay.
    pub overlay: Option<OverlayDisks>,
    /// Number of vCPUs, up to the host architecture's limit.
    pub vcpus: u8,
    /// Guest RAM size in MiB, subject to the host architecture's layout.
    pub memory_mib: u64,
    /// With an agent channel, time allowed for the guest to answer hello.
    pub agent_timeout: Option<Duration>,
    /// Extra kernel command-line arguments appended after the machine defaults.
    pub cmdline: String,
}

/// Disk images for a guest overlay root.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OverlayDisks {
    /// Read-only lower disk attached as `/dev/vda`.
    pub lower: PathBuf,
    /// Existing writable upper disk attached as `/dev/vdb`.
    pub upper: PathBuf,
}

/// Result of a clean [`run_monitor`] run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MonitorOutcome {
    /// Recorded [`ExitRecord`] if the machine started and ended, or `None` if the
    /// monitor exited before running a machine (start failure or idle terminate).
    pub exit_record: Option<ExitRecord>,
}

/// Fatal monitor infrastructure error (socket bind/accept or exit-journal I/O).
#[derive(Debug)]
pub enum MonitorError {
    /// Control-socket bind or server error.
    Control(ControlError),
    /// Host filesystem error while preparing directories or writing the exit journal.
    Io {
        /// Short operation description.
        context: &'static str,
        /// Path that failed.
        path: PathBuf,
        /// Underlying I/O error.
        source: io::Error,
    },
}

impl fmt::Display for MonitorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Control(err) => write!(f, "control server error: {err}"),
            Self::Io {
                context,
                path,
                source,
            } => write!(f, "{context} {}: {source}", path.display()),
        }
    }
}

impl std::error::Error for MonitorError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Control(err) => Some(err),
            Self::Io { source, .. } => Some(source),
        }
    }
}

struct StartFailure {
    code: i32,
    message: String,
}

/// Map a [`crate::Error`] encountered while building or starting a machine to a
/// control-protocol `(code, message)` pair.
fn classify_vivid_error(err: Error) -> (i32, String) {
    let code = match err {
        Error::Platform(PlatformError::Unsupported) => error_codes::UNSUPPORTED_PLATFORM,
        Error::ElfTruncated
        | Error::ElfBadMagic
        | Error::ElfUnsupportedClass(_)
        | Error::ElfUnsupportedEndianness(_)
        | Error::ElfUnsupportedType(_)
        | Error::ElfUnsupportedMachine { .. }
        | Error::ElfInvalidProgramHeaderSize(_)
        | Error::ElfTooManyProgramHeaders { .. }
        | Error::ElfFileSizeExceedsMemSize { .. }
        | Error::ElfArithmeticOverflow
        | Error::ElfSegmentOutOfFileBounds { .. }
        | Error::ElfSegmentBelowLowest { .. }
        | Error::ElfOverlappingSegments
        | Error::ElfNoLoadSegments
        | Error::ElfEntryOutsideSegments { .. }
        | Error::ImageBaseNotAligned { .. }
        | Error::ImageTruncated
        | Error::ImageBadMagic
        | Error::ImageBigEndian
        | Error::ImageZeroSize
        | Error::ImageFileExceedsImageSize { .. }
        | Error::ImageTextOffsetTooLarge { .. }
        | Error::InvalidKernelRange { .. }
        | Error::KernelOverlapsBootData { .. }
        | Error::KernelOutsideRam { .. }
        | Error::KernelAboveIdentityMap { .. }
        | Error::CmdlineTooLong { .. }
        | Error::CmdlineNotAscii
        | Error::CmdlineContainsNul => error_codes::ELF_LOAD_FAILED,
        Error::ThreadSpawn(_) => error_codes::INTERNAL_ERROR,
        Error::SnapshotBadMagic
        | Error::SnapshotUnsupportedVersion(_)
        | Error::SnapshotTruncated
        | Error::SnapshotMalformed(_)
        | Error::SnapshotConfigMismatch { .. } => error_codes::SNAPSHOT_FAILED,
        _ => error_codes::RUNTIME_INIT_FAILED,
    };
    (code, err.to_string())
}

/// Map a [`MachineExit`] and lease-expiry state to `(ExitReason, exit_code)`.
fn map_exit_outcome(exit: &MachineExit, lease_expired: bool) -> (ExitReason, i32) {
    match exit {
        MachineExit::PowerOff | MachineExit::Reset => (ExitReason::Exited, 0),
        MachineExit::Error { .. } | MachineExit::DeviceError { .. } => (ExitReason::Failed, -1),
        MachineExit::Stopped => {
            if lease_expired {
                (ExitReason::Failed, -1)
            } else {
                (ExitReason::Killed, SIGKILL)
            }
        }
    }
}

/// Run the Vivid monitor lifecycle until the machine ends, startup fails, or the
/// server is terminated while idle.
pub fn run_monitor(config: &MonitorConfig) -> Result<MonitorOutcome, MonitorError> {
    create_parent_dir(&config.control_socket, "create control socket directory")?;
    create_parent_dir(&config.exit_journal, "create exit journal directory")?;

    let server = WardenControlServer::bind_with_config(
        &config.control_socket,
        WardenControlConfig {
            send_buffer_size: Some(CONTROL_SEND_BUFFER_BYTES),
            ..WardenControlConfig::default()
        },
    )
    .map_err(MonitorError::Control)?;

    let (start_req, machine, agent_socket) = loop {
        match server.recv_command_timeout(IDLE_RECV_TIMEOUT) {
            Ok(None) => {}
            Ok(Some(ControlCommand::StartColdBoot(req))) => {
                if let Err(fail) = validate_start_cold_boot(config, &req) {
                    let _ = server.notify_start_failed(fail.code, fail.message);
                    continue;
                }
                match open_and_start_machine(config) {
                    Ok((machine, agent_socket)) => break (req, machine, agent_socket),
                    Err(fail) => {
                        let _ = server.notify_start_failed(fail.code, fail.message);
                        wait_for_clients_to_drain(&server, START_FAILED_FLUSH_WAIT);
                        server.shutdown();
                        return Ok(MonitorOutcome { exit_record: None });
                    }
                }
            }
            Ok(Some(ControlCommand::StartFromManifest(_))) => {
                let _ = server.notify_start_failed(
                    error_codes::EOPNOTSUPP,
                    "StartFromManifest is not supported by rvisor-vivid-monitor",
                );
            }
            Ok(Some(ControlCommand::Terminate(_))) => {
                server.shutdown();
                return Ok(MonitorOutcome { exit_record: None });
            }
            Ok(Some(ControlCommand::Exec {
                client_id,
                correlation_id,
                ..
            })) => {
                refuse_exec(&server.handle(), client_id, correlation_id);
            }
            Ok(Some(ControlCommand::Snapshot {
                client_id,
                correlation_id,
                ..
            })) => {
                refuse_snapshot(&server.handle(), client_id, correlation_id);
            }
            Ok(Some(ControlCommand::ConsoleResize { rows, cols })) => {
                eprintln!(
                    "rvisor-vivid-monitor: ignoring ConsoleResize ({rows}x{cols}) while idle"
                );
            }
            // `ControlCommand` is `#[non_exhaustive]`; log any future variant rather than silently dropping it.
            Ok(Some(other)) => {
                eprintln!(
                    "rvisor-vivid-monitor: unsupported control command while idle: {other:?}"
                );
            }
            Err(ControlError::Shutdown) => {
                server.shutdown();
                return Ok(MonitorOutcome { exit_record: None });
            }
            Err(err) => {
                server.shutdown();
                return Err(MonitorError::Control(err));
            }
        }
    };

    thread::scope(|scope| supervise(scope, config, &server, start_req, machine, agent_socket))
}

fn supervise<'scope>(
    scope: &'scope thread::Scope<'scope, '_>,
    config: &MonitorConfig,
    server: &WardenControlServer,
    start_req: WardenStartColdBoot,
    mut machine: HostMachine,
    agent_socket: Option<UnixStream>,
) -> Result<MonitorOutcome, MonitorError> {
    let answers = Answers::new(scope, server);
    let (mut startup, mut agent) = (None, None);
    match config.agent_timeout.zip(agent_socket) {
        Some((timeout, socket)) => {
            let deadline = bounded_deadline(Instant::now(), timeout);
            match Agent::start(scope, socket, machine.console_output(), deadline) {
                Ok(started) => (startup, agent) = (Some(deadline), Some(started)),
                Err(err) => return failed_agent_start(server, &mut machine, &err.to_string()),
            }
        }
        None => notify_ready(server, &mut machine)?,
    }

    let mut lease_expired = false;
    let mut terminate_deadline: Option<Instant> = None;
    let machine_exit = loop {
        let mut stop_now = false;
        for _ in 0..COMMAND_BATCH {
            match server.try_recv_command() {
                Ok(Some(ControlCommand::Terminate(term))) => {
                    if term.grace_ms == 0 || startup.is_some() {
                        stop_now = true;
                        break;
                    }
                    let candidate = bounded_deadline(
                        Instant::now(),
                        Duration::from_millis(u64::from(term.grace_ms)),
                    );
                    terminate_deadline = Some(match terminate_deadline {
                        Some(existing) => existing.min(candidate),
                        None => candidate,
                    });
                }
                Ok(Some(ControlCommand::Exec {
                    request,
                    admitted_at,
                    client_id,
                    correlation_id,
                })) => {
                    let dest = Destination {
                        client_id,
                        correlation_id,
                    };
                    // The server admits an Exec only after Ready, which follows the hello.
                    if let Some(agent) = &mut agent {
                        agent.enqueue(dest, request, admitted_at);
                    } else if config.agent_timeout.is_some() {
                        answers.fail(dest, "guest agent disconnected");
                    } else {
                        answers.refuse_exec(dest);
                    }
                }
                Ok(Some(ControlCommand::Snapshot {
                    client_id,
                    correlation_id,
                    ..
                })) => answers.refuse_snapshot(Destination {
                    client_id,
                    correlation_id,
                }),
                Ok(Some(ControlCommand::ConsoleResize { rows, cols })) => {
                    // `rvisor-vivid-monitor` does not attach an interactive PTY or negotiate
                    // `VIRTIO_CONSOLE_F_SIZE`, and `ConsoleResize` is a fire-and-forget wire
                    // notification with no reply correlation ID. Log rather than silently drop.
                    eprintln!(
                        "rvisor-vivid-monitor: ignoring unsupported ConsoleResize ({rows}x{cols})"
                    );
                }
                Ok(Some(ControlCommand::StartColdBoot(_))) => {
                    eprintln!("rvisor-vivid-monitor: unexpected StartColdBoot while running");
                }
                Ok(Some(ControlCommand::StartFromManifest(_))) => {
                    eprintln!("rvisor-vivid-monitor: unexpected StartFromManifest while running");
                }
                // `ControlCommand` is `#[non_exhaustive]`; log any future variant rather than silently dropping it.
                Ok(Some(other)) => {
                    eprintln!(
                        "rvisor-vivid-monitor: unsupported control command while running: {other:?}"
                    );
                }
                Ok(None) => break,
                Err(_) => {
                    stop_now = true;
                    break;
                }
            }
        }
        if stop_now {
            break machine.stop();
        }

        let now = Instant::now();
        let mut wait = SUPERVISE_SLICE;
        if let Some(fence) = server.lease_fence() {
            if fence.is_expired_at(now) {
                lease_expired = true;
                break machine.stop();
            }
            wait = wait.min(fence.remaining_at(now));
        }
        if let Some(deadline) = terminate_deadline {
            if now >= deadline {
                break machine.stop();
            }
            wait = wait.min(deadline - now);
        } else if server.terminate_requested() {
            // A `Terminate` is queued behind the current command batch; re-poll immediately so
            // we observe its `grace_ms` without waiting a full `SUPERVISE_SLICE`.
            wait = Duration::ZERO;
        }

        if let Some(session) = &mut agent {
            match session.poll(&answers) {
                Ok(true) => {
                    notify_ready(server, &mut machine)?;
                    startup = None;
                }
                Ok(false) => {}
                Err(_) if startup.is_some() => {
                    return failed_agent_start(server, &mut machine, "channel closed");
                }
                Err(_) => agent
                    .take()
                    .unwrap()
                    .fail_pending(&answers, "guest agent disconnected"),
            }
        }
        if let Some(deadline) = startup {
            if now >= deadline {
                return failed_agent_start(server, &mut machine, "timeout");
            }
            wait = wait.min(deadline - now);
        }
        if let Some(exit) = machine.wait_exit(now + wait) {
            if startup.is_some() {
                return failed_agent_start(server, &mut machine, &format!("{exit:?}"));
            }
            break exit;
        }
    };
    // Every vCPU and device thread is already joined by `wait_exit` or `stop`.
    server.close_admission();
    drop(machine);
    if let Some(agent) = agent {
        agent.fail_pending(&answers, "machine ended");
    }

    let (reason, exit_code) = map_exit_outcome(&machine_exit, lease_expired);
    let record = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: start_req.job_id,
        reason,
        worker_id: start_req.worker_id,
        epoch: start_req.epoch,
        attempt: start_req.attempt,
        exit_code,
        exited_at_unix_ms: now_unix_ms(),
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };

    // Persist exit journal atomically before emitting `Exited` so observers never race the rename.
    let journal_res = write_exit_journal(&config.exit_journal, &record);
    // Admission is already closed above, so draining to empty answers every admitted Exec and
    // Snapshot before `Exited`; any request arriving afterward receives `INVALID_STATE` from
    // the control server.
    fail_commands(server, &answers, config.agent_timeout.is_some());
    answers.flush(ANSWER_FLUSH_WAIT);
    let _ = server.notify_exited(record);

    wait_for_clients_to_drain(server, EXITED_FLUSH_WAIT);
    server.shutdown();

    journal_res?;
    Ok(MonitorOutcome {
        exit_record: Some(record),
    })
}

fn notify_ready(
    server: &WardenControlServer,
    machine: &mut HostMachine,
) -> Result<(), MonitorError> {
    server.notify_ready().map_err(|err| {
        let _ = machine.stop();
        server.shutdown();
        MonitorError::Control(err)
    })
}

fn fail_commands(server: &WardenControlServer, answers: &Answers<'_, '_>, agent: bool) {
    while let Ok(Some(command)) = server.try_recv_command() {
        match command {
            ControlCommand::Exec {
                client_id,
                correlation_id,
                ..
            } => {
                let dest = Destination {
                    client_id,
                    correlation_id,
                };
                if agent {
                    answers.fail(dest, "machine ended");
                } else {
                    answers.refuse_exec(dest);
                }
            }
            ControlCommand::Snapshot {
                client_id,
                correlation_id,
                ..
            } => answers.refuse_snapshot(Destination {
                client_id,
                correlation_id,
            }),
            ControlCommand::Terminate(_)
            | ControlCommand::ConsoleResize { .. }
            | ControlCommand::StartColdBoot(_)
            | ControlCommand::StartFromManifest(_) => {}
            // `ControlCommand` is `#[non_exhaustive]`; log any future variant rather than silently dropping it.
            other => {
                eprintln!(
                    "rvisor-vivid-monitor: unsupported control command during shutdown drain: {other:?}"
                );
            }
        }
    }
}

/// Validates every field of a [`WardenStartColdBoot`] payload before booting a machine.
///
/// `job_id`, `worker_id`, `attempt`, and `epoch` are carried into the terminal [`ExitRecord`].
/// `lease_deadline_ms` must be non-zero (enforced by [`WardenControlServer::lease_fence`]).
/// `rvisor-vivid-monitor` has no blob store of its own: a non-zero `spec_blob` is accepted only
/// when `rvisor-worker` has already materialized the image into `--lower-disk`/`--upper-disk`
/// overlay disks.
fn validate_start_cold_boot(
    config: &MonitorConfig,
    req: &WardenStartColdBoot,
) -> Result<(), StartFailure> {
    let WardenStartColdBoot {
        job_id: _,
        worker_id: _,
        attempt: _,
        epoch: _,
        spec_blob,
        lease_deadline_ms,
    } = req;
    if *lease_deadline_ms == 0 {
        return Err(StartFailure {
            code: error_codes::RUNTIME_INIT_FAILED,
            message: String::from("StartColdBoot lease_deadline_ms must be non-zero"),
        });
    }
    if !spec_blob.is_zero() && config.overlay.is_none() {
        return Err(StartFailure {
            code: error_codes::EOPNOTSUPP,
            message: String::from(
                "StartColdBoot with non-zero spec_blob requires pre-resolved --lower-disk/--upper-disk overlay disks",
            ),
        });
    }
    Ok(())
}

fn failed_agent_start(
    server: &WardenControlServer,
    machine: &mut HostMachine,
    reason: &str,
) -> Result<MonitorOutcome, MonitorError> {
    machine.stop();
    let tail = machine.console_output().snapshot();
    let message = format!(
        "guest agent did not answer hello ({reason}); console: {}",
        String::from_utf8_lossy(&tail)
    );
    if let Err(err) = server.notify_start_failed(error_codes::RUNTIME_INIT_FAILED, message) {
        server.shutdown();
        return Err(MonitorError::Control(err));
    }
    wait_for_clients_to_drain(server, START_FAILED_FLUSH_WAIT);
    server.shutdown();
    Ok(MonitorOutcome { exit_record: None })
}

/// Cap deadline arithmetic so an extreme CLI/wire timeout cannot overflow `Instant` and panic.
fn bounded_deadline(base: Instant, timeout: Duration) -> Instant {
    // 10 years is far beyond any real monitor timeout and safely below Linux/macOS `Instant` limits.
    const MAX_DEADLINE_SPAN: Duration = Duration::from_secs(10 * 365 * 24 * 60 * 60);
    base.checked_add(timeout)
        .unwrap_or_else(|| base + MAX_DEADLINE_SPAN)
}

fn open_and_start_machine(
    config: &MonitorConfig,
) -> Result<(HostMachine, Option<UnixStream>), StartFailure> {
    if let Some(overlay) = &config.overlay {
        if config.root_disk.is_some() {
            return Err(StartFailure {
                code: error_codes::RUNTIME_INIT_FAILED,
                message: "--lower-disk and --upper-disk conflict with --root-disk".into(),
            });
        }
        if config.initrd.is_none() {
            return Err(StartFailure {
                code: error_codes::RUNTIME_INIT_FAILED,
                message: "--lower-disk and --upper-disk require --initrd".into(),
            });
        }
        // Against a caller's slip, not a boundary: the paths are read again when opened.
        if let (Ok(lower), Ok(upper)) = (fs::metadata(&overlay.lower), fs::metadata(&overlay.upper))
            && (lower.dev(), lower.ino()) == (upper.dev(), upper.ino())
        {
            return Err(StartFailure {
                code: error_codes::RUNTIME_INIT_FAILED,
                message: "--lower-disk and --upper-disk name one file".into(),
            });
        }
    }
    let mut kernel_file = File::open(&config.kernel).map_err(|err| StartFailure {
        code: error_codes::IMAGE_RESOLVE_FAILED,
        message: format!("failed to open kernel {}: {err}", config.kernel.display()),
    })?;

    let mut extra = ExtraDevices::default();
    let root_disk = if let Some(overlay) = &config.overlay {
        let lower = open_disk(&overlay.lower, "lower", true)?;
        extra.disks.push(open_disk(&overlay.upper, "upper", false)?);
        Some(lower)
    } else {
        config
            .root_disk
            .as_deref()
            .map(|path| open_disk(path, "root", false))
            .transpose()?
    };

    let ram_bytes = config
        .memory_mib
        .checked_mul(1024 * 1024)
        .ok_or_else(|| StartFailure {
            code: error_codes::RUNTIME_INIT_FAILED,
            message: format!("memory_mib {} overflows byte count", config.memory_mib),
        })?;

    let initrd = config
        .initrd
        .as_deref()
        .map(|path| read_initrd(path, ram_bytes))
        .transpose()?;

    let machine_cfg = MachineConfig {
        initrd,
        extra_cmdline: extra_cmdline(
            config.overlay.is_some(),
            config.agent_timeout.is_some(),
            &config.cmdline,
        ),
        agent_channel: config.agent_timeout.map(|_| Default::default()),
        root_disk,
        extra,
        ..machine_config(ram_bytes, config.vcpus)
    };
    let prepared =
        HostMachine::build(machine_cfg, &mut kernel_file).map_err(start_failure_from_vivid)?;
    // Taken before the vCPUs run: a machine that ends drops the end it still holds.
    let agent_socket = prepared.take_agent_channel();
    let machine = prepared.start().map_err(start_failure_from_vivid)?;
    Ok((machine, agent_socket))
}

fn open_disk(
    path: &Path,
    name: &str,
    read_only: bool,
) -> Result<Block<Box<dyn BlockBackend>>, StartFailure> {
    let fail = |what: &dyn fmt::Display| StartFailure {
        code: error_codes::IMAGE_RESOLVE_FAILED,
        message: format!("failed to open {name} disk {}: {what}", path.display()),
    };
    // Without `O_NONBLOCK` a read-only open of a FIFO waits for a writer that may never come.
    let file = OpenOptions::new()
        .read(true)
        .write(!read_only)
        .custom_flags(O_NONBLOCK)
        .open(path)
        .map_err(|err| fail(&err))?;
    if !file.metadata().map_err(|err| fail(&err))?.is_file() {
        return Err(fail(&"not a regular file"));
    }
    let backend = FileBlockBackend::new(file).map_err(|err| StartFailure {
        code: error_codes::RUNTIME_INIT_FAILED,
        message: format!("invalid {name} disk {}: {err}", path.display()),
    })?;
    Block::new(
        Box::new(backend) as Box<dyn BlockBackend>,
        read_only,
        BLOCK_QUEUE_SIZE,
    )
    .map_err(start_failure_from_vivid)
}

fn extra_cmdline(overlay: bool, agent: bool, cmdline: &str) -> String {
    [
        overlay.then_some("rvisor.lower=/dev/vda rvisor.upper=/dev/vdb"),
        agent.then_some("rvisor.agent=/dev/hvc1"),
        (!cmdline.is_empty()).then_some(cmdline),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ")
}

/// Returns the machine view digest of a minimum-size monitor machine before loading a kernel.
pub fn probe_kvm() -> Result<[u8; 32], Error> {
    let machine = UnbootedMachine::<HostArch>::new(machine_config(MIN_RAM_BYTES, 1))?;
    Ok(machine.view_digest())
}

fn machine_config(ram_bytes: u64, vcpus: u8) -> MachineConfig {
    MachineConfig {
        ram_bytes,
        vcpus,
        initrd: None,
        extra_cmdline: String::new(),
        console: ConsoleConfig {
            output_capacity: CONSOLE_OUTPUT_RING_BYTES,
            input_capacity: CONSOLE_INPUT_RING_BYTES,
            input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: None,
        output_capacity: CAPTURED_OUTPUT_BYTES,
        agent_channel: None,
        extra: ExtraDevices::default(),
    }
}

/// Reads a regular file of at most `ram_bytes`. A pipe or a device is refused without waiting
/// for it, so the read cannot outlast the start's lease on a writer that never comes.
fn read_initrd(path: &Path, ram_bytes: u64) -> Result<Vec<u8>, StartFailure> {
    let fail = |what: &dyn fmt::Display| StartFailure {
        code: error_codes::IMAGE_RESOLVE_FAILED,
        message: format!("failed to read initial RAM disk {}: {what}", path.display()),
    };
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open(path)
        .map_err(|err| fail(&err))?;
    let meta = file.metadata().map_err(|err| fail(&err))?;
    if !meta.is_file() {
        return Err(fail(&"not a regular file"));
    }
    if meta.len() > ram_bytes {
        return Err(start_failure_from_vivid(Error::InitrdTooLarge));
    }
    match read_at_most(file, ram_bytes).map_err(|err| fail(&err))? {
        Some(bytes) => Ok(bytes),
        None => Err(start_failure_from_vivid(Error::InitrdTooLarge)),
    }
}

/// Reads at most `limit` bytes. Returns `Ok(None)` if the reader grows past `limit`
/// so a growing initrd fails cleanly instead of booting a silently truncated cpio archive.
fn read_at_most(reader: impl Read, limit: u64) -> io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    reader
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Ok(None);
    }
    Ok(Some(bytes))
}

fn start_failure_from_vivid(err: Error) -> StartFailure {
    let (code, message) = classify_vivid_error(err);
    StartFailure { code, message }
}

fn refuse_exec(control: &ControlHandle, client_id: u64, correlation_id: u64) {
    let _ = control.notify_exec_result(
        client_id,
        correlation_id,
        WardenExecResult::Failed {
            code: error_codes::EOPNOTSUPP,
            message: String::from("Exec is not supported by rvisor-vivid-monitor"),
        },
    );
}

fn refuse_snapshot(control: &ControlHandle, client_id: u64, correlation_id: u64) {
    let _ = control.notify_snapshot_result(
        client_id,
        correlation_id,
        Err((
            error_codes::EOPNOTSUPP,
            String::from("Snapshot is not supported by rvisor-vivid-monitor"),
        )),
    );
}

fn create_parent_dir(path: &Path, context: &'static str) -> Result<(), MonitorError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|source| MonitorError::Io {
            context,
            path: parent.to_path_buf(),
            source,
        })?;
    }
    Ok(())
}

fn write_exit_journal(path: &Path, record: &ExitRecord) -> Result<(), MonitorError> {
    create_parent_dir(path, "create exit journal directory")?;
    ExitJournal::write_atomic(path, record).map_err(MonitorError::Control)
}

fn wait_for_clients_to_drain(server: &WardenControlServer, max_wait: Duration) {
    let deadline = Instant::now() + max_wait;
    while server.connected_clients() > 0 && Instant::now() < deadline {
        thread::sleep(FLUSH_POLL);
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use rvisor_kernel_core::PlatformError;

    use crate::machine::FatalExit;

    use super::*;

    /// A directory this test made, removed with it.
    pub(super) struct TestDir(pub PathBuf);

    impl TestDir {
        pub fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            loop {
                let dir = std::env::temp_dir().join(format!(
                    "rvisor-vivid-{tag}-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                match fs::create_dir(&dir) {
                    Ok(()) => return Self(dir),
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(err) => panic!("create {}: {err}", dir.display()),
                }
            }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn overlay_words_precede_the_callers_cmdline() {
        let disks = "rvisor.lower=/dev/vda rvisor.upper=/dev/vdb";
        let caller = "rvisor.upper=/dev/other -- init-arg";
        assert_eq!(extra_cmdline(true, false, ""), disks);
        assert_eq!(
            extra_cmdline(true, false, caller),
            format!("{disks} {caller}")
        );
        assert_eq!(extra_cmdline(false, false, caller), caller);
    }

    #[test]
    fn invalid_overlay_fails_before_opening_the_kernel() {
        for (root_disk, initrd, flag) in [
            (Some("root".into()), Some("initrd".into()), "--root-disk"),
            (None, None, "--initrd"),
        ] {
            let config = MonitorConfig {
                control_socket: PathBuf::new(),
                exit_journal: PathBuf::new(),
                kernel: PathBuf::new(),
                initrd,
                root_disk,
                overlay: Some(OverlayDisks {
                    lower: "lower".into(),
                    upper: "upper".into(),
                }),
                vcpus: DEFAULT_VCPUS,
                memory_mib: DEFAULT_MEMORY_MIB,
                cmdline: String::new(),
                agent_timeout: None,
            };
            let Err(failure) = open_and_start_machine(&config) else {
                panic!("expected invalid overlay to fail");
            };
            assert_eq!(failure.code, error_codes::RUNTIME_INIT_FAILED);
            assert!(failure.message.contains(flag), "{}", failure.message);
        }
    }

    #[test]
    fn one_file_as_lower_and_upper_fails_before_opening_the_kernel() {
        let dir = &TestDir::new("one-file").0;
        let lower = dir.join("lower");
        fs::write(&lower, [0u8; 512]).unwrap();
        fs::hard_link(&lower, dir.join("link")).unwrap();
        std::os::unix::fs::symlink(&lower, dir.join("symlink")).unwrap();
        for upper in ["lower", "link", "symlink"] {
            let Err(failure) = open_and_start_machine(&MonitorConfig {
                control_socket: PathBuf::new(),
                exit_journal: PathBuf::new(),
                kernel: PathBuf::new(),
                initrd: Some("initrd".into()),
                root_disk: None,
                overlay: Some(OverlayDisks {
                    lower: lower.clone(),
                    upper: dir.join(upper),
                }),
                vcpus: DEFAULT_VCPUS,
                memory_mib: DEFAULT_MEMORY_MIB,
                cmdline: String::new(),
                agent_timeout: None,
            }) else {
                panic!("{upper} as both disks must fail the start");
            };
            assert_eq!(failure.code, error_codes::RUNTIME_INIT_FAILED);
            assert!(
                failure.message.contains("name one file"),
                "{}",
                failure.message
            );
        }
    }

    #[test]
    fn an_initial_ram_disk_that_grew_past_its_limit_is_rejected() {
        let grown = [7u8; 65536];
        assert_eq!(read_at_most(&grown[..], 4096).unwrap(), None);
        assert_eq!(
            read_at_most(&grown[..4096], 4096).unwrap().as_deref(),
            Some(&[7u8; 4096][..])
        );
        assert_eq!(
            read_at_most(&grown[..1], 4096).unwrap().as_deref(),
            Some(&[7u8][..])
        );
    }

    #[test]
    fn exit_outcome_mappings() {
        assert_eq!(
            map_exit_outcome(&MachineExit::PowerOff, false),
            (ExitReason::Exited, 0)
        );
        assert_eq!(
            map_exit_outcome(&MachineExit::Reset, false),
            (ExitReason::Exited, 0)
        );
        assert_eq!(
            map_exit_outcome(
                &MachineExit::Error {
                    vcpu: 0,
                    exit: FatalExit::Platform(PlatformError::Backend(-1)),
                },
                false,
            ),
            (ExitReason::Failed, -1)
        );
        assert_eq!(
            map_exit_outcome(
                &MachineExit::DeviceError {
                    device: 0,
                    error: PlatformError::Backend(14),
                },
                false,
            ),
            (ExitReason::Failed, -1)
        );
        assert_eq!(
            map_exit_outcome(&MachineExit::Stopped, false),
            (ExitReason::Killed, 9)
        );
        assert_eq!(
            map_exit_outcome(&MachineExit::Stopped, true),
            (ExitReason::Failed, -1)
        );
        assert_eq!(
            map_exit_outcome(&MachineExit::PowerOff, true),
            (ExitReason::Exited, 0)
        );
    }

    #[test]
    fn vivid_error_code_classifications() {
        assert_eq!(
            classify_vivid_error(Error::Platform(PlatformError::Unsupported)).0,
            error_codes::UNSUPPORTED_PLATFORM
        );
        let outside_ram = Error::KernelOutsideRam {
            kernel_start: 0,
            kernel_end: 1,
        };
        for err in [Error::ElfBadMagic, Error::ImageBadMagic, outside_ram] {
            assert_eq!(classify_vivid_error(err).0, error_codes::ELF_LOAD_FAILED);
        }
        assert_eq!(
            classify_vivid_error(Error::InitrdTooLarge).0,
            error_codes::RUNTIME_INIT_FAILED
        );
        assert_eq!(
            classify_vivid_error(Error::CmdlineNotAscii).0,
            error_codes::ELF_LOAD_FAILED
        );
        assert_eq!(
            classify_vivid_error(Error::Device("disk size")).0,
            error_codes::RUNTIME_INIT_FAILED
        );
        assert_eq!(
            classify_vivid_error(Error::ThreadSpawn(io::ErrorKind::WouldBlock)).0,
            error_codes::INTERNAL_ERROR
        );
        assert_eq!(
            classify_vivid_error(Error::SnapshotBadMagic).0,
            error_codes::SNAPSHOT_FAILED
        );
    }

    #[test]
    fn validate_start_cold_boot_checks_lease_and_spec_blob() {
        use rvisor_protocol::{Attempt, BlobId, JobId, PlacementEpoch};

        let base_config = MonitorConfig {
            control_socket: PathBuf::new(),
            exit_journal: PathBuf::new(),
            kernel: PathBuf::new(),
            initrd: None,
            root_disk: None,
            overlay: None,
            vcpus: DEFAULT_VCPUS,
            memory_mib: DEFAULT_MEMORY_MIB,
            cmdline: String::new(),
            agent_timeout: None,
        };
        let req = WardenStartColdBoot {
            job_id: JobId::new(1, 1),
            worker_id: 7,
            attempt: Attempt(1),
            epoch: PlacementEpoch(2),
            spec_blob: BlobId::ZERO,
            lease_deadline_ms: 60_000,
        };

        assert!(validate_start_cold_boot(&base_config, &req).is_ok());

        let zero_lease = WardenStartColdBoot {
            lease_deadline_ms: 0,
            ..req
        };
        let Err(fail) = validate_start_cold_boot(&base_config, &zero_lease) else {
            panic!("expected zero lease_deadline_ms to fail");
        };
        assert_eq!(fail.code, error_codes::RUNTIME_INIT_FAILED);
        assert!(
            fail.message.contains("lease_deadline_ms"),
            "{}",
            fail.message
        );

        let nonzero_spec = WardenStartColdBoot {
            spec_blob: BlobId::new(rvisor_protocol::BlobTag(1), [0xab; 32]),
            ..req
        };
        let Err(fail) = validate_start_cold_boot(&base_config, &nonzero_spec) else {
            panic!("expected non-zero spec_blob without overlay disks to fail");
        };
        assert_eq!(fail.code, error_codes::EOPNOTSUPP);
        assert!(fail.message.contains("spec_blob"), "{}", fail.message);

        let overlay_config = MonitorConfig {
            overlay: Some(OverlayDisks {
                lower: PathBuf::from("lower.erofs"),
                upper: PathBuf::from("upper.ext4"),
            }),
            ..base_config
        };
        assert!(validate_start_cold_boot(&overlay_config, &nonzero_spec).is_ok());
    }
}
