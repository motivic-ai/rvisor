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
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, JobRuntime, PlacementEpoch};

use crate::hooks::{JobLifecycleHook, JobSpawnContext};

mod detect;
mod telemetry;

#[cfg(test)]
mod tests;

pub use detect::detect_delegated_cgroup_root;
pub use telemetry::{
    CgroupSeriesFds, CgroupSeriesSample, CgroupTelemetrySample, PsiLine, PsiMetrics,
    SERIES_READ_BUF_LEN, parse_cpu_stat_usage_usec, parse_psi_pressure, read_cgroup_telemetry,
};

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
    pub(super) fn parse(raw: &str) -> Self {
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

        detect::probe_writable_subdir(&root)?;
        detect::try_enable_real_cgroup_controllers(&root);
        let controllers = detect::read_enabled_controllers(&root);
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
        let guest = job_dir.join("guest");
        if guest.is_dir() {
            Some(guest)
        } else {
            job_dir.is_dir().then_some(job_dir)
        }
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
        if let Err(err) = fs::write(&kill_path, "1\n")
            && err.kind() != ErrorKind::NotFound
        {
            eprintln!(
                "rvisor-worker cgroup: failed to write `{}`: {err}",
                kill_path.display()
            );
        }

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
                    Err(err) => {
                        eprintln!(
                            "rvisor-worker cgroup: failed to enable +{name} in `{}`: {err}",
                            subtree_path.display()
                        );
                    }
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
        if !tokens.is_empty()
            && let Err(err) = fs::write(&subtree_path, format!("{}\n", tokens.join(" ")))
            && !matches!(
                err.kind(),
                ErrorKind::NotFound | ErrorKind::PermissionDenied
            )
        {
            eprintln!(
                "rvisor-worker cgroup: failed to write `{}`: {err}",
                subtree_path.display()
            );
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

        let use_nested = self.policy.nested_warden_guest && ctx.runtime == JobRuntime::Warden;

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
