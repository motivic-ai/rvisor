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
