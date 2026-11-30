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
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use rvisor_kernel_fs::{MemoryEventsSnapshot, PollEvents};

    use super::*;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rvisor-warden-cgroup-test-{tag}-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create isolated temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn write_cgroup_file(dir: &Path, name: &str, contents: &str) {
        fs::write(dir.join(name), contents).expect("write fake cgroup file");
    }

    #[test]
    fn initial_seed_matches_host_snapshot_byte_for_byte() {
        let dir = TempDir::new("seed");
        write_cgroup_file(dir.path(), "memory.max", "536870912\n");
        write_cgroup_file(dir.path(), "memory.current", "134217728\n");
        write_cgroup_file(dir.path(), "cpu.max", "200000 100000\n");
        write_cgroup_file(dir.path(), "pids.max", "256\n");
        write_cgroup_file(
            dir.path(),
            "memory.pressure",
            "some avg10=1.25 avg60=0.50 avg300=0.10 total=42000\n\
             full avg10=0.25 avg60=0.05 avg300=0.00 total=9000\n",
        );
        write_cgroup_file(
            dir.path(),
            "memory.events",
            "low 1\nhigh 2\nmax 3\noom 4\noom_kill 5\noom_group_kill 6\n",
        );

        let snapshot = HostCgroupSnapshot::read_from(dir.path()).expect("read host snapshot");
        let cfg = cgroup_config_from_host_snapshot(&snapshot, None);
        let controller = CgroupController::new(cfg);

        let mut prev_events = HostMemoryEvents::default();
        let updated = sync_host_snapshot_into_controller(&controller, &snapshot, &mut prev_events);
        assert_eq!(updated, 6);

        assert_eq!(controller.memory_max(), CgroupLimit::Value(536_870_912));
        assert_eq!(controller.memory_current(), 134_217_728);
        assert_eq!(
            controller.cpu_max(),
            CgroupCpuMax::new(CgroupLimit::Value(200_000), 100_000).unwrap()
        );
        assert_eq!(controller.pids_max(), CgroupLimit::Value(256));
        assert_eq!(
            controller.memory_events(),
            MemoryEventsSnapshot {
                low: 1,
                high: 2,
                max: 3,
                oom: 4,
                oom_kill: 5,
                oom_group_kill: 6,
            }
        );
        let p = controller.memory_pressure();
        assert_eq!(
            format!(
                "some avg10={:.2} avg60={:.2} avg300={:.2} total={}\n\
                 full avg10={:.2} avg60={:.2} avg300={:.2} total={}\n",
                p.some.avg10,
                p.some.avg60,
                p.some.avg300,
                p.some.total_us,
                p.full.avg10,
                p.full.avg60,
                p.full.avg300,
                p.full.total_us,
            ),
            "some avg10=1.25 avg60=0.50 avg300=0.10 total=42000\n\
             full avg10=0.25 avg60=0.05 avg300=0.00 total=9000\n"
        );
    }

    #[test]
    fn refresh_propagates_updates_large_event_deltas_and_wakes_notifier() {
        let dir = TempDir::new("refresh");
        write_cgroup_file(dir.path(), "memory.max", "268435456\n");
        write_cgroup_file(dir.path(), "memory.current", "67108864\n");
        write_cgroup_file(dir.path(), "cpu.max", "max 100000\n");
        write_cgroup_file(dir.path(), "pids.max", "max\n");
        write_cgroup_file(
            dir.path(),
            "memory.pressure",
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n\
             full avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        );
        write_cgroup_file(
            dir.path(),
            "memory.events",
            "low 0\nhigh 1\nmax 0\noom 0\noom_kill 0\noom_group_kill 0\n",
        );

        let initial = HostCgroupSnapshot::read_from(dir.path()).expect("initial read");
        let controller = CgroupController::new(cgroup_config_from_host_snapshot(&initial, None));
        let mut prev_events = HostMemoryEvents::default();
        sync_host_snapshot_into_controller(&controller, &initial, &mut prev_events);

        let bridge = HostCgroupBridge::new(
            dir.path().to_path_buf(),
            Arc::clone(&controller),
            prev_events,
        );

        // No-op refresh must NOT advance the `memory.events` POLLPRI sequence.
        let seq_before_noop = controller.memory_events_notifier().sequence();
        bridge.refresh().expect("no-op refresh");
        assert_eq!(
            controller.memory_events_notifier().sequence(),
            seq_before_noop
        );

        // Update limits, usage, PSI, and bump `memory.events` by a large delta (10_000_000)
        // to verify O(1) update without spinning and exact POLLPRI wake.
        write_cgroup_file(dir.path(), "memory.max", "1073741824\n");
        write_cgroup_file(dir.path(), "memory.current", "200000000\n");
        write_cgroup_file(dir.path(), "cpu.max", "50000 100000\n");
        write_cgroup_file(dir.path(), "pids.max", "128\n");
        write_cgroup_file(
            dir.path(),
            "memory.pressure",
            "some avg10=12.34 avg60=5.67 avg300=0.89 total=999000\n\
             full avg10=3.21 avg60=1.10 avg300=0.02 total=123456\n",
        );
        write_cgroup_file(
            dir.path(),
            "memory.events",
            "low 0\nhigh 10000001\nmax 7\noom 0\noom_kill 2\noom_group_kill 0\n",
        );

        let seq_before_update = controller.memory_events_notifier().sequence();
        bridge.refresh().expect("refresh after update");
        let seq_after_update = controller.memory_events_notifier().sequence();

        // Three distinct counters advanced (`high`, `max`, `oom_kill`), each firing once.
        assert_eq!(seq_after_update, seq_before_update + 3);
        assert!(
            controller
                .memory_events_notifier()
                .readiness()
                .contains(PollEvents::PRI)
        );
        assert_eq!(controller.memory_max(), CgroupLimit::Value(1_073_741_824));
        assert_eq!(controller.memory_current(), 200_000_000);
        assert_eq!(
            controller.cpu_max(),
            CgroupCpuMax::new(CgroupLimit::Value(50_000), 100_000).unwrap()
        );
        assert_eq!(controller.pids_max(), CgroupLimit::Value(128));
        assert_eq!(
            controller.memory_events(),
            MemoryEventsSnapshot {
                low: 0,
                high: 10_000_001,
                max: 7,
                oom: 0,
                oom_kill: 2,
                oom_group_kill: 0,
            }
        );
        let pressure = controller.memory_pressure();
        assert_eq!(pressure.some.total_us, 999_000);
        assert_eq!(pressure.full.total_us, 123_456);
    }

    #[test]
    fn discover_guest_dir_handles_explicit_existing_and_missing_paths() {
        let root = TempDir::new("discover");
        let cgroup_mount = root.path().join("cgroup");
        let job_dir = cgroup_mount.join("rvisor.slice").join("job-1-2-0-3");
        let guest_dir = job_dir.join("guest");
        let proc_cgroup = root.path().join("proc_self_cgroup");

        // Explicit path always wins even if it does not exist yet (mount validates fail-closed).
        let explicit = root.path().join("explicit-nonexistent-guest");
        assert_eq!(
            HostCgroupBridge::discover_guest_dir_from(Some(&explicit), &proc_cgroup, &cgroup_mount),
            Some(explicit.clone())
        );

        // Missing `/proc/self/cgroup` returns `None`.
        assert_eq!(
            HostCgroupBridge::discover_guest_dir_from(None, &proc_cgroup, &cgroup_mount),
            None
        );

        // `/proc/self/cgroup` pointing to `<job>/warden`, but sibling `guest/` does not exist yet -> `None`.
        fs::write(&proc_cgroup, "0::/rvisor.slice/job-1-2-0-3/warden\n").unwrap();
        assert_eq!(
            HostCgroupBridge::discover_guest_dir_from(None, &proc_cgroup, &cgroup_mount),
            None
        );

        // Once sibling `guest/` directory exists, auto-discovery returns it.
        fs::create_dir_all(&guest_dir).unwrap();
        assert_eq!(
            HostCgroupBridge::discover_guest_dir_from(None, &proc_cgroup, &cgroup_mount),
            Some(guest_dir)
        );

        // Non-nested cgroup path returns `None`.
        fs::write(&proc_cgroup, "0::/user.slice/user-1000.slice\n").unwrap();
        assert_eq!(
            HostCgroupBridge::discover_guest_dir_from(None, &proc_cgroup, &cgroup_mount),
            None
        );
    }

    #[test]
    fn invalid_host_cpu_max_preserves_existing_finite_limit_and_deltas_saturate() {
        let valid = CgroupCpuMax::new(CgroupLimit::Value(50_000), 100_000).unwrap();
        let controller = CgroupController::new(CgroupConfig {
            cpu_max: valid,
            ..CgroupConfig::default()
        });
        let mut prev = HostMemoryEvents::default();

        for bad in [
            HostCpuMax {
                quota_us: HostCgroupLimit::Value(0),
                period_us: 100_000,
            },
            HostCpuMax {
                quota_us: HostCgroupLimit::Value(50_000),
                period_us: 0,
            },
        ] {
            assert_eq!(host_cpu_max_to_cgroup_cpu_max(bad), None);
            let snap = HostCgroupSnapshot {
                cpu_max: Some(bad),
                ..HostCgroupSnapshot::default()
            };
            sync_host_snapshot_into_controller(&controller, &snap, &mut prev);
            assert_eq!(
                controller.cpu_max(),
                valid,
                "invalid HostCpuMax must not overwrite valid finite limit"
            );
        }

        // Saturating `record_memory_event_delta` never wraps around u64::MAX.
        assert!(
            controller
                .record_memory_event_delta(MemoryEventKind::Max, u64::MAX - 5)
                .is_some()
        );
        assert!(
            controller
                .record_memory_event_delta(MemoryEventKind::Max, 100)
                .is_some()
        );
        assert_eq!(controller.memory_events().max, u64::MAX);
    }
}
