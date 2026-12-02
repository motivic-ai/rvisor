#![forbid(unsafe_code)]

//! Per-job cgroup v2 resource isolation and atomic process-tree teardown (issue #464).
//!
//! [`CgroupV2Hook`] implements [`crate::hooks::JobLifecycleHook`]:
//! - On [`JobLifecycleHook::after_spawn`], creates
//!   `<cgroup_root>/job-<shard>-<seq>-<attempt>-<epoch>`, configures `pids.max`,
//!   `memory.max`, and `cpu.max` (for each controller enabled in
//!   `cgroup.subtree_control`), and moves the spawned warden or bare supervisor PID into
//!   `cgroup.procs` via pure safe `std::fs::write`.
//! - On [`JobLifecycleHook::on_exit_committed`], writes `"1"` to `cgroup.kill` (Linux 5.14+
//!   atomic kill of the entire process tree, reaping all stubs and vCPU processes without a
//!   subreaper) strictly for that exact `(job_id, attempt, epoch)` directory, polls
//!   `cgroup.procs` briefly until empty, and removes the job cgroup directory with
//!   `std::fs::remove_dir` (retrying transient `EBUSY` until the drain deadline).

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, JobRuntime, PlacementEpoch};

use crate::hooks::{JobLifecycleHook, JobSpawnContext};

/// Default maximum time to wait for `cgroup.procs` to drain after writing `cgroup.kill`.
pub const DEFAULT_KILL_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

/// Poll interval while waiting for `cgroup.procs` to empty after `cgroup.kill`.
const KILL_DRAIN_POLL_STEP: Duration = Duration::from_millis(5);

/// Minimum `pids.max` applied by the default policy.
pub const MIN_PIDS_MAX: u32 = 128;

/// Maximum `pids.max` applied by the default policy.
pub const MAX_PIDS_MAX: u32 = 65_536;

/// Period in microseconds used when formatting `cpu.max` (`<quota_us> 100000`).
pub const CPU_MAX_PERIOD_US: u64 = 100_000;

/// Default memory reserve in MiB assigned to `<job_dir>/warden` in nested mode.
pub const DEFAULT_WARDEN_MEMORY_RESERVE_MIB: u32 = 64;

/// Configuration policy for per-job cgroup v2 resource limits.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CgroupPolicy {
    /// Fixed `pids.max` override (useful for deterministic fork-bomb tests).
    /// When `None`, `pids.max` is sized from `cpu_millis`:
    /// `(cpu_millis / 1000).max(1) * 64 + 128`, clamped to `[128, 65_536]`.
    pub pids_max_override: Option<u32>,
    /// Maximum duration to poll `cgroup.procs` after writing `cgroup.kill`
    /// and retry transient `EBUSY` on `fs::remove_dir`.
    pub kill_drain_timeout: Duration,
    /// When `true`, non-bare jobs use a two-level nested per-job cgroup v2 layout
    /// (`<job_dir>/warden` and `<job_dir>/guest`) with separate memory limits.
    pub nested_warden_guest: bool,
    /// Memory reserve in MiB assigned to `<job_dir>/warden` when
    /// `nested_warden_guest` is enabled (default: 64 MiB).
    pub warden_memory_reserve_mib: u32,
}

impl Default for CgroupPolicy {
    fn default() -> Self {
        Self {
            pids_max_override: None,
            kill_drain_timeout: DEFAULT_KILL_DRAIN_TIMEOUT,
            nested_warden_guest: false,
            warden_memory_reserve_mib: DEFAULT_WARDEN_MEMORY_RESERVE_MIB,
        }
    }
}

impl CgroupPolicy {
    /// Enable or disable the two-level nested `warden`/`guest` per-job cgroup layout.
    pub fn with_nested_warden_guest(mut self, enabled: bool) -> Self {
        self.nested_warden_guest = enabled;
        self
    }

    /// Override the memory reserve in MiB assigned to `<job_dir>/warden` in nested mode.
    pub fn with_warden_memory_reserve_mib(mut self, reserve_mib: u32) -> Self {
        self.warden_memory_reserve_mib = reserve_mib;
        self
    }

    /// Compute the `pids.max` limit for a job with `cpu_millis`.
    ///
    /// Sized generously for warden threads + per-address-space stubs + vCPU
    /// processes (issue #464), while capping fork bombs before they can exhaust
    /// the host PID table.
    pub fn pids_max_for(&self, cpu_millis: u32) -> u32 {
        if let Some(override_max) = self.pids_max_override {
            return override_max.max(1);
        }
        let vcpus = (cpu_millis / 1000).max(1);
        vcpus
            .saturating_mul(64)
            .saturating_add(128)
            .clamp(MIN_PIDS_MAX, MAX_PIDS_MAX)
    }
}

/// Controllers enabled in `<cgroup_root>/cgroup.subtree_control`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct EnabledControllers {
    pub pids: bool,
    pub memory: bool,
    pub cpu: bool,
}

impl EnabledControllers {
    fn parse(raw: &str) -> Self {
        let mut out = Self::default();
        for tok in raw.split_whitespace() {
            match tok {
                "pids" => out.pids = true,
                "memory" => out.memory = true,
                "cpu" => out.cpu = true,
                _ => {}
            }
        }
        out
    }
}

/// Deterministic per-placement cgroup directory name under `cgroup_root`.
///
/// Includes both `attempt` and `epoch` so retries and re-placements of the same
/// `JobId` never collide and delayed teardown for an older placement can never
/// touch a newer live placement.
pub fn job_cgroup_dir_name(job_id: JobId, attempt: u32, epoch: PlacementEpoch) -> String {
    format!(
        "job-{}-{}-{}-{}",
        job_id.shard, job_id.sequence, attempt, epoch.0
    )
}

#[derive(Clone, Debug)]
struct ActiveJobCgroup {
    dir: PathBuf,
    nested: bool,
}

/// Per-job cgroup v2 isolation hook (`pids.max`, `memory.max`, `cpu.max`, `cgroup.kill`).
#[derive(Debug)]
pub struct CgroupV2Hook {
    root: PathBuf,
    policy: CgroupPolicy,
    controllers: EnabledControllers,
    active: Mutex<HashMap<(JobId, u32, PlacementEpoch), ActiveJobCgroup>>,
}

impl CgroupV2Hook {
    /// Validate `root` as a writable cgroup v2 directory with `pids` enabled in
    /// `cgroup.subtree_control` and construct a [`CgroupV2Hook`].
    ///
    /// Verification checks:
    /// 1. `root` exists and is a directory.
    /// 2. `cgroup.controllers` or `cgroup.procs` exists inside `root`.
    /// 3. Creating and removing a probe subdirectory inside `root` succeeds.
    /// 4. The `pids` controller is enabled in `cgroup.subtree_control` (after
    ///    best-effort enabling on real `/sys/fs/cgroup/...`).
    pub fn open(root: impl Into<PathBuf>, policy: CgroupPolicy) -> io::Result<Self> {
        Self::open_inner(root.into(), policy, true)
    }

    fn open_inner(root: PathBuf, policy: CgroupPolicy, require_pids: bool) -> io::Result<Self> {
        if !root.is_dir() {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                format!(
                    "cgroup root `{}` does not exist or is not a directory",
                    root.display()
                ),
            ));
        }
        let has_controllers = root.join("cgroup.controllers").exists();
        let has_procs = root.join("cgroup.procs").exists();
        if !has_controllers && !has_procs {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "cgroup root `{}` is not a cgroup v2 directory \
                     (missing cgroup.controllers and cgroup.procs)",
                    root.display()
                ),
            ));
        }

        probe_writable_subdir(&root)?;
        try_enable_real_cgroup_controllers(&root);
        let controllers = read_enabled_controllers(&root);
        if require_pids && !controllers.pids {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "cgroup root `{}` does not have the `pids` controller enabled in \
                     cgroup.subtree_control",
                    root.display()
                ),
            ));
        }

        Ok(Self {
            root,
            policy,
            controllers,
            active: Mutex::new(HashMap::new()),
        })
    }

    /// Configured cgroup v2 root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Active resource limit policy.
    pub fn policy(&self) -> CgroupPolicy {
        self.policy
    }

    /// Controllers enabled in `cgroup.subtree_control` at open time.
    pub fn controllers(&self) -> EnabledControllers {
        self.controllers
    }

    /// Number of currently tracked active job cgroups.
    pub fn active_count(&self) -> usize {
        self.active.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Return the currently tracked job cgroup directory path for `(job_id, attempt, epoch)`, if any.
    pub fn job_dir_for(
        &self,
        job_id: JobId,
        attempt: u32,
        epoch: PlacementEpoch,
    ) -> Option<PathBuf> {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(job_id, attempt, epoch))
            .map(|entry| entry.dir.clone())
    }

    /// Return the guest cgroup directory path for `(job_id, attempt, epoch)`, if tracked.
    ///
    /// Returns `<job_dir>/guest` when nested `warden`/`guest` mode is active for this job,
    /// or `<job_dir>` in flat mode (including bare jobs).
    pub fn guest_cgroup_path(
        &self,
        job_id: JobId,
        attempt: u32,
        epoch: PlacementEpoch,
    ) -> Option<PathBuf> {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(job_id, attempt, epoch))
            .map(|entry| {
                if entry.nested {
                    entry.dir.join("guest")
                } else {
                    entry.dir.clone()
                }
            })
    }

    /// Return the existing guest cgroup directory path on disk for a re-attached
    /// placement `(job_id, attempt, epoch)`, if present.
    pub fn existing_guest_cgroup_path(
        &self,
        job_id: JobId,
        attempt: u32,
        epoch: PlacementEpoch,
    ) -> Option<PathBuf> {
        let job_dir = self.root.join(job_cgroup_dir_name(job_id, attempt, epoch));
        let dir = if self.policy.nested_warden_guest || job_dir.join("guest").is_dir() {
            job_dir.join("guest")
        } else {
            job_dir
        };
        dir.is_dir().then_some(dir)
    }

    /// Sample memory, CPU time, and PSI stall telemetry for an active job placement.
    ///
    /// Reads `<job_dir>/guest` when nested `warden`/`guest` mode is active for this job,
    /// or `<job_dir>` in flat mode. Returns `None` if `(job_id, attempt, epoch)` is not
    /// currently tracked as active.
    pub fn sample_telemetry(
        &self,
        job_id: JobId,
        attempt: u32,
        epoch: PlacementEpoch,
    ) -> Option<io::Result<CgroupTelemetrySample>> {
        let dir = self.guest_cgroup_path(job_id, attempt, epoch)?;
        Some(read_cgroup_telemetry(&dir))
    }

    fn cleanup_job_dir(&self, job_dir: &Path) {
        // Kernel 5.14+: atomically SIGKILL every process in the cgroup subtree.
        // Ignore NotFound if the directory was already removed.
        let kill_path = job_dir.join("cgroup.kill");
        let _ = fs::write(&kill_path, "1\n");

        // Poll `cgroup.procs` briefly until empty so `remove_dir` succeeds promptly.
        let guest_dir = job_dir.join("guest");
        let warden_dir = job_dir.join("warden");
        let procs_paths = [
            job_dir.join("cgroup.procs"),
            guest_dir.join("cgroup.procs"),
            warden_dir.join("cgroup.procs"),
        ];
        let deadline = Instant::now() + self.policy.kill_drain_timeout;
        loop {
            let all_drained = procs_paths
                .iter()
                .all(|path| match fs::read_to_string(path) {
                    Ok(contents) => contents.trim().is_empty(),
                    Err(err) if err.kind() == ErrorKind::NotFound => true,
                    Err(_) => false,
                });
            if all_drained || Instant::now() >= deadline {
                break;
            }
            thread::sleep(KILL_DRAIN_POLL_STEP);
        }

        // Remove nested child cgroups first (`guest`, `warden`), then the parent job dir,
        // retrying transient `EBUSY` (`ResourceBusy`) until `deadline`.
        remove_dir_retry(&guest_dir, deadline);
        remove_dir_retry(&warden_dir, deadline);
        remove_dir_retry(job_dir, deadline);
    }
}

fn remove_dir_retry(dir: &Path, deadline: Instant) {
    loop {
        match fs::remove_dir(dir) {
            Ok(()) => break,
            Err(err) if err.kind() == ErrorKind::NotFound => break,
            Err(err) if err.kind() == ErrorKind::ResourceBusy && Instant::now() < deadline => {
                thread::sleep(KILL_DRAIN_POLL_STEP);
            }
            Err(_) => break,
        }
    }
}

fn create_cgroup_dir(dir: &Path) -> io::Result<()> {
    match fs::create_dir(dir) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::AlreadyExists && dir.is_dir() => Ok(()),
        Err(err) => Err(io::Error::new(
            err.kind(),
            format!("failed to create job cgroup `{}`: {err}", dir.display()),
        )),
    }
}

fn write_memory_max(dir: &Path, memory_bytes: u64) -> io::Result<()> {
    fs::write(dir.join("memory.max"), format!("{memory_bytes}\n")).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!(
                "failed to write memory.max={memory_bytes} in `{}`: {err}",
                dir.display()
            ),
        )
    })
}

fn enable_nested_subtree_controllers(job_dir: &Path, controllers: EnabledControllers) {
    let subtree_path = job_dir.join("cgroup.subtree_control");
    if job_dir.starts_with("/sys/fs/cgroup") {
        for (name, enabled) in [
            ("pids", controllers.pids),
            ("memory", controllers.memory),
            ("cpu", controllers.cpu),
        ] {
            if enabled {
                match fs::write(&subtree_path, format!("+{name}\n")) {
                    Ok(()) => {}
                    Err(err)
                        if matches!(
                            err.kind(),
                            ErrorKind::NotFound | ErrorKind::PermissionDenied
                        ) => {}
                    Err(_) => {}
                }
            }
        }
    } else {
        let mut tokens = Vec::new();
        if controllers.pids {
            tokens.push("+pids");
        }
        if controllers.memory {
            tokens.push("+memory");
        }
        if controllers.cpu {
            tokens.push("+cpu");
        }
        if !tokens.is_empty() {
            let _ = fs::write(&subtree_path, format!("{}\n", tokens.join(" ")));
        }
    }
}

impl JobLifecycleHook for CgroupV2Hook {
    fn after_spawn(&self, ctx: &JobSpawnContext) -> io::Result<()> {
        let key = (ctx.job_id, ctx.attempt.0, ctx.epoch);
        let job_dir = self
            .root
            .join(job_cgroup_dir_name(ctx.job_id, ctx.attempt.0, ctx.epoch));
        create_cgroup_dir(&job_dir)?;

        let use_nested = self.policy.nested_warden_guest && ctx.runtime == JobRuntime::Rvisor;

        // Record the cgroup directory immediately so `on_exit_committed` will still
        // clean it up if any subsequent limit or `cgroup.procs` write fails.
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                key,
                ActiveJobCgroup {
                    dir: job_dir.clone(),
                    nested: use_nested,
                },
            );

        if self.controllers.pids {
            let pids_max = self.policy.pids_max_for(ctx.cpu_millis);
            fs::write(job_dir.join("pids.max"), format!("{pids_max}\n")).map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!(
                        "failed to write pids.max={pids_max} in `{}`: {err}",
                        job_dir.display()
                    ),
                )
            })?;
        }

        if self.controllers.cpu && ctx.cpu_millis > 0 {
            let quota_us = u64::from(ctx.cpu_millis).saturating_mul(100);
            fs::write(
                job_dir.join("cpu.max"),
                format!("{quota_us} {CPU_MAX_PERIOD_US}\n"),
            )
            .map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!(
                        "failed to write cpu.max={quota_us} {CPU_MAX_PERIOD_US} in `{}`: {err}",
                        job_dir.display()
                    ),
                )
            })?;
        }

        if use_nested {
            enable_nested_subtree_controllers(&job_dir, self.controllers);
            let warden_dir = job_dir.join("warden");
            let guest_dir = job_dir.join("guest");
            create_cgroup_dir(&warden_dir)?;
            create_cgroup_dir(&guest_dir)?;

            if self.controllers.memory {
                let reserve_mib = u64::from(self.policy.warden_memory_reserve_mib);
                if reserve_mib > 0 {
                    write_memory_max(&warden_dir, reserve_mib.saturating_mul(1024 * 1024))?;
                }
                if ctx.memory_mib > 0 {
                    let guest_mib = u64::from(ctx.memory_mib);
                    write_memory_max(&guest_dir, guest_mib.saturating_mul(1024 * 1024))?;
                    let total_bytes = guest_mib
                        .saturating_add(reserve_mib)
                        .saturating_mul(1024 * 1024);
                    write_memory_max(&job_dir, total_bytes)?;
                }
            }

            fs::write(warden_dir.join("cgroup.procs"), format!("{}\n", ctx.pid)).map_err(
                |err| {
                    io::Error::new(
                        err.kind(),
                        format!(
                            "failed to move pid {} into `{}/cgroup.procs`: {err}",
                            ctx.pid,
                            warden_dir.display()
                        ),
                    )
                },
            )?;
        } else {
            if self.controllers.memory && ctx.memory_mib > 0 {
                let memory_bytes = u64::from(ctx.memory_mib).saturating_mul(1024 * 1024);
                write_memory_max(&job_dir, memory_bytes)?;
            }

            fs::write(job_dir.join("cgroup.procs"), format!("{}\n", ctx.pid)).map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!(
                        "failed to move pid {} into `{}/cgroup.procs`: {err}",
                        ctx.pid,
                        job_dir.display()
                    ),
                )
            })?;
        }

        Ok(())
    }

    fn on_exit_committed(&self, job_id: JobId, attempt: u32, epoch: PlacementEpoch) {
        let key = (job_id, attempt, epoch);
        let tracked = self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        let job_dir = tracked
            .map(|entry| entry.dir)
            .unwrap_or_else(|| self.root.join(job_cgroup_dir_name(job_id, attempt, epoch)));
        if job_dir.is_dir() {
            self.cleanup_job_dir(&job_dir);
        }
    }
}

/// One line (`some` or `full`) of Linux PSI (`memory.pressure` / `cpu.pressure`) telemetry.
///
/// Averages are represented in integer basis points (`12.34` -> `1234`) to eliminate
/// floating-point representation ambiguity.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct PsiLine {
    pub avg10_bps: u32,
    pub avg60_bps: u32,
    pub avg300_bps: u32,
    pub total_us: u64,
}

/// Parsed Linux PSI (`memory.pressure` / `cpu.pressure`) metrics.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct PsiMetrics {
    pub some: PsiLine,
    pub full: Option<PsiLine>,
}

/// Point-in-time memory, CPU time, and PSI stall telemetry read from a cgroup v2 directory.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct CgroupTelemetrySample {
    pub current_memory_bytes: Option<u64>,
    /// Lifetime memory high-water mark from a fresh open of `memory.peak`.
    ///
    /// On Linux 6.12+ a write to `memory.peak` resets the watermark only for
    /// subsequent reads through that same file descriptor; a fresh open always
    /// reads the cgroup's lifetime peak. Use [`CgroupSeriesFds`] for per-interval peaks.
    pub lifetime_peak_bytes: Option<u64>,
    pub cpu_usage_usec: Option<u64>,
    pub memory_psi: Option<PsiMetrics>,
    pub cpu_psi: Option<PsiMetrics>,
}

/// Memory and CPU time sample read through held cgroup v2 file descriptors.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct CgroupSeriesSample {
    pub current_memory_bytes: Option<u64>,
    /// Peak memory since the previous sample on this descriptor, or `None` when
    /// `memory.peak` could not be opened read-write (older kernels or missing file).
    pub interval_peak_bytes: Option<u64>,
    pub cpu_usage_usec: Option<u64>,
}

/// Held cgroup v2 descriptors for sampling one live attempt's series without
/// per-sample path resolution or open/close syscalls.
///
/// Holds `memory.current` (read-only), `cpu.stat` (read-only), and optionally
/// `memory.peak` (read-write, so Linux 6.12+ `"1"` writes reset the watermark
/// for subsequent reads through this descriptor). When either `memory.current`
/// or `cpu.stat` cannot be opened, [`Self::open`] returns `None` and holds no
/// descriptors. When only `memory.peak` cannot be opened read-write,
/// `memory_peak` is `None` and the attempt has no kernel interval peak.
#[derive(Debug)]
pub struct CgroupSeriesFds {
    memory_current: File,
    memory_peak: Option<File>,
    cpu_stat: File,
}

/// Stack buffer size for reading `memory.current`, `memory.peak`, and `cpu.stat`
/// in a single `pread` syscall.
pub const SERIES_READ_BUF_LEN: usize = 1024;

impl CgroupSeriesFds {
    /// Open per-attempt series descriptors inside `cgroup_dir`.
    ///
    /// Returns `None` (holding no descriptors) if either `memory.current` or
    /// `cpu.stat` cannot be opened. A missing or read-only `memory.peak` alone
    /// succeeds with [`Self::has_exact_peak`] returning `false`.
    pub fn open(cgroup_dir: &Path) -> Option<Self> {
        let memory_current = File::open(cgroup_dir.join("memory.current")).ok()?;
        let cpu_stat = File::open(cgroup_dir.join("cpu.stat")).ok()?;
        let memory_peak = OpenOptions::new()
            .read(true)
            .write(true)
            .open(cgroup_dir.join("memory.peak"))
            .ok();
        Some(Self {
            memory_current,
            memory_peak,
            cpu_stat,
        })
    }

    /// Returns `true` when `memory.peak` is open read-write for exact kernel
    /// interval peaks.
    pub fn has_exact_peak(&self) -> bool {
        self.memory_peak.is_some()
    }

    /// Number of currently open descriptors held (2 or 3).
    pub fn open_fd_count(&self) -> usize {
        2 + usize::from(self.memory_peak.is_some())
    }

    /// Sample `memory.current`, `memory.peak`, and `cpu.stat` at offset 0 into a
    /// stack buffer.
    ///
    /// When `reset_peak` is `true` and `memory.peak` is held, writes `"1"`
    /// through the same descriptor after reading so subsequent reads observe
    /// only the peak since this sample.
    pub fn sample_with_buf(
        &self,
        reset_peak: bool,
        buf: &mut [u8; SERIES_READ_BUF_LEN],
    ) -> CgroupSeriesSample {
        let current_memory_bytes = read_u64_at_zero(&self.memory_current, buf);
        let interval_peak_bytes = self.memory_peak.as_ref().and_then(|f| {
            let peak = read_u64_at_zero(f, buf)?;
            if reset_peak
                && let Err(err) = write_all_at_zero(f, b"1")
                && matches!(
                    err.kind(),
                    ErrorKind::PermissionDenied | ErrorKind::InvalidInput
                )
            {
                return None;
            }
            Some(peak)
        });
        let cpu_usage_usec = read_cpu_stat_at_zero(&self.cpu_stat, buf);
        CgroupSeriesSample {
            current_memory_bytes,
            interval_peak_bytes,
            cpu_usage_usec,
        }
    }

    /// Convenience wrapper around [`Self::sample_with_buf`] using a local stack buffer.
    pub fn sample(&self, reset_peak: bool) -> CgroupSeriesSample {
        let mut buf = [0u8; SERIES_READ_BUF_LEN];
        self.sample_with_buf(reset_peak, &mut buf)
    }
}

fn read_at_zero(file: &File, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match file.read_at(buf, 0) {
            Ok(n) => return Ok(n),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

fn write_all_at_zero(file: &File, data: &[u8]) -> io::Result<()> {
    let mut offset = 0usize;
    while offset < data.len() {
        match file.write_at(&data[offset..], offset as u64) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::WriteZero,
                    "zero-length write to cgroup file",
                ));
            }
            Ok(n) => offset += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn read_u64_at_zero(file: &File, buf: &mut [u8; SERIES_READ_BUF_LEN]) -> Option<u64> {
    let n = read_at_zero(file, &mut buf[..64]).ok()?;
    let raw = std::str::from_utf8(&buf[..n]).ok()?;
    raw.trim().parse::<u64>().ok()
}

fn read_cpu_stat_at_zero(file: &File, buf: &mut [u8; SERIES_READ_BUF_LEN]) -> Option<u64> {
    let n = read_at_zero(file, buf).ok()?;
    let raw = std::str::from_utf8(&buf[..n]).ok()?;
    parse_cpu_stat_usage_usec(raw).ok().flatten()
}

fn parse_percent_to_bps(raw: &str) -> io::Result<u32> {
    let invalid = || {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("invalid PSI percentage `{raw}`"),
        )
    };
    if raw.is_empty() {
        return Err(invalid());
    }
    let (whole_str, frac_bps) = match raw.split_once('.') {
        Some((w, f)) => {
            if w.is_empty()
                || f.is_empty()
                || f.len() > 2
                || !w.bytes().all(|b| b.is_ascii_digit())
                || !f.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(invalid());
            }
            let f_val = f.parse::<u32>().map_err(|_| invalid())?;
            let scaled = if f.len() == 1 { f_val * 10 } else { f_val };
            (w, scaled)
        }
        None => {
            if !raw.bytes().all(|b| b.is_ascii_digit()) {
                return Err(invalid());
            }
            (raw, 0)
        }
    };
    let whole = whole_str.parse::<u32>().map_err(|_| invalid())?;
    whole
        .checked_mul(100)
        .and_then(|v| v.checked_add(frac_bps))
        .ok_or_else(invalid)
}

fn parse_psi_line_fields<'a>(tokens: impl Iterator<Item = &'a str>) -> io::Result<PsiLine> {
    let mut avg10_bps = None;
    let mut avg60_bps = None;
    let mut avg300_bps = None;
    let mut total_us = None;

    for tok in tokens {
        let Some((key, val)) = tok.split_once('=') else {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("malformed PSI field `{tok}`"),
            ));
        };
        match key {
            "avg10" => {
                if avg10_bps.is_some() {
                    return Err(io::Error::new(ErrorKind::InvalidData, "duplicate avg10"));
                }
                avg10_bps = Some(parse_percent_to_bps(val)?);
            }
            "avg60" => {
                if avg60_bps.is_some() {
                    return Err(io::Error::new(ErrorKind::InvalidData, "duplicate avg60"));
                }
                avg60_bps = Some(parse_percent_to_bps(val)?);
            }
            "avg300" => {
                if avg300_bps.is_some() {
                    return Err(io::Error::new(ErrorKind::InvalidData, "duplicate avg300"));
                }
                avg300_bps = Some(parse_percent_to_bps(val)?);
            }
            "total" => {
                if total_us.is_some() {
                    return Err(io::Error::new(ErrorKind::InvalidData, "duplicate total"));
                }
                let parsed = val.parse::<u64>().map_err(|_| {
                    io::Error::new(ErrorKind::InvalidData, format!("invalid PSI total `{val}`"))
                })?;
                total_us = Some(parsed);
            }
            other => {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    format!("unknown PSI field `{other}`"),
                ));
            }
        }
    }

    Ok(PsiLine {
        avg10_bps: avg10_bps
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "missing avg10 in PSI line"))?,
        avg60_bps: avg60_bps
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "missing avg60 in PSI line"))?,
        avg300_bps: avg300_bps
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "missing avg300 in PSI line"))?,
        total_us: total_us
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "missing total in PSI line"))?,
    })
}

/// Parse Linux `/sys/fs/cgroup/.../{memory,cpu}.pressure` contents into [`PsiMetrics`].
pub fn parse_psi_pressure(input: &str) -> Result<PsiMetrics, io::Error> {
    let mut some: Option<PsiLine> = None;
    let mut full: Option<PsiLine> = None;

    for raw_line in input.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let kind = parts
            .next()
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "empty PSI line"))?;
        match kind {
            "some" => {
                if some.is_some() {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "duplicate `some` line in PSI pressure",
                    ));
                }
                some = Some(parse_psi_line_fields(parts)?);
            }
            "full" => {
                if full.is_some() {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "duplicate `full` line in PSI pressure",
                    ));
                }
                full = Some(parse_psi_line_fields(parts)?);
            }
            other => {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    format!("unexpected PSI line prefix `{other}`"),
                ));
            }
        }
    }

    let some = some.ok_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidData,
            "missing `some` line in PSI pressure",
        )
    })?;
    Ok(PsiMetrics { some, full })
}

fn read_optional_u64_file(path: &Path) -> io::Result<Option<u64>> {
    match fs::read_to_string(path) {
        Ok(raw) => {
            let trimmed = raw.trim();
            let parsed = trimmed.parse::<u64>().map_err(|err| {
                io::Error::new(
                    ErrorKind::InvalidData,
                    format!("invalid u64 `{trimmed}` in `{}`: {err}", path.display()),
                )
            })?;
            Ok(Some(parsed))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Parse the `usage_usec <decimal u64>` line from Linux cgroup v2 `cpu.stat`.
///
/// Returns `Ok(None)` when the `usage_usec` line is absent, and `Err(InvalidData)`
/// when a `usage_usec` line is malformed, duplicated, or overflows `u64`.
pub fn parse_cpu_stat_usage_usec(input: &str) -> io::Result<Option<u64>> {
    let mut usage: Option<u64> = None;
    for raw_line in input.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = trimmed.split_whitespace().next().unwrap_or("");
        if key != "usage_usec" {
            continue;
        }
        if usage.is_some() {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "duplicate `usage_usec` line in cpu.stat",
            ));
        }
        let val = raw_line.strip_prefix("usage_usec ").ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("malformed `usage_usec` line `{raw_line}` in cpu.stat"),
            )
        })?;
        if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("malformed `usage_usec` value `{val}` in cpu.stat"),
            ));
        }
        let parsed = val.parse::<u64>().map_err(|err| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("invalid `usage_usec` value `{val}` in cpu.stat: {err}"),
            )
        })?;
        usage = Some(parsed);
    }
    Ok(usage)
}

fn read_optional_cpu_stat_usage_usec(path: &Path) -> io::Result<Option<u64>> {
    match fs::read_to_string(path) {
        Ok(raw) => parse_cpu_stat_usage_usec(&raw),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn read_optional_psi_file(path: &Path) -> io::Result<Option<PsiMetrics>> {
    match fs::read_to_string(path) {
        Ok(raw) => Ok(Some(parse_psi_pressure(&raw)?)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Read `memory.current`, `memory.peak`, `cpu.stat` (`usage_usec`), `memory.pressure`,
/// and `cpu.pressure` from `cgroup_dir` via fresh path opens.
///
/// On Linux 6.12+ a write to `memory.peak` resets the watermark only for later reads
/// through the same file descriptor; a fresh open always reads the cgroup's lifetime
/// peak (`lifetime_peak_bytes`). Use [`CgroupSeriesFds`] for per-interval peaks.
pub fn read_cgroup_telemetry(cgroup_dir: &Path) -> io::Result<CgroupTelemetrySample> {
    if !cgroup_dir.is_dir() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            format!(
                "cgroup directory `{}` does not exist or is not a directory",
                cgroup_dir.display()
            ),
        ));
    }

    let current_memory_bytes = read_optional_u64_file(&cgroup_dir.join("memory.current"))?;
    let lifetime_peak_bytes = read_optional_u64_file(&cgroup_dir.join("memory.peak"))?;
    let cpu_usage_usec = read_optional_cpu_stat_usage_usec(&cgroup_dir.join("cpu.stat"))?;
    let memory_psi = read_optional_psi_file(&cgroup_dir.join("memory.pressure"))?;
    let cpu_psi = read_optional_psi_file(&cgroup_dir.join("cpu.pressure"))?;

    Ok(CgroupTelemetrySample {
        current_memory_bytes,
        lifetime_peak_bytes,
        cpu_usage_usec,
        memory_psi,
        cpu_psi,
    })
}

fn probe_writable_subdir(root: &Path) -> io::Result<()> {
    static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe_dir = root.join(format!(".rvisor-probe-{}-{seq}", std::process::id()));
    fs::create_dir(&probe_dir).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!(
                "cgroup root `{}` is not writable (probe mkdir failed): {err}",
                root.display()
            ),
        )
    })?;
    let _ = fs::remove_dir(&probe_dir);
    Ok(())
}

fn read_enabled_controllers(root: &Path) -> EnabledControllers {
    match fs::read_to_string(root.join("cgroup.subtree_control")) {
        Ok(raw) => EnabledControllers::parse(&raw),
        Err(err) if err.kind() == ErrorKind::NotFound => {
            // Minimal mock cgroup directories may populate only `cgroup.controllers`.
            fs::read_to_string(root.join("cgroup.controllers"))
                .map(|raw| EnabledControllers::parse(&raw))
                .unwrap_or_default()
        }
        Err(_) => EnabledControllers::default(),
    }
}

/// On real Linux cgroupfs (`/sys/fs/cgroup/...`), try to enable `pids`, `memory`,
/// and `cpu` in `cgroup.subtree_control` when they are listed in `cgroup.controllers`
/// and not yet enabled. Best-effort: ignores errors (for example, `EBUSY` if processes
/// live directly in `root`). Never mutates mock directories outside `/sys/fs/cgroup`.
#[cfg(target_os = "linux")]
fn try_enable_real_cgroup_controllers(root: &Path) {
    if !root.starts_with("/sys/fs/cgroup") {
        return;
    }
    let Ok(avail_raw) = fs::read_to_string(root.join("cgroup.controllers")) else {
        return;
    };
    let avail = EnabledControllers::parse(&avail_raw);
    let current = read_enabled_controllers(root);
    let subtree_path = root.join("cgroup.subtree_control");
    for (name, available, enabled) in [
        ("pids", avail.pids, current.pids),
        ("memory", avail.memory, current.memory),
        ("cpu", avail.cpu, current.cpu),
    ] {
        if available && !enabled {
            let _ = fs::write(&subtree_path, format!("+{name}\n"));
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn try_enable_real_cgroup_controllers(_root: &Path) {}

#[cfg(any(target_os = "linux", test))]
fn is_writable_cgroup_v2_dir(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    if !dir.join("cgroup.controllers").exists() && !dir.join("cgroup.procs").exists() {
        return false;
    }
    probe_writable_subdir(dir).is_ok()
}

#[cfg(any(target_os = "linux", test))]
fn can_evacuate_self(candidate: &Path, self_pid: u32) -> bool {
    let Ok(procs_raw) = fs::read_to_string(candidate.join("cgroup.procs")) else {
        return false;
    };
    let mut saw_self = false;
    for tok in procs_raw.split_whitespace() {
        match tok.parse::<u32>() {
            Ok(pid) if pid == self_pid => saw_self = true,
            _ => return false,
        }
    }
    saw_self
}

#[cfg(any(target_os = "linux", test))]
fn detect_delegated_cgroup_root_with<F>(
    cgroup_fs_root: &Path,
    proc_self_cgroup: &str,
    self_pid: u32,
    try_enable: F,
) -> Option<PathBuf>
where
    F: Fn(&Path),
{
    let rel = parse_proc_self_cgroup_v2_path(proc_self_cgroup)?;
    let trimmed = rel.trim_start_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let candidate = cgroup_fs_root.join(trimmed);

    // 1. Standard Linux cgroup v2 delegated layout: `<delegated>/worker` (containing
    //    `rvisor-worker`) + sibling `<delegated>/job-*` sub-cgroups. Because Linux's
    //    no-internal-processes rule forbids enabling `subtree_control` on a cgroup
    //    that directly contains processes, check `candidate.parent()` first whenever
    //    it is non-root (`parent != cgroup_fs_root`).
    if let Some(parent) = candidate.parent()
        && parent != cgroup_fs_root
        && parent.starts_with(cgroup_fs_root)
        && is_writable_cgroup_v2_dir(parent)
    {
        if !read_enabled_controllers(parent).pids {
            try_enable(parent);
        }
        if read_enabled_controllers(parent).pids {
            return Some(parent.to_path_buf());
        }
    }

    // 2. Fallback: if `candidate` itself is writable (and non-root), check whether
    //    `pids` is already enabled (or can be enabled). If `candidate` directly holds
    //    only our own process, evacuate ourselves into `candidate/worker` so
    //    `candidate/cgroup.subtree_control` can accept `+pids +memory +cpu`.
    if !is_writable_cgroup_v2_dir(&candidate) {
        return None;
    }
    if !read_enabled_controllers(&candidate).pids {
        try_enable(&candidate);
    }
    if read_enabled_controllers(&candidate).pids {
        return Some(candidate);
    }

    if can_evacuate_self(&candidate, self_pid) {
        let worker_dir = candidate.join("worker");
        let created_or_exists = match fs::create_dir(&worker_dir) {
            Ok(()) => true,
            Err(err) if err.kind() == ErrorKind::AlreadyExists && worker_dir.is_dir() => true,
            Err(_) => false,
        };
        if created_or_exists
            && fs::write(worker_dir.join("cgroup.procs"), format!("{self_pid}\n")).is_ok()
        {
            try_enable(&candidate);
            if read_enabled_controllers(&candidate).pids {
                return Some(candidate);
            }
        }
    }

    None
}

/// Auto-detect a writable delegated cgroup v2 subtree for the current process on Linux.
///
/// Inspects `/proc/self/cgroup` for the unified v2 entry (`0::<path>`):
/// 1. First checks `candidate.parent()` (when non-root, i.e. `parent != /sys/fs/cgroup`)
///    to support the standard `<delegated>/worker` + sibling `<delegated>/job-*` layout
///    required by Linux's cgroup v2 no-internal-processes rule.
/// 2. Otherwise, if `candidate` itself is writable and non-root and contains only our own
///    PID in `cgroup.procs`, evacuates our PID into `candidate/worker/cgroup.procs` and
///    enables `+pids +memory +cpu` in `candidate/cgroup.subtree_control`.
///
/// Returns `None` on non-Linux hosts or when no writable delegated subtree with `pids`
/// enabled is available.
pub fn detect_delegated_cgroup_root() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let raw = fs::read_to_string("/proc/self/cgroup").ok()?;
        detect_delegated_cgroup_root_with(
            Path::new("/sys/fs/cgroup"),
            &raw,
            std::process::id(),
            try_enable_real_cgroup_controllers,
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_self_cgroup_v2_path(contents: &str) -> Option<&str> {
    for line in contents.lines() {
        if let Some(rest) = line.strip_prefix("0::") {
            return Some(rest.trim());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            // Restore write permissions before recursive cleanup in case a test made a dir read-only.
            fn make_writable(dir: &Path) {
                if let Ok(meta) = fs::metadata(dir) {
                    let mut perms = meta.permissions();
                    perms.set_mode(0o755);
                    let _ = fs::set_permissions(dir, perms);
                }
                if let Ok(entries) = fs::read_dir(dir) {
                    for entry in entries.flatten() {
                        if entry.path().is_dir() {
                            make_writable(&entry.path());
                        }
                    }
                }
            }
            make_writable(&self.0);
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Simulates Linux cgroup v2 `subtree_control` enabling with the no-internal-processes
    /// rule: refuses to enable controllers on `dir` if `dir/cgroup.procs` still lists any
    /// PID that has not been moved into `dir/worker/cgroup.procs`.
    fn mock_kernel_enable_controllers(dir: &Path) {
        let Ok(avail) = fs::read_to_string(dir.join("cgroup.controllers")) else {
            return;
        };
        let procs = fs::read_to_string(dir.join("cgroup.procs")).unwrap_or_default();
        let evacuated =
            fs::read_to_string(dir.join("worker").join("cgroup.procs")).unwrap_or_default();
        let evacuated_pids: Vec<&str> = evacuated.split_whitespace().collect();
        let has_internal_procs = procs
            .split_whitespace()
            .any(|pid| !evacuated_pids.contains(&pid));
        if has_internal_procs {
            return;
        }
        let parsed = EnabledControllers::parse(&avail);
        let mut enabled = Vec::new();
        if parsed.cpu {
            enabled.push("cpu");
        }
        if parsed.memory {
            enabled.push("memory");
        }
        if parsed.pids {
            enabled.push("pids");
        }
        let _ = fs::write(
            dir.join("cgroup.subtree_control"),
            format!("{}\n", enabled.join(" ")),
        );
    }

    #[test]
    fn pids_max_policy_formula_and_override() {
        let default = CgroupPolicy::default();
        assert_eq!(default.pids_max_for(0), 192);
        assert_eq!(default.pids_max_for(250), 192);
        assert_eq!(default.pids_max_for(1000), 192);
        assert_eq!(default.pids_max_for(4000), 384);
        assert_eq!(default.pids_max_for(16_000), 1152);
        assert_eq!(default.pids_max_for(u32::MAX), MAX_PIDS_MAX);

        let custom = CgroupPolicy {
            pids_max_override: Some(12),
            ..CgroupPolicy::default()
        };
        assert_eq!(custom.pids_max_for(4000), 12);

        let zero_override = CgroupPolicy {
            pids_max_override: Some(0),
            ..CgroupPolicy::default()
        };
        assert_eq!(zero_override.pids_max_for(1000), 1);
    }

    #[test]
    fn parse_proc_self_cgroup_v2_extracts_unified_path() {
        let sample = "12:devices:/user.slice\n0::/user.slice/user-1000.slice/rvisor.scope\n";
        assert_eq!(
            parse_proc_self_cgroup_v2_path(sample),
            Some("/user.slice/user-1000.slice/rvisor.scope")
        );
        assert_eq!(parse_proc_self_cgroup_v2_path("1:cpu:/foo\n"), None);
    }

    #[test]
    fn job_cgroup_dir_name_includes_shard_seq_attempt_epoch() {
        let name = job_cgroup_dir_name(JobId::new(3, 42), 2, PlacementEpoch(7));
        assert_eq!(name, "job-3-42-2-7");
    }

    #[test]
    fn open_fails_when_pids_controller_not_enabled() {
        let tmp = TempDir::new("rvisor-cg-nopids");
        fs::write(tmp.0.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        fs::write(tmp.0.join("cgroup.subtree_control"), "").unwrap();
        fs::write(tmp.0.join("cgroup.procs"), "").unwrap();

        let err = CgroupV2Hook::open(&tmp.0, CgroupPolicy::default()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("pids"),
            "error should mention missing pids controller: {err}"
        );
    }

    #[test]
    fn detect_delegated_prefers_writable_parent_with_pids_and_skips_cgroup_root() {
        let tmp = TempDir::new("rvisor-cg-detect-parent");
        let fs_root = tmp.0.join("sys_fs_cgroup");
        let parent = fs_root.join("user.slice").join("rvisor-delegated");
        let candidate = parent.join("worker");
        fs::create_dir_all(&candidate).unwrap();

        fs::write(parent.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        fs::write(parent.join("cgroup.subtree_control"), "pids memory cpu\n").unwrap();
        fs::write(parent.join("cgroup.procs"), "").unwrap();

        // Candidate holds the worker process and has empty subtree_control.
        fs::write(candidate.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        fs::write(candidate.join("cgroup.subtree_control"), "").unwrap();
        fs::write(candidate.join("cgroup.procs"), "12345\n").unwrap();

        let detected = detect_delegated_cgroup_root_with(
            &fs_root,
            "0::/user.slice/rvisor-delegated/worker\n",
            12345,
            mock_kernel_enable_controllers,
        );
        assert_eq!(detected, Some(parent));

        // When candidate is a direct child of cgroup_fs_root (`0::/direct`), parent IS
        // cgroup_fs_root and must NEVER be selected even if writable with pids enabled.
        fs::write(fs_root.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        fs::write(fs_root.join("cgroup.subtree_control"), "pids\n").unwrap();
        fs::write(fs_root.join("cgroup.procs"), "").unwrap();
        let direct = fs_root.join("direct");
        fs::create_dir_all(&direct).unwrap();
        fs::write(direct.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        fs::write(direct.join("cgroup.subtree_control"), "").unwrap();
        // Another process blocks evacuation of `direct`, so only parent could have matched.
        fs::write(direct.join("cgroup.procs"), "12345\n99999\n").unwrap();

        let detected_direct = detect_delegated_cgroup_root_with(
            &fs_root,
            "0::/direct\n",
            12345,
            mock_kernel_enable_controllers,
        );
        assert_eq!(detected_direct, None);
    }

    #[test]
    fn detect_delegated_evacuates_self_into_worker_subcgroup_and_enables_controllers() {
        let tmp = TempDir::new("rvisor-cg-detect-evac");
        let fs_root = tmp.0.join("sys_fs_cgroup");
        let parent = fs_root.join("user.slice");
        let candidate = parent.join("rvisor.scope");
        fs::create_dir_all(&candidate).unwrap();

        // Parent has no cgroup.controllers/procs (not delegated to us).
        fs::write(candidate.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        fs::write(candidate.join("cgroup.subtree_control"), "").unwrap();
        fs::write(candidate.join("cgroup.procs"), "54321\n").unwrap();

        let detected = detect_delegated_cgroup_root_with(
            &fs_root,
            "0::/user.slice/rvisor.scope\n",
            54321,
            mock_kernel_enable_controllers,
        );
        assert_eq!(detected, Some(candidate.clone()));
        assert_eq!(
            fs::read_to_string(candidate.join("worker").join("cgroup.procs")).unwrap(),
            "54321\n"
        );
        let enabled = read_enabled_controllers(&candidate);
        assert!(enabled.pids && enabled.memory && enabled.cpu);
    }

    #[test]
    fn detect_delegated_returns_none_when_readonly_or_other_pids_block_evacuation() {
        let tmp = TempDir::new("rvisor-cg-detect-ro");
        let fs_root = tmp.0.join("sys_fs_cgroup");
        let candidate = fs_root.join("user.slice").join("shared.scope");
        fs::create_dir_all(&candidate).unwrap();

        fs::write(candidate.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        fs::write(candidate.join("cgroup.subtree_control"), "").unwrap();
        // Another process shares this cgroup -> must not evacuate or return Some.
        fs::write(candidate.join("cgroup.procs"), "11111\n22222\n").unwrap();
        assert_eq!(
            detect_delegated_cgroup_root_with(
                &fs_root,
                "0::/user.slice/shared.scope\n",
                11111,
                mock_kernel_enable_controllers,
            ),
            None
        );
        assert!(!candidate.join("worker").exists());

        // Read-only candidate directory (when running as non-root) returns None cleanly.
        let ro_candidate = fs_root.join("user.slice").join("readonly.scope");
        fs::create_dir_all(&ro_candidate).unwrap();
        fs::write(ro_candidate.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        fs::write(ro_candidate.join("cgroup.subtree_control"), "pids\n").unwrap();
        fs::write(ro_candidate.join("cgroup.procs"), "").unwrap();

        let mut perms = fs::metadata(&ro_candidate).unwrap().permissions();
        perms.set_mode(0o555);
        fs::set_permissions(&ro_candidate, perms).unwrap();

        if crate::hooks::current_process_uid() != 0 {
            assert_eq!(
                detect_delegated_cgroup_root_with(
                    &fs_root,
                    "0::/user.slice/readonly.scope\n",
                    11111,
                    mock_kernel_enable_controllers,
                ),
                None
            );
        }
    }

    #[test]
    fn parse_cpu_stat_usage_usec_present_missing_and_malformed() {
        assert_eq!(
            parse_cpu_stat_usage_usec("usage_usec 123456\nuser_usec 100000\nsystem_usec 23456\n")
                .unwrap(),
            Some(123_456)
        );
        assert_eq!(
            parse_cpu_stat_usage_usec("user_usec 0\nusage_usec 0\nnr_periods 10\n").unwrap(),
            Some(0)
        );
        assert_eq!(
            parse_cpu_stat_usage_usec("user_usec 100\nsystem_usec 200\n").unwrap(),
            None
        );
        assert_eq!(parse_cpu_stat_usage_usec("").unwrap(), None);
        assert_eq!(
            parse_cpu_stat_usage_usec("usage_usec_other 42\n").unwrap(),
            None
        );

        for bad in [
            "usage_usec\n",
            "usage_usec \n",
            "usage_usec  123\n",
            " usage_usec 123\n",
            "usage_usec 123 \n",
            "usage_usec -1\n",
            "usage_usec +1\n",
            "usage_usec abc\n",
            "usage_usec 123 456\n",
            "usage_usec 18446744073709551616\n",
            "usage_usec 10\nusage_usec 20\n",
        ] {
            let err = parse_cpu_stat_usage_usec(bad).expect_err(&format!(
                "expected malformed cpu.stat rejection for `{bad:?}`"
            ));
            assert_eq!(err.kind(), ErrorKind::InvalidData);
        }
    }

    #[test]
    fn read_cgroup_telemetry_cpu_stat_present_missing_and_malformed() {
        let tmp = TempDir::new("rvisor-cg-cpu-stat");

        // Missing cpu.stat file -> None, never zero.
        let sample = read_cgroup_telemetry(&tmp.0).unwrap();
        assert_eq!(sample.cpu_usage_usec, None);

        // Present cpu.stat without usage_usec line -> None.
        fs::write(tmp.0.join("cpu.stat"), "user_usec 50\nsystem_usec 25\n").unwrap();
        let sample = read_cgroup_telemetry(&tmp.0).unwrap();
        assert_eq!(sample.cpu_usage_usec, None);

        // Present cpu.stat with usage_usec -> Some.
        fs::write(
            tmp.0.join("cpu.stat"),
            "usage_usec 987654\nuser_usec 900000\nsystem_usec 87654\n",
        )
        .unwrap();
        let sample = read_cgroup_telemetry(&tmp.0).unwrap();
        assert_eq!(sample.cpu_usage_usec, Some(987_654));

        // Malformed cpu.stat -> InvalidData.
        fs::write(tmp.0.join("cpu.stat"), "usage_usec not-a-number\n").unwrap();
        let err = read_cgroup_telemetry(&tmp.0).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn cgroup_series_fds_reads_at_zero_resets_peak_and_handles_ro_or_missing_peak() {
        let tmp = TempDir::new("rvisor-cg-series-fds");
        fs::write(tmp.0.join("memory.current"), "41943040\n").unwrap();
        fs::write(tmp.0.join("memory.peak"), "67108864\n").unwrap();
        fs::write(
            tmp.0.join("cpu.stat"),
            "usage_usec 2500000\nuser_usec 2000000\nsystem_usec 500000\n",
        )
        .unwrap();

        let fds = CgroupSeriesFds::open(&tmp.0).expect("open all three cgroup series files");
        assert!(fds.has_exact_peak());
        assert_eq!(fds.open_fd_count(), 3);

        // Read without reset leaves memory.peak intact.
        let s0 = fds.sample(false);
        assert_eq!(
            s0,
            CgroupSeriesSample {
                current_memory_bytes: Some(41_943_040),
                interval_peak_bytes: Some(67_108_864),
                cpu_usage_usec: Some(2_500_000),
            }
        );
        assert_eq!(
            fs::read_to_string(tmp.0.join("memory.peak")).unwrap(),
            "67108864\n"
        );

        // Read with reset returns pre-reset value and writes "1" through the same FD.
        let s1 = fds.sample(true);
        assert_eq!(s1.interval_peak_bytes, Some(67_108_864));
        assert!(
            fs::read_to_string(tmp.0.join("memory.peak"))
                .unwrap()
                .starts_with('1')
        );

        // Missing memory.peak -> 2 FDs, has_exact_peak == false, interval_peak_bytes == None.
        let no_peak_dir = tmp.0.join("no-peak");
        fs::create_dir(&no_peak_dir).unwrap();
        fs::write(no_peak_dir.join("memory.current"), "8388608\n").unwrap();
        fs::write(no_peak_dir.join("cpu.stat"), "usage_usec 1234\n").unwrap();
        let fds_no_peak = CgroupSeriesFds::open(&no_peak_dir).expect("open without memory.peak");
        assert!(!fds_no_peak.has_exact_peak());
        assert_eq!(fds_no_peak.open_fd_count(), 2);
        assert_eq!(
            fds_no_peak.sample(true),
            CgroupSeriesSample {
                current_memory_bytes: Some(8_388_608),
                interval_peak_bytes: None,
                cpu_usage_usec: Some(1_234),
            }
        );

        // Read-only memory.peak (simulating pre-6.12 kernel) -> RW open fails for non-root.
        let ro_dir = tmp.0.join("ro-peak");
        fs::create_dir(&ro_dir).unwrap();
        fs::write(ro_dir.join("memory.current"), "8388608\n").unwrap();
        let ro_peak = ro_dir.join("memory.peak");
        fs::write(&ro_peak, "16777216\n").unwrap();
        let mut perms = fs::metadata(&ro_peak).unwrap().permissions();
        perms.set_mode(0o444);
        fs::set_permissions(&ro_peak, perms).unwrap();
        fs::write(ro_dir.join("cpu.stat"), "usage_usec 4321\n").unwrap();

        if crate::hooks::current_process_uid() != 0 {
            let fds_ro = CgroupSeriesFds::open(&ro_dir).expect("open with read-only memory.peak");
            assert!(!fds_ro.has_exact_peak());
            assert_eq!(fds_ro.open_fd_count(), 2);
            assert_eq!(
                fds_ro.sample(true),
                CgroupSeriesSample {
                    current_memory_bytes: Some(8_388_608),
                    interval_peak_bytes: None,
                    cpu_usage_usec: Some(4_321),
                }
            );
        }

        let mut perms = fs::metadata(&ro_peak).unwrap().permissions();
        perms.set_mode(0o644);
        fs::set_permissions(&ro_peak, perms).unwrap();
    }

    #[test]
    fn cgroup_series_fds_rejects_partial_open_when_memory_current_or_cpu_stat_missing() {
        let tmp = TempDir::new("rvisor-cg-series-partial");

        let no_mem = tmp.0.join("no-mem");
        fs::create_dir(&no_mem).unwrap();
        fs::write(no_mem.join("memory.peak"), "8192\n").unwrap();
        fs::write(no_mem.join("cpu.stat"), "usage_usec 100\n").unwrap();
        assert!(CgroupSeriesFds::open(&no_mem).is_none());

        let no_cpu = tmp.0.join("no-cpu");
        fs::create_dir(&no_cpu).unwrap();
        fs::write(no_cpu.join("memory.current"), "4096\n").unwrap();
        fs::write(no_cpu.join("memory.peak"), "8192\n").unwrap();
        assert!(CgroupSeriesFds::open(&no_cpu).is_none());
    }
}
