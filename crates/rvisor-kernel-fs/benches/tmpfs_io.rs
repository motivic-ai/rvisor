#![forbid(unsafe_code)]

//! `tmpfs` regular-file cost through the public [`Vfs`] API: small-file create, unlink,
//! small and page-sized `pread`, and 64 KiB sequential write / overwrite / read throughput,
//! for files kept inline (the default until a file is first `mmap`ed) and files moved into
//! an F3 `FileContent` right after create (what every file would cost if created paged).
//!
//! Runs on Linux with the real `LinuxHost`, an `ExtentPool` with the warden's 2 MiB slabs
//! and one live guest page in it (a sandbox pool always holds guest memory), and an
//! `MmManager` over a no-op platform (no guest runs; file I/O never reaches the platform).
//!
//! Run with:
//! `cargo bench -p rvisor-kernel-fs --bench tmpfs_io`
//! (`-- --reps <n>` to change repetitions, default 5).

#[cfg(target_os = "linux")]
mod live {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Instant;

    use rvisor_kernel_arch::arm64::{self, ARM64_LAYOUT};
    use rvisor_kernel_arch::x86_64::{self, X86_64_LAYOUT};
    use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, Regs as PlatformRegs};
    use rvisor_kernel_core::{
        DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot,
        SpaceId, VcpuConfig, VcpuId, init_host,
    };
    use rvisor_kernel_frames::ExtentPool;
    use rvisor_kernel_fs::{FdTable, FileContentHost, OpenFlags, TmpFsConfig, Vfs};
    use rvisor_kernel_mm::{MmConfig, MmManager};
    use rvisor_kernel_platform::LinuxHost;
    use rvisor_kernel_table::QuiescenceDomain;
    use rvisor_kernel_task::TaskTables;

    const SMALL: usize = 100;
    const FILES: usize = 2000;
    const SMALL_OPS: usize = 100_000;
    const CHUNK: usize = 64 * 1024;
    const BIG: usize = 16 * 1024 * 1024;

    struct NoopPlatform {
        next_space: AtomicU64,
    }

    impl Platform for NoopPlatform {
        fn caps(&self) -> PlatformCaps {
            PlatformCaps {
                arch: host_arch(),
                cpu_feature_masking: false,
                native_dirty_tracking: false,
                precise_fault_access: false,
                device_mapping: false,
                vcpu_thread_movable: true,
                fp_state: match host_arch() {
                    ArchKind::Arm64 => arm64::DEFAULT_FP_LAYOUT,
                    ArchKind::X86_64 => x86_64::DEFAULT_FP_LAYOUT,
                },
            }
        }
        fn layout(&self) -> AddressSpaceLayout {
            match host_arch() {
                ArchKind::Arm64 => ARM64_LAYOUT,
                ArchKind::X86_64 => X86_64_LAYOUT,
            }
        }
        fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
            Ok(SpaceId(self.next_space.fetch_add(1, Ordering::Relaxed)))
        }
        fn destroy_address_space(&self, _: SpaceId) -> Result<(), PlatformError> {
            Ok(())
        }
        fn new_vcpu(&self, _: &VcpuConfig) -> Result<VcpuId, PlatformError> {
            Err(PlatformError::Unsupported)
        }
        fn destroy_vcpu(&self, _: VcpuId) -> Result<(), PlatformError> {
            Err(PlatformError::Unsupported)
        }
        fn map(
            &self,
            _: SpaceId,
            _: GuestRange,
            _: MapSource,
            _: Prot,
        ) -> Result<(), PlatformError> {
            Ok(())
        }
        fn protect(&self, _: SpaceId, _: GuestRange, _: Prot) -> Result<(), PlatformError> {
            Ok(())
        }
        fn unmap(&self, _: SpaceId, _: GuestRange) -> Result<(), PlatformError> {
            Ok(())
        }
        fn run(&self, _: VcpuId, _: SpaceId, _: &mut PlatformRegs) -> Result<Exit, PlatformError> {
            Err(PlatformError::Unsupported)
        }
        fn get_fp_state(&self, _: VcpuId, _: &mut [u8]) -> Result<(), PlatformError> {
            Err(PlatformError::Unsupported)
        }
        fn set_fp_state(&self, _: VcpuId, _: &[u8]) -> Result<(), PlatformError> {
            Err(PlatformError::Unsupported)
        }
        fn kick(&self, _: VcpuId) -> Result<(), PlatformError> {
            Ok(())
        }
        fn set_dirty_tracking(&self, _: bool) -> Result<(), PlatformError> {
            Err(PlatformError::Unsupported)
        }
        fn take_dirty(&self) -> Option<DirtyFrames> {
            None
        }
    }

    fn host_arch() -> ArchKind {
        if cfg!(target_arch = "aarch64") {
            ArchKind::Arm64
        } else {
            ArchKind::X86_64
        }
    }

    #[derive(Default)]
    struct Sample {
        create_ns: f64,
        unlink_ns: f64,
        pread_small_ns: f64,
        pread_page_ns: f64,
        write_mbs: f64,
        overwrite_mbs: f64,
        read_mbs: f64,
    }

    fn ns_per(start: Instant, n: usize) -> f64 {
        start.elapsed().as_nanos() as f64 / n as f64
    }

    fn mb_per_s(start: Instant, bytes: usize) -> f64 {
        bytes as f64 / start.elapsed().as_secs_f64() / 1e6
    }

    fn run_once(rep: usize, paged: bool) -> Sample {
        let quiescence = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).expect("TaskTables"));
        let pool = Arc::new(ExtentPool::with_min_slab_pages(512));
        let guest_page = pool.alloc_extent(1).expect("guest page");
        let mm = Arc::new(
            MmManager::new(
                tasks.table_set(),
                Arc::clone(&pool),
                Arc::new(NoopPlatform {
                    next_space: AtomicU64::new(1),
                }),
                MmConfig::default(),
            )
            .expect("MmManager"),
        );
        let vfs = new_vfs(&tasks, Arc::clone(&mm) as Arc<dyn FileContentHost>);
        let thread = quiescence.register();
        let root = rvisor_kernel_fs::MemFs::new(
            Arc::clone(&quiescence),
            &thread,
            Arc::clone(vfs.mem_store()),
        )
        .expect("MemFs");
        vfs.mount_root(
            &thread,
            root.filesystem(),
            rvisor_kernel_fs::MountFlags::EMPTY,
        )
        .expect("mount root");
        let ctx = vfs.create_root_fs_context(&thread, 0o022).expect("fs ctx");
        vfs.mkdir(&thread, ctx, b"/tmp", 0o1777).expect("mkdir");
        let _tmp = vfs
            .mount_tmpfs(&thread, ctx, b"/tmp", TmpFsConfig::with_limits(None, None))
            .expect("tmpfs");
        let fds = FdTable::with_default_limit();
        let rw = OpenFlags(rvisor_kernel_fs::O_RDWR);
        let create = OpenFlags(rvisor_kernel_fs::O_RDWR | rvisor_kernel_fs::O_CREAT);
        let small = [0x5au8; SMALL];
        let mut out = Sample::default();
        let open_new = |name: &[u8]| {
            let fd = vfs.open(&thread, ctx, &fds, name, create, 0o644).unwrap();
            if paged {
                vfs.file_content_for_fd(&thread, &fds, fd)
                    .unwrap()
                    .expect("FileContent");
            }
            fd
        };

        let names: Vec<Vec<u8>> = (0..FILES)
            .map(|i| format!("/tmp/f{rep}_{i}").into_bytes())
            .collect();
        let t = Instant::now();
        for name in &names {
            let fd = open_new(name);
            vfs.write(&thread, &fds, fd, &small).unwrap();
            vfs.close(&thread, &fds, fd).unwrap();
        }
        out.create_ns = ns_per(t, FILES);

        let fd = vfs.open(&thread, ctx, &fds, &names[0], rw, 0).unwrap();
        let mut buf = vec![0u8; 4096];
        let t = Instant::now();
        for _ in 0..SMALL_OPS {
            vfs.pread(&thread, &fds, fd, 0, &mut buf[..SMALL]).unwrap();
        }
        out.pread_small_ns = ns_per(t, SMALL_OPS);
        vfs.pwrite(&thread, &fds, fd, 0, &buf).unwrap();
        let t = Instant::now();
        for _ in 0..SMALL_OPS {
            vfs.pread(&thread, &fds, fd, 0, &mut buf).unwrap();
        }
        out.pread_page_ns = ns_per(t, SMALL_OPS);
        vfs.close(&thread, &fds, fd).unwrap();

        let t = Instant::now();
        for name in &names {
            vfs.unlink(&thread, ctx, name).unwrap();
        }
        out.unlink_ns = ns_per(t, FILES);

        let big = vec![0xa5u8; CHUNK];
        let fd = open_new(b"/tmp/big");
        let t = Instant::now();
        for _ in 0..BIG / CHUNK {
            vfs.write(&thread, &fds, fd, &big).unwrap();
        }
        out.write_mbs = mb_per_s(t, BIG);
        let t = Instant::now();
        for i in 0..BIG / CHUNK {
            vfs.pwrite(&thread, &fds, fd, (i * CHUNK) as u64, &big)
                .unwrap();
        }
        out.overwrite_mbs = mb_per_s(t, BIG);
        let mut rbuf = vec![0u8; CHUNK];
        let t = Instant::now();
        for i in 0..BIG / CHUNK {
            vfs.pread(&thread, &fds, fd, (i * CHUNK) as u64, &mut rbuf)
                .unwrap();
        }
        out.read_mbs = mb_per_s(t, BIG);
        assert_eq!(rbuf, big);
        vfs.close(&thread, &fds, fd).unwrap();
        vfs.unlink(&thread, ctx, b"/tmp/big").unwrap();

        vfs.close_all_fds(&thread, &fds);
        vfs.unpin_fs_context(&thread, ctx);
        pool.release_range(guest_page).unwrap();
        out
    }

    fn new_vfs(tasks: &Arc<TaskTables>, content: Arc<dyn FileContentHost>) -> Arc<Vfs> {
        Vfs::with_content_host(Arc::clone(tasks), content).expect("Vfs")
    }

    fn row(name: &str, unit: &str, mut v: Vec<f64>) {
        v.sort_by(f64::total_cmp);
        println!(
            "{name:<24} | {:>10.1} {unit:<6} | spread [{:.1}..{:.1}]",
            v[v.len() / 2],
            v[0],
            v[v.len() - 1]
        );
    }

    pub fn main() {
        let host: &'static LinuxHost = Box::leak(Box::new(LinuxHost::new()));
        init_host(host).expect("init_host");
        let mut reps = 5usize;
        let args: Vec<String> = std::env::args().collect();
        if let Some(i) = args.iter().position(|a| a == "--reps") {
            reps = args.get(i + 1).and_then(|s| s.parse().ok()).unwrap_or(reps);
        }
        let mut inline = Vec::new();
        let mut paged = Vec::new();
        for rep in 0..reps {
            inline.push(run_once(2 * rep, false));
            paged.push(run_once(2 * rep + 1, true));
        }
        println!("tmpfs_io ({reps} reps, median [min..max])");
        for (title, samples) in [
            ("inline until first mmap (default)", &inline),
            ("FileContent from create (mmap'd file)", &paged),
        ] {
            println!("-- {title}");
            let col = |f: fn(&Sample) -> f64| samples.iter().map(f).collect::<Vec<_>>();
            row("create+write100+close", "ns", col(|s| s.create_ns));
            row("unlink", "ns", col(|s| s.unlink_ns));
            row("pread 100 B", "ns", col(|s| s.pread_small_ns));
            row("pread 4 KiB", "ns", col(|s| s.pread_page_ns));
            row("append write 64 KiB", "MB/s", col(|s| s.write_mbs));
            row("overwrite 64 KiB", "MB/s", col(|s| s.overwrite_mbs));
            row("read 64 KiB", "MB/s", col(|s| s.read_mbs));
        }
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    live::main();
}
