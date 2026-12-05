//! Wave 4 agent primitives on `rvisor-vivid-monitor`:
//!
//! - In-place snapshot rollback under the exact same `job_id` and control socket
//! - Host-side `O(dirty_inodes)` overlay upper-disk `FsDiff` (zero guest exec)
//! - Portable `RVIM` rootfs image export (`sb.image()`) from the overlay upper disk

use std::sync::mpsc;
use std::time::{Duration, Instant};

use rvisor_blob::LocalDirStore;
use rvisor_kernel_core::PlatformError;
use rvisor_protocol::{BlobId, LifecycleEvent, SpawnMode};
use rvisor_warden_control::error_codes as ctrl_errors;

use crate::error::Error;
use crate::fs_diff::{
    FsDiff, FsDiffOptions, compute_upper_disk_diff_against_erofs,
    compute_upper_disk_diff_against_rvim,
};
use crate::image_export::{VividImageExportResult, export_upper_disk_image};

use super::agent::Agent;
use super::answers::Answers;
use super::snapshot_io::{self, LIFECYCLE_TIMEOUT, QUIESCE_TIMEOUT};
use super::{
    HostMachine, MonitorConfig, StartIdentity, bounded_deadline, classify_vivid_error, error_codes,
    next_operation_id, now_unix_ns,
};

/// Request for an in-place Vivid snapshot rollback.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VividRollbackRequest {
    /// Target `VividSnapshotManifest` blob ID in `config.blob_dir`.
    pub manifest: BlobId,
    /// Lifecycle mode delivered to the guest agent (`Resume` by default).
    pub mode: SpawnMode,
}

impl VividRollbackRequest {
    /// Create a rollback request targeting `manifest` with [`SpawnMode::Resume`].
    pub const fn new(manifest: BlobId) -> Self {
        Self {
            manifest,
            mode: SpawnMode::Resume,
        }
    }
}

/// Successful result of a live [`MonitorHandle::rollback`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VividRollbackOutcome {
    /// Target snapshot manifest that was restored.
    pub manifest: BlobId,
    /// `true` when rollback reused the live KVM VM and vCPUs in place; `false` when it used
    /// the clean machine-replacement fallback (e.g. UFFD pager or an arch without in-place reset).
    pub in_place_vcpu_reset: bool,
}

/// Request for a host-side `O(dirty_inodes)` [`FsDiff`] against the sandbox's overlay upper disk.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VividFsDiffRequest {
    /// Diff and optional unified text patch options.
    pub options: FsDiffOptions,
    /// Optional base `RVIM` image override; falls back to `MonitorConfig::base_image_id`, or
    /// to direct EROFS lower lookups on `OverlayDisks::lower` when both are `None`.
    pub base_image_id: Option<BlobId>,
}

/// Request to export the sandbox's overlay upper disk onto its base `RVIM` image (`sb.image()`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VividImageExportRequest {
    /// Optional base `RVIM` image override; falls back to `MonitorConfig::base_image_id`.
    pub base_image_id: Option<BlobId>,
    /// When `true`, stop the VM immediately after committing the portable image.
    pub stop_after: bool,
}

/// Cloneable control-loop handle for driving Wave 4 operations on a running Vivid monitor.
#[derive(Clone)]
pub struct MonitorHandle {
    tx: mpsc::Sender<MonitorWave4Command>,
}

impl MonitorHandle {
    pub(super) fn channel() -> (Self, mpsc::Receiver<MonitorWave4Command>) {
        let (tx, rx) = mpsc::channel();
        (Self { tx }, rx)
    }

    /// Roll the running Vivid sandbox back in place to `request.manifest` under the same
    /// `job_id` and control socket.
    pub fn rollback(
        &self,
        request: VividRollbackRequest,
    ) -> Result<VividRollbackOutcome, (i32, String)> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self
            .tx
            .send(MonitorWave4Command::Rollback { request, reply_tx })
            .is_err()
        {
            return Err((-3, String::from("Vivid monitor has exited")));
        }
        reply_rx
            .recv()
            .unwrap_or_else(|_| Err((-3, String::from("Vivid monitor exited during rollback"))))
    }

    /// Compute a host-side `O(dirty_inodes)` [`FsDiff`] on the running sandbox's overlay upper
    /// disk without guest exec.
    pub fn fs_diff(&self, request: VividFsDiffRequest) -> Result<FsDiff, (i32, String)> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self
            .tx
            .send(MonitorWave4Command::FsDiff { request, reply_tx })
            .is_err()
        {
            return Err((-3, String::from("Vivid monitor has exited")));
        }
        reply_rx
            .recv()
            .unwrap_or_else(|_| Err((-3, String::from("Vivid monitor exited during fs_diff"))))
    }

    /// Export the running sandbox's overlay upper disk onto its base `RVIM` image (`sb.image()`).
    pub fn export_image(
        &self,
        request: VividImageExportRequest,
    ) -> Result<VividImageExportResult, (i32, String)> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self
            .tx
            .send(MonitorWave4Command::ExportImage { request, reply_tx })
            .is_err()
        {
            return Err((-3, String::from("Vivid monitor has exited")));
        }
        reply_rx
            .recv()
            .unwrap_or_else(|_| Err((-3, String::from("Vivid monitor exited during export_image"))))
    }
}

pub(super) enum MonitorWave4Command {
    Rollback {
        request: VividRollbackRequest,
        reply_tx: mpsc::SyncSender<Result<VividRollbackOutcome, (i32, String)>>,
    },
    FsDiff {
        request: VividFsDiffRequest,
        reply_tx: mpsc::SyncSender<Result<FsDiff, (i32, String)>>,
    },
    ExportImage {
        request: VividImageExportRequest,
        reply_tx: mpsc::SyncSender<Result<VividImageExportResult, (i32, String)>>,
    },
}

impl MonitorWave4Command {
    pub(super) fn reply_err(self, code: i32, message: impl Into<String>) {
        let message = message.into();
        match self {
            Self::Rollback { reply_tx, .. } => {
                let _ = reply_tx.send(Err((code, message)));
            }
            Self::FsDiff { reply_tx, .. } => {
                let _ = reply_tx.send(Err((code, message)));
            }
            Self::ExportImage { reply_tx, .. } => {
                let _ = reply_tx.send(Err((code, message)));
            }
        }
    }
}

/// Drain and reject any queued Wave 4 commands while idle or after exit.
pub(super) fn fail_wave4_commands(
    rx: &mpsc::Receiver<MonitorWave4Command>,
    code: i32,
    message: &str,
) {
    while let Ok(cmd) = rx.try_recv() {
        cmd.reply_err(code, message);
    }
}

/// Outcome of dispatching one [`MonitorWave4Command`] inside `supervise()`.
pub(super) struct Wave4Dispatch {
    /// `true` when the supervisor should stop the VM cleanly after handling this command
    /// (e.g. `stop_after: true` on image export or fail-closed post-mutation rollback error).
    pub should_stop: bool,
}

/// Dispatch one Wave 4 command while the machine is running.
#[allow(clippy::too_many_arguments)]
pub(super) fn dispatch_wave4_command<'scope>(
    scope: &'scope std::thread::Scope<'scope, '_>,
    config: &MonitorConfig,
    start_id: &StartIdentity,
    machine: &mut HostMachine,
    agent: &mut Option<Agent>,
    answers: &Answers<'_, '_>,
    startup_pending: bool,
    cmd: MonitorWave4Command,
) -> Wave4Dispatch {
    if startup_pending {
        cmd.reply_err(
            ctrl_errors::INVALID_STATE,
            "sandbox is still starting (guest agent handshake pending)",
        );
        return Wave4Dispatch { should_stop: false };
    }

    match cmd {
        MonitorWave4Command::Rollback { request, reply_tx } => {
            let (result, fatal) =
                handle_rollback(scope, config, start_id, machine, agent, answers, request);
            let _ = reply_tx.send(result);
            Wave4Dispatch { should_stop: fatal }
        }
        MonitorWave4Command::FsDiff { request, reply_tx } => {
            let result = handle_fs_diff(config, machine, agent.as_mut(), answers, request);
            let _ = reply_tx.send(result);
            Wave4Dispatch { should_stop: false }
        }
        MonitorWave4Command::ExportImage { request, reply_tx } => {
            let (result, should_stop) =
                handle_export_image(config, machine, agent.as_mut(), answers, request);
            let _ = reply_tx.send(result);
            Wave4Dispatch { should_stop }
        }
    }
}

fn handle_rollback<'scope>(
    scope: &'scope std::thread::Scope<'scope, '_>,
    config: &MonitorConfig,
    start_id: &StartIdentity,
    machine: &mut HostMachine,
    agent: &mut Option<Agent>,
    answers: &Answers<'_, '_>,
    request: VividRollbackRequest,
) -> (Result<VividRollbackOutcome, (i32, String)>, bool) {
    let loaded = match snapshot_io::load_verified_snapshot(config, &request.manifest) {
        Ok(loaded) => loaded,
        Err(fail) => return (Err((fail.code, fail.message)), false),
    };

    let restore_event = match request.mode {
        SpawnMode::Resume => LifecycleEvent::Resumed,
        SpawnMode::Clone => LifecycleEvent::Cloned,
    };

    let writable_disk = config
        .overlay
        .as_ref()
        .map(|o| o.upper.as_path())
        .or(config.root_disk.as_deref());

    // Fast path: true in-place KVM VM / vCPU / RAM / disk reset without tearing down the VM.
    if config.pager_socket.is_none() {
        let files = match snapshot_io::open_ram_piece_files(&loaded.store, &loaded.ram_tree) {
            Ok(files) => files,
            Err(fail) => return (Err((fail.code, fail.message)), false),
        };
        let pieces = match snapshot_io::build_ram_pieces(&loaded.ram_tree, &files) {
            Ok(pieces) => pieces,
            Err(fail) => return (Err((fail.code, fail.message)), false),
        };

        let mut disk_err: Option<String> = None;
        let rollback_res = machine.rollback_mapped(&loaded.state, &pieces, || {
            if let (Some(disk_tree), Some(disk_path)) = (&loaded.disk_tree, writable_disk)
                && let Err(err) = snapshot_io::materialize_disk_file(
                    &loaded.store,
                    disk_tree,
                    disk_path,
                    loaded.manifest.disk_bytes,
                )
            {
                disk_err = Some(format!(
                    "failed to materialize disk {}: {err}",
                    disk_path.display()
                ));
                return Err(Error::Io(std::io::ErrorKind::Other));
            }
            Ok(())
        });

        match rollback_res {
            Ok(new_agent_socket) => {
                if let Some(old_agent) = agent.take() {
                    old_agent.fail_pending(answers, "sandbox rolled back");
                }
                match reattach_agent(
                    scope,
                    config.agent_timeout,
                    new_agent_socket,
                    restore_event,
                    answers,
                ) {
                    Ok(new_agent) => {
                        *agent = new_agent;
                        return (
                            Ok(VividRollbackOutcome {
                                manifest: request.manifest,
                                in_place_vcpu_reset: true,
                            }),
                            false,
                        );
                    }
                    Err(msg) => {
                        return (Err((error_codes::SNAPSHOT_FAILED, msg)), true);
                    }
                }
            }
            Err(Error::Platform(PlatformError::Unsupported)) if !machine.has_ended() => {
                // Architecture without in-place vCPU reset (e.g. arm64) or active UFFD watch:
                // fall through cleanly to same-control-socket machine replacement.
            }
            Err(err) if !machine.has_ended() => {
                // Non-destructive validation failure: live VM is untouched and resumed.
                let (code, message) = classify_vivid_error(err);
                return (Err((code, message)), false);
            }
            Err(err) => {
                // Post-mutation failure: machine already ended fail-closed.
                let msg = disk_err.unwrap_or_else(|| err.to_string());
                return (Err((error_codes::SNAPSHOT_FAILED, msg)), true);
            }
        }
    }

    // Fallback path (UFFD pager restore or arch without in-place reset):
    // Keep the exact same control socket, job_id, lease fence, and Answers writer while
    // cleanly replacing the underlying HostMachine.
    let _ = machine.stop();
    if let Some(old_agent) = agent.take() {
        old_agent.fail_pending(answers, "sandbox rolled back");
    }

    match snapshot_io::start_from_loaded_snapshot(config, &loaded, start_id.job_id) {
        Ok((new_machine, new_agent_socket)) => {
            *machine = new_machine;
            match reattach_agent(
                scope,
                config.agent_timeout,
                new_agent_socket,
                restore_event,
                answers,
            ) {
                Ok(new_agent) => {
                    *agent = new_agent;
                    (
                        Ok(VividRollbackOutcome {
                            manifest: request.manifest,
                            in_place_vcpu_reset: false,
                        }),
                        false,
                    )
                }
                Err(msg) => (Err((error_codes::SNAPSHOT_FAILED, msg)), true),
            }
        }
        Err(fail) => (Err((fail.code, fail.message)), true),
    }
}

fn reattach_agent<'scope>(
    scope: &'scope std::thread::Scope<'scope, '_>,
    agent_timeout: Option<Duration>,
    socket: Option<std::os::unix::net::UnixStream>,
    restore_event: LifecycleEvent,
    answers: &Answers<'_, '_>,
) -> Result<Option<Agent>, String> {
    let Some((timeout, socket)) = agent_timeout.zip(socket) else {
        return Ok(None);
    };
    let deadline = bounded_deadline(Instant::now(), timeout);
    let mut new_agent = Agent::start_restored(
        scope,
        socket,
        restore_event,
        next_operation_id(),
        now_unix_ns(),
        deadline,
    )
    .map_err(|err| format!("failed to start restored agent threads: {err}"))?;
    new_agent.wait_for_hello(timeout, answers)?;
    Ok(Some(new_agent))
}

fn quiesce_and_pause(
    machine: &mut HostMachine,
    agent: &mut Option<&mut Agent>,
    answers: &Answers<'_, '_>,
) -> Result<(u64, bool), (i32, String)> {
    let operation_id = next_operation_id();
    let mut quiesced = false;
    if let Some(a) = agent.as_deref_mut() {
        if let Err(msg) = a.quiesce(operation_id, QUIESCE_TIMEOUT, answers) {
            let _ = a.lifecycle(
                LifecycleEvent::Continued,
                operation_id,
                0,
                LIFECYCLE_TIMEOUT,
                answers,
            );
            return Err((error_codes::SNAPSHOT_FAILED, msg));
        }
        quiesced = true;
    }

    if let Err(err) = machine.pause() {
        if quiesced && let Some(a) = agent.as_deref_mut() {
            let _ = a.lifecycle(
                LifecycleEvent::Continued,
                operation_id,
                0,
                LIFECYCLE_TIMEOUT,
                answers,
            );
        }
        return Err((
            error_codes::SNAPSHOT_FAILED,
            format!("failed to pause machine: {err}"),
        ));
    }

    Ok((operation_id, quiesced))
}

fn resume_and_continue(
    machine: &mut HostMachine,
    agent: Option<&mut Agent>,
    answers: &Answers<'_, '_>,
    operation_id: u64,
    quiesced: bool,
) {
    machine.resume();
    if quiesced && let Some(a) = agent {
        let _ = a.lifecycle(
            LifecycleEvent::Continued,
            operation_id,
            0,
            LIFECYCLE_TIMEOUT,
            answers,
        );
    }
}

fn handle_fs_diff(
    config: &MonitorConfig,
    machine: &mut HostMachine,
    mut agent: Option<&mut Agent>,
    answers: &Answers<'_, '_>,
    request: VividFsDiffRequest,
) -> Result<FsDiff, (i32, String)> {
    let Some(overlay) = &config.overlay else {
        return Err((
            error_codes::EOPNOTSUPP,
            String::from("FsDiff requires overlay disks (--lower-disk and --upper-disk)"),
        ));
    };
    let base_image_id = request.base_image_id.or(config.base_image_id);
    let store = if base_image_id.is_some() {
        let Some(blob_dir) = &config.blob_dir else {
            return Err((
                error_codes::SNAPSHOT_FAILED,
                String::from("FsDiff with base_image_id requires --blob-dir"),
            ));
        };
        Some(LocalDirStore::open(blob_dir).map_err(|err| {
            (
                error_codes::SNAPSHOT_FAILED,
                format!("failed to open blob store {}: {err}", blob_dir.display()),
            )
        })?)
    } else {
        None
    };

    let (operation_id, quiesced) = quiesce_and_pause(machine, &mut agent, answers)?;

    let diff_res = match (store.as_ref(), base_image_id.as_ref()) {
        (Some(store), Some(base_id)) => {
            compute_upper_disk_diff_against_rvim(store, base_id, &overlay.upper, &request.options)
        }
        _ => {
            compute_upper_disk_diff_against_erofs(&overlay.lower, &overlay.upper, &request.options)
        }
    }
    .map_err(|err| (error_codes::SNAPSHOT_FAILED, err));

    resume_and_continue(machine, agent, answers, operation_id, quiesced);
    diff_res
}

fn handle_export_image(
    config: &MonitorConfig,
    machine: &mut HostMachine,
    mut agent: Option<&mut Agent>,
    answers: &Answers<'_, '_>,
    request: VividImageExportRequest,
) -> (Result<VividImageExportResult, (i32, String)>, bool) {
    let Some(overlay) = &config.overlay else {
        return (
            Err((
                error_codes::EOPNOTSUPP,
                String::from("image export requires overlay disks (--lower-disk and --upper-disk)"),
            )),
            false,
        );
    };
    let Some(base_image_id) = request.base_image_id.or(config.base_image_id) else {
        return (
            Err((
                error_codes::SNAPSHOT_FAILED,
                String::from("image export requires --base-image or request.base_image_id"),
            )),
            false,
        );
    };
    let Some(blob_dir) = &config.blob_dir else {
        return (
            Err((
                error_codes::SNAPSHOT_FAILED,
                String::from("image export requires --blob-dir"),
            )),
            false,
        );
    };
    let store = match LocalDirStore::open(blob_dir) {
        Ok(store) => store,
        Err(err) => {
            return (
                Err((
                    error_codes::SNAPSHOT_FAILED,
                    format!("failed to open blob store {}: {err}", blob_dir.display()),
                )),
                false,
            );
        }
    };

    let (operation_id, quiesced) = match quiesce_and_pause(machine, &mut agent, answers) {
        Ok(pair) => pair,
        Err(err) => return (Err(err), false),
    };

    match export_upper_disk_image(&store, &base_image_id, &overlay.upper) {
        Ok(exported) => {
            if !request.stop_after {
                resume_and_continue(machine, agent, answers, operation_id, quiesced);
            }
            (Ok(exported), request.stop_after)
        }
        Err(err) => {
            resume_and_continue(machine, agent, answers, operation_id, quiesced);
            (Err((error_codes::SNAPSHOT_FAILED, err)), false)
        }
    }
}
