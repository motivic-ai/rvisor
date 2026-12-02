#![forbid(unsafe_code)]

//! Fork+exec (`50 x /bin/true`) and isolated file-backed dense read-fault benchmarks on
//! `SeccompTrapPlatform`, comparing `MmConfig::file_fault_around_pages` windows (`1`, `16`,
//! `64`, `256`) in one `--release` invocation.
//!
//! Run with:
//! `cargo bench -p rvisor-kernel-sys --bench fork_exec_cost`

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod live {
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, Condvar, Mutex, OnceLock};
    use std::thread::{self, JoinHandle};
    use std::time::Instant;

    use rvisor_kernel_abi::mm::{MAP_FIXED, MAP_PRIVATE};
    use rvisor_kernel_arch::x86_64::X86_64;
    use rvisor_kernel_arch::{AddressSpaceLayout, Arch, Regs};
    use rvisor_kernel_core::{
        DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot,
        SpaceId, VcpuConfig, VcpuId, init_host,
    };
    use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
    use rvisor_kernel_fs::{FdTable, FileContentHost, MemFs, MountFlags, OpenFlags, Vfs};
    use rvisor_kernel_mm::{FileExtentInit, MmConfig, MmManager};
    use rvisor_kernel_platform::{LinuxHost, SeccompTrapPlatform};
    use rvisor_kernel_sys::{
        ElfImage, ElfLoadSpec, GuestMm, Kernel, KernelConfig, NewTask, NoInterp, TaskExit,
        TaskSpawner, load_elf64, run_guest_task,
    };
    use rvisor_kernel_table::{QuiescenceDomain, TableSet};
    use rvisor_kernel_task::{SpawnedTask, TaskHandleSet, TaskTables};

    const WINDOWS: [u32; 4] = [1, 16, 64, 256];
    const REPS: usize = 3;
    const FORK_EXEC_ITERS: usize = 50;
    const DENSE_FILE_PAGES: usize = 256;
    const PAGE: u64 = PAGE_SIZE as u64;
    const CODE_VA: u64 = 0x0000_0000_4000_0000;
    const DATA_VA: u64 = 0x0000_0001_0000_0000;
    const STACK_TOP: u64 = 0x0000_0000_7000_0000;
    const SYS_EXIT_GROUP: u64 = 231;

    // loop: mov al, [rdi]; add rdi, rdx; dec rsi; jnz loop; mov eax, 231; syscall
    const GUEST_READ_LOOP: [u8; 17] = [
        0x8a, 0x07, 0x48, 0x01, 0xd7, 0x48, 0xff, 0xce, 0x75, 0xf6, 0xb8, 0xe7, 0x00, 0x00, 0x00,
        0x0f, 0x05,
    ];

    static NEXT_VCPU: AtomicU32 = AtomicU32::new(1);

    fn next_vcpu_id() -> VcpuId {
        VcpuId(NEXT_VCPU.fetch_add(1, Ordering::Relaxed))
    }

    struct HostState {
        platform: Option<Arc<SeccompTrapPlatform>>,
    }

    fn host_state() -> &'static HostState {
        static STATE: OnceLock<HostState> = OnceLock::new();
        STATE.get_or_init(|| {
            let host: &'static LinuxHost = Box::leak(Box::new(LinuxHost::new()));
            let _ = init_host(host);
            let platform = SeccompTrapPlatform::new().ok().map(Arc::new);
            HostState { platform }
        })
    }

    /// Zero-overhead `Platform` wrapper counting `map`, `unmap`, `protect`,
    /// `destroy_address_space`, `reset_vcpu`, and `Exit::Fault` exits from `Platform::run`.
    struct CountingPlatform<P: Platform> {
        inner: Arc<P>,
        maps: AtomicU64,
        unmaps: AtomicU64,
        protects: AtomicU64,
        destroy_spaces: AtomicU64,
        resets: AtomicU64,
        faults: AtomicU64,
    }

    impl<P: Platform> CountingPlatform<P> {
        fn new(inner: Arc<P>) -> Arc<Self> {
            Arc::new(Self {
                inner,
                maps: AtomicU64::new(0),
                unmaps: AtomicU64::new(0),
                protects: AtomicU64::new(0),
                destroy_spaces: AtomicU64::new(0),
                resets: AtomicU64::new(0),
                faults: AtomicU64::new(0),
            })
        }

        fn reset(&self) {
            self.maps.store(0, Ordering::Relaxed);
            self.unmaps.store(0, Ordering::Relaxed);
            self.protects.store(0, Ordering::Relaxed);
            self.destroy_spaces.store(0, Ordering::Relaxed);
            self.resets.store(0, Ordering::Relaxed);
            self.faults.store(0, Ordering::Relaxed);
        }

        fn counts(&self) -> (u64, u64, u64, u64) {
            (
                self.maps.load(Ordering::Relaxed),
                self.unmaps.load(Ordering::Relaxed),
                self.faults.load(Ordering::Relaxed),
                self.destroy_spaces.load(Ordering::Relaxed),
            )
        }
    }

    impl<P: Platform> Platform for CountingPlatform<P> {
        fn caps(&self) -> PlatformCaps {
            self.inner.caps()
        }
        fn layout(&self) -> AddressSpaceLayout {
            self.inner.layout()
        }
        fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
            self.inner.new_address_space()
        }
        fn destroy_address_space(&self, space: SpaceId) -> Result<(), PlatformError> {
            self.destroy_spaces.fetch_add(1, Ordering::Relaxed);
            self.inner.destroy_address_space(space)
        }
        fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
            self.inner.new_vcpu(cfg)
        }
        fn destroy_vcpu(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
            self.inner.destroy_vcpu(vcpu)
        }
        fn reset_vcpu(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
            self.resets.fetch_add(1, Ordering::Relaxed);
            self.inner.reset_vcpu(vcpu)
        }
        fn map(
            &self,
            space: SpaceId,
            at: GuestRange,
            src: MapSource,
            prot: Prot,
        ) -> Result<(), PlatformError> {
            self.maps.fetch_add(1, Ordering::Relaxed);
            self.inner.map(space, at, src, prot)
        }
        fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
            self.protects.fetch_add(1, Ordering::Relaxed);
            self.inner.protect(space, at, prot)
        }
        fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
            self.unmaps.fetch_add(1, Ordering::Relaxed);
            self.inner.unmap(space, at)
        }
        fn run(
            &self,
            vcpu: VcpuId,
            space: SpaceId,
            regs: &mut Regs,
        ) -> Result<Exit, PlatformError> {
            let res = self.inner.run(vcpu, space, regs);
            if matches!(res, Ok(Exit::Fault { .. })) {
                self.faults.fetch_add(1, Ordering::Relaxed);
            }
            res
        }
        fn get_fp_state(&self, vcpu: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
            self.inner.get_fp_state(vcpu, out)
        }
        fn set_fp_state(&self, vcpu: VcpuId, bytes: &[u8]) -> Result<(), PlatformError> {
            self.inner.set_fp_state(vcpu, bytes)
        }
        fn kick(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
            self.inner.kick(vcpu)
        }
        fn set_dirty_tracking(&self, enabled: bool) -> Result<(), PlatformError> {
            self.inner.set_dirty_tracking(enabled)
        }
        fn take_dirty(&self) -> Option<DirtyFrames> {
            self.inner.take_dirty()
        }
    }

    struct BenchSpawner<P: Platform> {
        platform: Arc<P>,
        quiescence: Arc<QuiescenceDomain>,
        live: Arc<(Mutex<usize>, Condvar)>,
        threads: Mutex<Vec<JoinHandle<()>>>,
    }

    impl<P: Platform + 'static> BenchSpawner<P> {
        fn new(platform: Arc<P>, quiescence: Arc<QuiescenceDomain>) -> Arc<Self> {
            Arc::new(Self {
                platform,
                quiescence,
                live: Arc::new((Mutex::new(0), Condvar::new())),
                threads: Mutex::new(Vec::new()),
            })
        }

        fn join_all(&self) {
            let (lock, cv) = &*self.live;
            let mut guard = lock.lock().unwrap();
            while *guard > 0 {
                guard = cv.wait(guard).unwrap();
            }
            drop(guard);
            let handles: Vec<_> = self.threads.lock().unwrap().drain(..).collect();
            for h in handles {
                let _ = h.join();
            }
        }
    }

    struct LiveGuard(Arc<(Mutex<usize>, Condvar)>);
    impl Drop for LiveGuard {
        fn drop(&mut self) {
            let (lock, cv) = &*self.0;
            *lock.lock().unwrap() -= 1;
            cv.notify_all();
        }
    }

    impl<P: Platform + 'static> TaskSpawner for BenchSpawner<P> {
        fn spawn(&self, kernel: Arc<Kernel>, task: NewTask) -> Result<(), NewTask> {
            *self.live.0.lock().unwrap() += 1;
            let guard = LiveGuard(Arc::clone(&self.live));
            let platform = Arc::clone(&self.platform);
            let quiescence = Arc::clone(&self.quiescence);
            let slot = Arc::new(Mutex::new(Some(task)));
            let thread_slot = Arc::clone(&slot);
            let res = thread::Builder::new()
                .name("bench-task".into())
                .spawn(move || {
                    let _guard = guard;
                    let Some(task) = thread_slot.lock().unwrap().take() else {
                        return;
                    };
                    let mut thread = quiescence.register();
                    match platform.new_vcpu(&VcpuConfig {
                        id: next_vcpu_id(),
                        cpu_features: Default::default(),
                    }) {
                        Ok(vcpu) => {
                            let _ = run_guest_task(&kernel, task, vcpu, &mut thread);
                            let _ = platform.destroy_vcpu(vcpu);
                        }
                        Err(_) => kernel.discard_task(task, &thread),
                    }
                });
            match res {
                Ok(h) => {
                    let mut threads = self.threads.lock().unwrap();
                    threads.retain(|t| !t.is_finished());
                    threads.push(h);
                    Ok(())
                }
                Err(_) => match slot.lock().unwrap().take() {
                    Some(task) => Err(task),
                    None => Ok(()),
                },
            }
        }
    }

    #[derive(Clone, Copy)]
    struct ForkExecSample {
        total_ms: f64,
        maps: u64,
        unmaps: u64,
        faults: u64,
    }

    fn run_fork_exec_once(
        base_platform: &Arc<SeccompTrapPlatform>,
        busybox_bytes: &[u8],
        file_fault_around_pages: u32,
    ) -> ForkExecSample {
        let platform = CountingPlatform::new(Arc::clone(base_platform));
        let quiescence = QuiescenceDomain::new();
        let pool = Arc::new(ExtentPool::with_min_slab_pages(512));
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).expect("TaskTables::new"));
        let mm = Arc::new(
            MmManager::new(
                tasks.table_set(),
                Arc::clone(&pool),
                Arc::clone(&platform),
                MmConfig {
                    file_fault_around_pages,
                    ..MmConfig::default()
                },
            )
            .expect("MmManager::new"),
        );
        let vfs = Vfs::with_content_host(
            Arc::clone(&tasks),
            Arc::clone(&mm) as Arc<dyn FileContentHost>,
        )
        .expect("Vfs::with_content_host");
        let mut thread = quiescence.register();
        let root = MemFs::new(
            Arc::clone(&quiescence),
            &thread,
            Arc::clone(vfs.mem_store()),
        )
        .expect("MemFs::new");
        vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
            .expect("mount_root");
        let fs_ctx = vfs
            .create_root_fs_context(&thread, 0o022)
            .expect("create_root_fs_context");

        // Install /bin/busybox and symlinks /bin/sh, /bin/true in MemFs.
        let setup_fds = FdTable::with_default_limit();
        vfs.mkdir(&thread, fs_ctx, b"/bin", 0o755)
            .expect("mkdir /bin");
        let bb_fd = vfs
            .open(
                &thread,
                fs_ctx,
                &setup_fds,
                b"/bin/busybox",
                OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::TRUNC,
                0o755,
            )
            .expect("create /bin/busybox");
        let mut off = 0usize;
        while off < busybox_bytes.len() {
            let n = vfs
                .write(&thread, &setup_fds, bb_fd, &busybox_bytes[off..])
                .expect("write /bin/busybox");
            off += n;
        }
        vfs.close(&thread, &setup_fds, bb_fd)
            .expect("close /bin/busybox");
        vfs.symlink(&thread, fs_ctx, b"/bin/busybox", b"/bin/sh")
            .expect("symlink /bin/sh");
        vfs.symlink(&thread, fs_ctx, b"/bin/busybox", b"/bin/true")
            .expect("symlink /bin/true");

        // Pre-promote /bin/busybox into a resident FileContent so execve maps it directly.
        let bb_fc = {
            let rd = vfs
                .open(
                    &thread,
                    fs_ctx,
                    &setup_fds,
                    b"/bin/busybox",
                    OpenFlags::RDONLY,
                    0,
                )
                .expect("open /bin/busybox");
            let fc = vfs
                .file_content_for_fd(&thread, &setup_fds, rd)
                .expect("file_content_for_fd")
                .expect("busybox FileContent");
            vfs.close(&thread, &setup_fds, rd).expect("close rd");
            fc
        };

        let spawner = BenchSpawner::new(Arc::clone(&platform), Arc::clone(&quiescence));
        let kernel = Kernel::new(KernelConfig {
            platform: Arc::clone(&platform) as Arc<dyn Platform>,
            mm: Arc::clone(&mm) as Arc<dyn GuestMm>,
            tasks: Arc::clone(&tasks),
            vfs: Some(Arc::clone(&vfs)),
            net: None,
            spawner: Arc::clone(&spawner) as Arc<dyn TaskSpawner>,
            guest_cpu: rvisor_kernel_arch::CpuFeatures::default(),
        });

        let as_handle = mm
            .create_address_space(&thread)
            .expect("create_address_space");
        let SpawnedTask {
            mut owner,
            thread_group,
            ..
        } = tasks
            .spawn_init_process(
                &thread,
                TaskHandleSet {
                    address_space: as_handle,
                    ..TaskHandleSet::default()
                },
            )
            .expect("spawn_init_process");

        let script =
            format!("i=0; while [ $i -lt {FORK_EXEC_ITERS} ]; do /bin/true; i=$((i+1)); done");
        let argv: &[&[u8]] = &[b"/bin/sh", b"-c", script.as_bytes()];
        let spec = ElfLoadSpec::new(argv, &[b"PATH=/bin"]);
        let loaded = load_elf64(
            &*mm,
            &thread,
            as_handle,
            ElfImage::Content(bb_fc),
            &mut NoInterp,
            &spec,
        )
        .expect("load_elf64");
        loaded.install_into_task(&tasks, &mut owner);

        let init = NewTask {
            owner,
            thread_group,
            address_space: as_handle,
            files: Some(FdTable::with_default_limit()),
            fs_ctx: Some(fs_ctx),
        };

        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: next_vcpu_id(),
                cpu_features: Default::default(),
            })
            .expect("new_vcpu");

        platform.reset();
        let t0 = Instant::now();
        let outcome = run_guest_task(&kernel, init, vcpu, &mut thread).expect("run_guest_task");
        let elapsed = t0.elapsed();
        assert_eq!(outcome, TaskExit::GroupExited(0));
        spawner.join_all();
        let _ = platform.destroy_vcpu(vcpu);

        let (maps, unmaps, faults, _destroys) = platform.counts();
        drop(kernel);
        drop(spawner);
        drop(vfs);
        drop(root);
        drop(mm);

        ForkExecSample {
            total_ms: elapsed.as_secs_f64() * 1e3,
            maps,
            unmaps,
            faults,
        }
    }

    #[derive(Clone, Copy)]
    struct DenseSample {
        total_us: f64,
        maps: u64,
        unmaps: u64,
        faults: u64,
    }

    fn run_dense_file_fault_once(
        base_platform: &Arc<SeccompTrapPlatform>,
        file_fault_around_pages: u32,
    ) -> DenseSample {
        let platform = CountingPlatform::new(Arc::clone(base_platform));
        let pool = Arc::new(ExtentPool::with_min_slab_pages(512));
        let tables = TableSet::new(QuiescenceDomain::new());
        let mm = MmManager::new(
            &tables,
            Arc::clone(&pool),
            Arc::clone(&platform),
            MmConfig {
                file_fault_around_pages,
                ..MmConfig::default()
            },
        )
        .expect("MmManager::new");
        let thread = mm.quiescence().register();
        let as_h = mm
            .create_address_space(&thread)
            .expect("create_address_space");
        let space = mm.platform_space(as_h).expect("platform_space");

        mm.map_initial_segment(
            &thread,
            as_h,
            CODE_VA,
            PAGE,
            Prot::READ.union(Prot::EXEC),
            0,
            &GUEST_READ_LOOP,
            true,
        )
        .expect("map code");

        // Build a single 256-page contiguous resident FileContent.
        let backing = pool
            .alloc_extent(DENSE_FILE_PAGES as u32)
            .expect("alloc 256-page extent");
        let fc = mm
            .create_file_content_from_extents(
                &thread,
                (DENSE_FILE_PAGES as u64) * PAGE,
                &[FileExtentInit {
                    file_page: 0,
                    slice: backing,
                    share_ref: false,
                    cow_on_write: true,
                }],
            )
            .expect("create_file_content_from_extents");
        let va = mm
            .mmap_file(
                &thread,
                as_h,
                DATA_VA,
                (DENSE_FILE_PAGES as u64) * PAGE,
                Prot::READ,
                MAP_PRIVATE | MAP_FIXED,
                fc,
                0,
            )
            .expect("mmap_file");
        assert_eq!(va, DATA_VA);

        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: next_vcpu_id(),
                cpu_features: Default::default(),
            })
            .expect("new_vcpu");
        let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP - 64);
        regs.rdi = DATA_VA;
        regs.rsi = DENSE_FILE_PAGES as u64;
        regs.rdx = PAGE;

        platform.reset();
        let t0 = Instant::now();
        loop {
            match platform.run(vcpu, space, &mut regs).expect("platform.run") {
                Exit::Fault { addr, access } => {
                    mm.handle_fault(as_h, addr, access).expect("handle_fault");
                }
                Exit::Syscall => {
                    assert_eq!(X86_64::syscall_nr(&regs), SYS_EXIT_GROUP);
                    break;
                }
                other => panic!("unexpected guest exit: {other:?}"),
            }
        }
        mm.destroy_address_space(&thread, as_h)
            .expect("destroy_address_space");
        let elapsed = t0.elapsed();

        let (maps, unmaps, faults, _destroys) = platform.counts();
        let _ = platform.destroy_vcpu(vcpu);
        mm.destroy_file_content(&thread, fc)
            .expect("destroy_file_content");
        drop(mm);
        assert_eq!(pool.live_frames(), 0);

        DenseSample {
            total_us: elapsed.as_secs_f64() * 1e6,
            maps,
            unmaps,
            faults,
        }
    }

    fn stats(mut vals: Vec<f64>) -> (f64, f64, f64) {
        vals.sort_by(f64::total_cmp);
        (vals[0], vals[vals.len() / 2], vals[vals.len() - 1])
    }

    pub fn run() {
        let Some(platform) = host_state().platform.clone() else {
            println!("skipped: SeccompTrapPlatform unsupported on this host");
            return;
        };

        let loadavg = fs::read_to_string("/proc/loadavg")
            .unwrap_or_default()
            .trim()
            .to_string();
        println!("=== fork_exec_cost (SeccompTrapPlatform, reps={REPS}) loadavg: {loadavg} ===");

        // 1. Isolated 256-page resident file dense read-fault microbench (interleaved reps).
        println!(
            "\n[1] Isolated 256-page resident FileContent dense read-fault + destroy_address_space:"
        );
        println!(
            "{:<10} {:>10} {:>10} {:>10} {:>10} {:>8} {:>8} {:>8}",
            "window", "min_us", "med_us", "max_us", "med_us/pg", "faults", "maps", "unmaps"
        );
        let mut dense_times: [Vec<f64>; WINDOWS.len()] = Default::default();
        let mut dense_last = [DenseSample {
            total_us: 0.0,
            maps: 0,
            unmaps: 0,
            faults: 0,
        }; WINDOWS.len()];
        for _ in 0..REPS {
            for (i, &w) in WINDOWS.iter().enumerate() {
                let s = run_dense_file_fault_once(&platform, w);
                dense_times[i].push(s.total_us);
                dense_last[i] = s;
            }
        }
        for (i, &w) in WINDOWS.iter().enumerate() {
            let (min, med, max) = stats(dense_times[i].clone());
            let last = dense_last[i];
            println!(
                "{:<10} {:>10.1} {:>10.1} {:>10.1} {:>10.2} {:>8} {:>8} {:>8}",
                w,
                min,
                med,
                max,
                med / (DENSE_FILE_PAGES as f64),
                last.faults,
                last.maps,
                last.unmaps
            );
        }

        // 2. 50 x /bin/true (fork + execve + wait4) via host /bin/busybox (interleaved reps).
        let busybox_path = [Path::new("/bin/busybox"), Path::new("/usr/bin/busybox")]
            .into_iter()
            .find(|p| p.exists());
        let Some(bb_path) = busybox_path else {
            println!("\n[2] skipped: /bin/busybox not found on host");
            return;
        };
        let busybox_bytes = fs::read(bb_path).expect("read /bin/busybox");
        println!(
            "\n[2] {FORK_EXEC_ITERS} x /bin/true (fork + execve + wait4, {} KiB static busybox):",
            busybox_bytes.len() / 1024
        );
        println!(
            "{:<10} {:>10} {:>10} {:>10} {:>10} {:>10} {:>10} {:>10}",
            "window", "min_ms", "med_ms", "max_ms", "ms/iter", "faults", "maps", "unmaps"
        );
        let mut fe_times: [Vec<f64>; WINDOWS.len()] = Default::default();
        let mut fe_last = [ForkExecSample {
            total_ms: 0.0,
            maps: 0,
            unmaps: 0,
            faults: 0,
        }; WINDOWS.len()];
        for _ in 0..REPS {
            for (i, &w) in WINDOWS.iter().enumerate() {
                let s = run_fork_exec_once(&platform, &busybox_bytes, w);
                fe_times[i].push(s.total_ms);
                fe_last[i] = s;
            }
        }
        for (i, &w) in WINDOWS.iter().enumerate() {
            let (min, med, max) = stats(fe_times[i].clone());
            let last = fe_last[i];
            println!(
                "{:<10} {:>10.2} {:>10.2} {:>10.2} {:>10.3} {:>10} {:>10} {:>10}",
                w,
                min,
                med,
                max,
                med / (FORK_EXEC_ITERS as f64),
                last.faults,
                last.maps,
                last.unmaps
            );
        }
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    live::run();
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    println!("skipped: fork_exec_cost needs Linux x86-64");
}
