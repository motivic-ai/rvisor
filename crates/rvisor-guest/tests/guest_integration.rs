#![forbid(unsafe_code)]

//! Library integration tests simulating `/run/rvisor` and `/sys/fs/cgroup` in
//! isolated temporary directories.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_guest::{
    CpuMax, ForkRequest, GuestError, GuestInterface, HoldRequest, Limit, MaintenanceEvent,
    MaintenanceKind, SignalEvent, SnapshotRequest,
};
use rvisor_protocol::{JobId, JobTier};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

/// RAII temporary sandbox fixture with separate simulated `rvisor/` and `cgroup/` roots.
struct FakeSandbox {
    root: PathBuf,
    guest_dir: PathBuf,
    cgroup_dir: PathBuf,
}

impl FakeSandbox {
    fn new(label: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "rvisor-guest-test-{}-{}-{id}",
            std::process::id(),
            label
        ));
        let guest_dir = root.join("run-rvisor");
        let cgroup_dir = root.join("cgroup");
        fs::create_dir_all(guest_dir.join("meta")).expect("create guest meta dir");
        fs::create_dir_all(&cgroup_dir).expect("create cgroup dir");

        Self {
            root,
            guest_dir,
            cgroup_dir,
        }
    }

    fn populate_defaults(&self) {
        self.write_guest("events", "cloned 0\nresumed 0\nmaintenance 0\n");
        self.write_guest("maintenance", "");
        self.write_guest("signal", "");
        self.write_guest("hold", "");
        self.write_guest("lifetime", "3600\n");
        self.write_guest("snapshot", "");
        self.write_guest("fork", "");
        self.write_meta("job_id", "3:42\n");
        self.write_meta("template", "ubuntu-slim\n");
        self.write_meta("region", "us-east-1\n");
        self.write_meta("tier", "spot\n");
        self.write_meta("custom_key", "custom_val\n");

        self.write_cgroup("memory.max", "536870912\n");
        self.write_cgroup("memory.current", "134217728\n");
        self.write_cgroup("memory.events", "low 0\nhigh 1\nmax 2\noom 0\noom_kill 0\n");
        self.write_cgroup("cpu.max", "200000 100000\n");
        self.write_cgroup("pids.max", "max\n");
        self.write_cgroup("pids.current", "17\n");
    }

    fn guest_interface(&self) -> GuestInterface {
        GuestInterface::from_paths(&self.guest_dir, &self.cgroup_dir)
    }

    fn write_guest(&self, rel: &str, content: &str) {
        fs::write(self.guest_dir.join(rel), content).expect("write guest file");
    }

    fn write_meta(&self, key: &str, content: &str) {
        fs::write(self.guest_dir.join("meta").join(key), content).expect("write meta file");
    }

    fn write_cgroup(&self, rel: &str, content: &str) {
        fs::write(self.cgroup_dir.join(rel), content).expect("write cgroup file");
    }

    fn guest_path(&self, rel: &str) -> PathBuf {
        self.guest_dir.join(rel)
    }
}

impl Drop for FakeSandbox {
    fn drop(&mut self) {
        // Restore writable permissions on any chmod'd test files before cleanup.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for name in ["hold", "lifetime", "snapshot", "fork", "events", "signal"] {
                let path = self.guest_dir.join(name);
                if path.exists() {
                    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o644));
                }
            }
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn is_effective_root() -> bool {
    let Ok(status) = fs::read_to_string("/proc/self/status") else {
        return false;
    };
    status
        .lines()
        .find(|line| line.starts_with("Uid:"))
        .and_then(|line| line.split_ascii_whitespace().nth(2))
        == Some("0")
}

#[test]
fn open_default_checks_guest_root_presence() {
    if !Path::new(rvisor_guest::DEFAULT_GUEST_DIR).is_dir()
        && std::env::var_os(rvisor_guest::ENV_GUEST_DIR).is_none()
    {
        let err = GuestInterface::open_default().unwrap_err();
        assert!(err.is_not_inside_sandbox());
    }
}

#[test]
fn sandbox_info_reads_meta_events_and_maintenance() {
    let sb = FakeSandbox::new("sandbox-info");
    sb.populate_defaults();
    sb.write_guest("maintenance", "evt-7 migrate 15000\nevt-8 renumber 60000\n");
    sb.write_guest("events", "cloned 2\nresumed 1\nmaintenance 3\n");
    // Subdirectory inside meta/ should be ignored cleanly.
    fs::create_dir(sb.guest_dir.join("meta").join("nested_dir")).unwrap();

    let guest = GuestInterface::open(&sb.guest_dir, &sb.cgroup_dir).expect("open succeeds");
    assert!(guest.is_inside_sandbox());

    let info = guest.sandbox_info().expect("sandbox_info");
    assert_eq!(info.job_id.as_deref(), Some("3:42"));
    assert_eq!(info.parsed_job_id(), Some(JobId::new(3, 42)));

    // Verify canonical `meta/job_id` takes precedence when legacy `meta/sandbox_id` is also present.
    sb.write_meta("sandbox_id", "9:999\n");
    let info_both = guest.sandbox_info().expect("sandbox_info with both keys");
    assert_eq!(info_both.job_id.as_deref(), Some("3:42"));
    // Removing `meta/job_id` falls back to legacy `meta/sandbox_id`.
    fs::remove_file(sb.guest_dir.join("meta").join("job_id")).unwrap();
    let info_legacy = guest.sandbox_info().expect("sandbox_info legacy fallback");
    assert_eq!(info_legacy.job_id.as_deref(), Some("9:999"));
    assert_eq!(info_legacy.parsed_job_id(), Some(JobId::new(9, 999)));
    // Restore canonical `meta/job_id`.
    sb.write_meta("job_id", "3:42\n");
    fs::remove_file(sb.guest_dir.join("meta").join("sandbox_id")).unwrap();
    assert_eq!(info.template.as_deref(), Some("ubuntu-slim"));
    assert_eq!(info.region.as_deref(), Some("us-east-1"));
    assert_eq!(info.tier.as_deref(), Some("spot"));
    assert_eq!(info.job_tier(), Some(JobTier::Spot));
    assert_eq!(
        info.meta.get("custom_key").map(String::as_str),
        Some("custom_val")
    );
    assert_eq!(info.events.cloned(), 2);
    assert_eq!(info.events.resumed(), 1);
    assert_eq!(info.events.maintenance(), 3);
    assert_eq!(
        info.maintenance,
        vec![
            MaintenanceEvent {
                id: "evt-7".into(),
                kind: MaintenanceKind::Migrate,
                remaining_ms: 15_000,
            },
            MaintenanceEvent {
                id: "evt-8".into(),
                kind: MaintenanceKind::Renumber,
                remaining_ms: 60_000,
            },
        ]
    );
}

#[test]
fn event_watcher_detects_concurrent_in_place_updates_via_seek_zero() {
    let sb = FakeSandbox::new("watch-inplace");
    sb.populate_defaults();
    let guest = sb.guest_interface();

    let mut watcher = guest.watch_events().expect("open watcher");
    assert_eq!(watcher.last_seen().cloned(), 0);
    assert_eq!(watcher.poll_changes().unwrap(), None);

    let events_path = sb.guest_path("events");
    let (next_tx, next_rx) = mpsc::channel::<()>();
    let writer = thread::spawn(move || {
        fs::write(&events_path, "cloned 1\nresumed 0\nmaintenance 0\n").unwrap();
        // Wait until the reader observes the first delta before applying the second update.
        next_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        fs::write(
            &events_path,
            "cloned 1\nresumed 0\nmaintenance 2\ncustom_event 5\n",
        )
        .unwrap();
    });

    let first = watcher
        .wait_for_change(Duration::from_secs(5), Duration::from_millis(5))
        .expect("first change observed");
    assert_eq!(first.cloned_delta(), 1);
    assert_eq!(first.maintenance_delta(), 0);
    assert_eq!(watcher.last_seen().cloned(), 1);

    next_tx.send(()).unwrap();

    let second = watcher
        .wait_for_change(Duration::from_secs(5), Duration::from_millis(5))
        .expect("second change observed");
    assert_eq!(second.maintenance_delta(), 2);
    assert_eq!(second.get("custom_event").map(|c| c.delta()), Some(5));
    assert_eq!(watcher.last_seen().maintenance(), 2);
    assert_eq!(watcher.last_seen().get("custom_event"), Some(5));

    writer.join().expect("writer exits cleanly");
}

#[test]
fn event_watcher_handles_atomic_rename_updates() {
    let sb = FakeSandbox::new("watch-rename");
    sb.populate_defaults();
    let guest = sb.guest_interface();
    let mut watcher = guest.watch_events().expect("open watcher");

    let events_path = sb.guest_path("events");
    let staging_path = sb.guest_path("events.tmp");
    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        fs::write(&staging_path, "cloned 0\nresumed 4\nmaintenance 0\n").unwrap();
        fs::rename(&staging_path, &events_path).unwrap();
    });

    let delta = watcher
        .wait_for_change(Duration::from_secs(2), Duration::from_millis(5))
        .expect("rename change observed");
    assert_eq!(delta.resumed_delta(), 4);
    assert_eq!(watcher.last_seen().resumed(), 4);

    writer.join().expect("writer exits cleanly");
}

#[test]
fn event_watcher_times_out_when_no_change_arrives() {
    let sb = FakeSandbox::new("watch-timeout");
    sb.populate_defaults();
    let guest = sb.guest_interface();
    let mut watcher = guest.watch_events().expect("open watcher");

    let start = Instant::now();
    let err = watcher
        .wait_for_change(Duration::from_millis(45), Duration::from_millis(10))
        .unwrap_err();
    let elapsed = start.elapsed();

    assert!(err.is_timeout());
    assert!(
        elapsed >= Duration::from_millis(35),
        "timed out too early: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_millis(500),
        "timed out too late: {elapsed:?}"
    );

    // Zero timeout checks immediately and times out without sleeping.
    let err0 = watcher
        .wait_for_change(Duration::ZERO, Duration::from_millis(5))
        .unwrap_err();
    assert!(err0.is_timeout());
}

#[test]
fn hold_guard_raii_lifecycle_and_ack() {
    let sb = FakeSandbox::new("hold-raii");
    sb.populate_defaults();
    let guest = sb.guest_interface();
    let hold_path = sb.guest_path("hold");

    #[cfg(target_os = "linux")]
    let observed_raw_fd: Option<i32>;
    {
        let mut guard = guest
            .acquire_hold(HoldRequest::for_kind(
                MaintenanceKind::Migrate,
                Duration::from_secs(5),
            ))
            .expect("acquire hold");
        assert_eq!(guard.request().event_kind, "migrate");
        assert_eq!(guard.request().max_ms, 5_000);
        assert_eq!(guard.path(), hold_path);

        #[cfg(target_os = "linux")]
        {
            use std::os::fd::{AsFd, AsRawFd};
            let raw_fd = guard.as_fd().as_raw_fd();
            observed_raw_fd = Some(raw_fd);
            let target = fs::read_link(format!("/proc/self/fd/{raw_fd}"))
                .expect("hold fd must be open while guard is live");
            assert_eq!(target, hold_path);
        }

        guard.ack("maint-42").expect("ack event");
        guard.ack("maint-43").expect("ack second event");
        assert!(matches!(
            guard.ack("bad id").unwrap_err(),
            GuestError::InvalidInput { .. }
        ));
    } // `HoldGuard` dropped here -> OS file descriptor closes automatically.

    #[cfg(target_os = "linux")]
    if let Some(raw_fd) = observed_raw_fd {
        let link = fs::read_link(format!("/proc/self/fd/{raw_fd}"));
        assert!(
            link.as_deref().ok() != Some(hold_path.as_path()),
            "hold fd {raw_fd} must be closed after HoldGuard drop"
        );
    }

    let recorded = fs::read_to_string(&hold_path).expect("read hold file");
    assert_eq!(recorded, "migrate 5000\nack maint-42\nack maint-43\n");

    // Explicit release() path.
    sb.write_guest("hold", "");
    let guard = guest
        .acquire_hold(HoldRequest::new("pause", 1500))
        .expect("acquire hold for explicit release");
    guard.release().expect("explicit release");
    assert_eq!(fs::read_to_string(&hold_path).unwrap(), "pause 1500\n");
}

#[test]
fn snapshot_and_fork_transaction_files_open_rdwr_and_write_at_offset_zero() {
    let sb = FakeSandbox::new("transactions");
    sb.populate_defaults();
    let guest = sb.guest_interface();

    // Seed with prior bytes to prove `O_RDWR` writes from offset 0 (never `O_APPEND`).
    sb.write_guest("snapshot", "STALE\n");
    let err = guest
        .trigger_snapshot(SnapshotRequest::with_mode("stop").option("tag", "v1"))
        .unwrap_err();
    // On a passive regular file (no warden kernel handler), reading back from offset 0
    // reads the written request lines (no `role` field) -> ParseError.
    assert!(err.is_parse_error(), "expected ParseError, got {err:?}");
    let snap_file = fs::read_to_string(sb.guest_path("snapshot")).unwrap();
    assert_eq!(snap_file, "action snapshot\nmode stop\ntag v1\n");

    sb.write_guest("fork", "STALE\n");
    let fork_err = guest.trigger_fork(ForkRequest::new()).unwrap_err();
    assert!(
        fork_err.is_parse_error(),
        "expected ParseError, got {fork_err:?}"
    );
    let fork_file = fs::read_to_string(sb.guest_path("fork")).unwrap();
    assert_eq!(fork_file, "action fork\n");

    // Reserved keys (`action`, `mode`) must be rejected before touching the file.
    assert!(matches!(
        guest
            .trigger_snapshot(SnapshotRequest::new().option("action", "other"))
            .unwrap_err(),
        GuestError::InvalidInput { .. }
    ));
    assert!(matches!(
        guest
            .trigger_snapshot(SnapshotRequest::new().option("mode", "stop"))
            .unwrap_err(),
        GuestError::InvalidInput { .. }
    ));
    assert!(matches!(
        guest
            .trigger_fork(ForkRequest::new().option("action", "other"))
            .unwrap_err(),
        GuestError::InvalidInput { .. }
    ));
}

#[test]
fn lifetime_read_and_truncating_write() {
    let sb = FakeSandbox::new("lifetime");
    sb.populate_defaults();
    let guest = sb.guest_interface();

    assert_eq!(guest.read_lifetime().unwrap(), "3600");
    // Shorter value must cleanly truncate prior content.
    guest.set_lifetime("45").expect("set shorter lifetime");
    assert_eq!(guest.read_lifetime().unwrap(), "45");
    assert_eq!(
        fs::read_to_string(sb.guest_path("lifetime")).unwrap(),
        "45\n"
    );

    assert!(matches!(
        guest.set_lifetime("").unwrap_err(),
        GuestError::InvalidInput { .. }
    ));
    assert!(matches!(
        guest.set_lifetime("10\n20").unwrap_err(),
        GuestError::InvalidInput { .. }
    ));
}

#[test]
fn signal_read_write_batch_clear_and_validation() {
    let sb = FakeSandbox::new("signal");
    sb.populate_defaults();
    let guest = sb.guest_interface();

    // Empty initial table
    let empty = guest.read_signals().expect("read empty signal table");
    assert!(empty.is_empty());

    // Single signal registration writes `<event> <signal>\n`
    guest
        .set_signal(SignalEvent::Maintenance, "SIGUSR1")
        .expect("set maintenance SIGUSR1");
    assert_eq!(
        fs::read_to_string(sb.guest_path("signal")).unwrap(),
        "maintenance SIGUSR1\n"
    );

    // Multi-line atomic batch overwrites cleanly in one write
    guest
        .set_signals(&[
            (SignalEvent::Cloned, "10"),
            (SignalEvent::Resumed, "RTMIN+2"),
            (SignalEvent::Maintenance, "SIGUSR2"),
        ])
        .expect("set batch signals");
    assert_eq!(
        fs::read_to_string(sb.guest_path("signal")).unwrap(),
        "cloned 10\nresumed RTMIN+2\nmaintenance SIGUSR2\n"
    );

    // Clear writes `<event> clear\n` and truncates prior content
    guest
        .clear_signal(SignalEvent::Maintenance)
        .expect("clear maintenance");
    assert_eq!(
        fs::read_to_string(sb.guest_path("signal")).unwrap(),
        "maintenance clear\n"
    );

    // Simulate kernel `SignalAttr::show` read output and parse back
    sb.write_guest("signal", "cloned 10\nresumed 34\nmaintenance 12\n");
    let table = guest.read_signals().expect("parse signal table");
    assert_eq!(table.len(), 3);
    assert_eq!(table.get(SignalEvent::Cloned), Some(10));
    assert_eq!(table.get(SignalEvent::Resumed), Some(34));
    assert_eq!(table.get(SignalEvent::Maintenance), Some(12));

    // Invalid / uncatchable signals fail client-side before touching the file
    for bad in ["SIGKILL", "9", "SIGSTOP", "19", "65", "-1", "bad\nline", ""] {
        assert!(
            matches!(
                guest.set_signal(SignalEvent::Cloned, bad).unwrap_err(),
                GuestError::InvalidInput { .. }
            ),
            "expected InvalidInput for `{bad:?}`"
        );
    }
    assert!(matches!(
        guest.set_signals(&[]).unwrap_err(),
        GuestError::InvalidInput { .. }
    ));
    // File content unchanged after rejected writes
    assert_eq!(
        fs::read_to_string(sb.guest_path("signal")).unwrap(),
        "cloned 10\nresumed 34\nmaintenance 12\n"
    );
}

#[test]
fn cgroup_limits_reads_full_and_partial_hierarchies() {
    let sb = FakeSandbox::new("cgroup");
    sb.populate_defaults();
    let guest = sb.guest_interface();

    let limits = guest.read_cgroup_limits().expect("full cgroup limits");
    assert_eq!(limits.memory_max, Some(Limit::Value(536_870_912)));
    assert_eq!(limits.memory_current, Some(134_217_728));
    assert_eq!(limits.memory_events.get("high"), Some(&1));
    assert_eq!(limits.memory_events.get("max"), Some(&2));
    assert_eq!(limits.memory_events.get("oom_kill"), Some(&0));
    assert_eq!(
        limits.cpu_max,
        Some(CpuMax {
            quota_us: Limit::Value(200_000),
            period_us: 100_000,
        })
    );
    assert_eq!(limits.pids_max, Some(Limit::Max));
    assert_eq!(limits.pids_current, Some(17));

    // Removing optional files should yield None instead of failing.
    fs::remove_file(sb.cgroup_dir.join("pids.max")).unwrap();
    fs::remove_file(sb.cgroup_dir.join("pids.current")).unwrap();
    let partial = guest.read_cgroup_limits().expect("partial cgroup limits");
    assert_eq!(partial.pids_max, None);
    assert_eq!(partial.pids_current, None);
    assert_eq!(partial.memory_max, Some(Limit::Value(536_870_912)));

    // Malformed cgroup file must return ParseError.
    sb.write_cgroup("memory.max", "not-a-limit\n");
    assert!(guest.read_cgroup_limits().unwrap_err().is_parse_error());
}

#[test]
fn missing_sandbox_dir_vs_missing_files_and_malformed_inputs() {
    let sb = FakeSandbox::new("errors");
    let nonexistent_guest = sb.root.join("does-not-exist-rvisor");
    let nonexistent_cgroup = sb.root.join("does-not-exist-cgroup");

    // open() fails eagerly with NotInsideSandbox.
    let err = GuestInterface::open(&nonexistent_guest, &sb.cgroup_dir).unwrap_err();
    assert!(err.is_not_inside_sandbox());

    // Lazy from_paths() reports NotInsideSandbox on every guest operation.
    let outside = GuestInterface::from_paths(&nonexistent_guest, &nonexistent_cgroup);
    assert!(!outside.is_inside_sandbox());
    assert!(outside.read_events().unwrap_err().is_not_inside_sandbox());
    assert!(outside.watch_events().unwrap_err().is_not_inside_sandbox());
    assert!(
        outside
            .read_maintenance()
            .unwrap_err()
            .is_not_inside_sandbox()
    );
    assert!(
        outside
            .read_meta("sandbox_id")
            .unwrap_err()
            .is_not_inside_sandbox()
    );
    assert!(outside.read_all_meta().unwrap_err().is_not_inside_sandbox());
    assert!(outside.sandbox_info().unwrap_err().is_not_inside_sandbox());
    assert!(
        outside
            .acquire_hold(HoldRequest::new("migrate", 1000))
            .unwrap_err()
            .is_not_inside_sandbox()
    );
    assert!(
        outside
            .trigger_snapshot(SnapshotRequest::new())
            .unwrap_err()
            .is_not_inside_sandbox()
    );
    assert!(
        outside
            .trigger_fork(ForkRequest::new())
            .unwrap_err()
            .is_not_inside_sandbox()
    );
    assert!(outside.read_lifetime().unwrap_err().is_not_inside_sandbox());
    assert!(
        outside
            .set_lifetime("100")
            .unwrap_err()
            .is_not_inside_sandbox()
    );
    assert!(outside.read_signals().unwrap_err().is_not_inside_sandbox());
    assert!(
        outside
            .set_signal(SignalEvent::Maintenance, "SIGUSR1")
            .unwrap_err()
            .is_not_inside_sandbox()
    );
    assert!(
        outside
            .clear_signal(SignalEvent::Maintenance)
            .unwrap_err()
            .is_not_inside_sandbox()
    );
    assert!(outside.read_cgroup_limits().unwrap_err().is_not_found());

    // A regular file at guest_dir also counts as NotInsideSandbox.
    let file_as_dir = sb.root.join("not-a-dir");
    fs::write(&file_as_dir, "plain file").unwrap();
    assert!(
        GuestInterface::open(&file_as_dir, &sb.cgroup_dir)
            .unwrap_err()
            .is_not_inside_sandbox()
    );

    // Existing guest_dir with missing files yields NotFound (not NotInsideSandbox).
    let inside = sb.guest_interface();
    assert!(inside.read_events().unwrap_err().is_not_found());
    assert!(inside.read_maintenance().unwrap_err().is_not_found());
    assert!(inside.read_meta("missing").unwrap_err().is_not_found());
    assert!(inside.read_lifetime().unwrap_err().is_not_found());
    assert!(inside.read_signals().unwrap_err().is_not_found());
    assert!(
        inside
            .set_signal(SignalEvent::Cloned, "SIGUSR1")
            .unwrap_err()
            .is_not_found()
    );
    assert!(
        inside
            .acquire_hold(HoldRequest::new("migrate", 1000))
            .unwrap_err()
            .is_not_found()
    );
    assert!(
        inside
            .trigger_snapshot(SnapshotRequest::new())
            .unwrap_err()
            .is_not_found()
    );

    // Malformed guest files yield ParseError.
    sb.populate_defaults();
    sb.write_guest("events", "cloned notanumber\n");
    assert!(inside.read_events().unwrap_err().is_parse_error());
    sb.write_guest("maintenance", "broken-line\n");
    assert!(inside.read_maintenance().unwrap_err().is_parse_error());
    sb.write_guest("snapshot", "malformed_single_word\n");
    assert!(
        inside
            .trigger_snapshot(SnapshotRequest::new())
            .unwrap_err()
            .is_parse_error()
    );
    sb.write_guest("fork", "");
    assert!(
        inside
            .trigger_fork(ForkRequest::new())
            .unwrap_err()
            .is_parse_error()
    );
}

#[cfg(unix)]
#[test]
fn permission_denied_is_distinguished() {
    use std::os::unix::fs::PermissionsExt;

    if is_effective_root() {
        // Root bypasses standard DAC file mode checks.
        return;
    }

    let sb = FakeSandbox::new("perms");
    sb.populate_defaults();
    let guest = sb.guest_interface();

    let readonly = fs::Permissions::from_mode(0o444);
    fs::set_permissions(sb.guest_path("hold"), readonly.clone()).unwrap();
    fs::set_permissions(sb.guest_path("lifetime"), readonly.clone()).unwrap();
    fs::set_permissions(sb.guest_path("snapshot"), readonly).unwrap();

    assert!(
        guest
            .acquire_hold(HoldRequest::new("migrate", 1000))
            .unwrap_err()
            .is_permission_denied()
    );
    assert!(guest.set_lifetime("99").unwrap_err().is_permission_denied());
    assert!(
        guest
            .trigger_snapshot(SnapshotRequest::new())
            .unwrap_err()
            .is_permission_denied()
    );
    // Verify the error display mentions the path clearly.
    let err = guest.set_lifetime("99").unwrap_err();
    assert!(err.to_string().contains("permission denied"));
    assert!(Path::new(&sb.guest_path("lifetime")).exists());
}
