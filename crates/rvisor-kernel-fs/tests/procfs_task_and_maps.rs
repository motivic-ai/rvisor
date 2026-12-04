//! ProcFs task directory, clock rebase, task states, `/proc/<pid>/maps` deduplication,
//! socket fd symlinks, and static PID attr-node O(1) bounds.

#![forbid(unsafe_code)]

mod extentfs_proc_common;

use core::sync::atomic::Ordering;
use extentfs_proc_common::TestEnv;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::Prot;
use rvisor_kernel_fs::{
    FdTable, MountFlags, OpenFlags, ProcFsConfig, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG, with_proc_tgid,
};
use rvisor_kernel_table::{DeferredList, Handle, held_lock_count};
use rvisor_kernel_task::{ExitStatus, ForkOptions, TaskHandleSet, ThreadCloneOptions, WNOHANG};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn audit_4_procfs_static_pid_attr_nodes_bounded_o1() {
    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o555)
        .unwrap();

    let init = env
        .tasks
        .spawn_init_process(&env.thread, TaskHandleSet::default())
        .unwrap();
    let procfs = env
        .vfs
        .mount_procfs(
            &env.thread,
            env.fs_ctx,
            b"/proc",
            ProcFsConfig {
                max_cached_dentries: 48,
                ..ProcFsConfig::default()
            },
        )
        .unwrap();

    let baseline_attr_nodes = env.vfs.attr_store().active_node_count();

    let mut deferred = DeferredList::new();
    for _ in 0..40 {
        let child = env
            .tasks
            .fork_process(&init.owner, ForkOptions::default(), &env.thread)
            .unwrap();
        let pid = child.tgid;
        for file in [
            "stat",
            "status",
            "comm",
            "cmdline",
            "maps",
            "limits",
            "mounts",
            "cgroup",
            "oom_score_adj",
        ] {
            let path = format!("/proc/{pid}/{file}");
            let _ = env.read_to_string(path.as_bytes()).unwrap();
        }
        env.write_all(format!("/proc/{pid}/comm").as_bytes(), b"worker\n")
            .unwrap();
        assert_eq!(
            env.read_to_string(format!("/proc/{pid}/comm").as_bytes())
                .unwrap(),
            "worker\n"
        );
        env.write_all(format!("/proc/{pid}/oom_score_adj").as_bytes(), b"42\n")
            .unwrap();
        assert_eq!(
            env.read_to_string(format!("/proc/{pid}/oom_score_adj").as_bytes())
                .unwrap(),
            "42\n"
        );

        let _ = env
            .tasks
            .exit_task_with_status(child.owner, ExitStatus::Normal(0), &env.thread);
        let _ = env
            .tasks
            .wait_for_child(
                &init.owner,
                pid as i32,
                WNOHANG,
                &mut env.thread,
                &mut deferred,
            )
            .unwrap();
    }

    procfs.reclaim_stale(&mut env.thread);
    assert_eq!(
        env.vfs.attr_store().active_node_count(),
        baseline_attr_nodes,
        "AttrFileStore node count must remain strictly O(1) across process churn"
    );
    assert_eq!(held_lock_count(), 0);
}
#[test]
fn procfs_task_dir_comm_stat_status_libcuda_open_creat_trunc_and_thread_exit() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o755)
        .unwrap();
    let _procfs = env
        .vfs
        .mount_procfs(&env.thread, env.fs_ctx, b"/proc", ProcFsConfig::default())
        .unwrap();

    // Create main process (PID 1, TID 1), a worker thread in the same thread group (TID 2),
    // and a separate process (PID 3, TID 3).
    let init = env
        .tasks
        .spawn_init_process(&env.thread, TaskHandleSet::default())
        .unwrap();
    let pid1 = init.tid;
    assert_eq!(pid1, 1);
    env.tasks.set_comm(init.task, b"cuda_host");

    let worker = env
        .tasks
        .clone_thread_with_options(&init.owner, ThreadCloneOptions::default(), &env.thread)
        .unwrap();
    let tid2 = worker.tid;
    assert_eq!(tid2, 2);

    let other = env
        .tasks
        .fork_process(&init.owner, ForkOptions::default(), &env.thread)
        .unwrap();
    let pid3 = other.tid;
    assert_eq!(pid3, 3);
    env.tasks.set_comm(other.task, b"other_proc");

    with_proc_tgid(pid1, || {
        // Initial worker comm was inherited from parent by `clone_thread`.
        assert_eq!(
            env.read_to_string(b"/proc/self/task/2/comm").unwrap(),
            "cuda_host\n"
        );

        // `stat` and `fstat` on `/proc/self/task`, `/proc/self/task/<tid>`, and `.../comm`.
        let st_task_dir = env
            .vfs
            .stat(&env.thread, env.fs_ctx, b"/proc/self/task")
            .unwrap();
        assert_eq!(st_task_dir.mode & S_IFMT, S_IFDIR);
        let st_tid_dir = env
            .vfs
            .stat(&env.thread, env.fs_ctx, b"/proc/self/task/2")
            .unwrap();
        assert_eq!(st_tid_dir.mode & S_IFMT, S_IFDIR);
        let st_comm = env
            .vfs
            .stat(&env.thread, env.fs_ctx, b"/proc/self/task/2/comm")
            .unwrap();
        assert_eq!(st_comm.mode & S_IFMT, S_IFREG);

        // Exact `libcuda.so` open flags: `O_WRONLY | O_CREAT | O_TRUNC`, mode 0666.
        let fd = env
            .vfs
            .open(
                &env.thread,
                env.fs_ctx,
                &env.fds,
                b"/proc/self/task/2/comm",
                OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::TRUNC,
                0o666,
            )
            .unwrap();
        let fst_comm = env.vfs.fstat(&env.thread, &env.fds, fd).unwrap();
        assert_eq!(fst_comm.mode & S_IFMT, S_IFREG);
        let written = env
            .vfs
            .write(&env.thread, &env.fds, fd, b"cuda00001400006")
            .unwrap();
        assert_eq!(written, 15);
        env.vfs.close(&env.thread, &env.fds, fd).unwrap();

        // Reading via `/proc/self/task/2/comm` and `/proc/1/task/2/comm` reflects the new name,
        // while the main thread's `comm` is untouched.
        assert_eq!(
            env.read_to_string(b"/proc/self/task/2/comm").unwrap(),
            "cuda00001400006\n"
        );
        assert_eq!(
            env.read_to_string(b"/proc/1/task/2/comm").unwrap(),
            "cuda00001400006\n"
        );
        assert_eq!(
            env.read_to_string(b"/proc/self/comm").unwrap(),
            "cuda_host\n"
        );
        assert_eq!(
            env.read_to_string(b"/proc/self/task/1/comm").unwrap(),
            "cuda_host\n"
        );
        let raw_comm = env.tasks.comm(worker.task);
        assert_eq!(&raw_comm[..15], b"cuda00001400006");
        assert_eq!(raw_comm[15], 0);

        // Truncation of >15-byte names and stripping of trailing `\n`, plus `O_RDWR`.
        let rw_fd = env
            .vfs
            .open(
                &env.thread,
                env.fs_ctx,
                &env.fds,
                b"/proc/self/task/2/comm",
                OpenFlags::RDWR,
                0,
            )
            .unwrap();
        env.vfs
            .write(&env.thread, &env.fds, rw_fd, b"0123456789abcdef_overflow\n")
            .unwrap();
        assert_eq!(
            env.read_to_string(b"/proc/self/task/2/comm").unwrap(),
            "0123456789abcde\n"
        );
        env.vfs
            .write(&env.thread, &env.fds, rw_fd, b"short_name\n")
            .unwrap();
        assert_eq!(
            env.read_to_string(b"/proc/self/task/2/comm").unwrap(),
            "short_name\n"
        );

        // `/proc/self/task/2/stat` and `/proc/self/task/2/status` report TID 2 and its comm.
        let stat_line = env.read_to_string(b"/proc/self/task/2/stat").unwrap();
        assert!(stat_line.starts_with("2 (short_name) "));
        let status = env.read_to_string(b"/proc/self/task/2/status").unwrap();
        assert!(status.contains("Name:\tshort_name\n"));
        assert!(status.contains("Tgid:\t1\n"));
        assert!(status.contains("Pid:\t2\n"));

        // `readdir` on `/proc/self/task` lists live TIDs [1, 2]; `/proc/self/task/2` lists
        // `comm`, `stat`, `status`.
        let task_entries = env.readdir_names(b"/proc/self/task").unwrap();
        assert!(task_entries.contains(&"1".to_string()));
        assert!(task_entries.contains(&"2".to_string()));
        assert!(!task_entries.contains(&"3".to_string()));

        let tid_entries = env.readdir_names(b"/proc/self/task/2").unwrap();
        assert!(tid_entries.contains(&"comm".to_string()));
        assert!(tid_entries.contains(&"stat".to_string()));
        assert!(tid_entries.contains(&"status".to_string()));

        // Nonexistent TID and TID from another process MUST return `ENOENT`, and
        // `O_CREAT` on a non-existent file under an existing TID dir returns `EACCES`.
        assert_eq!(
            env.vfs
                .open(
                    &env.thread,
                    env.fs_ctx,
                    &env.fds,
                    b"/proc/self/task/999/comm",
                    OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::TRUNC,
                    0o666,
                )
                .unwrap_err(),
            Errno::ENOENT
        );
        assert_eq!(
            env.vfs
                .open(
                    &env.thread,
                    env.fs_ctx,
                    &env.fds,
                    b"/proc/self/task/2/nonexistent",
                    OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::TRUNC,
                    0o666,
                )
                .unwrap_err(),
            Errno::EACCES
        );
        assert_eq!(
            env.vfs
                .open(
                    &env.thread,
                    env.fs_ctx,
                    &env.fds,
                    b"/proc/self/task/3/comm",
                    OpenFlags::RDONLY,
                    0,
                )
                .unwrap_err(),
            Errno::ENOENT
        );
        assert_eq!(
            env.vfs
                .stat(&env.thread, env.fs_ctx, b"/proc/1/task/3")
                .unwrap_err(),
            Errno::ENOENT
        );

        // Same-thread-group write via explicit `/proc/1/task/2/comm` succeeds.
        env.write_all(b"/proc/1/task/2/comm", b"same_tg_ok\n")
            .unwrap();
        assert_eq!(
            env.read_to_string(b"/proc/1/task/2/comm").unwrap(),
            "same_tg_ok\n"
        );
        assert_eq!(
            env.read_to_string(b"/proc/self/task/2/comm").unwrap(),
            "same_tg_ok\n"
        );

        // Cross-process `comm` writes MUST fail with `EINVAL` (Linux `comm_write`
        // `same_thread_group` check) and leave the target process's `comm` unchanged.
        assert_eq!(
            env.write_all(b"/proc/3/comm", b"hijacked\n").unwrap_err(),
            Errno::EINVAL
        );
        assert_eq!(
            env.write_all(b"/proc/3/task/3/comm", b"hijacked\n")
                .unwrap_err(),
            Errno::EINVAL
        );
        assert_eq!(env.read_to_string(b"/proc/3/comm").unwrap(), "other_proc\n");
        assert_eq!(
            env.read_to_string(b"/proc/3/task/3/comm").unwrap(),
            "other_proc\n"
        );

        // Switching to process 3: it can write its own `comm`, but cannot write
        // process 1's `/proc/1/comm` or `/proc/1/task/2/comm`.
        with_proc_tgid(pid3, || {
            env.write_all(b"/proc/3/task/3/comm", b"other_self\n")
                .unwrap();
            assert_eq!(
                env.read_to_string(b"/proc/3/task/3/comm").unwrap(),
                "other_self\n"
            );
            assert_eq!(env.read_to_string(b"/proc/3/comm").unwrap(), "other_self\n");
            assert_eq!(
                env.write_all(b"/proc/1/comm", b"hijack1\n").unwrap_err(),
                Errno::EINVAL
            );
            assert_eq!(
                env.write_all(b"/proc/1/task/2/comm", b"hijack2\n")
                    .unwrap_err(),
                Errno::EINVAL
            );
            assert_eq!(env.read_to_string(b"/proc/1/comm").unwrap(), "cuda_host\n");
            assert_eq!(
                env.read_to_string(b"/proc/1/task/2/comm").unwrap(),
                "same_tg_ok\n"
            );
        });

        // Exit worker thread TID 2: it disappears from `/proc/self/task`, lookups return
        // `ENOENT`, and the already-open FD returns `ESRCH`.
        assert!(!env.tasks.exit_task(worker.owner, 0, &env.thread));
        let task_entries_after = env.readdir_names(b"/proc/self/task").unwrap();
        assert!(task_entries_after.contains(&"1".to_string()));
        assert!(!task_entries_after.contains(&"2".to_string()));
        assert_eq!(
            env.vfs
                .stat(&env.thread, env.fs_ctx, b"/proc/self/task/2")
                .unwrap_err(),
            Errno::ENOENT
        );
        assert_eq!(
            env.vfs
                .open(
                    &env.thread,
                    env.fs_ctx,
                    &env.fds,
                    b"/proc/self/task/2/comm",
                    OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::TRUNC,
                    0o666,
                )
                .unwrap_err(),
            Errno::ENOENT
        );
        let mut buf = [0u8; 32];
        assert_eq!(
            env.vfs
                .read(&env.thread, &env.fds, rw_fd, &mut buf)
                .unwrap_err(),
            Errno::ESRCH
        );
        assert_eq!(
            env.vfs
                .write(&env.thread, &env.fds, rw_fd, b"dead")
                .unwrap_err(),
            Errno::ESRCH
        );
        env.vfs.close(&env.thread, &env.fds, rw_fd).unwrap();
    });

    assert!(env.tasks.exit_task(other.owner, 0, &env.thread));
    assert!(env.tasks.exit_task(init.owner, 0, &env.thread));
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn proc_uptime_and_stat_reflect_clock_rebase() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o755)
        .unwrap();
    let _proc = env
        .vfs
        .mount_procfs(&env.thread, env.fs_ctx, b"/proc", ProcFsConfig::default())
        .unwrap();

    let parse_uptime = |s: &str| -> f64 { s.split_whitespace().next().unwrap().parse().unwrap() };
    let parse_btime = |s: &str| -> u64 {
        s.lines()
            .find_map(|l| l.strip_prefix("btime "))
            .expect("btime line")
            .trim()
            .parse()
            .unwrap()
    };

    let up_before = parse_uptime(&env.read_to_string(b"/proc/uptime").unwrap());
    let btime_before = parse_btime(&env.read_to_string(b"/proc/stat").unwrap());

    // Shift boottime by +500s and realtime by +1000s (so realtime - boottime shifts by +500s).
    env.tasks
        .clock_rebase()
        .set_offsets(rvisor_kernel_task::ClockOffsets {
            monotonic_offset_ns: 100_000_000_000,
            boottime_offset_ns: 500_000_000_000,
            realtime_offset_ns: 1_000_000_000_000,
        });

    let up_after = parse_uptime(&env.read_to_string(b"/proc/uptime").unwrap());
    let btime_after = parse_btime(&env.read_to_string(b"/proc/stat").unwrap());

    assert!(
        up_after >= up_before + 499.0 && up_after <= up_before + 505.0,
        "/proc/uptime must reflect rebased CLOCK_BOOTTIME: {up_before} -> {up_after}"
    );
    assert!(
        btime_after >= btime_before + 498 && btime_after <= btime_before + 502,
        "/proc/stat btime must reflect rebased CLOCK_REALTIME - CLOCK_BOOTTIME: {btime_before} -> {btime_after}"
    );

    // Shifting boottime and realtime by the exact same delta keeps btime invariant.
    env.tasks
        .clock_rebase()
        .set_offsets(rvisor_kernel_task::ClockOffsets {
            monotonic_offset_ns: 300_000_000_000,
            boottime_offset_ns: 700_000_000_000,
            realtime_offset_ns: 1_200_000_000_000,
        });
    let btime_same = parse_btime(&env.read_to_string(b"/proc/stat").unwrap());
    assert!(
        btime_same.abs_diff(btime_after) <= 1,
        "btime must stay invariant when realtime and boottime shift equally: {btime_after} -> {btime_same}"
    );
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn proc_task_stat_and_status_reflect_running_sleeping_stopped_and_zombie() {
    use rvisor_kernel_abi::signal::{SIGCONT, SIGSTOP, SigInfo};
    use rvisor_kernel_task::WaitKind;

    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o755)
        .unwrap();
    let _proc = env
        .vfs
        .mount_procfs(&env.thread, env.fs_ctx, b"/proc", ProcFsConfig::default())
        .unwrap();

    let parse_stat_state = |s: &str| -> char {
        let after_comm = s.rsplit_once(") ").expect("stat comm").1;
        after_comm.chars().next().expect("state char")
    };
    let parse_status_state = |s: &str| -> String {
        s.lines()
            .find_map(|l| l.strip_prefix("State:\t"))
            .expect("State line")
            .to_string()
    };

    let init = env
        .tasks
        .spawn_init_process(&env.thread, TaskHandleSet::default())
        .unwrap();
    let sibling = env
        .tasks
        .clone_thread_with_options(&init.owner, ThreadCloneOptions::default(), &env.thread)
        .unwrap();
    let child = env
        .tasks
        .fork_process(&init.owner, ForkOptions::default(), &env.thread)
        .unwrap();

    let init_stat = format!("/proc/{}/stat", init.tid);
    let init_status = format!("/proc/{}/status", init.tid);
    let sib_stat = format!("/proc/{}/task/{}/stat", init.tid, sibling.tid);
    let sib_status = format!("/proc/{}/task/{}/status", init.tid, sibling.tid);
    let child_stat = format!("/proc/{}/stat", child.tid);
    let child_status = format!("/proc/{}/status", child.tid);

    // 1. Running ('R') for both leader and sibling.
    assert_eq!(
        parse_stat_state(&env.read_to_string(init_stat.as_bytes()).unwrap()),
        'R'
    );
    assert_eq!(
        parse_status_state(&env.read_to_string(init_status.as_bytes()).unwrap()),
        "R (running)"
    );
    assert_eq!(
        parse_stat_state(&env.read_to_string(sib_stat.as_bytes()).unwrap()),
        'R'
    );
    assert_eq!(
        parse_status_state(&env.read_to_string(sib_status.as_bytes()).unwrap()),
        "R (running)"
    );

    // 2. Sibling enters interruptible wait -> sibling shows 'S' while leader remains 'R'.
    let tasks_for_sib = Arc::clone(&env.tasks);
    let quiescence_for_sib = Arc::clone(&env.quiescence);
    let sib_handle = sibling.task;
    let sib_owner = sibling.owner;
    let sib_join = thread::spawn(move || {
        let mut t = quiescence_for_sib.register();
        let ticket = tasks_for_sib.prepare_wait(sib_handle);
        let _ = tasks_for_sib.wait_with_ticket(
            &sib_owner,
            &mut t,
            ticket,
            WaitKind::Interruptible,
            None,
        );
        (sib_owner, t)
    });

    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while !env.tasks.waiters().is_in_interruptible_wait(sib_handle) {
        assert!(
            Instant::now() < wait_deadline,
            "sibling did not enter interruptible wait"
        );
        thread::yield_now();
    }

    assert_eq!(
        parse_stat_state(&env.read_to_string(sib_stat.as_bytes()).unwrap()),
        'S'
    );
    assert_eq!(
        parse_status_state(&env.read_to_string(sib_status.as_bytes()).unwrap()),
        "S (sleeping)"
    );
    assert_eq!(
        parse_stat_state(&env.read_to_string(init_stat.as_bytes()).unwrap()),
        'R'
    );
    assert_eq!(
        parse_status_state(&env.read_to_string(init_status.as_bytes()).unwrap()),
        "R (running)"
    );

    // Wake sibling -> transitions back to 'R'.
    assert!(env.tasks.waiters().wake_event(sib_handle));
    let (sib_owner, _sib_thread) = sib_join.join().unwrap();
    assert_eq!(
        parse_stat_state(&env.read_to_string(sib_stat.as_bytes()).unwrap()),
        'R'
    );
    assert_eq!(
        parse_status_state(&env.read_to_string(sib_status.as_bytes()).unwrap()),
        "R (running)"
    );

    // 3. Job-control stop ('T') takes precedence over 'R'/'S', and SIGCONT restores 'R'.
    env.tasks
        .notify_group_stopped(child.thread_group, SIGSTOP, &env.thread);
    assert_eq!(
        parse_stat_state(&env.read_to_string(child_stat.as_bytes()).unwrap()),
        'T'
    );
    assert_eq!(
        parse_status_state(&env.read_to_string(child_status.as_bytes()).unwrap()),
        "T (stopped)"
    );

    env.tasks
        .queue_group_signal(child.thread_group, SIGCONT, SigInfo::default(), &env.thread)
        .unwrap();
    assert_eq!(
        parse_stat_state(&env.read_to_string(child_stat.as_bytes()).unwrap()),
        'R'
    );
    assert_eq!(
        parse_status_state(&env.read_to_string(child_status.as_bytes()).unwrap()),
        "R (running)"
    );

    // 4. Exited unreaped child shows 'Z' (zombie).
    assert!(env.tasks.exit_task(child.owner, 0, &env.thread));
    assert_eq!(
        parse_stat_state(&env.read_to_string(child_stat.as_bytes()).unwrap()),
        'Z'
    );
    assert_eq!(
        parse_status_state(&env.read_to_string(child_status.as_bytes()).unwrap()),
        "Z (zombie)"
    );

    let mut deferred = DeferredList::new();
    let reaped = env
        .tasks
        .wait_for_child(
            &init.owner,
            child.tid as i32,
            WNOHANG,
            &mut env.thread,
            &mut deferred,
        )
        .unwrap();
    assert!(reaped.is_some());
    assert!(!env.tasks.exit_task(sib_owner, 0, &env.thread));
    assert!(env.tasks.exit_task(init.owner, 0, &env.thread));
    assert_eq!(held_lock_count(), 0);
}

// Keep `S_IFLNK` / `S_IFREG` verified in scope.
#[allow(dead_code)]
const _SANITY_MODES: (u32, u32) = (S_IFREG, S_IFLNK);

#[test]
fn proc_maps_deduplicates_deleted_fallback_lookups_per_origin() {
    use core::sync::atomic::AtomicUsize;
    use rvisor_kernel_core::kind::{AddressSpace, Dentry, Mount};
    use rvisor_kernel_fs::{
        BackingEntry, FileKind, Filesystem, FilesystemConfig, FsBacking, ProcMemory,
    };
    use rvisor_kernel_mm::{MappingFlags, MappingKind, NamedVmaInfo, VmaInfo, VmaOrigin};

    struct CountingBacking {
        lookups: Arc<AtomicUsize>,
    }

    impl FsBacking for CountingBacking {
        fn supports_lookup_miss(&self) -> bool {
            true
        }

        fn lookup(&self, _parent_ino: u64, name: &[u8]) -> Result<Option<BackingEntry>, Errno> {
            self.lookups.fetch_add(1, Ordering::Relaxed);
            if name == b"app.elf" {
                Ok(Some(BackingEntry {
                    ino: 42,
                    mode: S_IFREG | 0o755,
                    uid: 0,
                    gid: 0,
                    nlink: 1,
                    rdev: 0,
                    size: 4096,
                    file_kind: FileKind::REGULAR,
                    backend_id: 0,
                    symlink_target: None,
                }))
            } else {
                Ok(None)
            }
        }
    }

    struct FixedProcMem {
        vmas: Vec<NamedVmaInfo>,
    }

    impl ProcMemory for FixedProcMem {
        fn vmas(&self, _space: Handle<AddressSpace>) -> Vec<VmaInfo> {
            self.vmas.iter().map(|n| n.vma).collect()
        }

        fn named_vmas(&self, _space: Handle<AddressSpace>) -> Vec<NamedVmaInfo> {
            self.vmas.clone()
        }
    }

    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o555)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol", 0o755)
        .unwrap();

    let lookups = Arc::new(AtomicUsize::new(0));
    let vol_fs = Filesystem::new(
        Arc::clone(&env.quiescence),
        &env.thread,
        FilesystemConfig::compact("vol"),
        Some(Arc::new(CountingBacking {
            lookups: Arc::clone(&lookups),
        })),
    )
    .unwrap();
    let vol_dev = vol_fs.id().raw();
    let vol_mount: Handle<Mount> = env
        .vfs
        .mount_at(&env.thread, env.fs_ctx, b"/vol", vol_fs, MountFlags::EMPTY)
        .unwrap();

    let _procfs = env
        .vfs
        .mount_procfs(&env.thread, env.fs_ctx, b"/proc", ProcFsConfig::default())
        .unwrap();

    let space = Handle::<AddressSpace>::from_raw_parts(1, 1);
    let spawned = env
        .tasks
        .spawn_init_process(
            &env.thread,
            TaskHandleSet {
                address_space: space,
                ..TaskHandleSet::default()
            },
        )
        .unwrap();

    // Stale/evicted dentry handle so `dentry_pin_word` returns None and triggers fallback walk.
    let evicted_dentry = Handle::<Dentry>::from_raw_parts(999, 1);
    let app_origin = Arc::new(VmaOrigin::new(
        "/vol/app.elf",
        vol_dev,
        42,
        vol_mount,
        evicted_dentry,
        false,
    ));
    let missing_origin = Arc::new(VmaOrigin::new(
        "/vol/missing.so",
        vol_dev,
        99,
        vol_mount,
        evicted_dentry,
        false,
    ));

    let mut named_vmas = Vec::new();
    for i in 0..4u64 {
        named_vmas.push(NamedVmaInfo {
            vma: VmaInfo {
                start: 0x0040_0000 + i * 0x1000,
                end: 0x0040_1000 + i * 0x1000,
                prot: Prot::READ,
                kind: MappingKind::File,
                flags: MappingFlags::PRIVATE,
                file_content: Handle::INVALID,
                file_offset: i * 0x1000,
            },
            origin: Some(Arc::clone(&app_origin)),
        });
    }
    for i in 0..3u64 {
        named_vmas.push(NamedVmaInfo {
            vma: VmaInfo {
                start: 0x0050_0000 + i * 0x1000,
                end: 0x0050_1000 + i * 0x1000,
                prot: Prot::READ,
                kind: MappingKind::File,
                flags: MappingFlags::PRIVATE,
                file_content: Handle::INVALID,
                file_offset: i * 0x1000,
            },
            origin: Some(Arc::clone(&missing_origin)),
        });
    }
    env.vfs
        .set_proc_memory(Arc::new(FixedProcMem { vmas: named_vmas }));

    let maps = env.read_to_string(b"/proc/1/maps").unwrap();

    // 4 VMAs of /vol/app.elf + 3 VMAs of /vol/missing.so => 2 distinct origins => 2 lookups!
    assert_eq!(
        lookups.load(Ordering::Relaxed),
        2,
        "expected exactly 1 fallback lookup per distinct origin; maps:\n{maps}"
    );
    assert_eq!(maps.matches("/vol/app.elf\n").count(), 4, "{maps}");
    assert_eq!(
        maps.matches("/vol/missing.so (deleted)\n").count(),
        3,
        "{maps}"
    );
    let _ = env.tasks.exit_task(spawned.owner, 0, &env.thread);
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn proc_pid_fd_socket_symlinks_use_file_handle_inode() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o555)
        .unwrap();
    let procfs = env
        .vfs
        .mount_procfs(&env.thread, env.fs_ctx, b"/proc", ProcFsConfig::default())
        .unwrap();
    let registry = procfs.process_registry().expect("default registry");
    let init = env
        .tasks
        .spawn_init_process(&env.thread, TaskHandleSet::default())
        .expect("init");
    assert_eq!(init.tgid, 1);

    let child_fds = FdTable::with_default_limit();
    registry.set_fd_table(1, Arc::clone(&child_fds));

    // Use distinct backend_ids far away from the FileDescription handles so a
    // regression back to `meta.backend_id` fails immediately.
    let cases = [
        (rvisor_kernel_fs::FileKind::UNIX_SOCKET, 0x10_0001u64),
        (rvisor_kernel_fs::FileKind::INET_SOCKET, 0x20_0002u64),
        (rvisor_kernel_fs::FileKind::NETLINK_SOCKET, 0x30_0003u64),
    ];

    let mut opened = Vec::new();
    for (kind, backend_id) in cases {
        let fd = env
            .vfs
            .create_anon_fd(
                &env.thread,
                &child_fds,
                kind,
                OpenFlags::RDWR,
                backend_id,
                0,
            )
            .unwrap();
        let file_h = child_fds
            .list_open_fds()
            .into_iter()
            .find_map(|(n, h)| (n == fd).then_some(h))
            .expect("socket fd installed");
        let expected_ino = file_h.to_u64().max(1);
        assert_ne!(
            expected_ino, backend_id,
            "test invariant: handle inode must differ from backend_id"
        );
        let expected = format!("socket:[{expected_ino}]");
        let link = String::from_utf8(
            env.vfs
                .readlink(
                    &env.thread,
                    env.fs_ctx,
                    format!("/proc/1/fd/{fd}").as_bytes(),
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(link, expected, "kind={kind:?}");

        // Duplicated FDs share the same FileDescription handle and socket inode.
        let dup_fd = env.vfs.dup(&env.thread, &child_fds, fd).unwrap();
        let dup_link = String::from_utf8(
            env.vfs
                .readlink(
                    &env.thread,
                    env.fs_ctx,
                    format!("/proc/1/fd/{dup_fd}").as_bytes(),
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(dup_link, expected, "dup kind={kind:?}");
        opened.push(dup_fd);
        opened.push(fd);
    }

    for fd in opened {
        env.vfs.close(&env.thread, &child_fds, fd).unwrap();
    }
    let _ = env.tasks.exit_task(init.owner, 0, &env.thread);
    assert_eq!(held_lock_count(), 0);
}
