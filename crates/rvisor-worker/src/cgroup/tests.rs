use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_protocol::{JobId, PlacementEpoch};

use super::detect::{
    detect_delegated_cgroup_root_with, parse_proc_self_cgroup_v2_path, read_enabled_controllers,
};
use super::{
    CgroupPolicy, CgroupSeriesFds, CgroupSeriesSample, CgroupV2Hook, EnabledControllers,
    MAX_PIDS_MAX, job_cgroup_dir_name, parse_cpu_stat_usage_usec, read_cgroup_telemetry,
};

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
    let evacuated = fs::read_to_string(dir.join("worker").join("cgroup.procs")).unwrap_or_default();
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
