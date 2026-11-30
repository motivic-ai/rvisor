#![forbid(unsafe_code)]

//! Per-job cgroup v2 resource isolation and atomic process-tree teardown (issue #464).
//!
//! [`CgroupV2Hook`] implements [`crate::hooks::JobLifecycleHook`]:
//! - On [`JobLifecycleHook::after_spawn`], creates `<cgroup_root>/job-<shard>-<seq>-<epoch>`,
//!   configures `pids.max`, `memory.max`, and `cpu.max` (for each controller enabled in
//!   `cgroup.subtree_control`), and moves the spawned warden or bare supervisor PID into
//!   `cgroup.procs` via pure safe `std::fs::write`.
//! - On [`JobLifecycleHook::on_exit_committed`], writes `"1"` to `cgroup.kill` (Linux 5.14+
//!   atomic kill of the entire process tree, reaping all stubs and vCPU processes without a
//!   subreaper), polls `cgroup.procs` briefly until empty, and removes the job cgroup
//!   directory with `std::fs::remove_dir`.

use std::collections::HashMap;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, PlacementEpoch};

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

/// Configuration policy for per-job cgroup v2 resource limits.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CgroupPolicy {
    /// Fixed `pids.max` override (useful for deterministic fork-bomb tests).
    /// When `None`, `pids.max` is sized from `cpu_millis`:
    /// `(cpu_millis / 1000).max(1) * 64 + 128`, clamped to `[128, 65_536]`.
    pub pids_max_override: Option<u32>,
    /// Maximum duration to poll `cgroup.procs` after writing `cgroup.kill`
    /// before attempting `fs::remove_dir`.
    pub kill_drain_timeout: Duration,
}

impl Default for CgroupPolicy {
    fn default() -> Self {
        Self {
            pids_max_override: None,
            kill_drain_timeout: DEFAULT_KILL_DRAIN_TIMEOUT,
        }
    }
}

impl CgroupPolicy {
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
/// Includes `epoch` so retries and re-placements of the same `JobId` never collide.
pub fn job_cgroup_dir_name(job_id: JobId, epoch: PlacementEpoch) -> String {
    format!("job-{}-{}-{}", job_id.shard, job_id.sequence, epoch.0)
}

/// Per-job cgroup v2 isolation hook (`pids.max`, `memory.max`, `cpu.max`, `cgroup.kill`).
pub struct CgroupV2Hook {
    root: PathBuf,
    policy: CgroupPolicy,
    controllers: EnabledControllers,
    active: Mutex<HashMap<JobId, PathBuf>>,
}

impl CgroupV2Hook {
    /// Validate `root` as a writable cgroup v2 directory and construct a [`CgroupV2Hook`].
    ///
    /// Verification checks:
    /// 1. `root` exists and is a directory.
    /// 2. `cgroup.controllers` or `cgroup.procs` exists inside `root`.
    /// 3. Creating and removing a probe subdirectory inside `root` succeeds.
    pub fn open(root: impl Into<PathBuf>, policy: CgroupPolicy) -> io::Result<Self> {
        let root = root.into();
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

    /// Return the currently tracked job cgroup directory path for `job_id`, if any.
    pub fn job_dir_for(&self, job_id: JobId) -> Option<PathBuf> {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&job_id)
            .cloned()
    }

    fn cleanup_job_dir(&self, job_dir: &Path) {
        // Kernel 5.14+: atomically SIGKILL every process in the cgroup subtree.
        // Ignore NotFound if the directory was already removed.
        let kill_path = job_dir.join("cgroup.kill");
        let _ = fs::write(&kill_path, "1\n");

        // Poll `cgroup.procs` briefly until empty so `remove_dir` succeeds promptly.
        let procs_path = job_dir.join("cgroup.procs");
        let deadline = Instant::now() + self.policy.kill_drain_timeout;
        loop {
            match fs::read_to_string(&procs_path) {
                Ok(contents) if contents.trim().is_empty() => break,
                Err(err) if err.kind() == ErrorKind::NotFound => break,
                _ if Instant::now() >= deadline => break,
                _ => thread::sleep(KILL_DRAIN_POLL_STEP),
            }
        }

        let _ = fs::remove_dir(job_dir);
    }

    fn find_stale_job_dirs(&self, job_id: JobId) -> Vec<PathBuf> {
        let prefix = format!("job-{}-{}-", job_id.shard, job_id.sequence);
        let Ok(entries) = fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut matches = Vec::new();
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && name.starts_with(&prefix)
                && entry.path().is_dir()
            {
                matches.push(entry.path());
            }
        }
        matches
    }
}

impl JobLifecycleHook for CgroupV2Hook {
    fn after_spawn(&self, ctx: &JobSpawnContext) -> io::Result<()> {
        let job_dir = self.root.join(job_cgroup_dir_name(ctx.job_id, ctx.epoch));
        match fs::create_dir(&job_dir) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::AlreadyExists && job_dir.is_dir() => {}
            Err(err) => {
                return Err(io::Error::new(
                    err.kind(),
                    format!("failed to create job cgroup `{}`: {err}", job_dir.display()),
                ));
            }
        }

        // Record the cgroup directory immediately so `on_exit_committed` will still
        // clean it up if any subsequent limit or `cgroup.procs` write fails.
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(ctx.job_id, job_dir.clone());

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

        if self.controllers.memory && ctx.memory_mib > 0 {
            let memory_bytes = u64::from(ctx.memory_mib).saturating_mul(1024 * 1024);
            fs::write(job_dir.join("memory.max"), format!("{memory_bytes}\n")).map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!(
                        "failed to write memory.max={memory_bytes} in `{}`: {err}",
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

        Ok(())
    }

    fn on_exit_committed(&self, job_id: JobId) {
        let tracked = self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&job_id);
        if let Some(job_dir) = tracked {
            self.cleanup_job_dir(&job_dir);
        } else {
            for stale_dir in self.find_stale_job_dirs(job_id) {
                self.cleanup_job_dir(&stale_dir);
            }
        }
    }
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

/// Auto-detect a writable delegated cgroup v2 subtree for the current process on Linux.
///
/// Inspects `/proc/self/cgroup` for the unified v2 entry (`0::<path>`). To avoid
/// cluttering the host root cgroup, only non-root subtrees (`<path>` != `"/"`) where
/// `CgroupV2Hook::open` succeeds and `pids` is enabled in `cgroup.subtree_control` are
/// auto-selected. Returns `None` on non-Linux hosts or when no delegated subtree is
/// available.
pub fn detect_delegated_cgroup_root() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let raw = fs::read_to_string("/proc/self/cgroup").ok()?;
        let rel = parse_proc_self_cgroup_v2_path(&raw)?;
        let trimmed = rel.trim_start_matches('/');
        if trimmed.is_empty() {
            return None;
        }
        let candidate = Path::new("/sys/fs/cgroup").join(trimmed);
        let hook = CgroupV2Hook::open(&candidate, CgroupPolicy::default()).ok()?;
        if hook.controllers().pids {
            Some(candidate)
        } else {
            None
        }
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
    use super::*;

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
    fn job_cgroup_dir_name_includes_shard_seq_epoch() {
        let name = job_cgroup_dir_name(JobId::new(3, 42), PlacementEpoch(7));
        assert_eq!(name, "job-3-42-7");
    }
}
