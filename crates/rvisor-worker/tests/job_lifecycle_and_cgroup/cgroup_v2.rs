use std::fs;
use std::io::ErrorKind;
use std::net::TcpListener;
use std::thread;
use std::time::Duration;

use rvisor_protocol::{
    Attempt, JobId, JobRuntime, LeaderTerm, LeaseTerm, PlacementEpoch, ReadyOutcome, SpawnBatch,
    WorkerMessage,
};
use rvisor_worker::{
    CgroupPolicy, CgroupV2Hook, DEFAULT_WARDEN_MEMORY_RESERVE_MIB, JobLifecycleHook,
    JobSpawnContext, job_cgroup_dir_name,
};

use crate::harness::{
    TempDir, accept_and_join, make_spawn_item, make_worker_config, send_worker_msg,
    wait_for_exit_report, wait_for_ready_or_fail, wait_until, write_warden_launcher,
};

#[test]
fn cgroup_v2_hook_mock_filesystem_writes_exact_limits_kill_and_cleans_up() {
    let tmp = TempDir::new("rvisor-cgroup-mock");
    let root = tmp.0.join("cg-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
    fs::write(root.join("cgroup.subtree_control"), "cpu memory pids\n").unwrap();
    fs::write(root.join("cgroup.procs"), "").unwrap();

    let policy = CgroupPolicy {
        pids_max_override: None,
        kill_drain_timeout: Duration::from_millis(5),
        ..CgroupPolicy::default()
    };
    let hook = CgroupV2Hook::open(&root, policy).expect("open mock cgroup v2 root");
    assert!(hook.controllers().pids);
    assert!(hook.controllers().memory);
    assert!(hook.controllers().cpu);
    assert_eq!(hook.active_count(), 0);

    let job_id = JobId::new(2, 11);
    let epoch = PlacementEpoch(3);
    let ctx = JobSpawnContext {
        job_id,
        tenant_id: 42,
        attempt: Attempt(1),
        epoch,
        pid: 42424,
        uid: 1000,
        cpu_millis: 2000,
        memory_mib: 256,
        runtime: JobRuntime::Rvisor,
        is_prestarted_pool: false,
    };

    hook.after_spawn(&ctx).expect("after_spawn");
    assert_eq!(hook.active_count(), 1);

    let job_dir = root.join(job_cgroup_dir_name(job_id, 1, epoch));
    assert_eq!(hook.job_dir_for(job_id, 1, epoch), Some(job_dir.clone()));
    assert!(job_dir.is_dir());
    assert_eq!(
        fs::read_to_string(job_dir.join("pids.max")).unwrap(),
        "256\n"
    );
    assert_eq!(
        fs::read_to_string(job_dir.join("memory.max")).unwrap(),
        format!("{}\n", 256u64 * 1024 * 1024)
    );
    assert_eq!(
        fs::read_to_string(job_dir.join("cpu.max")).unwrap(),
        "200000 100000\n"
    );
    assert_eq!(
        fs::read_to_string(job_dir.join("cgroup.procs")).unwrap(),
        "42424\n"
    );

    hook.on_exit_committed(job_id, 1, epoch);
    assert_eq!(hook.active_count(), 0);
    assert_eq!(hook.job_dir_for(job_id, 1, epoch), None);
    assert_eq!(
        fs::read_to_string(job_dir.join("cgroup.kill")).unwrap(),
        "1\n"
    );

    // Idempotent second call must not panic or fail.
    hook.on_exit_committed(job_id, 1, epoch);

    // Clean up mock regular files and verify `remove_dir` removes an empty cgroup dir
    // (as happens on real Linux cgroupfs where virtual files don't block rmdir).
    for f in [
        "pids.max",
        "memory.max",
        "cpu.max",
        "cgroup.procs",
        "cgroup.kill",
    ] {
        let _ = fs::remove_file(job_dir.join(f));
    }
    fs::remove_dir(&job_dir).expect("empty job dir removable");
    assert!(!job_dir.exists());

    // Verify partial controller delegation (only `pids` enabled): memory.max and cpu.max
    // must NOT be written.
    let partial_root = tmp.0.join("cg-partial");
    fs::create_dir_all(&partial_root).unwrap();
    fs::write(partial_root.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
    fs::write(partial_root.join("cgroup.subtree_control"), "pids\n").unwrap();
    let partial_hook = CgroupV2Hook::open(
        &partial_root,
        CgroupPolicy {
            pids_max_override: Some(16),
            kill_drain_timeout: Duration::from_millis(5),
            ..CgroupPolicy::default()
        },
    )
    .unwrap();
    assert!(partial_hook.controllers().pids);
    assert!(!partial_hook.controllers().memory);
    assert!(!partial_hook.controllers().cpu);

    partial_hook.after_spawn(&ctx).unwrap();
    let partial_job_dir = partial_root.join("job-2-11-1-3");
    assert_eq!(
        fs::read_to_string(partial_job_dir.join("pids.max")).unwrap(),
        "16\n"
    );
    assert!(!partial_job_dir.join("memory.max").exists());
    assert!(!partial_job_dir.join("cpu.max").exists());
    assert_eq!(
        fs::read_to_string(partial_job_dir.join("cgroup.procs")).unwrap(),
        "42424\n"
    );
}

#[test]
fn worker_startup_rejects_unusable_explicit_cgroup_root_and_accepts_valid_mock_root() {
    let tmp = TempDir::new("rvisor-cgroup-worker");
    let marker_dir = tmp.0.join("markers");
    fs::create_dir_all(&marker_dir).unwrap();
    let launcher = write_warden_launcher(&tmp.0, "exit_clean", &marker_dir);

    // 1. Nonexistent --cgroup-root fails immediately at startup.
    let missing_cfg = make_worker_config(
        "127.0.0.1:1".parse().unwrap(),
        &tmp.0.join("missing"),
        launcher.clone(),
        0,
    )
    .with_cgroup_root(tmp.0.join("does-not-exist"));
    let err = rvisor_worker::worker::run(missing_cfg).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotFound);

    // 2. Plain directory missing cgroup.controllers/cgroup.procs fails immediately.
    let plain_dir = tmp.0.join("plain");
    fs::create_dir_all(&plain_dir).unwrap();
    let plain_cfg = make_worker_config(
        "127.0.0.1:1".parse().unwrap(),
        &tmp.0.join("plain-work"),
        launcher.clone(),
        0,
    )
    .with_cgroup_root(&plain_dir);
    let err = rvisor_worker::worker::run(plain_cfg).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);

    // 2b. Directory with empty `cgroup.subtree_control` (no `pids` controller enabled)
    //     must fail explicit `--cgroup-root` startup cleanly.
    let empty_sub_dir = tmp.0.join("empty-subtree");
    fs::create_dir_all(&empty_sub_dir).unwrap();
    fs::write(
        empty_sub_dir.join("cgroup.controllers"),
        "cpu memory pids\n",
    )
    .unwrap();
    fs::write(empty_sub_dir.join("cgroup.subtree_control"), "").unwrap();
    fs::write(empty_sub_dir.join("cgroup.procs"), "").unwrap();
    let empty_sub_cfg = make_worker_config(
        "127.0.0.1:1".parse().unwrap(),
        &tmp.0.join("empty-sub-work"),
        launcher.clone(),
        0,
    )
    .with_cgroup_root(&empty_sub_dir);
    let err = rvisor_worker::worker::run(empty_sub_cfg).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    assert!(
        err.to_string().contains("pids"),
        "expected error to mention missing pids controller: {err}"
    );

    // 3. Valid mock cgroup root wired via `with_cgroup_root` into a real worker run.
    let mock_cg = tmp.0.join("mock-cg");
    fs::create_dir_all(&mock_cg).unwrap();
    fs::write(mock_cg.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
    fs::write(mock_cg.join("cgroup.subtree_control"), "cpu memory pids\n").unwrap();
    fs::write(mock_cg.join("cgroup.procs"), "").unwrap();

    let cp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = make_worker_config(
        cp_listener.local_addr().unwrap(),
        &tmp.0.join("valid-work"),
        launcher,
        0,
    )
    .with_cgroup_root(&mock_cg);

    let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));
    let mut cp = accept_and_join(&cp_listener);

    let job_id = JobId::new(6, 606);
    send_worker_msg(
        &mut cp,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_spawn_item(job_id, 13, 4)],
        }),
        60,
    );
    let outcome = wait_for_ready_or_fail(&mut cp, job_id);
    assert!(matches!(outcome, ReadyOutcome::Ready { .. }));
    let _ = wait_for_exit_report(&mut cp, job_id);

    let job_dir = mock_cg.join("job-6-606-1-4");
    assert!(wait_until(Duration::from_secs(2), || {
        fs::read_to_string(job_dir.join("cgroup.kill")).is_ok_and(|s| s == "1\n")
    }));

    assert_eq!(
        fs::read_to_string(job_dir.join("pids.max")).unwrap(),
        "192\n"
    );
    assert_eq!(
        fs::read_to_string(job_dir.join("memory.max")).unwrap(),
        format!("{}\n", 128u64 * 1024 * 1024)
    );
    assert_eq!(
        fs::read_to_string(job_dir.join("cpu.max")).unwrap(),
        "150000 100000\n"
    );
    let procs_pid: u32 = fs::read_to_string(job_dir.join("cgroup.procs"))
        .unwrap()
        .trim()
        .parse()
        .expect("numeric pid in cgroup.procs");
    assert!(procs_pid > 0);
    assert_eq!(
        fs::read_to_string(job_dir.join("cgroup.kill")).unwrap(),
        "1\n"
    );

    drop(cp);
    worker.join().unwrap().unwrap();
}

#[test]
fn live_linux_cgroup_v2_pids_max_caps_fork_bomb_and_cgroup_kill_reaps_all() {
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("SKIP: live Linux cgroup v2 test requires Linux");
        return;
    }

    #[cfg(target_os = "linux")]
    {
        use std::path::PathBuf;
        use std::process::{Command, Stdio};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use rvisor_worker::detect_delegated_cgroup_root;

        let root_candidate = std::env::var_os("RVISOR_TEST_CGROUP_ROOT")
            .map(PathBuf::from)
            .or_else(detect_delegated_cgroup_root);

        let Some(delegated_root) = root_candidate else {
            eprintln!(
                "SKIP: no writable delegated cgroup v2 subtree available on this host \
                 (set RVISOR_TEST_CGROUP_ROOT to run live cgroup v2 test)"
            );
            return;
        };

        let policy = CgroupPolicy {
            pids_max_override: Some(6),
            kill_drain_timeout: Duration::from_secs(2),
            ..CgroupPolicy::default()
        };
        let hook = match CgroupV2Hook::open(&delegated_root, policy) {
            Ok(h) if h.controllers().pids => h,
            Ok(_) => {
                eprintln!(
                    "SKIP: delegated cgroup `{}` does not have `pids` enabled in subtree_control",
                    delegated_root.display()
                );
                return;
            }
            Err(err) => {
                eprintln!(
                    "SKIP: delegated cgroup `{}` is not usable: {err}",
                    delegated_root.display()
                );
                return;
            }
        };

        static LIVE_SEQ: AtomicUsize = AtomicUsize::new(1);
        let seq = LIVE_SEQ.fetch_add(1, Ordering::Relaxed) as u64;
        let job_id = JobId::new(9, seq);
        let epoch = PlacementEpoch(1);

        struct LiveGuard {
            child: Option<std::process::Child>,
            hook: Arc<CgroupV2Hook>,
            job_id: JobId,
            attempt: u32,
            epoch: PlacementEpoch,
        }
        impl Drop for LiveGuard {
            fn drop(&mut self) {
                self.hook
                    .on_exit_committed(self.job_id, self.attempt, self.epoch);
                if let Some(mut c) = self.child.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
        }

        let hook = Arc::new(hook);
        let child = Command::new("/bin/sh")
            .arg("-c")
            .arg(
                "sleep 0.1; \
                 i=0; \
                 while [ $i -lt 25 ]; do \
                   sleep 30 & \
                   i=$((i + 1)); \
                 done; \
                 sleep 30",
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn fork-bomb test shell");
        let pid = child.id();
        let mut guard = LiveGuard {
            child: Some(child),
            hook: Arc::clone(&hook),
            job_id,
            attempt: 1,
            epoch,
        };

        let ctx = JobSpawnContext {
            job_id,
            tenant_id: 1,
            attempt: Attempt(1),
            epoch,
            pid,
            uid: 0,
            cpu_millis: 1000,
            memory_mib: 64,
            runtime: JobRuntime::Rvisor,
            is_prestarted_pool: false,
        };

        hook.after_spawn(&ctx)
            .expect("move child into live cgroup v2");
        let job_dir = hook.job_dir_for(job_id, 1, epoch).expect("tracked job dir");

        // Give the fork-bomb loop time to hit pids.max.
        thread::sleep(Duration::from_millis(400));
        let pids_current: u32 = fs::read_to_string(job_dir.join("pids.current"))
            .expect("read pids.current")
            .trim()
            .parse()
            .expect("parse pids.current");
        assert!(
            pids_current <= 6,
            "pids.max=6 must cap fork bomb, observed pids.current={pids_current}"
        );

        // Tear down via on_exit_committed -> cgroup.kill -> remove_dir.
        hook.on_exit_committed(job_id, 1, epoch);
        if let Some(mut c) = guard.child.take() {
            let _ = c.wait();
        }

        assert!(
            !job_dir.exists(),
            "live cgroup v2 directory `{}` must be removed after cgroup.kill",
            job_dir.display()
        );
    }
}

#[test]
fn cgroup_v2_hook_on_exit_committed_prevents_aba_across_epochs_and_attempts() {
    let tmp = TempDir::new("rvisor-cgroup-aba");
    let root = tmp.0.join("cg-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
    fs::write(root.join("cgroup.subtree_control"), "cpu memory pids\n").unwrap();
    fs::write(root.join("cgroup.procs"), "").unwrap();

    let hook = CgroupV2Hook::open(
        &root,
        CgroupPolicy {
            pids_max_override: Some(32),
            kill_drain_timeout: Duration::from_millis(5),
            ..CgroupPolicy::default()
        },
    )
    .unwrap();

    let job_id = JobId::new(7, 707);
    let mk_ctx = |attempt: u32, epoch: u64, pid: u32| JobSpawnContext {
        job_id,
        tenant_id: 1,
        attempt: Attempt(attempt),
        epoch: PlacementEpoch(epoch),
        pid,
        uid: 1000,
        cpu_millis: 1000,
        memory_mib: 64,
        runtime: JobRuntime::Rvisor,
        is_prestarted_pool: false,
    };

    hook.after_spawn(&mk_ctx(1, 1, 1001)).unwrap();
    hook.after_spawn(&mk_ctx(1, 2, 1002)).unwrap();
    hook.after_spawn(&mk_ctx(2, 1, 1003)).unwrap();
    assert_eq!(hook.active_count(), 3);

    let dir_a1_e1 = root.join(job_cgroup_dir_name(job_id, 1, PlacementEpoch(1)));
    let dir_a1_e2 = root.join(job_cgroup_dir_name(job_id, 1, PlacementEpoch(2)));
    let dir_a2_e1 = root.join(job_cgroup_dir_name(job_id, 2, PlacementEpoch(1)));
    assert!(dir_a1_e1.is_dir());
    assert!(dir_a1_e2.is_dir());
    assert!(dir_a2_e1.is_dir());

    // Delayed exit for (attempt=1, epoch=1) MUST NOT touch (attempt=1, epoch=2) or (attempt=2, epoch=1).
    hook.on_exit_committed(job_id, 1, PlacementEpoch(1));
    assert_eq!(hook.active_count(), 2);
    assert_eq!(hook.job_dir_for(job_id, 1, PlacementEpoch(1)), None);
    assert_eq!(
        hook.job_dir_for(job_id, 1, PlacementEpoch(2)),
        Some(dir_a1_e2.clone())
    );
    assert_eq!(
        hook.job_dir_for(job_id, 2, PlacementEpoch(1)),
        Some(dir_a2_e1.clone())
    );
    assert_eq!(
        fs::read_to_string(dir_a1_e1.join("cgroup.kill")).unwrap(),
        "1\n"
    );
    assert!(
        !dir_a1_e2.join("cgroup.kill").exists(),
        "newer epoch placement must not be killed by older epoch teardown"
    );
    assert!(
        !dir_a2_e1.join("cgroup.kill").exists(),
        "newer attempt placement must not be killed by older attempt teardown"
    );

    // Even a repeated/untracked call for (1, PlacementEpoch(1)) must not scan or touch siblings.
    hook.on_exit_committed(job_id, 1, PlacementEpoch(1));
    assert!(!dir_a1_e2.join("cgroup.kill").exists());
    assert!(!dir_a2_e1.join("cgroup.kill").exists());
    assert_eq!(hook.active_count(), 2);
}

#[test]
fn nested_warden_guest_cgroup_layout_limits_pid_placement_and_teardown() {
    let tmp = TempDir::new("rvisor-cgroup-nested");
    let root = tmp.0.join("cg-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
    fs::write(root.join("cgroup.subtree_control"), "cpu memory pids\n").unwrap();
    fs::write(root.join("cgroup.procs"), "").unwrap();

    let default_policy = CgroupPolicy::default();
    assert!(!default_policy.nested_warden_guest);
    assert_eq!(
        default_policy.warden_memory_reserve_mib,
        DEFAULT_WARDEN_MEMORY_RESERVE_MIB
    );

    let policy = CgroupPolicy {
        kill_drain_timeout: Duration::from_millis(5),
        ..CgroupPolicy::default()
    }
    .with_nested_warden_guest(true);
    assert!(policy.nested_warden_guest);
    assert_eq!(policy.warden_memory_reserve_mib, 64);

    let hook = CgroupV2Hook::open(&root, policy).expect("open nested mock cgroup root");
    let job_id = JobId::new(4, 21);
    let epoch = PlacementEpoch(2);
    let ctx = JobSpawnContext {
        job_id,
        tenant_id: 99,
        attempt: Attempt(1),
        epoch,
        pid: 51515,
        uid: 1000,
        cpu_millis: 2000,
        memory_mib: 256,
        runtime: JobRuntime::Rvisor,
        is_prestarted_pool: false,
    };

    hook.after_spawn(&ctx).expect("after_spawn nested");
    let job_dir = root.join(job_cgroup_dir_name(job_id, 1, epoch));
    let warden_dir = job_dir.join("warden");
    let guest_dir = job_dir.join("guest");

    assert!(job_dir.is_dir());
    assert!(warden_dir.is_dir());
    assert!(guest_dir.is_dir());
    assert_eq!(hook.job_dir_for(job_id, 1, epoch), Some(job_dir.clone()));
    assert_eq!(
        hook.guest_cgroup_path(job_id, 1, epoch),
        Some(guest_dir.clone())
    );

    // Parent aggregate limits and subtree_control.
    assert_eq!(
        fs::read_to_string(job_dir.join("pids.max")).unwrap(),
        "256\n"
    );
    assert_eq!(
        fs::read_to_string(job_dir.join("cpu.max")).unwrap(),
        "200000 100000\n"
    );
    assert_eq!(
        fs::read_to_string(job_dir.join("memory.max")).unwrap(),
        format!("{}\n", (256u64 + 64u64) * 1024 * 1024)
    );
    let subtree = fs::read_to_string(job_dir.join("cgroup.subtree_control")).unwrap();
    assert!(subtree.contains("+pids"));
    assert!(subtree.contains("+memory"));
    assert!(subtree.contains("+cpu"));

    // Separate warden and guest memory.max limits, and PID placed in warden/cgroup.procs.
    assert_eq!(
        fs::read_to_string(warden_dir.join("memory.max")).unwrap(),
        format!("{}\n", 64u64 * 1024 * 1024)
    );
    assert_eq!(
        fs::read_to_string(guest_dir.join("memory.max")).unwrap(),
        format!("{}\n", 256u64 * 1024 * 1024)
    );
    assert_eq!(
        fs::read_to_string(warden_dir.join("cgroup.procs")).unwrap(),
        "51515\n"
    );
    assert!(!job_dir.join("cgroup.procs").exists());
    assert!(!guest_dir.join("cgroup.procs").exists());

    // Only a warden has a guest to put in a cgroup of its own: bare and vivid jobs stay
    // flat even when nested_warden_guest is enabled.
    for (sequence, runtime) in [(22, JobRuntime::Bare), (23, JobRuntime::Vivid)] {
        let flat_job_id = JobId::new(4, sequence);
        let flat_ctx = JobSpawnContext {
            job_id: flat_job_id,
            tenant_id: 99,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            pid: 61616,
            uid: 1000,
            cpu_millis: 1000,
            memory_mib: 128,
            runtime,
            is_prestarted_pool: false,
        };
        hook.after_spawn(&flat_ctx).expect("after_spawn flat");
        let flat_dir = root.join(job_cgroup_dir_name(flat_job_id, 1, PlacementEpoch(1)));
        assert!(!flat_dir.join("warden").exists(), "{runtime:?}");
        assert!(!flat_dir.join("guest").exists(), "{runtime:?}");
        assert_eq!(
            hook.guest_cgroup_path(flat_job_id, 1, PlacementEpoch(1)),
            Some(flat_dir.clone())
        );
        assert_eq!(
            fs::read_to_string(flat_dir.join("cgroup.procs")).unwrap(),
            "61616\n"
        );
        assert_eq!(
            hook.existing_guest_cgroup_path(flat_job_id, 1, PlacementEpoch(1)),
            Some(flat_dir)
        );
        hook.on_exit_committed(flat_job_id, 1, PlacementEpoch(1));
    }

    // Teardown writes cgroup.kill and removes child sub-cgroups then parent.
    hook.on_exit_committed(job_id, 1, epoch);
    assert_eq!(hook.active_count(), 0);
    assert_eq!(hook.guest_cgroup_path(job_id, 1, epoch), None);
    assert_eq!(
        fs::read_to_string(job_dir.join("cgroup.kill")).unwrap(),
        "1\n"
    );

    // Clear synthetic regular files in child dirs (simulating virtual cgroupfs files)
    // and verify on_exit_committed removes guest and warden subdirs cleanly.
    let _ = fs::remove_file(guest_dir.join("memory.max"));
    let _ = fs::remove_file(warden_dir.join("memory.max"));
    let _ = fs::remove_file(warden_dir.join("cgroup.procs"));
    hook.on_exit_committed(job_id, 1, epoch);
    assert!(!guest_dir.exists(), "guest sub-cgroup must be removed");
    assert!(!warden_dir.exists(), "warden sub-cgroup must be removed");

    // Clear synthetic regular files in parent job_dir and remove it.
    for f in [
        "pids.max",
        "cpu.max",
        "memory.max",
        "cgroup.subtree_control",
        "cgroup.kill",
    ] {
        let _ = fs::remove_file(job_dir.join(f));
    }
    fs::remove_dir(&job_dir).expect("parent job_dir removable once children are gone");
    assert!(!job_dir.exists());
}
