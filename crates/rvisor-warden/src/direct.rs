//! Direct standalone ELF execution mode
//! (`rvisor-warden [--rootfs <dir>] --run <elf-path> [-- <guest-args...>]`).
//!
//! Used by `rvisor-conformance` and `rvisor-bench` (Issue #6): loads a static ELF
//! directly without a control socket or blob directory, streams guest console output
//! to stdout, forwards host `SIGTERM`/`SIGINT` cleanly to the guest, and returns the
//! guest's exit code (`128 + signo` on uncaught fatal signal).

use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_kernel_abi::signal::{SIGINT, SIGTERM};
use rvisor_kernel_sys::TaskExit;

use crate::cgroup::HostCgroupBridge;
use crate::cli::{BlobSource, DirectImageArgs, DirectRunArgs};
use crate::error::WardenError;
use crate::fs_mount::{RootSource, SandboxFsConfig};
use crate::image::{
    ResolvedColdBoot, resolve_direct_elf, resolve_image_boot_with_cwd, resolve_rootfs_elf,
};
use crate::runtime::{RunningSandbox, SandboxCompletion};
use crate::services::NicSource;
use crate::snapshot::connect_pager_blob_store;
use crate::tty::HostTerminal;
use crate::volume::connect_volume_pager;

const SIGNAL_POLL_SLICE: Duration = Duration::from_millis(20);

/// Execute `<elf-path>` directly on the host's native platform backend and return
/// the process exit code (`0..=255`, or `128 + signo` on fatal signal).
pub fn run_direct(args: &DirectRunArgs) -> Result<i32, WardenError> {
    let root = match &args.rootfs {
        Some(dir) => RootSource::HostDir(dir.clone()),
        None => RootSource::Empty,
    };
    let host_tty = args.tty.and_then(|_| HostTerminal::enter());
    let fs = SandboxFsConfig {
        stderr_passthrough: true,
        root,
        tty: host_tty.as_ref().and_then(HostTerminal::size).or(args.tty),
        gpus: args.gpus.clone(),
        nic: args.net.nic_socket.clone().map(NicSource::Connect),
        data_socket: args.data_socket.clone(),
        data_worker_socket: args.data_worker_socket.clone(),
        data_namespace: args.data_namespace.clone(),
        guest_cgroup_dir: HostCgroupBridge::discover_guest_dir(args.guest_cgroup.as_deref()),
        ..args
            .net
            .job_id
            .map_or_else(SandboxFsConfig::default, SandboxFsConfig::for_job)
    };
    run_direct_inner(args, host_tty.as_ref(), |boot| {
        RunningSandbox::launch_with_fs(args.platform, boot, fs.clone())
    })
}

/// Execute `<elf-path>` with an injectable sandbox launcher (supports portable
/// in-process unit and integration tests alongside native execution).
pub fn run_direct_with_launcher<F>(args: &DirectRunArgs, launcher: F) -> Result<i32, WardenError>
where
    F: FnMut(ResolvedColdBoot) -> Result<RunningSandbox, WardenError>,
{
    run_direct_inner(args, None, launcher)
}

fn run_direct_inner<F>(
    args: &DirectRunArgs,
    host_tty: Option<&HostTerminal>,
    launcher: F,
) -> Result<i32, WardenError>
where
    F: FnMut(ResolvedColdBoot) -> Result<RunningSandbox, WardenError>,
{
    let boot = match &args.rootfs {
        Some(_) => resolve_rootfs_elf(&args.elf_path, &args.guest_args),
        None => resolve_direct_elf(&args.elf_path, &args.guest_args)?,
    };
    run_boot_with_launcher(boot, host_tty, None, launcher)
}

/// Boot the entry program of `args.image` with the image mounted as the guest's `/`.
pub fn run_direct_image(args: &DirectImageArgs) -> Result<i32, WardenError> {
    if let Some(ref path) = args.export_root {
        crate::rootfs::remove_stale_export_file(path)?;
    }
    let volume_pager = match &args.blobs {
        BlobSource::Pager { socket, job_id }
            if !args.volumes.is_empty() || !args.buckets.is_empty() =>
        {
            Some(connect_volume_pager(*job_id, socket)?)
        }
        _ => None,
    };
    let base_store: Arc<dyn BlobStore> = match (&volume_pager, &args.blobs) {
        (Some(pager), _) => pager.clone(),
        (None, BlobSource::Pager { socket, job_id }) => connect_pager_blob_store(*job_id, socket)?,
        (None, BlobSource::Dir(dir)) => Arc::new(LocalDirStore::open(dir)?),
    };
    let store = crate::rootfs::layer_export_store(base_store, args.export_blob_dir.as_deref())?;
    let argv = args
        .guest_args
        .iter()
        .map(|a| a.clone().into_string())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| WardenError::Cli("`--image` guest argv must be valid UTF-8".into()))?;
    let boot =
        resolve_image_boot_with_cwd(&store, &args.image, argv, &args.env, args.cwd.as_deref())?;
    run_boot_with_launcher(boot, None, args.export_root.as_deref(), |boot| {
        let base = match &args.blobs {
            BlobSource::Pager { job_id, .. } => SandboxFsConfig::for_job(*job_id),
            BlobSource::Dir(_) => SandboxFsConfig::default(),
        };
        let fs = SandboxFsConfig {
            data_socket: args.data_socket.clone(),
            data_worker_socket: args.data_worker_socket.clone(),
            data_namespace: args.data_namespace.clone(),
            gpus: args.gpus.clone(),
            guest_cgroup_dir: HostCgroupBridge::discover_guest_dir(args.guest_cgroup.as_deref()),
            export_root_at_exit: args.export_root.is_some(),
            cwd: args.cwd.clone(),
            volume_mounts: args.volumes.clone(),
            bucket_mounts: args.buckets.clone(),
            volume_pager: volume_pager.clone(),
            volume_placement_epoch: args.volume_epoch,
            ..base
        };
        RunningSandbox::launch_with_fs(args.platform, boot, fs)
    })
}

fn run_boot_with_launcher<F>(
    boot: ResolvedColdBoot,
    host_tty: Option<&HostTerminal>,
    export_root: Option<&Path>,
    mut launcher: F,
) -> Result<i32, WardenError>
where
    F: FnMut(ResolvedColdBoot) -> Result<RunningSandbox, WardenError>,
{
    let signals = DirectSignalForwarder::install();
    let mut sandbox = launcher(boot)?;

    let mut sigterm_forwarded = false;
    let mut sigint_forwarded = false;

    let completion = loop {
        if signals.take_sigterm() {
            if !sigterm_forwarded {
                sigterm_forwarded = true;
                let _ = sandbox.send_signal(SIGTERM);
            } else {
                sandbox.discard_console_output();
                let _ = sandbox.send_sigkill();
            }
        }
        if signals.take_sigint() {
            if !sigint_forwarded {
                sigint_forwarded = true;
                let _ = sandbox.send_signal(SIGINT);
            } else {
                sandbox.discard_console_output();
                let _ = sandbox.send_sigkill();
            }
        }
        if let Some(size) = host_tty.and_then(HostTerminal::take_resize) {
            sandbox.resize_tty(size);
        }

        if let Some(comp) = sandbox.recv_completion_timeout(SIGNAL_POLL_SLICE) {
            break comp;
        }
    };

    let _ = io::stdout().flush();
    if completion.live_frames_after_teardown != 0 {
        eprintln!(
            "rvisor-warden: {} guest frames still live after teardown",
            completion.live_frames_after_teardown
        );
    }
    let _ = io::stderr().flush();

    finish_direct_completion(completion, export_root)
}

fn finish_direct_completion(
    completion: SandboxCompletion,
    export_root: Option<&Path>,
) -> Result<i32, WardenError> {
    if let Some(err) = completion.volume_sync_error {
        return Err(WardenError::Volume(format!("final publish failed: {err}")));
    }

    match completion.result {
        Ok(exit) => {
            let code = task_exit_to_process_code(exit);
            if let Some(path) = export_root
                && matches!(exit, TaskExit::Exited(0) | TaskExit::GroupExited(0))
            {
                match completion.root_export {
                    Some(Ok(image_id)) => crate::rootfs::write_export_id_atomic(path, &image_id)?,
                    Some(Err(err)) => {
                        return Err(WardenError::Internal(format!(
                            "failed to export root filesystem: {err}"
                        )));
                    }
                    None => {
                        return Err(WardenError::Internal(
                            "root export requested but no export result was produced".into(),
                        ));
                    }
                }
            }
            Ok(code)
        }
        Err(err) => Err(WardenError::RunLoop(err)),
    }
}

/// Convert a guest [`TaskExit`] to a POSIX process exit status (`128 + signo` on signal).
#[inline]
pub const fn task_exit_to_process_code(exit: TaskExit) -> i32 {
    match exit {
        TaskExit::Exited(code) | TaskExit::GroupExited(code) => code & 0xFF,
        TaskExit::Signaled { signo, .. } => 128 + (signo & 0x7F),
    }
}

struct DirectSignalForwarder {
    sigterm: Arc<AtomicBool>,
    sigint: Arc<AtomicBool>,
    #[cfg(unix)]
    ids: Vec<signal_hook::SigId>,
}

impl DirectSignalForwarder {
    fn install() -> Self {
        let sigterm = Arc::new(AtomicBool::new(false));
        let sigint = Arc::new(AtomicBool::new(false));
        #[cfg(unix)]
        let mut ids = Vec::with_capacity(2);
        #[cfg(unix)]
        {
            if let Ok(id) =
                signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&sigterm))
            {
                ids.push(id);
            }
            if let Ok(id) =
                signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&sigint))
            {
                ids.push(id);
            }
        }
        Self {
            sigterm,
            sigint,
            #[cfg(unix)]
            ids,
        }
    }

    fn take_sigterm(&self) -> bool {
        self.sigterm.swap(false, Ordering::AcqRel)
    }

    fn take_sigint(&self) -> bool {
        self.sigint.swap(false, Ordering::AcqRel)
    }
}

impl Drop for DirectSignalForwarder {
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

    #[test]
    fn root_export_direct_failure_exits_with_warden_error() {
        use std::sync::atomic::{AtomicU64, Ordering};

        struct TempDir(std::path::PathBuf);
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = TempDir(std::env::temp_dir().join(format!(
            "rvisor-direct-export-unit-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        )));
        std::fs::create_dir_all(&dir.0).expect("create temp dir");
        let export_path = dir.0.join("out.id");

        let failed = SandboxCompletion {
            result: Ok(TaskExit::GroupExited(0)),
            stats: None,
            live_frames_after_teardown: 0,
            root_export: Some(Err("store write failed".into())),
            volume_sync_error: None,
        };
        let err = finish_direct_completion(failed, Some(&export_path))
            .expect_err("export failure after exit 0 must return Err");
        assert!(err.to_string().contains("store write failed"), "{err}");
        assert!(!export_path.exists());

        let nonzero = SandboxCompletion {
            result: Ok(TaskExit::GroupExited(7)),
            stats: None,
            live_frames_after_teardown: 0,
            root_export: None,
            volume_sync_error: None,
        };
        assert_eq!(
            finish_direct_completion(nonzero, Some(&export_path)).unwrap(),
            7
        );
        assert!(!export_path.exists());
    }
}
