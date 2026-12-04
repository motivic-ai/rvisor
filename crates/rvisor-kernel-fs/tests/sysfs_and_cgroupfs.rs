//! SysFs CPU topology / THP / cgroup mountpoint and CgroupFs v2 format, validation,
//! enforcement, and `memory.events` `EPOLLPRI` notifier tests.

#![forbid(unsafe_code)]

mod extentfs_proc_common;

use extentfs_proc_common::TestEnv;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::{
    CgroupConfig, CgroupCpuMax, CgroupLimit, EPOLL_CTL_ADD, EPOLLPRI, EpollEvent, EpollWaitOutcome,
    MemoryEventKind, MemoryPressure, MemoryPressureLine, OpenFlags, PollEvents, PollFd,
    PollOutcome, S_IFDIR, S_IFMT, SeekFrom, SysFsConfig,
};
use rvisor_kernel_table::{DeferredList, held_lock_count};
use rvisor_kernel_task::{
    ClockId, Deadline, ExitStatus, ForkOptions, TaskHandleSet, ThreadCloneOptions, WNOHANG,
};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

#[test]
fn sysfs_cpu_topology_1_and_4_vcpus_thp_and_cgroup_mountpoint() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/sys1", 0o555)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/sys4", 0o555)
        .unwrap();

    let _sys1 = env
        .vfs
        .mount_sysfs(
            &env.thread,
            env.fs_ctx,
            b"/sys1",
            SysFsConfig {
                num_cpus: 1,
                ..SysFsConfig::default()
            },
        )
        .unwrap();
    let _sys4 = env
        .vfs
        .mount_sysfs(
            &env.thread,
            env.fs_ctx,
            b"/sys4",
            SysFsConfig {
                num_cpus: 4,
                max_cpus: Some(8),
                ..SysFsConfig::default()
            },
        )
        .unwrap();

    // 1 vCPU layout.
    assert_eq!(
        env.read_to_string(b"/sys1/devices/system/cpu/online")
            .unwrap(),
        "0\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys1/devices/system/cpu/possible")
            .unwrap(),
        "0\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys1/devices/system/cpu/present")
            .unwrap(),
        "0\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys1/devices/system/cpu/cpu0/online")
            .unwrap(),
        "1\n"
    );
    assert_eq!(
        env.vfs
            .stat(
                &env.thread,
                env.fs_ctx,
                b"/sys1/devices/system/cpu/cpu1/online"
            )
            .unwrap_err(),
        Errno::ENOENT
    );

    // 4 vCPU (max 8) layout.
    assert_eq!(
        env.read_to_string(b"/sys4/devices/system/cpu/online")
            .unwrap(),
        "0-3\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys4/devices/system/cpu/possible")
            .unwrap(),
        "0-7\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys4/devices/system/cpu/present")
            .unwrap(),
        "0-3\n"
    );
    for i in 0..4 {
        let p = format!("/sys4/devices/system/cpu/cpu{i}/online");
        assert_eq!(env.read_to_string(p.as_bytes()).unwrap(), "1\n");
    }
    assert_eq!(
        env.vfs
            .stat(
                &env.thread,
                env.fs_ctx,
                b"/sys4/devices/system/cpu/cpu4/online"
            )
            .unwrap_err(),
        Errno::ENOENT
    );

    // Transparent hugepage informational file is read-only.
    assert_eq!(
        env.read_to_string(b"/sys4/kernel/mm/transparent_hugepage/enabled")
            .unwrap(),
        "always [madvise] never\n"
    );
    assert_eq!(
        env.write_all(b"/sys4/kernel/mm/transparent_hugepage/enabled", b"never\n")
            .unwrap_err(),
        Errno::EROFS
    );

    // `/sys/fs/cgroup` mountpoint directory exists and is a directory.
    let cg_st = env
        .vfs
        .stat(&env.thread, env.fs_ctx, b"/sys4/fs/cgroup")
        .unwrap();
    assert_eq!(cg_st.mode & S_IFMT, S_IFDIR);
}

// ---------------------------------------------------------------------------
// W5: CgroupFs tests (byte-for-byte compatible with `rvisor-guest/src/cgroup.rs`)
// ---------------------------------------------------------------------------

/// Exact mirror of `rvisor-guest/src/cgroup.rs::parse_kv_u64_map` to verify byte-for-byte
/// compatibility without violating Rule 1 (no dependency from `rvisor-kernel-fs` on `rvisor-guest`).
fn parse_kv_u64_map_like_guest(s: &str) -> Result<BTreeMap<String, u64>, &'static str> {
    let mut map = BTreeMap::new();
    for line in s.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_ascii_whitespace();
        let key = parts.next().ok_or("missing key")?;
        let val = parts
            .next()
            .ok_or("missing value")?
            .parse::<u64>()
            .map_err(|_| "invalid u64")?;
        if parts.next().is_some() {
            return Err("trailing token");
        }
        if map.insert(key.to_string(), val).is_some() {
            return Err("duplicate key");
        }
    }
    Ok(map)
}

#[test]
fn cgroupfs_byte_for_byte_format_live_procs_validation_and_enforcement() {
    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/sys", 0o555)
        .unwrap();
    let _sysfs = env
        .vfs
        .mount_sysfs(&env.thread, env.fs_ctx, b"/sys", SysFsConfig::default())
        .unwrap();

    // Mount CgroupFs directly onto SysFs's `/sys/fs/cgroup` mountpoint!
    let cgroupfs = env
        .vfs
        .mount_cgroupfs(
            &env.thread,
            env.fs_ctx,
            b"/sys/fs/cgroup",
            CgroupConfig {
                writable: true,
                memory_max: CgroupLimit::Value(512 * 1024 * 1024),
                memory_current: 1024 * 1024,
                cpu_max: CgroupCpuMax::new(CgroupLimit::Value(200_000), 100_000).unwrap(),
                pids_max: CgroupLimit::Value(64),
                ..CgroupConfig::default()
            },
        )
        .unwrap();
    let ctrl = cgroupfs.controller();

    // 1. Verify exact formats on initial read.
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/cgroup.controllers")
            .unwrap(),
        "cpu memory pids\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/cgroup.subtree_control")
            .unwrap(),
        "\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/memory.max").unwrap(),
        "536870912\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/memory.current")
            .unwrap(),
        "1048576\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/cpu.max").unwrap(),
        "200000 100000\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/pids.max").unwrap(),
        "64\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/memory.events").unwrap(),
        "low 0\nhigh 0\nmax 0\noom 0\noom_kill 0\noom_group_kill 0\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/memory.pressure")
            .unwrap(),
        "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n\
         full avg10=0.00 avg60=0.00 avg300=0.00 total=0\n"
    );

    // 2. Verify `cgroup.procs` & `pids.current` reflect live `TaskTables` tasks!
    let init = env
        .tasks
        .spawn_init_process(&env.thread, TaskHandleSet::default())
        .unwrap();
    let child = env
        .tasks
        .fork_process(&init.owner, ForkOptions::default(), &env.thread)
        .unwrap();
    let thr = env
        .tasks
        .clone_thread_with_options(&child.owner, ThreadCloneOptions::default(), &env.thread)
        .unwrap();
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/cgroup.procs").unwrap(),
        "1\n2\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/pids.current").unwrap(),
        "3\n"
    );

    // Exit extra thread -> pids.current drops to 2 while PID 2 remains in cgroup.procs.
    let _ = env
        .tasks
        .exit_task_with_status(thr.owner, ExitStatus::Normal(0), &env.thread);
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/pids.current").unwrap(),
        "2\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/cgroup.procs").unwrap(),
        "1\n2\n"
    );

    // 3. Valid & invalid writes (`-EINVAL`) across all writable cgroup v2 files!
    env.write_all(b"/sys/fs/cgroup/cgroup.subtree_control", b"+cpu +memory\n")
        .unwrap();
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/cgroup.subtree_control")
            .unwrap(),
        "cpu memory\n"
    );
    env.write_all(b"/sys/fs/cgroup/cgroup.subtree_control", b"-cpu +pids\n")
        .unwrap();
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/cgroup.subtree_control")
            .unwrap(),
        "memory pids\n"
    );
    assert_eq!(
        env.write_all(b"/sys/fs/cgroup/cgroup.subtree_control", b"cpu\n")
            .unwrap_err(),
        Errno::EINVAL
    );
    assert_eq!(
        env.write_all(b"/sys/fs/cgroup/cgroup.subtree_control", b"+unknown\n")
            .unwrap_err(),
        Errno::EINVAL
    );

    env.write_all(b"/sys/fs/cgroup/memory.max", b"max\n")
        .unwrap();
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/memory.max").unwrap(),
        "max\n"
    );
    env.write_all(b"/sys/fs/cgroup/memory.max", b"16777216\n")
        .unwrap();
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/memory.max").unwrap(),
        "16777216\n"
    );
    for bad in [&b""[..], b"-1\n", b"notanumber\n", b"+123\n", b"123 456\n"] {
        assert_eq!(
            env.write_all(b"/sys/fs/cgroup/memory.max", bad)
                .unwrap_err(),
            Errno::EINVAL,
            "memory.max must reject {:?}",
            String::from_utf8_lossy(bad)
        );
    }

    env.write_all(b"/sys/fs/cgroup/cpu.max", b"max 50000\n")
        .unwrap();
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/cpu.max").unwrap(),
        "max 50000\n"
    );
    env.write_all(b"/sys/fs/cgroup/cpu.max", b"25000\n")
        .unwrap();
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/cpu.max").unwrap(),
        "25000 50000\n"
    );
    for bad in [
        &b""[..],
        b"0 100000\n",
        b"100000 0\n",
        b"max 0\n",
        b"-5 100000\n",
        b"10000 20000 30000\n",
    ] {
        assert_eq!(
            env.write_all(b"/sys/fs/cgroup/cpu.max", bad).unwrap_err(),
            Errno::EINVAL,
            "cpu.max must reject {:?}",
            String::from_utf8_lossy(bad)
        );
    }

    env.write_all(b"/sys/fs/cgroup/pids.max", b"3\n").unwrap();
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/pids.max").unwrap(),
        "3\n"
    );
    assert_eq!(
        env.write_all(b"/sys/fs/cgroup/pids.max", b"-2\n")
            .unwrap_err(),
        Errno::EINVAL
    );

    // 4. Live controller enforcement & PSI / events formatting.
    ctrl.set_memory_current(15 * 1024 * 1024);
    assert!(ctrl.check_memory_limit(1024 * 1024).is_ok());
    assert_eq!(
        ctrl.check_memory_limit(2 * 1024 * 1024).unwrap_err(),
        Errno::ENOMEM
    );
    assert!(ctrl.check_pids_limit(1).is_ok());
    assert_eq!(ctrl.check_pids_limit(2).unwrap_err(), Errno::EAGAIN);

    ctrl.set_memory_pressure(MemoryPressure {
        some: MemoryPressureLine {
            avg10: 1.25,
            avg60: 0.50,
            avg300: 0.10,
            total_us: 4200,
        },
        full: MemoryPressureLine {
            avg10: 0.25,
            avg60: 0.10,
            avg300: 0.00,
            total_us: 900,
        },
    });
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/memory.pressure")
            .unwrap(),
        "some avg10=1.25 avg60=0.50 avg300=0.10 total=4200\n\
         full avg10=0.25 avg60=0.10 avg300=0.00 total=900\n"
    );

    ctrl.record_memory_event(MemoryEventKind::Low);
    ctrl.record_memory_event(MemoryEventKind::High);
    ctrl.record_memory_event(MemoryEventKind::High);
    ctrl.record_memory_event(MemoryEventKind::Max);
    ctrl.record_memory_event(MemoryEventKind::Oom);
    ctrl.record_memory_event(MemoryEventKind::OomKill);
    ctrl.record_memory_event(MemoryEventKind::OomGroupKill);
    let ev_txt = env.read_to_string(b"/sys/fs/cgroup/memory.events").unwrap();
    let parsed = parse_kv_u64_map_like_guest(&ev_txt).expect("guest kv parser");
    assert_eq!(parsed.get("low"), Some(&1));
    assert_eq!(parsed.get("high"), Some(&2));
    assert_eq!(parsed.get("max"), Some(&1));
    assert_eq!(parsed.get("oom"), Some(&1));
    assert_eq!(parsed.get("oom_kill"), Some(&1));
    assert_eq!(parsed.get("oom_group_kill"), Some(&1));

    // Read-only cgroup mount rejects writes cleanly.
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/cg_ro", 0o555)
        .unwrap();
    let _cg_ro = env
        .vfs
        .mount_cgroupfs(
            &env.thread,
            env.fs_ctx,
            b"/cg_ro",
            CgroupConfig {
                writable: false,
                ..CgroupConfig::default()
            },
        )
        .unwrap();
    assert_eq!(
        env.write_all(b"/cg_ro/memory.max", b"4096\n").unwrap_err(),
        Errno::EACCES
    );

    // Cleanly reap child before exiting test.
    let _ = env
        .tasks
        .exit_task_with_status(child.owner, ExitStatus::Normal(0), &env.thread);
    let mut deferred = DeferredList::new();
    let _ = env
        .tasks
        .wait_for_child(&init.owner, 2, WNOHANG, &mut env.thread, &mut deferred)
        .unwrap();
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn cgroupfs_memory_events_attr_notifier_and_epoll_pri_wakeup() {
    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/sys", 0o555)
        .unwrap();
    let _sysfs = env
        .vfs
        .mount_sysfs(&env.thread, env.fs_ctx, b"/sys", SysFsConfig::default())
        .unwrap();
    let cgroupfs = env
        .vfs
        .mount_cgroupfs(
            &env.thread,
            env.fs_ctx,
            b"/sys/fs/cgroup",
            CgroupConfig::default(),
        )
        .unwrap();
    let ctrl = Arc::clone(cgroupfs.controller());

    let task = env
        .tasks
        .spawn_init_process(&env.thread, TaskHandleSet::default())
        .unwrap();

    // Open `memory.events` and watch it via real `epoll` for `EPOLLPRI`!
    let ev_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/sys/fs/cgroup/memory.events",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let epfd = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            epfd,
            EPOLL_CTL_ADD,
            ev_fd,
            Some(EpollEvent {
                events: EPOLLPRI,
                data: 0xC600_0001,
            }),
        )
        .unwrap();

    // Initially NO `EPOLLPRI` should fire (non-blocking 0-deadline check).
    let now_dl = env.tasks.clock_rebase().now_nanos(ClockId::Monotonic);
    let mut out = [EpollEvent::default(); 4];
    let initial = env
        .vfs
        .epoll_wait(
            &env.fds,
            epfd,
            &mut out,
            Some(Deadline::new(ClockId::Monotonic, now_dl)),
            &task.owner,
            &mut env.thread,
        )
        .unwrap();
    assert!(matches!(
        initial,
        EpollWaitOutcome::Ready(0) | EpollWaitOutcome::TimedOut
    ));

    // Spawn a background thread that triggers `record_memory_event` shortly after we block in `epoll_wait`!
    let ctrl_bg = Arc::clone(&ctrl);
    let bg = thread::spawn(move || {
        thread::sleep(Duration::from_millis(15));
        let _ = ctrl_bg.record_memory_event(MemoryEventKind::High);
    });

    let wait_dl = env
        .tasks
        .clock_rebase()
        .now_nanos(ClockId::Monotonic)
        .saturating_add(5_000_000_000);
    let woke = env
        .vfs
        .epoll_wait(
            &env.fds,
            epfd,
            &mut out,
            Some(Deadline::new(ClockId::Monotonic, wait_dl)),
            &task.owner,
            &mut env.thread,
        )
        .unwrap();
    bg.join().unwrap();

    assert_eq!(woke, EpollWaitOutcome::Ready(1));
    assert_eq!(out[0].data, 0xC600_0001);
    assert_ne!(out[0].events & EPOLLPRI, 0);

    // Read `memory.events` at offset 0 -> gets updated counter AND re-arms `EPOLLPRI`!
    let mut buf = [0u8; 512];
    let n = env
        .vfs
        .read(&env.thread, &env.fds, ev_fd, &mut buf)
        .unwrap();
    let txt = core::str::from_utf8(&buf[..n]).unwrap();
    assert!(txt.contains("high 1\n"), "expected high 1 in {txt}");

    // Immediately re-checking with 0 timeout must NOT spuriously fire `EPOLLPRI`.
    let now_dl2 = env.tasks.clock_rebase().now_nanos(ClockId::Monotonic);
    let rearmed = env
        .vfs
        .epoll_wait(
            &env.fds,
            epfd,
            &mut out,
            Some(Deadline::new(ClockId::Monotonic, now_dl2)),
            &task.owner,
            &mut env.thread,
        )
        .unwrap();
    assert!(matches!(
        rearmed,
        EpollWaitOutcome::Ready(0) | EpollWaitOutcome::TimedOut
    ));

    // Deferred notification path (`record_memory_event_deferred`) also wakes `epoll` cleanly!
    let (_seq, deferred) = ctrl.record_memory_event_deferred(MemoryEventKind::Oom);
    deferred.dispatch();
    let woke2 = env
        .vfs
        .epoll_wait(
            &env.fds,
            epfd,
            &mut out,
            Some(Deadline::new(ClockId::Monotonic, now_dl2)),
            &task.owner,
            &mut env.thread,
        )
        .unwrap();
    assert_eq!(woke2, EpollWaitOutcome::Ready(1));
    assert_ne!(out[0].events & EPOLLPRI, 0);

    env.vfs
        .lseek(&env.thread, &env.fds, ev_fd, SeekFrom::Start(0))
        .unwrap();
    let n2 = env
        .vfs
        .read(&env.thread, &env.fds, ev_fd, &mut buf)
        .unwrap();
    let txt2 = core::str::from_utf8(&buf[..n2]).unwrap();
    assert!(
        txt2.contains("high 1\n") && txt2.contains("oom 1\n"),
        "got {txt2}"
    );

    env.vfs.close(&env.thread, &env.fds, epfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, ev_fd).unwrap();
    assert_eq!(held_lock_count(), 0);
}
#[test]
fn audit_12_18_cgroupfs_multi_watcher_memory_events_pri_and_atomic_cpu_max() {
    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/sys", 0o555)
        .unwrap();
    let _sysfs = env
        .vfs
        .mount_sysfs(&env.thread, env.fs_ctx, b"/sys", SysFsConfig::default())
        .unwrap();
    let cgroupfs = env
        .vfs
        .mount_cgroupfs(
            &env.thread,
            env.fs_ctx,
            b"/sys/fs/cgroup",
            CgroupConfig::default(),
        )
        .unwrap();
    let ctrl = Arc::clone(cgroupfs.controller());

    let task = env
        .tasks
        .spawn_init_process(&env.thread, TaskHandleSet::default())
        .unwrap();

    // Open TWO independent FDs watching `/sys/fs/cgroup/memory.events`!
    let ev_fd1 = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/sys/fs/cgroup/memory.events",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let ev_fd2 = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/sys/fs/cgroup/memory.events",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();

    let ep1 = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    let ep2 = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep1,
            EPOLL_CTL_ADD,
            ev_fd1,
            Some(EpollEvent {
                events: EPOLLPRI,
                data: 1,
            }),
        )
        .unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep2,
            EPOLL_CTL_ADD,
            ev_fd2,
            Some(EpollEvent {
                events: EPOLLPRI,
                data: 2,
            }),
        )
        .unwrap();

    // Neither watcher sees PRI before any event fires.
    assert!(
        !env.vfs
            .poll_readiness(&env.thread, &env.fds, ev_fd1)
            .unwrap()
            .contains(PollEvents::PRI)
    );
    assert!(
        !env.vfs
            .poll_readiness(&env.thread, &env.fds, ev_fd2)
            .unwrap()
            .contains(PollEvents::PRI)
    );

    // Fire a single memory event -> BOTH independent watchers MUST observe EPOLLPRI/POLLPRI!
    let _ = ctrl.record_memory_event(MemoryEventKind::Max);
    let now_dl = env.tasks.clock_rebase().now_nanos(ClockId::Monotonic);
    let mut out = [EpollEvent::default(); 2];
    assert_eq!(
        env.vfs
            .epoll_wait(
                &env.fds,
                ep1,
                &mut out,
                Some(Deadline::new(ClockId::Monotonic, now_dl)),
                &task.owner,
                &mut env.thread,
            )
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_ne!(out[0].events & EPOLLPRI, 0);

    // Watcher 1 reads at offset 0 -> re-arms ONLY watcher 1!
    let mut buf = [0u8; 256];
    let n1 = env
        .vfs
        .read(&env.thread, &env.fds, ev_fd1, &mut buf)
        .unwrap();
    assert!(
        core::str::from_utf8(&buf[..n1])
            .unwrap()
            .contains("max 1\n")
    );
    assert!(
        !env.vfs
            .poll_readiness(&env.thread, &env.fds, ev_fd1)
            .unwrap()
            .contains(PollEvents::PRI)
    );

    // Watcher 2 has NOT read yet -> MUST STILL observe BOTH `poll(POLLPRI)` and `epoll(EPOLLPRI)`!
    let mut pfds = [PollFd {
        fd: ev_fd2 as i32,
        events: PollEvents::PRI.bits() as u16,
        revents: 0,
    }];
    assert_eq!(
        env.vfs
            .poll_fds(
                &env.fds,
                &mut pfds,
                Some(Deadline::new(ClockId::Monotonic, now_dl)),
                &task.owner,
                &mut env.thread,
            )
            .unwrap(),
        PollOutcome::Ready(1)
    );
    assert_ne!(pfds[0].revents & (PollEvents::PRI.bits() as u16), 0);

    assert_eq!(
        env.vfs
            .epoll_wait(
                &env.fds,
                ep2,
                &mut out,
                Some(Deadline::new(ClockId::Monotonic, now_dl)),
                &task.owner,
                &mut env.thread,
            )
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_ne!(out[0].events & EPOLLPRI, 0);

    // Once watcher 2 reads at offset 0, watcher 2 is re-armed too!
    let n2 = env
        .vfs
        .read(&env.thread, &env.fds, ev_fd2, &mut buf)
        .unwrap();
    assert!(
        core::str::from_utf8(&buf[..n2])
            .unwrap()
            .contains("max 1\n")
    );
    assert!(
        !env.vfs
            .poll_readiness(&env.thread, &env.fds, ev_fd2)
            .unwrap()
            .contains(PollEvents::PRI)
    );

    env.vfs.close(&env.thread, &env.fds, ep1).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep2).unwrap();
    env.vfs.close(&env.thread, &env.fds, ev_fd1).unwrap();
    env.vfs.close(&env.thread, &env.fds, ev_fd2).unwrap();

    // Finding 18: atomic single-token vs two-token `cpu.max` writes under single lock.
    env.write_all(b"/sys/fs/cgroup/cpu.max", b"50000 200000\n")
        .unwrap();
    assert_eq!(
        ctrl.cpu_max(),
        CgroupCpuMax {
            quota_us: CgroupLimit::Value(50_000),
            period_us: 200_000,
        }
    );
    env.write_all(b"/sys/fs/cgroup/cpu.max", b"max\n").unwrap();
    assert_eq!(
        ctrl.cpu_max(),
        CgroupCpuMax {
            quota_us: CgroupLimit::Max,
            period_us: 200_000,
        }
    );
    assert_eq!(held_lock_count(), 0);
}
