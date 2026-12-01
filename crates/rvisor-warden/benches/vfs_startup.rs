#![forbid(unsafe_code)]

//! Sandbox VFS start-up cost benchmark:
//!
//! Measures creating a fresh sandbox VFS (`SandboxFs::build` with standard mounts:
//! `/`, `/dev`, `/dev/pts`, `/dev/shm`, `/proc`, `/sys`, `/sys/fs/cgroup`, `/tmp`,
//! `/run/rvisor`, plus console FDs 0/1/2) on real `LinuxHost` (`mmap` +
//! `madvise(MADV_NOHUGEPAGE)` + `alloc_region_zero_filled() == true`):
//!
//! 1. **Part 1 (Full `SandboxFs::build` + teardown):**
//!    - `Host::alloc_region` calls, `Host::release_region` calls (zero-leak check),
//!      and total allocated virtual region bytes per sandbox.
//!    - Wall-clock time (median, min..max across rounds) for `build`, `drop`, and
//!      `build + drop`.
//!    - Resident memory delta (`/proc/self/smaps_rollup` `Pss` and `Pss_Anon`,
//!      plus `/proc/self/status` `RssAnon`) across `N` simultaneously live sandboxes.
//! 2. **Part 2 (Per-mount / per-component breakdown):**
//!    - Exact `Host::alloc_region` calls, allocated virtual bytes, and `RssAnon`
//!      attributed to each step of constructing a sandbox VFS.
//!
//! Run optimised via:
//! `cargo bench -p rvisor-warden --bench vfs_startup`

#[cfg(target_os = "linux")]
mod linux {
    use std::hint::black_box;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, OnceLock};
    use std::time::Instant;

    use rvisor_kernel_abi::errno::Errno;
    use rvisor_kernel_core::kind::FileContent;
    use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
    use rvisor_kernel_fs::{
        CgroupConfig, CreateInodeSpec, DevFs, DevPtsFs, FdTable, FileContentHost, FileKind,
        MountFlags, OpenFlags, ProcFsConfig, ProcProcessRegistry, SysFsConfig, TmpFs, TmpFsConfig,
        Vfs,
    };
    use rvisor_kernel_mm::FileBacking;
    use rvisor_kernel_platform::LinuxHost;
    use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
    use rvisor_kernel_task::TaskTables;
    use rvisor_protocol::{JobId, JobTier};
    use rvisor_warden::fs_mount::{SandboxFs, SandboxFsConfig};
    use rvisor_warden_guestfs::{GuestFs, GuestFsConfig};

    const SANDBOXES_PER_ROUND: usize = 20;
    const ROUNDS: usize = 5;

    struct CountingHost {
        inner: LinuxHost,
        alloc_calls: AtomicUsize,
        alloc_bytes: AtomicUsize,
        release_calls: AtomicUsize,
    }

    impl CountingHost {
        fn new() -> Self {
            Self {
                inner: LinuxHost::new(),
                alloc_calls: AtomicUsize::new(0),
                alloc_bytes: AtomicUsize::new(0),
                release_calls: AtomicUsize::new(0),
            }
        }

        fn snapshot(&self) -> (usize, usize, usize) {
            (
                self.alloc_calls.load(Ordering::Relaxed),
                self.alloc_bytes.load(Ordering::Relaxed),
                self.release_calls.load(Ordering::Relaxed),
            )
        }
    }

    impl Host for CountingHost {
        fn page_size(&self) -> usize {
            self.inner.page_size()
        }

        fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
            let region = self.inner.alloc_region(len)?;
            self.alloc_calls.fetch_add(1, Ordering::Relaxed);
            self.alloc_bytes.fetch_add(region.len, Ordering::Relaxed);
            Ok(region)
        }

        fn alloc_region_zero_filled(&self) -> bool {
            self.inner.alloc_region_zero_filled()
        }

        fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
            self.inner.alloc_backing(len)
        }

        fn map_readonly_private(
            &self,
            source_id: u64,
            offset: u64,
            len: usize,
        ) -> Result<HostRegion, HostError> {
            self.inner.map_readonly_private(source_id, offset, len)
        }

        fn release_region(&self, region: RegionId) -> Result<(), HostError> {
            self.release_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.release_region(region)
        }

        fn discard_pages(
            &self,
            region: RegionId,
            page_offset: usize,
            page_count: usize,
        ) -> Result<(), HostError> {
            self.inner.discard_pages(region, page_offset, page_count)
        }

        fn dirty_pages(
            &self,
            region: RegionId,
            page_offset: usize,
            page_count: usize,
            bitmap_out: &mut [u64],
        ) -> Result<usize, HostError> {
            self.inner
                .dirty_pages(region, page_offset, page_count, bitmap_out)
        }

        fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
            self.inner.fill_random(buf)
        }

        fn monotonic_nanos(&self) -> u64 {
            self.inner.monotonic_nanos()
        }

        fn boottime_nanos(&self) -> u64 {
            self.inner.boottime_nanos()
        }

        fn realtime_nanos(&self) -> u64 {
            self.inner.realtime_nanos()
        }

        fn write_console(&self, bytes: &[u8]) {
            self.inner.write_console(bytes)
        }
    }

    fn counting_host() -> &'static CountingHost {
        static HOST: OnceLock<&'static CountingHost> = OnceLock::new();
        HOST.get_or_init(|| {
            let h: &'static CountingHost = Box::leak(Box::new(CountingHost::new()));
            let _ = init_host(h);
            h
        })
    }

    struct NoopContentHost;

    impl FileContentHost for NoopContentHost {
        fn create_file_content(
            &self,
            _: &RegisteredThread,
            _: u64,
            _: Option<Arc<dyn FileBacking>>,
        ) -> Result<Handle<FileContent>, Errno> {
            Err(Errno::ENOSYS)
        }

        fn read_file(&self, _: Handle<FileContent>, _: u64, _: &mut [u8]) -> Result<usize, Errno> {
            Err(Errno::ENOSYS)
        }

        fn write_file(&self, _: Handle<FileContent>, _: u64, _: &[u8]) -> Result<usize, Errno> {
            Err(Errno::ENOSYS)
        }

        fn truncate_file(&self, _: Handle<FileContent>, _: u64) -> Result<(), Errno> {
            Err(Errno::ENOSYS)
        }

        fn file_size(&self, _: Handle<FileContent>) -> Result<u64, Errno> {
            Err(Errno::ENOSYS)
        }

        fn is_page_dirty_writable(&self, _: Handle<FileContent>, _: u64) -> bool {
            false
        }

        fn has_dirty_pages(&self, _: Handle<FileContent>) -> bool {
            false
        }

        fn resident_page_runs(
            &self,
            _: Handle<FileContent>,
        ) -> Result<Vec<(u64, u64, bool)>, Errno> {
            Ok(Vec::new())
        }

        fn destroy_file_content(
            &self,
            _: &RegisteredThread,
            _: Handle<FileContent>,
        ) -> Result<(), Errno> {
            Err(Errno::ENOSYS)
        }

        fn release_file_content(&self, _: &RegisteredThread, _: Handle<FileContent>) {}
    }

    #[derive(Copy, Clone, Debug)]
    struct MemSample {
        pss_kib: i64,
        pss_anon_kib: i64,
        rss_anon_kib: i64,
    }

    fn read_mem_sample() -> MemSample {
        let mut pss_kib = -1;
        let mut pss_anon_kib = -1;
        if let Ok(s) = std::fs::read_to_string("/proc/self/smaps_rollup") {
            for line in s.lines() {
                if let Some(rest) = line.strip_prefix("Pss:") {
                    pss_kib = rest
                        .split_whitespace()
                        .next()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(-1);
                } else if let Some(rest) = line.strip_prefix("Pss_Anon:") {
                    pss_anon_kib = rest
                        .split_whitespace()
                        .next()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(-1);
                }
            }
        }
        let rss_anon_kib = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("RssAnon:"))
                    .and_then(|l| l.split_whitespace().nth(1))
                    .and_then(|v| v.parse().ok())
            })
            .unwrap_or(-1);
        MemSample {
            pss_kib,
            pss_anon_kib,
            rss_anon_kib,
        }
    }

    fn stats(samples: &[f64]) -> (f64, f64, f64) {
        let mut sorted = samples.to_vec();
        sorted.sort_by(f64::total_cmp);
        let min = sorted[0];
        let med = sorted[sorted.len() / 2];
        let max = sorted[sorted.len() - 1];
        (med, min, max)
    }

    struct LiveSandbox {
        _fs: SandboxFs,
        _tasks: Arc<TaskTables>,
    }

    fn build_one(content_host: &Arc<dyn FileContentHost>) -> LiveSandbox {
        let q = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&q)).expect("TaskTables::new"));
        let thread = q.register();
        let fs = SandboxFs::build(
            &thread,
            &tasks,
            Arc::clone(content_host),
            SandboxFsConfig::default(),
        )
        .expect("SandboxFs::build");
        drop(thread);
        LiveSandbox {
            _fs: fs,
            _tasks: tasks,
        }
    }

    fn bench_full_sandbox_fs() {
        let h = counting_host();
        let content_host: Arc<dyn FileContentHost> = Arc::new(NoopContentHost);

        // Warmup once so static/allocator caches are populated.
        let warm = build_one(&content_host);
        drop(warm);

        let mut build_us = Vec::with_capacity(ROUNDS);
        let mut drop_us = Vec::with_capacity(ROUNDS);
        let mut total_us = Vec::with_capacity(ROUNDS);
        let mut pss_kib = Vec::with_capacity(ROUNDS);
        let mut pss_anon_kib = Vec::with_capacity(ROUNDS);
        let mut rss_anon_kib = Vec::with_capacity(ROUNDS);
        let mut regions_per_sb = 0usize;
        let mut vbytes_per_sb = 0usize;
        let mut leaked_total = 0isize;

        for _ in 0..ROUNDS {
            let (a0, b0, r0) = h.snapshot();
            let m0 = read_mem_sample();

            let t0 = Instant::now();
            let mut keep = Vec::with_capacity(SANDBOXES_PER_ROUND);
            for _ in 0..SANDBOXES_PER_ROUND {
                keep.push(black_box(build_one(&content_host)));
            }
            let t_build = t0.elapsed();

            let m1 = read_mem_sample();
            let (a1, b1, _) = h.snapshot();

            let t1 = Instant::now();
            drop(keep);
            let t_drop = t1.elapsed();

            let (a2, _, r2) = h.snapshot();
            let alloc_delta = a2 - a0;
            let release_delta = r2 - r0;
            leaked_total += (alloc_delta as isize) - (release_delta as isize);

            regions_per_sb = (a1 - a0) / SANDBOXES_PER_ROUND;
            vbytes_per_sb = (b1 - b0) / SANDBOXES_PER_ROUND;

            let b_us = t_build.as_secs_f64() * 1e6 / SANDBOXES_PER_ROUND as f64;
            let d_us = t_drop.as_secs_f64() * 1e6 / SANDBOXES_PER_ROUND as f64;
            build_us.push(b_us);
            drop_us.push(d_us);
            total_us.push(b_us + d_us);

            pss_kib.push((m1.pss_kib - m0.pss_kib) as f64 / SANDBOXES_PER_ROUND as f64);
            pss_anon_kib
                .push((m1.pss_anon_kib - m0.pss_anon_kib) as f64 / SANDBOXES_PER_ROUND as f64);
            rss_anon_kib
                .push((m1.rss_anon_kib - m0.rss_anon_kib) as f64 / SANDBOXES_PER_ROUND as f64);
        }

        let (b_med, b_min, b_max) = stats(&build_us);
        let (d_med, d_min, d_max) = stats(&drop_us);
        let (t_med, t_min, t_max) = stats(&total_us);
        let (p_med, p_min, p_max) = stats(&pss_kib);
        let (pa_med, pa_min, pa_max) = stats(&pss_anon_kib);
        let (ra_med, ra_min, ra_max) = stats(&rss_anon_kib);

        println!(
            "## Part 1: Full SandboxFs::build + drop ({SANDBOXES_PER_ROUND} live sandboxes/round, {ROUNDS} rounds)"
        );
        println!("| metric | median | min..max |");
        println!("|---|---|---|");
        println!("| build time (us/sandbox) | {b_med:.1} | {b_min:.1}..{b_max:.1} |");
        println!("| drop time (us/sandbox) | {d_med:.1} | {d_min:.1}..{d_max:.1} |");
        println!("| build + drop (us/sandbox) | {t_med:.1} | {t_min:.1}..{t_max:.1} |");
        println!(
            "| Host::alloc_region calls / sandbox | {regions_per_sb} | exact (leaked={leaked_total}) |"
        );
        println!(
            "| allocated virtual bytes / sandbox | {} KiB ({:.2} MiB) | exact |",
            vbytes_per_sb / 1024,
            vbytes_per_sb as f64 / (1024.0 * 1024.0)
        );
        println!("| smaps_rollup Pss (KiB/sandbox) | {p_med:.1} | {p_min:.1}..{p_max:.1} |");
        println!(
            "| smaps_rollup Pss_Anon (KiB/sandbox) | {pa_med:.1} | {pa_min:.1}..{pa_max:.1} |"
        );
        println!("| status RssAnon (KiB/sandbox) | {ra_med:.1} | {ra_min:.1}..{ra_max:.1} |");
        assert_eq!(
            leaked_total, 0,
            "SandboxFs leaked {leaked_total} host regions!"
        );
    }

    fn bench_component_breakdown() {
        let h = counting_host();
        let content_host: Arc<dyn FileContentHost> = Arc::new(NoopContentHost);

        println!();
        println!("## Part 2: Per-component Host::alloc_region breakdown (1 sandbox)");
        println!("| step | alloc_region calls | virtual KiB |");
        println!("|---|---|---|");

        let mut total_calls = 0usize;
        let mut total_bytes = 0usize;
        let mut measure = |label: &str, f: &mut dyn FnMut()| {
            let (a0, b0, _) = h.snapshot();
            f();
            let (a1, b1, _) = h.snapshot();
            let dc = a1 - a0;
            let db = b1 - b0;
            total_calls += dc;
            total_bytes += db;
            println!("| {label} | {dc} | {} |", db / 1024);
        };

        let q = QuiescenceDomain::new();
        let mut tasks_opt = None;
        measure("TaskTables::new + stdin wait queue", &mut || {
            let tasks = Arc::new(TaskTables::new(Arc::clone(&q)).unwrap());
            let t = q.register();
            let _wq = tasks.wait_table().create_queue(&t).unwrap();
            tasks_opt = Some((tasks, _wq));
        });
        let (tasks, stdin_queue) = tasks_opt.unwrap();
        let thread = q.register();

        let mut vfs_opt = None;
        measure("Vfs::with_content_host (core tables + IPC)", &mut || {
            vfs_opt = Some(
                Vfs::with_content_host(Arc::clone(&tasks), Arc::clone(&content_host)).unwrap(),
            );
        });
        let vfs = vfs_opt.unwrap();

        let mut root_opt = None;
        let mut ctx_opt = None;
        measure(
            "/ (TmpFs root + mount_root + fs_ctx + 6 mountpoints)",
            &mut || {
                let root = TmpFs::new(
                    Arc::clone(&q),
                    &thread,
                    TmpFsConfig {
                        root_mode: 0o755,
                        ..TmpFsConfig::with_limits(None, None)
                    },
                    Arc::clone(vfs.mem_store()),
                )
                .unwrap();
                vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
                    .unwrap();
                let ctx = vfs.create_root_fs_context(&thread, 0).unwrap();
                for dir in [
                    b"/dev".as_slice(),
                    b"/proc",
                    b"/sys",
                    b"/tmp",
                    b"/run",
                    b"/run/rvisor",
                ] {
                    vfs.mkdir(&thread, ctx, dir, 0o755).unwrap();
                }
                root_opt = Some(root);
                ctx_opt = Some(ctx);
            },
        );
        let _root = root_opt.unwrap();
        let ctx = ctx_opt.unwrap();

        let mut devfs_opt = None;
        measure("/dev (DevFs + shm dir + mount_at)", &mut || {
            let devfs = DevFs::new(Arc::clone(&q), &thread).unwrap();
            let dev = devfs.filesystem();
            dev.create_entry(
                &thread,
                dev.root_dentry(),
                b"shm",
                &CreateInodeSpec::directory(0o1777),
                false,
            )
            .unwrap();
            vfs.mount_at(&thread, ctx, b"/dev", dev, MountFlags::RDONLY)
                .unwrap();
            devfs_opt = Some(devfs);
        });
        let _devfs = devfs_opt.unwrap();

        let mut devpts_opt = None;
        measure("/dev/pts (DevPtsFs + mount_at)", &mut || {
            let devpts = DevPtsFs::new(Arc::clone(&q), &thread, vfs.pty_registry()).unwrap();
            vfs.mount_at(
                &thread,
                ctx,
                b"/dev/pts",
                devpts.filesystem(),
                MountFlags::EMPTY,
            )
            .unwrap();
            devpts_opt = Some(devpts);
        });
        let _devpts = devpts_opt.unwrap();

        let mut shm_opt = None;
        measure("/dev/shm (mount_tmpfs)", &mut || {
            shm_opt = Some(
                vfs.mount_tmpfs(&thread, ctx, b"/dev/shm", TmpFsConfig::default())
                    .unwrap(),
            );
        });
        let _shm = shm_opt.unwrap();

        let mut proc_opt = None;
        measure("/proc (mount_procfs + sys/net dirs)", &mut || {
            let processes = ProcProcessRegistry::new();
            let procfs = vfs
                .mount_procfs(
                    &thread,
                    ctx,
                    b"/proc",
                    ProcFsConfig {
                        process_provider: Some(processes as _),
                        ..ProcFsConfig::default()
                    },
                )
                .unwrap();
            let proc = procfs.filesystem();
            let dir = CreateInodeSpec::directory(0o555);
            let (sys, pinned_sys) =
                match proc.create_entry(&thread, proc.root_dentry(), b"sys", &dir, false) {
                    Ok((d, _)) => (d, false),
                    Err(Errno::EEXIST) => (
                        proc.lookup_child_pinned(&thread, proc.root_dentry(), b"sys")
                            .unwrap(),
                        true,
                    ),
                    Err(e) => panic!("create /proc/sys: {e:?}"),
                };
            proc.create_entry(&thread, proc.root_dentry(), b"net", &dir, false)
                .unwrap();
            proc.create_entry(&thread, sys, b"net", &dir, false)
                .unwrap();
            if pinned_sys {
                proc.unpin_dentry(&thread, sys);
            }
            proc_opt = Some(procfs);
        });
        let _proc = proc_opt.unwrap();

        let mut sysfs_opt = None;
        measure("/sys (mount_sysfs)", &mut || {
            sysfs_opt = Some(
                vfs.mount_sysfs(&thread, ctx, b"/sys", SysFsConfig::default())
                    .unwrap(),
            );
        });
        let _sysfs = sysfs_opt.unwrap();

        let mut cgroup_opt = None;
        measure("/sys/fs/cgroup (mount_cgroupfs)", &mut || {
            cgroup_opt = Some(
                vfs.mount_cgroupfs(&thread, ctx, b"/sys/fs/cgroup", CgroupConfig::default())
                    .unwrap(),
            );
        });
        let _cgroup = cgroup_opt.unwrap();

        let mut tmp_opt = None;
        measure("/tmp (mount_tmpfs)", &mut || {
            tmp_opt = Some(
                vfs.mount_tmpfs(&thread, ctx, b"/tmp", TmpFsConfig::default())
                    .unwrap(),
            );
        });
        let _tmp = tmp_opt.unwrap();

        let mut guestfs_opt = None;
        measure("/run/rvisor (GuestFs + mount_at)", &mut || {
            let guestfs = GuestFs::new(
                Arc::clone(&q),
                &thread,
                Arc::clone(vfs.attr_store()),
                GuestFsConfig::new(JobId::new(0, 0), "", "", JobTier::OnDemand),
            )
            .unwrap();
            vfs.mount_at(
                &thread,
                ctx,
                b"/run/rvisor",
                guestfs.filesystem(),
                MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
            )
            .unwrap();
            guestfs_opt = Some(guestfs);
        });
        let _guestfs = guestfs_opt.unwrap();

        let fds = FdTable::with_default_limit();
        measure("console FDs 0/1/2 (create_anon_fd x3)", &mut || {
            for (stream, flags) in [
                (0u64, OpenFlags::RDONLY),
                (1u64, OpenFlags::WRONLY),
                (2u64, OpenFlags::WRONLY),
            ] {
                let _ = vfs
                    .create_anon_fd(
                        &thread,
                        &fds,
                        FileKind(FileKind::CUSTOM_BASE),
                        flags,
                        stream,
                        0,
                    )
                    .unwrap();
            }
        });

        println!(
            "| **TOTAL** | **{total_calls}** | **{}** |",
            total_bytes / 1024
        );

        // Clean teardown.
        vfs.close_all_fds(&thread, &fds);
        vfs.release_file_contents(&thread);
        vfs.unpin_fs_context(&thread, ctx);
        tasks.wait_table().destroy_queue(stdin_queue, &thread);
        drop(thread);
    }

    pub fn main() {
        let _ = counting_host();
        bench_full_sandbox_fs();
        bench_component_breakdown();
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    linux::main();
    #[cfg(not(target_os = "linux"))]
    println!("vfs_startup: Linux-only (LinuxHost)");
}
