use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::gpu::{
    OciCharDevice, RunscContainerGuard, RunscRootGuard, discover_host_gpu0,
    discover_nvidia_oci_devices, is_effective_root, privileged_cmd, runsc_root_arg,
    runsc_supports_driver, set_dir_mode_0755, sudo_noninteractive_ok, validate_confined_dir,
    write_gpu_oci_bundle,
};
use crate::gpu_snapshot::{find_in_path, realtime_ns};

use super::STEP_TIMEOUT;
use super::report::RunRow;
use super::system::{
    Listing, drop_caches_since, log_len, log_snapshot, set_clock_offsets, set_first_full_check,
    spawn_logged, timed, wait_served_after, wait_serving,
};
use super::warden::{
    Restored, Taken, last_seq, last_seq_before, set_live_scores, set_restore_scores,
    set_stop_scores, sync_dir, wait_destination, wait_exit,
};

/// What every `runsc` invocation of a scoreboard run shares. `runsc` is the comparison point
/// only: nothing but this benchmark starts it.
pub(super) struct RunscCtx {
    bin: PathBuf,
    timeout_bin: PathBuf,
    cuda_checkpoint: PathBuf,
    use_sudo: bool,
    allow_unsupported: bool,
    devices: Vec<OciCharDevice>,
    canon_base: PathBuf,
    work: PathBuf,
    root: PathBuf,
    _root_guard: RunscRootGuard,
}

impl RunscCtx {
    pub(super) fn new(
        tmp: &Path,
        bin: PathBuf,
        cuda_checkpoint: PathBuf,
        driver: &str,
    ) -> Result<Self, String> {
        let (canon_base, work) = validate_confined_dir(&std::env::temp_dir(), tmp)
            .map_err(|e| format!("unsafe temp dir for privileged runsc cleanup: {e}"))?;
        let use_sudo = !is_effective_root();
        if use_sudo && !sudo_noninteractive_ok() {
            return Err(
                "runsc requires root or passwordless sudo (sudo -n true failed)".to_owned(),
            );
        }
        let timeout_bin = find_in_path("timeout").ok_or("runsc requires `timeout` in PATH")?;
        let root = work.join("runsc-root");
        fs::create_dir(&root).map_err(|e| format!("create {}: {e}", root.display()))?;
        set_dir_mode_0755(&root)?;
        Ok(Self {
            allow_unsupported: !runsc_supports_driver(&bin, driver),
            devices: discover_nvidia_oci_devices(discover_host_gpu0()?.minor),
            bin: fs::canonicalize(&bin).unwrap_or(bin),
            timeout_bin,
            cuda_checkpoint,
            use_sudo,
            _root_guard: RunscRootGuard {
                canon_base: canon_base.clone(),
                root: root.clone(),
                use_sudo,
            },
            canon_base,
            work,
            root,
        })
    }

    /// `runsc` with its global flags, under `timeout` so that a dead harness leaves no sandbox.
    fn wrapper(&self) -> Command {
        let mut cmd = privileged_cmd(self.use_sudo, &self.timeout_bin);
        cmd.args(["-k", "5", "1800"]);
        cmd
    }

    fn cmd(&self) -> Command {
        let mut cmd = self.wrapper();
        cmd.arg(&self.bin).arg(runsc_root_arg(&self.root)).args([
            "--platform=systrap",
            "--network=none",
            "--ignore-cgroups",
            "--nvproxy",
        ]);
        if self.allow_unsupported {
            cmd.arg("--nvproxy-allow-unsupported-driver");
        }
        cmd
    }

    /// A directory for one checkpoint image, removed with privilege when the guard drops.
    fn image_dir(&self, name: &str) -> Result<(PathBuf, RunscRootGuard), String> {
        let dir = self.work.join(name);
        fs::create_dir(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        set_dir_mode_0755(&dir)?;
        let guard = RunscRootGuard {
            canon_base: self.canon_base.clone(),
            root: dir.clone(),
            use_sudo: self.use_sudo,
        };
        Ok((dir, guard))
    }

    fn container(&self, id: &str) -> RunscContainerGuard {
        RunscContainerGuard::new(
            self.bin.clone(),
            self.root.clone(),
            id.to_owned(),
            self.use_sudo,
        )
    }

    /// Restores `image` into a new container `id` and deletes it once its first full check
    /// has passed.
    fn restore(
        &self,
        id: &str,
        bundle: &Path,
        image: &Path,
        floor_seq: u64,
    ) -> Result<Restored, String> {
        let mut cmd = self.cmd();
        cmd.args(["restore", "--detach", "--bundle"])
            .arg(bundle)
            .arg(format!("--image-path={}", image.display()))
            .arg(id);
        let request = realtime_ns();
        let t0 = Instant::now();
        // The container guard is declared after the child that started it, so it drops first.
        let (mut restoring, log) = spawn_logged(cmd)?;
        let mut guard = self.container(id);
        if !wait_exit(&mut restoring, STEP_TIMEOUT, "runsc restore")? {
            return Err("runsc restore failed".to_owned());
        }
        let ready_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let (first_op, verified, _) = wait_destination(&log, floor_seq, STEP_TIMEOUT)?;
        guard.cleanup();
        Ok(Restored {
            request,
            ready_ms,
            first_op,
            verified,
            lines: log_snapshot(&log),
            disk_read_bytes: None,
        })
    }

    fn checkpoint(&self, id: &str, image: &Path, leave_running: bool) -> Result<Taken, String> {
        let mut cmd = self.cmd();
        cmd.arg("checkpoint")
            .arg(format!("--image-path={}", image.display()))
            .arg(format!(
                "--cuda-checkpoint-path={}",
                self.cuda_checkpoint.display()
            ));
        if leave_running {
            cmd.arg("--leave-running");
        }
        cmd.arg(id);
        let request = realtime_ns();
        timed(cmd, "runsc checkpoint")?;
        let ack = realtime_ns();
        let (files, bytes, listing_ms) = sync_dir(image, self.use_sudo)?;
        Ok(Taken {
            request,
            ack,
            durable: realtime_ns(),
            files,
            bytes,
            listing_ms,
            peak_rss: None,
            pss: None,
        })
    }
}

pub(super) fn run_runsc(
    ctx: &RunscCtx,
    ckpt: &Path,
    ptx: &Path,
    mib: u64,
    drop_cache: bool,
    row: &mut RunRow,
) -> Result<(), String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let bundle = ctx.work.join(format!("bundle-{seq}"));
    let ptx = ptx.display().to_string();
    write_gpu_oci_bundle(
        &bundle,
        Path::new("/"),
        &[
            ckpt.display().to_string(),
            "serve".to_owned(),
            mib.to_string(),
        ],
        &[("PATH", "/usr/bin:/bin"), ("CKPT_PTX", &ptx)],
        &ctx.devices,
    )?;
    let (live_dir, _live_guard) = ctx.image_dir(&format!("live-{seq}"))?;
    let (stop_dir, _stop_guard) = ctx.image_dir(&format!("stop-{seq}"))?;
    let id = |role: &str| format!("rvisor-parity-{}-{seq}-{role}", std::process::id());

    // The container guard is declared after the child that started it, so it drops first.
    let source = id("src");
    let mut run = ctx.cmd();
    run.args(["run", "--bundle"]).arg(&bundle).arg(&source);
    let (mut child, log) = spawn_logged(run)?;
    let mut source_guard = ctx.container(&source);
    row.set("device_bytes", wait_serving(&log)? as f64);

    let mut empty = ctx.wrapper();
    empty.arg("true");
    row.set("runsc_wrapper_ms", timed(empty, "the runsc wrapper")?);

    let from_line = log_len(&log);
    let live = ctx.checkpoint(&source, &live_dir, true)?;
    wait_served_after(&log, from_line, live.durable)?;
    set_live_scores(row, &log_snapshot(&log), &live)?;

    let stop = ctx.checkpoint(&source, &stop_dir, false)?;
    set_stop_scores(row, &stop);
    source_guard.cleanup();
    wait_exit(&mut child, Duration::from_secs(60), "runsc run")?;
    let mut lines = log_snapshot(&log);

    let empty = Listing::new();
    let drop_caches = || {
        if drop_cache {
            drop_caches_since(&[(&stop_dir, &empty), (&live_dir, &empty)], ctx.use_sudo)
        } else {
            Ok(0.0)
        }
    };
    row.set("cache_dropped_bytes", drop_caches()?);
    let from_stop = ctx.restore(&id("dst"), &bundle, &stop_dir, last_seq(&lines)?)?;
    drop_caches()?;
    let from_live = ctx.restore(
        &id("dst-live"),
        &bundle,
        &live_dir,
        last_seq_before(&lines, live.request)?,
    )?;
    set_restore_scores(row, &from_stop, &from_live);
    set_first_full_check(row, "source_full_check_ms", &lines);
    lines.extend(from_stop.lines);
    lines.extend(from_live.lines);
    set_clock_offsets(row, &lines);
    Ok(())
}
