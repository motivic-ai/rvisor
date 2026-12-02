//! Direct standalone ELF execution mode
//! (`rvisor-warden [--rootfs <dir>] --run <elf-path> [-- <guest-args...>]`).
//!
//! Used by `rvisor-conformance` and `rvisor-bench` (Issue #6): loads a static ELF
//! directly without a control socket or blob directory, streams guest console output
//! to stdout, forwards host `SIGTERM`/`SIGINT` cleanly to the guest, and returns the
//! guest's exit code (`128 + signo` on uncaught fatal signal).

use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, LocalDirStore, hex_encode};
use rvisor_kernel_abi::signal::{SIGINT, SIGKILL, SIGTERM};
use rvisor_kernel_sys::TaskExit;
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden_snapshot::{CaptureOptions, RestoreOptions};

use crate::cgroup::HostCgroupBridge;
use crate::cli::{BlobSource, DirectImageArgs, DirectRunArgs};
use crate::error::WardenError;
use crate::fs_mount::{RootSource, SandboxFsConfig};
use crate::image::{
    ResolvedColdBoot, resolve_direct_elf, resolve_image_boot_with_cwd, resolve_rootfs_elf,
};
use crate::runtime::{RunningSandbox, SandboxCompletion, set_console_sink};
use crate::services::NicSource;
use crate::snapshot::connect_pager_blob_store;
use crate::tty::HostTerminal;
use crate::volume::connect_volume_pager;

const SIGNAL_POLL_SLICE: Duration = Duration::from_millis(20);
const SNAPSHOT_READY_TIMEOUT: Duration = Duration::from_secs(10);
const SNAPSHOT_TEARDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Execute `<elf-path>` directly on the host's native platform backend and return
/// the process exit code (`0..=255`, or `128 + signo` on fatal signal).
///
/// When `--snapshot-roundtrip <blob-dir>` is set, launches the guest, waits for it to
/// emit `ready` on stdout, captures a live full snapshot into `<blob-dir>`, tears down
/// the original sandbox, lazily restores from the committed manifest, tears down the
/// restored sandbox, and prints one machine-parseable summary line on stdout.
pub fn run_direct(args: &DirectRunArgs) -> Result<i32, WardenError> {
    if let Some(ref blob_dir) = args.snapshot_roundtrip_dir {
        return run_direct_snapshot_roundtrip(args, blob_dir);
    }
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

fn native_host_arch() -> Result<HostArch, WardenError> {
    if cfg!(target_arch = "aarch64") {
        Ok(HostArch::Arm64)
    } else if cfg!(target_arch = "x86_64") {
        Ok(HostArch::X86_64)
    } else {
        Err(WardenError::UnsupportedPlatform {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            detail: "snapshot roundtrip requires aarch64 or x86_64 Linux",
        })
    }
}

const CONSOLE_TAIL_CAP: usize = 4096;
const READY_LINE_SCAN_CAP: usize = 256;

#[derive(Default)]
struct ReadyScan {
    ready: bool,
    line: Vec<u8>,
    tail: Vec<u8>,
}

impl ReadyScan {
    fn push(&mut self, bytes: &[u8]) {
        if self.ready {
            return;
        }
        self.tail.extend_from_slice(bytes);
        if self.tail.len() > 2 * CONSOLE_TAIL_CAP {
            self.tail.drain(..self.tail.len() - CONSOLE_TAIL_CAP);
        }
        for &b in bytes {
            if b == b'\n' {
                self.ready |= Self::is_ready_line(&self.line);
                self.line.clear();
            } else if self.line.len() < READY_LINE_SCAN_CAP {
                self.line.push(b);
            }
        }
        self.ready |= Self::is_ready_line(&self.line);
    }

    fn is_ready_line(line: &[u8]) -> bool {
        let trimmed = line.trim_ascii_start();
        trimmed.len() >= 5 && trimmed[..5].eq_ignore_ascii_case(b"ready")
    }

    fn tail_text(&self) -> String {
        let start = self.tail.len().saturating_sub(CONSOLE_TAIL_CAP);
        String::from_utf8_lossy(&self.tail[start..]).into_owned()
    }
}

struct ReadyConsoleGuard {
    scan: Arc<Mutex<ReadyScan>>,
    cv: Arc<Condvar>,
}

impl ReadyConsoleGuard {
    fn install() -> Self {
        let scan = Arc::new(Mutex::new(ReadyScan::default()));
        let cv = Arc::new(Condvar::new());
        let sink_scan = Arc::clone(&scan);
        let sink_cv = Arc::clone(&cv);
        set_console_sink(Some(Arc::new(move |bytes| {
            let mut g = sink_scan.lock().unwrap_or_else(|e| e.into_inner());
            if !g.ready {
                g.push(bytes);
                sink_cv.notify_all();
            }
        })));
        Self { scan, cv }
    }

    fn wait_ready_step(&self, slice: Duration) -> bool {
        let g = self.scan.lock().unwrap_or_else(|e| e.into_inner());
        if g.ready {
            return true;
        }
        let (next, _) = self
            .cv
            .wait_timeout(g, slice)
            .unwrap_or_else(|e| e.into_inner());
        next.ready
    }

    fn tail_text(&self) -> String {
        self.scan
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tail_text()
    }
}

impl Drop for ReadyConsoleGuard {
    fn drop(&mut self) {
        set_console_sink(None);
    }
}

/// Owns a roundtrip sandbox so every exit path kills it and waits at most
/// `SNAPSHOT_TEARDOWN_TIMEOUT`; a runner that overruns is detached, never joined.
struct BoundedSandbox(Option<RunningSandbox>);

impl BoundedSandbox {
    fn get(&self) -> &RunningSandbox {
        self.0.as_ref().expect("sandbox present")
    }

    fn kill_and_wait(&mut self, what: &str) -> Result<SandboxCompletion, WardenError> {
        let mut sandbox = self.0.take().expect("sandbox present");
        sandbox.discard_console_output();
        let _ = sandbox.send_sigkill();
        match sandbox.recv_completion_timeout(SNAPSHOT_TEARDOWN_TIMEOUT) {
            Some(comp) => Ok(comp),
            None => {
                std::mem::forget(sandbox);
                Err(WardenError::Internal(format!(
                    "{what} sandbox did not tear down within {SNAPSHOT_TEARDOWN_TIMEOUT:?}"
                )))
            }
        }
    }
}

impl Drop for BoundedSandbox {
    fn drop(&mut self) {
        if self.0.is_some() {
            let _ = self.kill_and_wait("roundtrip");
        }
    }
}

fn check_teardown(what: &str, comp: &SandboxCompletion) -> Result<(), WardenError> {
    let clean = matches!(
        comp.result,
        Ok(TaskExit::Exited(0) | TaskExit::GroupExited(0))
            | Ok(TaskExit::Signaled { signo: SIGKILL, .. })
    );
    if !clean || comp.live_frames_after_teardown != 0 {
        return Err(WardenError::Internal(format!(
            "{what} sandbox did not end cleanly: result={:?} live_frames_after_teardown={}",
            comp.result, comp.live_frames_after_teardown
        )));
    }
    Ok(())
}

fn run_direct_snapshot_roundtrip(
    args: &DirectRunArgs,
    blob_dir: &Path,
) -> Result<i32, WardenError> {
    let arch = native_host_arch()?;
    let boot = resolve_direct_elf(&args.elf_path, &args.guest_args)?;
    let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(blob_dir)?);

    let host_tty = args.tty.and_then(|_| HostTerminal::enter());
    let tty = host_tty.as_ref().and_then(HostTerminal::size).or(args.tty);
    let fs = SandboxFsConfig {
        stderr_passthrough: true,
        tty,
        ..SandboxFsConfig::default()
    };

    let console = ReadyConsoleGuard::install();
    let mut sandbox = BoundedSandbox(Some(RunningSandbox::launch_with_fs(
        args.platform,
        boot,
        fs,
    )?));

    let deadline = Instant::now() + SNAPSHOT_READY_TIMEOUT;
    while !console.wait_ready_step(Duration::from_millis(5)) {
        if let Some(comp) = sandbox
            .0
            .as_mut()
            .and_then(|sb| sb.recv_completion_timeout(Duration::from_millis(1)))
        {
            drop(sandbox.0.take());
            return Err(WardenError::Internal(format!(
                "guest exited before printing `ready` ({:?}); console tail: {:?}",
                comp.result,
                console.tail_text()
            )));
        }
        if Instant::now() >= deadline {
            sandbox.kill_and_wait("original")?;
            return Err(WardenError::Internal(format!(
                "timed out waiting for guest to print `ready` before snapshot; console tail: {:?}",
                console.tail_text()
            )));
        }
    }

    let t_snap = Instant::now();
    let snap = sandbox
        .get()
        .snapshot_live(&store, CaptureOptions::durable_full(JobId::new(1, 1), arch))?;
    let snapshot_ms = t_snap.elapsed().as_secs_f64() * 1000.0;
    let stw_ms = snap.stats.stw_pause_ns as f64 / 1_000_000.0;
    let data_bytes = snap.stats.memory_data_bytes_written;

    check_teardown("original", &sandbox.kill_and_wait("original")?)?;

    let t_restore = Instant::now();
    let (restored, _info) = RunningSandbox::restore_on_backend(
        args.platform,
        &store,
        &snap.manifest_id,
        RestoreOptions::resume(1),
    )?;
    let restore_ms = t_restore.elapsed().as_secs_f64() * 1000.0;
    let mut restored = BoundedSandbox(Some(restored));
    check_teardown("restored", &restored.kill_and_wait("restored")?)?;
    drop(host_tty);
    drop(console);

    let manifest_hex = hex_encode(&snap.manifest_id.digest);
    println!(
        "snapshot_ms={snapshot_ms:.3} stw_ms={stw_ms:.3} restore_ms={restore_ms:.3} data_bytes={data_bytes} manifest={manifest_hex}"
    );
    let _ = io::stdout().flush();
    Ok(0)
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
        BlobSource::Pager { socket, job_id } if !args.volumes.is_empty() => {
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
            BlobSource::Pager { job_id, .. } if volume_pager.is_some() => {
                SandboxFsConfig::for_job(*job_id)
            }
            _ => SandboxFsConfig::default(),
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
