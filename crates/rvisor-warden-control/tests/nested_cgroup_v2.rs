#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_warden_control::cgroup::{
    CgroupError, GUEST_SUBGROUP_NAME, HostCgroupLimit, HostCgroupSnapshot, HostCpuMax,
    HostMemoryEvents, HostPsiMetrics, HostPsiWindow, MAX_CGROUP_FILE_BYTES, NestedJobCgroupLayout,
    WARDEN_SUBGROUP_NAME, attach_pid_to_guest_cgroup, job_cgroup_dir_name,
    parse_proc_self_cgroup_v2, read_bounded_cgroup_file, read_cgroup_pids,
};

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-warden-cgroup-test-{label}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create unique temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

// ---------------------------------------------------------------------------
// 1. Naming parity & NestedJobCgroupLayout construction
// ---------------------------------------------------------------------------

#[test]
fn job_cgroup_naming_matches_worker_convention() {
    let job_id = JobId {
        shard: 1,
        sequence: 42,
    };
    let dir_name = job_cgroup_dir_name(job_id, 0, PlacementEpoch(3));
    assert_eq!(dir_name, "job-1-42-0-3");

    let root = Path::new("/sys/fs/cgroup/rvisor");
    let layout = NestedJobCgroupLayout::for_job(root, job_id, 0, PlacementEpoch(3));
    assert_eq!(
        layout.job_dir,
        PathBuf::from("/sys/fs/cgroup/rvisor/job-1-42-0-3")
    );
    assert_eq!(
        layout.warden_dir,
        PathBuf::from("/sys/fs/cgroup/rvisor/job-1-42-0-3/warden")
    );
    assert_eq!(
        layout.guest_dir,
        PathBuf::from("/sys/fs/cgroup/rvisor/job-1-42-0-3/guest")
    );
    assert_eq!(WARDEN_SUBGROUP_NAME, "warden");
    assert_eq!(GUEST_SUBGROUP_NAME, "guest");
}

#[test]
fn from_guest_dir_validates_nested_layout() {
    let guest = PathBuf::from("/sys/fs/cgroup/rvisor/job-2-99-1-4/guest");
    let layout = NestedJobCgroupLayout::from_guest_dir(guest.clone()).expect("valid guest dir");
    assert_eq!(
        layout.job_dir,
        PathBuf::from("/sys/fs/cgroup/rvisor/job-2-99-1-4")
    );
    assert_eq!(
        layout.warden_dir,
        PathBuf::from("/sys/fs/cgroup/rvisor/job-2-99-1-4/warden")
    );
    assert_eq!(layout.guest_dir, guest);

    // Reject path traversal.
    let err = NestedJobCgroupLayout::from_guest_dir(PathBuf::from(
        "/sys/fs/cgroup/rvisor/../job-2-99-1-4/guest",
    ))
    .unwrap_err();
    assert!(matches!(err, CgroupError::InvalidLayout(_)));

    // Reject non-guest leaf.
    let err = NestedJobCgroupLayout::from_guest_dir(PathBuf::from(
        "/sys/fs/cgroup/rvisor/job-2-99-1-4/warden",
    ))
    .unwrap_err();
    assert!(matches!(err, CgroupError::InvalidLayout(_)));

    // Reject root-level `/guest` with no parent job directory.
    let err = NestedJobCgroupLayout::from_guest_dir(PathBuf::from("/guest")).unwrap_err();
    assert!(matches!(err, CgroupError::InvalidLayout(_)));
}

// ---------------------------------------------------------------------------
// 2. `/proc/self/cgroup` unified v2 parsing & discovery
// ---------------------------------------------------------------------------

#[test]
fn proc_self_cgroup_v2_parsing_and_discovery() {
    let mount = Path::new("/sys/fs/cgroup");

    // Standard unified v2 single line.
    let unified = "0::/rvisor/job-1-42-0-3/warden\n";
    assert_eq!(
        parse_proc_self_cgroup_v2(unified),
        Some("/rvisor/job-1-42-0-3/warden")
    );
    let layout = NestedJobCgroupLayout::discover_from_proc_self_cgroup(mount, unified)
        .expect("discover nested layout");
    assert_eq!(
        layout.job_dir,
        PathBuf::from("/sys/fs/cgroup/rvisor/job-1-42-0-3")
    );
    assert_eq!(
        layout.warden_dir,
        PathBuf::from("/sys/fs/cgroup/rvisor/job-1-42-0-3/warden")
    );
    assert_eq!(
        layout.guest_dir,
        PathBuf::from("/sys/fs/cgroup/rvisor/job-1-42-0-3/guest")
    );

    // Hybrid v1 + v2 multi-line `/proc/self/cgroup`.
    let hybrid = "\
12:pids:/rvisor/job-1-42-0-3/warden
6:memory:/rvisor/job-1-42-0-3/warden
1:name=systemd:/system.slice/rvisor-worker.service
0::/rvisor/job-1-42-0-3/warden
";
    assert_eq!(
        parse_proc_self_cgroup_v2(hybrid),
        Some("/rvisor/job-1-42-0-3/warden")
    );
    assert_eq!(
        NestedJobCgroupLayout::discover_from_proc_self_cgroup(mount, hybrid),
        Some(layout)
    );

    // v1-only, empty, relative, NUL, and duplicate `0::` lines are rejected.
    assert_eq!(parse_proc_self_cgroup_v2(""), None);
    assert_eq!(
        parse_proc_self_cgroup_v2("1:name=systemd:/user.slice\n2:memory:/foo\n"),
        None
    );
    assert_eq!(parse_proc_self_cgroup_v2("0::relative/path\n"), None);
    assert_eq!(parse_proc_self_cgroup_v2("0::\n"), None);
    assert_eq!(parse_proc_self_cgroup_v2("0::/a\0b/warden\n"), None);
    assert_eq!(
        parse_proc_self_cgroup_v2("0::/rvisor/job-1/warden\n0::/rvisor/job-2/warden\n"),
        None
    );
}

#[test]
fn discover_rejects_traversal_and_non_nested_paths() {
    let mount = Path::new("/sys/fs/cgroup");

    // Path traversal attempts.
    assert!(
        NestedJobCgroupLayout::discover_from_warden_cgroup(mount, "/rvisor/../job-1/warden")
            .is_none()
    );
    assert!(
        NestedJobCgroupLayout::discover_from_warden_cgroup(mount, "/../job-1/warden").is_none()
    );
    assert!(
        NestedJobCgroupLayout::discover_from_warden_cgroup(mount, "/rvisor/./job-1/warden")
            .is_none()
    );
    assert!(
        NestedJobCgroupLayout::discover_from_warden_cgroup(mount, "/rvisor//job-1/warden")
            .is_none()
    );
    assert!(
        NestedJobCgroupLayout::discover_from_warden_cgroup(
            Path::new("/sys/fs/../cgroup"),
            "/rvisor/job-1/warden"
        )
        .is_none()
    );
    assert!(
        NestedJobCgroupLayout::discover_from_warden_cgroup(Path::new(""), "/rvisor/job-1/warden")
            .is_none()
    );

    // Flat non-nested job cgroup or wrong leaf name.
    assert!(
        NestedJobCgroupLayout::discover_from_warden_cgroup(mount, "/rvisor/job-1-42-0-3").is_none()
    );
    assert!(
        NestedJobCgroupLayout::discover_from_warden_cgroup(mount, "/rvisor/job-1-42-0-3/guest")
            .is_none()
    );
    assert!(NestedJobCgroupLayout::discover_from_warden_cgroup(mount, "/warden").is_none());
    assert!(NestedJobCgroupLayout::discover_from_warden_cgroup(mount, "/").is_none());
    assert!(
        NestedJobCgroupLayout::discover_from_warden_cgroup(mount, "rvisor/job-1-42-0-3/warden")
            .is_none()
    );
}

// ---------------------------------------------------------------------------
// 3. HostCgroupSnapshot parsing, optional files, corrupt/oversized rejection, deltas
// ---------------------------------------------------------------------------

#[test]
fn snapshot_reads_full_realistic_guest_cgroup() {
    let tmp = TempDirGuard::new("full-snapshot");
    let guest_dir = tmp.path().join("job-1-42-0-3").join("guest");
    fs::create_dir_all(&guest_dir).expect("create guest dir");

    fs::write(guest_dir.join("memory.max"), "536870912\n").unwrap();
    fs::write(guest_dir.join("memory.high"), "max\n").unwrap();
    fs::write(guest_dir.join("memory.current"), "134217728\n").unwrap();
    fs::write(guest_dir.join("memory.peak"), "268435456\n").unwrap();
    fs::write(guest_dir.join("cpu.max"), "200000 100000\n").unwrap();
    fs::write(guest_dir.join("pids.max"), "256\n").unwrap();
    fs::write(guest_dir.join("pids.current"), "7\n").unwrap();
    fs::write(
        guest_dir.join("memory.events"),
        "\
low 0
high 3
max 1
oom 2
oom_kill 1
oom_group_kill 0
sock_throttled 99
",
    )
    .unwrap();
    fs::write(
        guest_dir.join("memory.pressure"),
        "\
some avg10=1.25 avg60=0.50 avg300=0.00 total=123456
full avg10=0.10 avg60=0.05 avg300=0.00 total=7890
",
    )
    .unwrap();

    let snap = HostCgroupSnapshot::read_from(&guest_dir).expect("read full snapshot");
    assert_eq!(snap.memory_max, Some(HostCgroupLimit::Value(536_870_912)));
    assert_eq!(snap.memory_high, Some(HostCgroupLimit::Max));
    assert_eq!(snap.memory_current, Some(134_217_728));
    assert_eq!(snap.memory_peak, Some(268_435_456));
    assert_eq!(
        snap.cpu_max,
        Some(HostCpuMax {
            quota_us: HostCgroupLimit::Value(200_000),
            period_us: 100_000,
        })
    );
    assert_eq!(snap.pids_max, Some(HostCgroupLimit::Value(256)));
    assert_eq!(snap.pids_current, Some(7));
    assert_eq!(
        snap.memory_events,
        Some(HostMemoryEvents {
            low: 0,
            high: 3,
            max: 1,
            oom: 2,
            oom_kill: 1,
            oom_group_kill: 0,
        })
    );
    assert_eq!(
        snap.memory_pressure,
        Some(HostPsiMetrics {
            some: HostPsiWindow {
                avg10_bps: 125,
                avg60_bps: 50,
                avg300_bps: 0,
                total_us: 123_456,
            },
            full: Some(HostPsiWindow {
                avg10_bps: 10,
                avg60_bps: 5,
                avg300_bps: 0,
                total_us: 7_890,
            }),
        })
    );

    let some = snap.memory_pressure.unwrap().some;
    assert!((some.avg10_percent() - 1.25).abs() < f64::EPSILON);
    assert!((some.avg60_percent() - 0.50).abs() < f64::EPSILON);
    assert!((some.avg300_percent() - 0.0).abs() < f64::EPSILON);
}

#[test]
fn snapshot_handles_missing_optional_files_and_missing_dir() {
    let tmp = TempDirGuard::new("optional-files");
    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(&guest_dir).unwrap();

    // Only memory.current and cpu.max ("max 100000") exist; memory.peak & memory.pressure absent.
    fs::write(guest_dir.join("memory.current"), "4096\n").unwrap();
    fs::write(guest_dir.join("cpu.max"), "max 100000\n").unwrap();

    let snap = HostCgroupSnapshot::read_from(&guest_dir).expect("read partial snapshot");
    assert_eq!(snap.memory_current, Some(4096));
    assert_eq!(
        snap.cpu_max,
        Some(HostCpuMax {
            quota_us: HostCgroupLimit::Max,
            period_us: 100_000,
        })
    );
    assert_eq!(snap.memory_max, None);
    assert_eq!(snap.memory_high, None);
    assert_eq!(snap.memory_peak, None);
    assert_eq!(snap.pids_max, None);
    assert_eq!(snap.pids_current, None);
    assert_eq!(snap.memory_events, None);
    assert_eq!(snap.memory_pressure, None);

    // Missing directory returns Io error.
    let missing = tmp.path().join("does-not-exist");
    assert!(matches!(
        HostCgroupSnapshot::read_from(&missing),
        Err(CgroupError::Io { .. })
    ));

    // Regular file instead of directory returns NotADirectory.
    let not_dir = tmp.path().join("regular-file");
    fs::write(&not_dir, "hello").unwrap();
    assert!(matches!(
        HostCgroupSnapshot::read_from(&not_dir),
        Err(CgroupError::NotADirectory { .. })
    ));
}

#[test]
fn snapshot_rejects_corrupt_and_oversized_files() {
    let tmp = TempDirGuard::new("corrupt-files");

    // 1. Corrupt cpu.max (zero period).
    let d1 = tmp.path().join("bad-cpu-period");
    fs::create_dir_all(&d1).unwrap();
    fs::write(d1.join("cpu.max"), "100000 0\n").unwrap();
    assert!(matches!(
        HostCgroupSnapshot::read_from(&d1),
        Err(CgroupError::InvalidFormat { .. })
    ));

    // 2. Corrupt cpu.max (zero quota).
    let d2 = tmp.path().join("bad-cpu-quota");
    fs::create_dir_all(&d2).unwrap();
    fs::write(d2.join("cpu.max"), "0 100000\n").unwrap();
    assert!(matches!(
        HostCgroupSnapshot::read_from(&d2),
        Err(CgroupError::InvalidFormat { .. })
    ));

    // 3. Corrupt memory.max (negative number).
    let d3 = tmp.path().join("bad-mem-max");
    fs::create_dir_all(&d3).unwrap();
    fs::write(d3.join("memory.max"), "-1\n").unwrap();
    assert!(matches!(
        HostCgroupSnapshot::read_from(&d3),
        Err(CgroupError::InvalidFormat { .. })
    ));

    // 4. Corrupt memory.events (missing value).
    let d4 = tmp.path().join("bad-events");
    fs::create_dir_all(&d4).unwrap();
    fs::write(d4.join("memory.events"), "oom_kill\n").unwrap();
    assert!(matches!(
        HostCgroupSnapshot::read_from(&d4),
        Err(CgroupError::InvalidFormat { .. })
    ));

    // 5. Corrupt memory.pressure (missing `some` line).
    let d5 = tmp.path().join("bad-psi");
    fs::create_dir_all(&d5).unwrap();
    fs::write(
        d5.join("memory.pressure"),
        "full avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
    )
    .unwrap();
    assert!(matches!(
        HostCgroupSnapshot::read_from(&d5),
        Err(CgroupError::InvalidFormat { .. })
    ));

    // 6. Oversized file (> 64 KiB) rejected without OOM.
    let d6 = tmp.path().join("oversized");
    fs::create_dir_all(&d6).unwrap();
    let huge = vec![b'0'; MAX_CGROUP_FILE_BYTES + 1];
    fs::write(d6.join("memory.current"), &huge).unwrap();
    assert!(matches!(
        HostCgroupSnapshot::read_from(&d6),
        Err(CgroupError::FileTooLarge {
            max_bytes: MAX_CGROUP_FILE_BYTES,
            ..
        })
    ));
    assert!(matches!(
        read_bounded_cgroup_file(&d6.join("memory.current")),
        Err(CgroupError::FileTooLarge { .. })
    ));
}

#[test]
fn delta_memory_events_computes_saturating_deltas() {
    let prev = HostCgroupSnapshot {
        memory_events: Some(HostMemoryEvents {
            low: 1,
            high: 5,
            max: 2,
            oom: 1,
            oom_kill: 1,
            oom_group_kill: 0,
        }),
        ..HostCgroupSnapshot::default()
    };

    // Unchanged snapshot yields all zeros (no spurious POLLPRI).
    let same_delta = prev.delta_memory_events(&prev);
    assert_eq!(same_delta, HostMemoryEvents::default());
    assert!(!same_delta.has_any());

    // Advancing counters report exact deltas.
    let next = HostCgroupSnapshot {
        memory_events: Some(HostMemoryEvents {
            low: 1,
            high: 8,
            max: 4,
            oom: 2,
            oom_kill: 2,
            oom_group_kill: 1,
        }),
        ..HostCgroupSnapshot::default()
    };
    let delta = next.delta_memory_events(&prev);
    assert_eq!(
        delta,
        HostMemoryEvents {
            low: 0,
            high: 3,
            max: 2,
            oom: 1,
            oom_kill: 1,
            oom_group_kill: 1,
        }
    );
    assert!(delta.has_any());

    // Counter reset saturates cleanly at 0 without underflow.
    let reset = HostCgroupSnapshot {
        memory_events: Some(HostMemoryEvents::default()),
        ..HostCgroupSnapshot::default()
    };
    assert_eq!(
        reset.delta_memory_events(&next),
        HostMemoryEvents::default()
    );

    // Missing `previous` returns current counts; missing `current` returns zeros.
    let empty = HostCgroupSnapshot::default();
    assert_eq!(
        next.delta_memory_events(&empty),
        next.memory_events.unwrap()
    );
    assert_eq!(
        empty.delta_memory_events(&next),
        HostMemoryEvents::default()
    );
}

// ---------------------------------------------------------------------------
// 4. Guest stub PID placement & cgroup.procs inspection
// ---------------------------------------------------------------------------

#[test]
fn attach_pid_and_read_procs_isolates_guest_from_warden() {
    let tmp = TempDirGuard::new("attach-pids");
    let job_id = JobId {
        shard: 3,
        sequence: 7,
    };
    let layout = NestedJobCgroupLayout::for_job(tmp.path(), job_id, 2, PlacementEpoch(9));
    fs::create_dir_all(&layout.warden_dir).unwrap();
    fs::create_dir_all(&layout.guest_dir).unwrap();

    // Seed warden cgroup with the warden PID.
    fs::write(layout.warden_dir.join("cgroup.procs"), "1001\n").unwrap();

    // Missing `guest/cgroup.procs` must fail and MUST NOT create a regular file.
    let missing_err = attach_pid_to_guest_cgroup(&layout.guest_dir, 2002).unwrap_err();
    assert!(matches!(missing_err, CgroupError::MissingProcsFile { .. }));
    assert!(!layout.guest_dir.join("cgroup.procs").exists());

    // Create simulated `guest/cgroup.procs`.
    fs::write(layout.guest_dir.join("cgroup.procs"), "").unwrap();

    // Reject PID 0.
    assert!(matches!(
        attach_pid_to_guest_cgroup(&layout.guest_dir, 0),
        Err(CgroupError::InvalidPid(0))
    ));

    // Attach two guest stub PIDs.
    attach_pid_to_guest_cgroup(&layout.guest_dir, 2002).expect("attach stub 1");
    attach_pid_to_guest_cgroup(&layout.guest_dir, 2003).expect("attach stub 2");

    // Verify guest cgroup has both stub PIDs and warden cgroup is completely untouched.
    assert_eq!(
        read_cgroup_pids(&layout.guest_dir).unwrap(),
        vec![2002, 2003]
    );
    assert_eq!(read_cgroup_pids(&layout.warden_dir).unwrap(), vec![1001]);

    // Corrupt cgroup.procs content is rejected.
    fs::write(layout.guest_dir.join("cgroup.procs"), "2002\nnot-a-pid\n").unwrap();
    assert!(matches!(
        read_cgroup_pids(&layout.guest_dir),
        Err(CgroupError::InvalidFormat { .. })
    ));

    // PID 0 inside cgroup.procs is rejected.
    fs::write(layout.guest_dir.join("cgroup.procs"), "0\n").unwrap();
    assert!(matches!(
        read_cgroup_pids(&layout.guest_dir),
        Err(CgroupError::InvalidFormat { .. })
    ));
}
