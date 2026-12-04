//! ProcFs core tests: system files, arm64 cpuinfo, retired FDs, dynamic per-PID files,
//! and virtual filesystem namespace mutation guards.

#![forbid(unsafe_code)]

mod extentfs_proc_common;

use extentfs_proc_common::{TestEnv, TestPlatform, test_host};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::Host;
use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_fs::{
    AttrTree, CgroupConfig, CreateInodeSpec, FdTable, OpenFlags, ProcArch, ProcFsConfig,
    ProcLimits, ProcRlimit, ProcVmaInfo, PtyIoctl, ReadOnlyAttr, SysFsConfig, with_proc_tgid,
};
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_table::{DeferredList, TableSet, held_lock_count};
use rvisor_kernel_task::{ExitStatus, ForkOptions, TaskHandleSet, ThreadCloneOptions, WNOHANG};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

#[test]
fn procfs_system_files_cpuinfo_meminfo_uptime_version_stat_loadavg_mounts_filesystems() {
    let host = test_host();
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o555)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc_x86", 0o555)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/mnt_tmp", 0o755)
        .unwrap();

    // Simulate a sandbox booted 12.34s ago without mutating the shared host clock.
    let boot_mono = host.monotonic_nanos().saturating_sub(12_340_000_000);
    let proc_arm = env
        .vfs
        .mount_procfs(
            &env.thread,
            env.fs_ctx,
            b"/proc",
            ProcFsConfig {
                num_cpus: 4,
                arch: ProcArch::Aarch64,
                total_memory_bytes: 512 * 1024 * 1024,
                boot_monotonic_ns: Some(boot_mono),
                ..ProcFsConfig::default()
            },
        )
        .unwrap();

    let _proc_x86 = env
        .vfs
        .mount_procfs(
            &env.thread,
            env.fs_ctx,
            b"/proc_x86",
            ProcFsConfig {
                num_cpus: 2,
                arch: ProcArch::X86_64,
                ..ProcFsConfig::default()
            },
        )
        .unwrap();

    // 1. `/proc/cpuinfo` arch-aware (arm64 4 vCPUs & x86_64 2 vCPUs).
    let arm_cpu = env.read_to_string(b"/proc/cpuinfo").unwrap();
    assert_eq!(arm_cpu.matches("processor\t:").count(), 4);
    assert!(arm_cpu.contains("CPU architecture: 8"));
    assert!(arm_cpu.contains("Features\t:"));

    let x86_cpu = env.read_to_string(b"/proc_x86/cpuinfo").unwrap();
    assert_eq!(x86_cpu.matches("processor\t:").count(), 2);
    assert!(x86_cpu.contains("vendor_id\t: GenuineIntel"));
    assert!(x86_cpu.contains("cpu cores\t: 2"));
    assert!(x86_cpu.contains("flags\t\t:"));

    // 2. `/proc/meminfo` reflects configured total + live stats updates + slab bytes.
    let stats = proc_arm.default_stats().expect("default stats");
    stats.set_used_memory_bytes(64 * 1024 * 1024);
    stats.set_cached_bytes(32 * 1024 * 1024);
    let meminfo = env.read_to_string(b"/proc/meminfo").unwrap();
    assert!(meminfo.contains("MemTotal:"));
    assert!(meminfo.contains("524288 kB")); // 512 MiB
    assert!(meminfo.contains("MemFree:"));
    assert!(meminfo.contains("MemAvailable:"));
    assert!(meminfo.contains("Cached:"));
    assert!(meminfo.contains("32768 kB"));
    assert!(meminfo.contains("Slab:"));

    // 3. `/proc/uptime` uses Rule-H1 `host().monotonic_nanos()` and advances monotonically!
    let uptime = env.read_to_string(b"/proc/uptime").unwrap();
    let parts: Vec<&str> = uptime.split_whitespace().collect();
    assert_eq!(parts.len(), 2);
    let secs: f64 = parts[0].parse().unwrap();
    assert!(secs >= 12.34, "expected uptime >= 12.34s, got {uptime}");
    thread::sleep(Duration::from_millis(20));
    let uptime2 = env.read_to_string(b"/proc/uptime").unwrap();
    let secs2: f64 = uptime2.split_whitespace().next().unwrap().parse().unwrap();
    assert!(secs2 >= secs, "uptime must be monotonic: {secs} -> {secs2}");

    // 4. `/proc/version`, `/proc/stat`, `/proc/loadavg`, `/proc/filesystems`.
    let version = env.read_to_string(b"/proc/version").unwrap();
    assert!(version.starts_with("Linux version "));

    let stat_txt = env.read_to_string(b"/proc/stat").unwrap();
    assert!(stat_txt.contains("cpu  "));
    assert!(stat_txt.contains("cpu0 "));
    assert!(stat_txt.contains("cpu3 "));
    assert!(stat_txt.contains("btime "));
    assert!(stat_txt.contains("processes "));
    assert!(stat_txt.contains("procs_running "));

    let loadavg = env.read_to_string(b"/proc/loadavg").unwrap();
    assert_eq!(loadavg.split_whitespace().count(), 5);

    let filesystems = env.read_to_string(b"/proc/filesystems").unwrap();
    assert!(filesystems.contains("nodev\tproc\n"));
    assert!(filesystems.contains("nodev\tsysfs\n"));
    assert!(filesystems.contains("nodev\tcgroup2\n"));
    assert!(filesystems.contains("\textentfs\n"));

    // 5. `/proc/mounts` reflects live mount & umount immediately!
    let mounts_before = env.read_to_string(b"/proc/mounts").unwrap();
    assert!(mounts_before.contains(" / memfs "));
    assert!(mounts_before.contains(" /proc proc "));
    assert!(!mounts_before.contains(" /mnt_tmp tmpfs "));

    let _tmp = env
        .vfs
        .mount_tmpfs(&env.thread, env.fs_ctx, b"/mnt_tmp", Default::default())
        .unwrap();
    let mounts_during = env.read_to_string(b"/proc/mounts").unwrap();
    assert!(mounts_during.contains("tmpfs /mnt_tmp tmpfs rw,relatime 0 0"));

    env.vfs
        .umount_at(&env.thread, env.fs_ctx, b"/mnt_tmp")
        .unwrap();
    let mounts_after = env.read_to_string(b"/proc/mounts").unwrap();
    assert!(!mounts_after.contains(" /mnt_tmp tmpfs "));
}

#[test]
fn procfs_arm64_cpuinfo_features_match_guest_view_and_omit_hidden_bits() {
    use rvisor_kernel_arch::arm64::{CpuFeatures, hwcap, hwcap2};

    fn arm64_features_line(hwcap_bits: u64, hwcap2_bits: u64) -> String {
        let env = TestEnv::new();
        env.vfs
            .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o555)
            .unwrap();
        let _proc = env
            .vfs
            .mount_procfs(
                &env.thread,
                env.fs_ctx,
                b"/proc",
                ProcFsConfig {
                    num_cpus: 1,
                    arch: ProcArch::Aarch64,
                    arm64_hwcap: hwcap_bits,
                    arm64_hwcap2: hwcap2_bits,
                    ..ProcFsConfig::default()
                },
            )
            .unwrap();
        let cpuinfo = env.read_to_string(b"/proc/cpuinfo").unwrap();
        let line = cpuinfo
            .lines()
            .find(|l| l.starts_with("Features\t:"))
            .expect("missing Features line in /proc/cpuinfo");
        line.strip_prefix("Features\t:").unwrap().trim().to_string()
    }

    // 1. Default / zero bits -> empty Features list.
    assert_eq!(arm64_features_line(0, 0), "");

    // 2. All bits set via `CpuFeatures::guest_view()` -> exact allowlisted names in bit order.
    let all_guest = CpuFeatures {
        hwcap: u64::MAX,
        hwcap2: u64::MAX,
        ..CpuFeatures::default()
    }
    .guest_view();
    let all_features = arm64_features_line(all_guest.hwcap, all_guest.hwcap2);
    assert_eq!(
        all_features,
        "fp asimd evtstrm aes pmull sha1 sha2 crc32 atomics fphp asimdhp \
         asimdrdm jscvt fcma lrcpc dcpop sha3 sm3 sm4 asimddp sha512 asimdfhm \
         dit uscat ilrcpc flagm dcpodp flagm2 frint i8mm bf16 dgh"
    );
    let tokens: Vec<&str> = all_features.split_whitespace().collect();
    for forbidden in [
        "sve", "sve2", "paca", "pacg", "bti", "mte", "cpuid", "ssbs", "sb", "sme", "rng", "mops",
    ] {
        assert!(
            !tokens.contains(&forbidden),
            "forbidden feature {forbidden:?} leaked into /proc/cpuinfo: {all_features}"
        );
    }

    // 3. Even if unmasked hidden bits are passed directly to `ProcFsConfig`, none are emitted.
    let hidden_hwcap =
        hwcap::CPUID | hwcap::SVE | hwcap::SSBS | hwcap::SB | hwcap::PACA | hwcap::PACG;
    let hidden_hwcap2 =
        hwcap2::SVE2 | hwcap2::RNG | hwcap2::BTI | hwcap2::MTE | hwcap2::SME | hwcap2::MOPS;
    assert_eq!(arm64_features_line(hidden_hwcap, hidden_hwcap2), "");

    // 4. Mixed allowed + hidden bits -> only allowed bits appear, in Linux bit order.
    let mixed = CpuFeatures {
        hwcap: hwcap::FP | hwcap::ASIMD | hwcap::CRC32 | hwcap::ATOMICS | hidden_hwcap,
        hwcap2: hwcap2::FRINT | hwcap2::BF16 | hidden_hwcap2,
        ..CpuFeatures::default()
    }
    .guest_view();
    assert_eq!(
        arm64_features_line(mixed.hwcap, mixed.hwcap2),
        "fp asimd crc32 atomics frint bf16"
    );
}

#[test]
fn fd_owner_proc_omits_retired_description() {
    let env = TestEnv::new();
    let init = env
        .tasks
        .spawn_init_process(&env.thread, TaskHandleSet::default())
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o555)
        .unwrap();
    let _proc = env
        .vfs
        .mount_procfs(&env.thread, env.fs_ctx, b"/proc", ProcFsConfig::default())
        .unwrap();
    let files = FdTable::new(128);
    env.vfs.register_proc_files(init.tgid, &files);
    let (reader, writer) = env.vfs.create_pipe_files(&env.thread, 0).unwrap();
    let fd = files.alloc_fd(reader.handle(), false).unwrap();
    let name = fd.to_string();
    let path = format!("/proc/1/fd/{fd}");
    let readlink = || {
        env.vfs
            .readlink(&env.thread, env.fs_ctx, path.as_bytes())
            .map(|target| String::from_utf8(target).unwrap())
    };
    let listed = || env.readdir_names(b"/proc/1/fd").unwrap().contains(&name);
    assert!(readlink().unwrap().starts_with("pipe:["));
    assert!(listed());

    // A proc reader copies the slot handle without pinning its description.
    env.vfs.unpin_file(&env.thread, reader);
    assert_eq!((readlink(), listed()), (Err(Errno::ENOENT), false));
    files.remove_fd(fd).unwrap();
    env.vfs.unpin_file(&env.thread, writer);
}

#[test]
fn procfs_dynamic_per_pid_self_stat_52_fields_fd_maps_stale_enoent_and_bounded_reclaim() {
    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o555)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let _dev = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();

    let procfs = env
        .vfs
        .mount_procfs(
            &env.thread,
            env.fs_ctx,
            b"/proc",
            ProcFsConfig {
                num_cpus: 2,
                max_cached_dentries: 48,
                ..ProcFsConfig::default()
            },
        )
        .unwrap();
    let registry = procfs.process_registry().expect("default registry");

    // Spawn init (PID 1) and fork child (PID 2), plus clone a second thread in PID 2.
    let init = env
        .tasks
        .spawn_init_process(&env.thread, TaskHandleSet::default())
        .expect("init");
    assert_eq!(init.tgid, 1);
    let child = env
        .tasks
        .fork_process(&init.owner, ForkOptions::default(), &env.thread)
        .expect("fork child");
    assert_eq!(child.tgid, 2);
    let child_thr2 = env
        .tasks
        .clone_thread_with_options(&child.owner, ThreadCloneOptions::default(), &env.thread)
        .expect("clone thread");

    // Create real file, pipe, eventfd, and PTY slave FDs in child's FdTable!
    let child_fds = FdTable::new(1024);
    let f_reg = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &child_fds,
            b"/hello_proc.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    let (f_pipe_r, f_pipe_w) = env.vfs.create_pipe(&env.thread, &child_fds, 0).unwrap();
    let f_efd = env
        .vfs
        .create_eventfd(&env.thread, &child_fds, 0, 0)
        .unwrap();
    let f_ptmx = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &child_fds,
            b"/dev/ptmx",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    env.vfs
        .pty_ioctl(&env.thread, &child_fds, f_ptmx, PtyIoctl::TiocSPtlck(false))
        .unwrap();
    let f_pts0 = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &child_fds,
            b"/dev/pts/0",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();

    // Populate metadata for PID 1 and PID 2.
    registry.set_comm(1, "init");
    registry.set_exe(1, "/sbin/init");
    registry.set_comm(2, "worker-app");
    registry.set_cmdline(
        2,
        vec!["/usr/bin/worker".into(), "--port".into(), "8080".into()],
    );
    registry.set_exe(2, "/usr/bin/worker");
    registry.set_fd_table(2, Arc::clone(&child_fds));
    registry.set_ids(2, [1000, 1000, 1000, 1000], [1000, 1000, 1000, 1000]);
    registry.set_vm_stats(2, 16 * 1024 * 1024, 4 * 1024 * 1024);
    registry.set_sig_masks(2, 0x0001, 0x0002, 0x0004, 0x0008, 0x0010);
    registry.set_limits(
        2,
        ProcLimits {
            nofile: ProcRlimit::new(Some(2048), Some(65536)),
            ..ProcLimits::default()
        },
    );

    // Build a real `VmaInfo` from `MmManager` and convert via `ProcVmaInfo::from_vma_info`!
    let pool = Arc::new(ExtentPool::new());
    let platform = TestPlatform::new();
    let mm_tables = TableSet::new(Arc::clone(&env.quiescence));
    let mm = MmManager::new(&mm_tables, pool, platform, MmConfig::default()).unwrap();
    let as_h = mm.create_address_space(&env.thread).unwrap();
    let vmas: Vec<ProcVmaInfo> = mm
        .list_vmas(as_h)
        .unwrap()
        .iter()
        .map(|v| ProcVmaInfo::from_vma_info(v, 0, 0, 0, Some("[sigreturn]".into())))
        .collect();
    registry.set_vmas(2, vmas);
    mm.destroy_address_space(&env.thread, as_h).unwrap();

    // 1. `/proc/self` dynamically tracks calling task's TGID!
    with_proc_tgid(1, || {
        assert_eq!(
            env.vfs
                .readlink(&env.thread, env.fs_ctx, b"/proc/self")
                .unwrap(),
            b"1"
        );
        assert_eq!(env.read_to_string(b"/proc/self/comm").unwrap(), "init\n");
    });
    with_proc_tgid(2, || {
        assert_eq!(
            env.vfs
                .readlink(&env.thread, env.fs_ctx, b"/proc/self")
                .unwrap(),
            b"2"
        );
        assert_eq!(
            env.read_to_string(b"/proc/self/comm").unwrap(),
            "worker-app\n"
        );
        let self_mounts = env.read_to_string(b"/proc/self/mounts").unwrap();
        assert!(self_mounts.contains(" /proc proc "));
    });

    // 2. `/proc/2/stat` MUST have exact 52 Linux fields!
    let stat_line = env.read_to_string(b"/proc/2/stat").unwrap();
    let trimmed = stat_line.trim_end();
    let close_paren = trimmed.rfind(')').expect("closing paren in stat");
    let prefix = &trimmed[..=close_paren];
    assert_eq!(prefix, "2 (worker-app)");
    let rest_fields: Vec<&str> = trimmed[close_paren + 1..].split_whitespace().collect();
    assert_eq!(
        rest_fields.len(),
        50,
        "fields 3..=52 must be exactly 50 fields (total 52): {stat_line}"
    );
    assert_eq!(rest_fields[0], "R"); // field 3: state
    assert_eq!(rest_fields[1], "1"); // field 4: ppid
    assert_eq!(rest_fields[17], "2"); // field 20: num_threads == 2!

    // 3. `/proc/2/status`, `cmdline`, `exe`, `maps`, `limits`, `cgroup`, `oom_score_adj`.
    let status = env.read_to_string(b"/proc/2/status").unwrap();
    assert!(status.contains("Name:\tworker-app\n"));
    assert!(status.contains("State:\tR (running)\n"));
    assert!(status.contains("Tgid:\t2\n"));
    assert!(status.contains("Pid:\t2\n"));
    assert!(status.contains("PPid:\t1\n"));
    assert!(status.contains("Threads:\t2\n"));
    assert!(status.contains("Uid:\t1000\t1000\t1000\t1000\n"));
    assert!(status.contains("Gid:\t1000\t1000\t1000\t1000\n"));
    assert!(status.contains("SigPnd:\t0000000000000001\n"));
    assert!(status.contains("SigBlk:\t0000000000000004\n"));
    assert!(status.contains("SigIgn:\t0000000000000008\n"));
    assert!(status.contains("SigCgt:\t0000000000000010\n"));
    assert!(status.contains("VmSize:"));
    assert!(status.contains("16384 kB"));
    assert!(status.contains("VmRSS:"));
    assert!(status.contains("4096 kB"));

    assert_eq!(
        env.read_all(b"/proc/2/cmdline").unwrap(),
        b"/usr/bin/worker\0--port\08080\0"
    );
    assert_eq!(
        env.vfs
            .readlink(&env.thread, env.fs_ctx, b"/proc/2/exe")
            .unwrap(),
        b"/usr/bin/worker"
    );
    let maps = env.read_to_string(b"/proc/2/maps").unwrap();
    assert!(maps.contains("[sigreturn]"));
    assert!(maps.contains("r-xp"));

    let limits = env.read_to_string(b"/proc/2/limits").unwrap();
    assert!(limits.contains("Max open files"));
    assert!(limits.contains("2048"));
    assert!(limits.contains("65536"));

    assert_eq!(env.read_to_string(b"/proc/2/cgroup").unwrap(), "0::/\n");

    assert_eq!(env.read_to_string(b"/proc/2/oom_score_adj").unwrap(), "0\n");
    env.write_all(b"/proc/2/oom_score_adj", b"-500\n").unwrap();
    assert_eq!(
        env.read_to_string(b"/proc/2/oom_score_adj").unwrap(),
        "-500\n"
    );
    assert_eq!(
        env.write_all(b"/proc/2/oom_score_adj", b"2000\n")
            .unwrap_err(),
        Errno::EINVAL
    );

    // 4. `/proc/2/fd/*` enumerates open FDs and resolves exact symlink targets!
    let fd_entries = env.readdir_names(b"/proc/2/fd").unwrap();
    assert!(fd_entries.contains(&f_reg.to_string()));
    assert!(fd_entries.contains(&f_pipe_r.to_string()));
    assert!(fd_entries.contains(&f_efd.to_string()));
    assert!(fd_entries.contains(&f_pts0.to_string()));

    let reg_link = String::from_utf8(
        env.vfs
            .readlink(
                &env.thread,
                env.fs_ctx,
                format!("/proc/2/fd/{f_reg}").as_bytes(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(reg_link, "/hello_proc.txt");

    let pipe_link = String::from_utf8(
        env.vfs
            .readlink(
                &env.thread,
                env.fs_ctx,
                format!("/proc/2/fd/{f_pipe_r}").as_bytes(),
            )
            .unwrap(),
    )
    .unwrap();
    assert!(pipe_link.starts_with("pipe:["), "got {pipe_link}");

    let efd_link = String::from_utf8(
        env.vfs
            .readlink(
                &env.thread,
                env.fs_ctx,
                format!("/proc/2/fd/{f_efd}").as_bytes(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(efd_link, "anon_inode:[eventfd]");

    let pts_link = String::from_utf8(
        env.vfs
            .readlink(
                &env.thread,
                env.fs_ctx,
                format!("/proc/2/fd/{f_pts0}").as_bytes(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(pts_link, "/dev/pts/0");

    // Closing an FD immediately invalidates `/proc/2/fd/<closed>` -> `-ENOENT`!
    env.vfs.close(&env.thread, &child_fds, f_efd).unwrap();
    assert_eq!(
        env.vfs
            .readlink(
                &env.thread,
                env.fs_ctx,
                format!("/proc/2/fd/{f_efd}").as_bytes()
            )
            .unwrap_err(),
        Errno::ENOENT
    );

    // Close remaining child FDs cleanly.
    env.vfs.close(&env.thread, &child_fds, f_pts0).unwrap();
    env.vfs.close(&env.thread, &child_fds, f_ptmx).unwrap();
    env.vfs.close(&env.thread, &child_fds, f_pipe_w).unwrap();
    env.vfs.close(&env.thread, &child_fds, f_pipe_r).unwrap();
    env.vfs.close(&env.thread, &child_fds, f_reg).unwrap();

    // 5. Exit child's two threads -> becomes zombie ('Z'), then reap -> `-ENOENT`!
    let _ = env
        .tasks
        .exit_task_with_status(child_thr2.owner, ExitStatus::Normal(0), &env.thread);
    let _ = env
        .tasks
        .exit_task_with_status(child.owner, ExitStatus::Normal(7), &env.thread);
    let zombie_stat = env.read_to_string(b"/proc/2/stat").unwrap();
    assert!(
        zombie_stat.contains(") Z "),
        "expected zombie state in {zombie_stat}"
    );

    let mut deferred = DeferredList::new();
    let reaped = env
        .tasks
        .wait_for_child(&init.owner, 2, WNOHANG, &mut env.thread, &mut deferred)
        .unwrap()
        .expect("reap pid 2");
    assert_eq!(reaped.pid, 2);

    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/proc/2")
            .unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/proc/2/stat")
            .unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/proc/99999")
            .unwrap_err(),
        Errno::ENOENT
    );
    let proc_entries = env.readdir_names(b"/proc").unwrap();
    assert!(proc_entries.contains(&"1".to_string()));
    assert!(!proc_entries.contains(&"2".to_string()));

    // 6. High-churn leak check: spawn, inspect `/proc/<pid>/{stat,status}`, exit, and reap
    //    120 distinct processes -> dentry count & dynamic attr nodes MUST stay strictly bounded!
    for _ in 0..120 {
        let p = env
            .tasks
            .fork_process(&init.owner, ForkOptions::default(), &env.thread)
            .unwrap();
        let pid = p.tgid;
        let _ = env
            .read_to_string(format!("/proc/{pid}/stat").as_bytes())
            .unwrap();
        let _ = env
            .read_to_string(format!("/proc/{pid}/status").as_bytes())
            .unwrap();
        let _ = env
            .tasks
            .exit_task_with_status(p.owner, ExitStatus::Normal(0), &env.thread);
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
    let live_dentries = procfs.filesystem().memory_stats().dentry_live_rows;
    assert!(
        live_dentries <= 64,
        "procfs leaked dentries across 120 exited processes: {live_dentries}"
    );
    assert_eq!(held_lock_count(), 0);
}
#[test]
fn audit_2_virtual_fs_namespace_mutation_guards_and_attr_store_isolation() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o555)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/sys", 0o555)
        .unwrap();

    let _init = env
        .tasks
        .spawn_init_process(&env.thread, TaskHandleSet::default())
        .unwrap();
    let _procfs = env
        .vfs
        .mount_procfs(&env.thread, env.fs_ctx, b"/proc", ProcFsConfig::default())
        .unwrap();
    let _sysfs = env
        .vfs
        .mount_sysfs(&env.thread, env.fs_ctx, b"/sys", SysFsConfig::default())
        .unwrap();
    // Child mount onto RDONLY `/sys/fs/cgroup` MUST still succeed!
    let _cgroupfs = env
        .vfs
        .mount_cgroupfs(
            &env.thread,
            env.fs_ctx,
            b"/sys/fs/cgroup",
            CgroupConfig::default(),
        )
        .unwrap();

    // 1. `/sys` (mounted RDONLY): all guest namespace mutations & writable opens return EROFS.
    assert_eq!(
        env.vfs
            .unlink(&env.thread, env.fs_ctx, b"/sys/devices/system/cpu/online")
            .unwrap_err(),
        Errno::EROFS
    );
    assert_eq!(
        env.vfs
            .mkdir(&env.thread, env.fs_ctx, b"/sys/newdir", 0o755)
            .unwrap_err(),
        Errno::EROFS
    );
    assert_eq!(
        env.vfs
            .rmdir(&env.thread, env.fs_ctx, b"/sys/devices")
            .unwrap_err(),
        Errno::EROFS
    );
    assert_eq!(
        env.vfs
            .symlink(&env.thread, env.fs_ctx, b"/x", b"/sys/sym")
            .unwrap_err(),
        Errno::EROFS
    );
    assert_eq!(
        env.vfs
            .link(
                &env.thread,
                env.fs_ctx,
                b"/sys/devices/system/cpu/online",
                b"/sys/online_link"
            )
            .unwrap_err(),
        Errno::EROFS
    );
    assert_eq!(
        env.vfs
            .rename(
                &env.thread,
                env.fs_ctx,
                b"/sys/devices/system/cpu/online",
                b"/sys/devices/system/cpu/online2",
                0
            )
            .unwrap_err(),
        Errno::EROFS
    );
    assert_eq!(
        env.vfs
            .open(
                &env.thread,
                env.fs_ctx,
                &env.fds,
                b"/sys/created",
                OpenFlags::RDWR | OpenFlags::CREAT,
                0o644
            )
            .unwrap_err(),
        Errno::EROFS
    );

    // 2. `/proc`: all guest namespace mutations return EACCES while virtual files stay intact.
    assert_eq!(
        env.vfs
            .unlink(&env.thread, env.fs_ctx, b"/proc/cpuinfo")
            .unwrap_err(),
        Errno::EACCES
    );
    assert_eq!(
        env.vfs
            .mkdir(&env.thread, env.fs_ctx, b"/proc/newdir", 0o755)
            .unwrap_err(),
        Errno::EACCES
    );
    assert_eq!(
        env.vfs
            .rmdir(&env.thread, env.fs_ctx, b"/proc/1")
            .unwrap_err(),
        Errno::EACCES
    );
    assert_eq!(
        env.vfs
            .symlink(&env.thread, env.fs_ctx, b"/x", b"/proc/sym")
            .unwrap_err(),
        Errno::EACCES
    );
    assert_eq!(
        env.vfs
            .link(&env.thread, env.fs_ctx, b"/proc/cpuinfo", b"/proc/cpu2")
            .unwrap_err(),
        Errno::EACCES
    );
    assert_eq!(
        env.vfs
            .rename(&env.thread, env.fs_ctx, b"/proc/cpuinfo", b"/proc/moved", 0)
            .unwrap_err(),
        Errno::EACCES
    );
    assert_eq!(
        env.vfs
            .open(
                &env.thread,
                env.fs_ctx,
                &env.fds,
                b"/proc/evil_create",
                OpenFlags::RDWR | OpenFlags::CREAT,
                0o644
            )
            .unwrap_err(),
        Errno::EACCES
    );

    // 3. `/sys/fs/cgroup`: guest namespace mutations return EACCES, while writing existing
    //    control files (even with O_TRUNC) still succeeds!
    assert_eq!(
        env.vfs
            .unlink(&env.thread, env.fs_ctx, b"/sys/fs/cgroup/memory.max")
            .unwrap_err(),
        Errno::EACCES
    );
    assert_eq!(
        env.vfs
            .mkdir(&env.thread, env.fs_ctx, b"/sys/fs/cgroup/sub", 0o755)
            .unwrap_err(),
        Errno::EACCES
    );
    assert_eq!(
        env.vfs
            .rename(
                &env.thread,
                env.fs_ctx,
                b"/sys/fs/cgroup/memory.max",
                b"/sys/fs/cgroup/moved",
                0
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
                b"/sys/fs/cgroup/new_file",
                OpenFlags::WRONLY | OpenFlags::CREAT,
                0o644
            )
            .unwrap_err(),
        Errno::EACCES
    );

    // Verify `/proc/cpuinfo`, `/sys/devices/system/cpu/online`, and `/sys/fs/cgroup/memory.max`
    // are 100% intact and writable cgroup control files still accept `O_WRONLY | O_TRUNC`.
    assert!(
        env.read_to_string(b"/proc/cpuinfo")
            .unwrap()
            .contains("processor")
    );
    assert_eq!(
        env.read_to_string(b"/sys/devices/system/cpu/online")
            .unwrap(),
        "0\n"
    );
    let cg_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/sys/fs/cgroup/memory.max",
            OpenFlags::WRONLY | OpenFlags::TRUNC,
            0,
        )
        .unwrap();
    env.vfs
        .write(&env.thread, &env.fds, cg_fd, b"33554432\n")
        .unwrap();
    env.vfs.close(&env.thread, &env.fds, cg_fd).unwrap();
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/memory.max").unwrap(),
        "33554432\n"
    );

    // 4. Direct AttrFsBacking FileKind isolation check: freeing a non-ATTR (FileKind::REGULAR)
    //    inode whose backend_id aliases a live AttrFileStore node MUST NOT unregister that node!
    let isolated_tree = AttrTree::new(
        Arc::clone(&env.quiescence),
        &env.thread,
        "test_attr",
        Arc::clone(env.vfs.attr_store()),
    )
    .unwrap();
    let (_, attr_inode) = isolated_tree
        .add_file(
            &env.thread,
            b"/keep",
            ReadOnlyAttr::new(|_ctx, out| {
                out.extend_from_slice(b"intact\n");
                Ok(())
            }),
        )
        .unwrap();
    let live_attr_node_id = isolated_tree
        .filesystem()
        .read_inode_meta(attr_inode)
        .unwrap()
        .backend_id;
    assert!(env.vfs.attr_store().get_node(live_attr_node_id).is_some());

    // Internal `create_entry` of a FileKind::REGULAR inode with colliding `backend_id` + unlink:
    let reg_spec = CreateInodeSpec::regular(0o644, live_attr_node_id);
    let root_d = isolated_tree.filesystem().root_dentry();
    let _ = isolated_tree
        .filesystem()
        .create_entry(&env.thread, root_d, b"reg_collider", &reg_spec, false)
        .unwrap();
    isolated_tree
        .filesystem()
        .unlink(&env.thread, root_d, b"reg_collider")
        .unwrap();
    // The live ATTR node MUST still be registered!
    assert!(env.vfs.attr_store().get_node(live_attr_node_id).is_some());
    assert_eq!(held_lock_count(), 0);
}
