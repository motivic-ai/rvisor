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
use rvisor_kernel_abi::signal::{SIGINT, SIGTERM};
use rvisor_kernel_sys::TaskExit;
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden_snapshot::{CaptureOptions, RestoreOptions};

use crate::cli::{DirectImageArgs, DirectRunArgs};
use crate::error::WardenError;
use crate::fs_mount::{RootSource, SandboxFsConfig};
use crate::image::{ResolvedColdBoot, resolve_direct_elf, resolve_image_boot, resolve_rootfs_elf};
use crate::runtime::{RunningSandbox, set_console_sink};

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
    run_direct_with_launcher(args, |boot| {
        RunningSandbox::launch_with_fs(
            args.platform,
            boot,
            SandboxFsConfig::with_root(root.clone()),
        )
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

struct ReadyConsoleGuard {
    buf: Arc<Mutex<Vec<u8>>>,
    cv: Arc<Condvar>,
}

impl ReadyConsoleGuard {
    fn install() -> Self {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let cv = Arc::new(Condvar::new());
        let sink_buf = Arc::clone(&buf);
        let sink_cv = Arc::clone(&cv);
        set_console_sink(Some(Arc::new(move |bytes| {
            let mut g = sink_buf.lock().unwrap_or_else(|e| e.into_inner());
            g.extend_from_slice(bytes);
            sink_cv.notify_all();
        })));
        Self { buf, cv }
    }

    fn has_ready_line(bytes: &[u8]) -> bool {
        String::from_utf8_lossy(bytes).lines().any(|line| {
            let trimmed = line.trim_start();
            trimmed.len() >= 5 && trimmed.as_bytes()[..5].eq_ignore_ascii_case(b"ready")
        })
    }

    fn contains_ready(&self) -> bool {
        let g = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        Self::has_ready_line(&g)
    }

    fn wait_ready_step(&self, slice: Duration) -> bool {
        let g = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        if Self::has_ready_line(&g) {
            return true;
        }
        let (next, _) = self
            .cv
            .wait_timeout(g, slice)
            .unwrap_or_else(|e| e.into_inner());
        Self::has_ready_line(&next)
    }
}

impl Drop for ReadyConsoleGuard {
    fn drop(&mut self) {
        set_console_sink(None);
    }
}

fn run_direct_snapshot_roundtrip(
    args: &DirectRunArgs,
    blob_dir: &Path,
) -> Result<i32, WardenError> {
    let arch = native_host_arch()?;
    let boot = resolve_direct_elf(&args.elf_path, &args.guest_args)?;
    let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(blob_dir)?);

    let console = ReadyConsoleGuard::install();
    let mut sandbox = RunningSandbox::launch_on_backend(args.platform, boot)?;

    let deadline = Instant::now() + SNAPSHOT_READY_TIMEOUT;
    loop {
        if console.contains_ready() {
            break;
        }
        if let Some(comp) = sandbox.recv_completion_timeout(Duration::from_millis(1)) {
            return Err(WardenError::Internal(format!(
                "guest exited before printing `ready` ({:?})",
                comp.result
            )));
        }
        if Instant::now() >= deadline {
            let _ = sandbox.send_sigkill();
            let _ = sandbox.recv_completion_timeout(SNAPSHOT_TEARDOWN_TIMEOUT);
            return Err(WardenError::Internal(
                "timed out waiting for guest to print `ready` before snapshot".into(),
            ));
        }
        if console.wait_ready_step(Duration::from_millis(5)) {
            break;
        }
    }

    let t_snap = Instant::now();
    let snap =
        sandbox.snapshot_live(&store, CaptureOptions::durable_full(JobId::new(1, 1), arch))?;
    let snapshot_ms = t_snap.elapsed().as_secs_f64() * 1000.0;
    let stw_ms = snap.stats.stw_pause_ns as f64 / 1_000_000.0;
    let data_bytes = snap.stats.memory_data_bytes_written;

    let _ = sandbox.send_sigkill();
    let _ = sandbox.recv_completion_timeout(SNAPSHOT_TEARDOWN_TIMEOUT);
    drop(sandbox);

    let t_restore = Instant::now();
    let (mut restored, _info) = RunningSandbox::restore_on_backend(
        args.platform,
        &store,
        &snap.manifest_id,
        RestoreOptions::resume(1),
    )?;
    let restore_ms = t_restore.elapsed().as_secs_f64() * 1000.0;

    let _ = restored.send_sigkill();
    let _ = restored.recv_completion_timeout(SNAPSHOT_TEARDOWN_TIMEOUT);
    drop(restored);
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
    let boot = match &args.rootfs {
        Some(_) => resolve_rootfs_elf(&args.elf_path, &args.guest_args),
        None => resolve_direct_elf(&args.elf_path, &args.guest_args)?,
    };
    run_boot_with_launcher(boot, launcher)
}

/// Boot the entry program of `args.image` with the image mounted as the guest's `/`.
pub fn run_direct_image(args: &DirectImageArgs) -> Result<i32, WardenError> {
    let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&args.blob_dir)?);
    let argv = args
        .guest_args
        .iter()
        .map(|a| a.clone().into_string())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| WardenError::Cli("`--image` guest argv must be valid UTF-8".into()))?;
    let boot = resolve_image_boot(&store, &args.image, argv, &[])?;
    run_boot_with_launcher(boot, |boot| {
        RunningSandbox::launch_with_fs(args.platform, boot, SandboxFsConfig::default())
    })
}

fn run_boot_with_launcher<F>(boot: ResolvedColdBoot, mut launcher: F) -> Result<i32, WardenError>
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
                let _ = sandbox.send_sigkill();
            }
        }
        if signals.take_sigint() {
            if !sigint_forwarded {
                sigint_forwarded = true;
                let _ = sandbox.send_signal(SIGINT);
            } else {
                let _ = sandbox.send_sigkill();
            }
        }

        if let Some(comp) = sandbox.recv_completion_timeout(SIGNAL_POLL_SLICE) {
            break comp;
        }
    };

    let _ = io::stdout().flush();
    let _ = io::stderr().flush();

    match completion.result {
        Ok(exit) => Ok(task_exit_to_process_code(exit)),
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
