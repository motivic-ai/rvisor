//! Host-to-guest cgroup v2 synchronization bridge for `rvisor-warden`.
//!
//! Bridges host-side `<job_cgroup>/guest` limits, usage, PSI (`memory.pressure`),
//! and `memory.events` telemetry parsed by `rvisor_warden_control::cgroup` into the
//! sandbox's mounted `/sys/fs/cgroup` ([`CgroupController`]).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rvisor_kernel_fs::{
    CgroupConfig, CgroupController, CgroupCpuMax, CgroupLimit, MemoryEventKind, MemoryPressure,
    MemoryPressureLine,
};
use rvisor_kernel_task::TaskTables;
use rvisor_warden_control::{
    CgroupError, DEFAULT_CGROUP_V2_MOUNT, HostCgroupLimit, HostCgroupSnapshot, HostCpuMax,
    HostMemoryEvents, HostPsiMetrics, HostPsiWindow, NestedJobCgroupLayout,
    read_bounded_cgroup_file,
};

const PROC_SELF_CGROUP_PATH: &str = "/proc/self/cgroup";

/// Convert a host cgroup v2 numeric limit into a guest `cgroupfs` [`CgroupLimit`].
#[inline]
pub const fn host_limit_to_cgroup_limit(limit: HostCgroupLimit) -> CgroupLimit {
    match limit {
        HostCgroupLimit::Max => CgroupLimit::Max,
        HostCgroupLimit::Value(v) => CgroupLimit::Value(v),
    }
}

/// Convert a host cgroup v2 `cpu.max` pair into a guest `cgroupfs` [`CgroupCpuMax`].
///
/// Returns `None` if the host value is invalid (`period_us == 0` or `quota_us == Value(0)`).
#[inline]
pub fn host_cpu_max_to_cgroup_cpu_max(cpu_max: HostCpuMax) -> Option<CgroupCpuMax> {
    CgroupCpuMax::new(
        host_limit_to_cgroup_limit(cpu_max.quota_us),
        cpu_max.period_us,
    )
    .ok()
}

/// Convert one host PSI window (`some` or `full`) into a guest `cgroupfs` [`MemoryPressureLine`].
#[inline]
pub fn host_psi_window_to_pressure_line(window: HostPsiWindow) -> MemoryPressureLine {
    MemoryPressureLine {
        avg10: window.avg10_percent(),
        avg60: window.avg60_percent(),
        avg300: window.avg300_percent(),
        total_us: window.total_us,
    }
}

/// Convert parsed host `memory.pressure` PSI metrics into a guest `cgroupfs` [`MemoryPressure`].
#[inline]
pub fn host_psi_to_memory_pressure(psi: HostPsiMetrics) -> MemoryPressure {
    MemoryPressure {
        some: host_psi_window_to_pressure_line(psi.some),
        full: psi
            .full
            .map(host_psi_window_to_pressure_line)
            .unwrap_or_default(),
    }
}

/// Build an initial [`CgroupConfig`] seeded from a host [`HostCgroupSnapshot`].
///
/// Maps `memory.max`, `memory.current`, `cpu.max`, `pids.max`, and `pids.current`
/// (with live [`TaskTables`] taking precedence for `pids.current` and `cgroup.procs`
/// when `tasks` is `Some`). Call [`sync_host_snapshot_into_controller`] after mount
/// to also populate initial `memory.pressure` and `memory.events`.
pub fn cgroup_config_from_host_snapshot(
    snapshot: &HostCgroupSnapshot,
    tasks: Option<Arc<TaskTables>>,
) -> CgroupConfig {
    CgroupConfig {
        memory_max: snapshot
            .memory_max
            .map(host_limit_to_cgroup_limit)
            .unwrap_or_default(),
        memory_current: snapshot.memory_current.unwrap_or(0),
        cpu_max: snapshot
            .cpu_max
            .and_then(host_cpu_max_to_cgroup_cpu_max)
            .unwrap_or_default(),
        pids_max: snapshot
            .pids_max
            .map(host_limit_to_cgroup_limit)
            .unwrap_or_default(),
        pids_current: snapshot.pids_current.unwrap_or(0),
        tasks,
        ..CgroupConfig::default()
    }
}

/// Mirror a [`HostCgroupSnapshot`] into a live guest [`CgroupController`].
///
/// Updates `memory.max`, `memory.current`, `cpu.max`, `pids.max`, and `memory.pressure`,
/// and applies any positive `memory.events` counter deltas via
/// [`CgroupController::record_memory_event_delta`] so `POLLPRI`/`EPOLLPRI` waiters wake
/// strictly when host event counters advance.
///
/// Caller MUST hold zero kernel locks.
///
/// Returns the number of `memory.events` counter kinds that advanced.
fn advance_event_high_water(
    prev_events: &mut HostMemoryEvents,
    events: HostMemoryEvents,
) -> HostMemoryEvents {
    let delta = events.saturating_sub(*prev_events);
    prev_events.low = prev_events.low.max(events.low);
    prev_events.high = prev_events.high.max(events.high);
    prev_events.max = prev_events.max.max(events.max);
    prev_events.oom = prev_events.oom.max(events.oom);
    prev_events.oom_kill = prev_events.oom_kill.max(events.oom_kill);
    prev_events.oom_group_kill = prev_events.oom_group_kill.max(events.oom_group_kill);
    delta
}

fn apply_snapshot_and_event_delta(
    controller: &CgroupController,
    snapshot: &HostCgroupSnapshot,
    event_delta: Option<HostMemoryEvents>,
) -> usize {
    if let Some(limit) = snapshot.memory_max {
        controller.set_memory_max(host_limit_to_cgroup_limit(limit));
    }
    if let Some(current) = snapshot.memory_current {
        controller.set_memory_current(current);
    }
    if let Some(cpu_max) = snapshot.cpu_max.and_then(host_cpu_max_to_cgroup_cpu_max) {
        let _ = controller.set_cpu_max(cpu_max);
    }
    if let Some(pids_max) = snapshot.pids_max {
        controller.set_pids_max(host_limit_to_cgroup_limit(pids_max));
    }
    if let Some(pressure) = snapshot.memory_pressure {
        controller.set_memory_pressure(host_psi_to_memory_pressure(pressure));
    }

    let mut updated_kinds = 0usize;
    if let Some(delta) = event_delta {
        for (kind, count) in [
            (MemoryEventKind::Low, delta.low),
            (MemoryEventKind::High, delta.high),
            (MemoryEventKind::Max, delta.max),
            (MemoryEventKind::Oom, delta.oom),
            (MemoryEventKind::OomKill, delta.oom_kill),
            (MemoryEventKind::OomGroupKill, delta.oom_group_kill),
        ] {
            if controller.record_memory_event_delta(kind, count).is_some() {
                updated_kinds += 1;
            }
        }
    }

    updated_kinds
}

pub fn sync_host_snapshot_into_controller(
    controller: &CgroupController,
    snapshot: &HostCgroupSnapshot,
    prev_events: &mut HostMemoryEvents,
) -> usize {
    let event_delta = snapshot
        .memory_events
        .map(|events| advance_event_high_water(prev_events, events));
    apply_snapshot_and_event_delta(controller, snapshot, event_delta)
}

/// Live host-to-guest cgroup v2 bridge for one sandbox.
///
/// Tracks the host `<job_cgroup>/guest` directory, the mounted guest
/// [`CgroupController`], and the high-water mark of `memory.events` counters so
/// repeated [`Self::refresh`] calls emit `POLLPRI`/`EPOLLPRI` notifications only
/// on monotonic counter increases.
pub struct HostCgroupBridge {
    guest_cgroup_dir: PathBuf,
    controller: Arc<CgroupController>,
    last_events: Mutex<HostMemoryEvents>,
}

impl std::fmt::Debug for HostCgroupBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostCgroupBridge")
            .field("guest_cgroup_dir", &self.guest_cgroup_dir)
            .finish_non_exhaustive()
    }
}

impl HostCgroupBridge {
    /// Create a new [`HostCgroupBridge`] bound to `guest_cgroup_dir` and `controller`.
    ///
    /// `initial_events` should reflect the `memory.events` counters already applied to
    /// `controller` at mount time so the next [`Self::refresh`] only propagates deltas.
    pub fn new(
        guest_cgroup_dir: PathBuf,
        controller: Arc<CgroupController>,
        initial_events: HostMemoryEvents,
    ) -> Self {
        Self {
            guest_cgroup_dir,
            controller,
            last_events: Mutex::new(initial_events),
        }
    }

    /// Host-side `<job_cgroup>/guest` directory path.
    #[inline]
    pub fn guest_cgroup_dir(&self) -> &Path {
        &self.guest_cgroup_dir
    }

    /// Mounted guest [`CgroupController`] updated by this bridge.
    #[inline]
    pub fn controller(&self) -> &Arc<CgroupController> {
        &self.controller
    }

    /// Read a fresh [`HostCgroupSnapshot`] from `guest_cgroup_dir` and apply it into
    /// the guest [`CgroupController`].
    ///
    /// Caller MUST hold zero kernel locks.
    pub fn refresh(&self) -> Result<HostCgroupSnapshot, CgroupError> {
        let snapshot = HostCgroupSnapshot::read_from(&self.guest_cgroup_dir)?;
        let event_delta = snapshot.memory_events.map(|events| {
            let mut prev_events = self
                .last_events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            advance_event_high_water(&mut prev_events, events)
        });
        apply_snapshot_and_event_delta(&self.controller, &snapshot, event_delta);
        Ok(snapshot)
    }

    /// Resolve the host `<job_cgroup>/guest` directory for a warden process.
    ///
    /// If `explicit` is `Some(path)`, returns `Some(path.to_path_buf())` unconditionally
    /// so subsequent mount setup validates it fail-closed. Otherwise, performs best-effort
    /// discovery via `/proc/self/cgroup` under `/sys/fs/cgroup` and returns
    /// `Some(<job_cgroup>/guest)` only when that directory actually exists on disk.
    pub fn discover_guest_dir(explicit: Option<&Path>) -> Option<PathBuf> {
        Self::discover_guest_dir_from(
            explicit,
            Path::new(PROC_SELF_CGROUP_PATH),
            Path::new(DEFAULT_CGROUP_V2_MOUNT),
        )
    }

    /// Testable core of [`Self::discover_guest_dir`] with configurable `/proc/self/cgroup`
    /// path and cgroup v2 mount root.
    pub fn discover_guest_dir_from(
        explicit: Option<&Path>,
        proc_self_cgroup_path: &Path,
        cgroup_mount: &Path,
    ) -> Option<PathBuf> {
        if let Some(path) = explicit {
            return Some(path.to_path_buf());
        }
        let contents = read_bounded_cgroup_file(proc_self_cgroup_path).ok()?;
        let layout =
            NestedJobCgroupLayout::discover_from_proc_self_cgroup(cgroup_mount, &contents)?;
        layout.guest_dir.is_dir().then_some(layout.guest_dir)
    }
}

#[cfg(test)]
#[path = "cgroup_tests.rs"]
mod tests;
