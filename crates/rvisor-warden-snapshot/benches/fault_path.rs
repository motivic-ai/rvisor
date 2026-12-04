#![forbid(unsafe_code)]

//! Anonymous demand-zero page-fault path through `MmManager::handle_fault` on live
//! x86-64 platforms, comparing `MmConfig::fault_around_pages` windows in one run.
//!
//! A raw guest loop stores one byte per page over a fresh anonymous `mmap`; every
//! `Exit::Fault` goes to `handle_fault`. Rows report touch µs/page, the share of it
//! spent inside `handle_fault`, traps per run, and (sparse pass) the host memory
//! committed for 64 touched pages spread over 16 MiB, before and after one Full
//! snapshot capture (`SnapshotEngine::capture_snapshot` into a `MemoryStore`).
//!
//! Run with:
//! `cargo bench -p rvisor-warden-snapshot --bench fault_path`
//! (`-- --reps <n>` to change repetitions, default 7).

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod live {
    use std::collections::HashMap;
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use std::sync::Arc;
    use std::time::Instant;

    use rvisor_blob::{BlobStore, MemoryStore};
    use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE};
    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::x86_64::X86_64;
    use rvisor_kernel_core::{
        Exit, ExtentRun, GuestRange, MapSource, Platform, Prot, VcpuConfig, VcpuId, init_host,
    };
    use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
    use rvisor_kernel_mm::{MmConfig, MmManager};
    use rvisor_kernel_platform::{
        BackingRegistry, KvmPlatform, LinuxHost, PtracePlatform, SeccompTrapPlatform,
    };
    use rvisor_kernel_table::{QuiescenceDomain, TableSet};
    use rvisor_kernel_task::{StopTheWorldCoordinator, TaskTables};
    use rvisor_protocol::{HostArch, JobId};
    use rvisor_warden_snapshot::{CaptureInput, CaptureOptions, SnapshotEngine, SnapshotLineage};

    const PAGE: u64 = PAGE_SIZE as u64;
    const CODE_VA: u64 = 0x0000_0000_4000_0000;
    const DATA_VA: u64 = 0x0000_0001_0000_0000;
    const STACK_TOP: u64 = 0x0000_0000_7000_0000;
    const DENSE_PAGES: u64 = 1024;
    const SPARSE_PAGES: u64 = 4096;
    const SPARSE_STRIDE: u64 = 64;
    const SLAB_PAGES: u32 = 512;
    const SYS_EXIT_GROUP: u64 = 231;

    // loop: mov byte [rdi], 1; add rdi, rdx; dec rsi; jnz loop; mov eax, 231; syscall
    const GUEST: [u8; 18] = [
        0xc6, 0x07, 0x01, 0x48, 0x01, 0xd7, 0x48, 0xff, 0xce, 0x75, 0xf5, 0xb8, 0xe7, 0x00, 0x00,
        0x00, 0x0f, 0x05,
    ];

    struct Sample {
        touch_ns: u64,
        mmap_ns: u64,
        handle_ns: u64,
        faults: u64,
        stub_rss_kib: Option<u64>,
        warden_shmem_kib: i64,
        live_frames: usize,
        capture: Option<CaptureSample>,
    }

    struct CaptureSample {
        capture_us: u64,
        scanned: u64,
        zero_folded: u64,
        zero_discarded: u64,
        memfd_before_kib: u64,
        memfd_after_kib: u64,
        shmem_delta_kib: i64,
    }

    fn proc_kib(path: &str, key: &str) -> Option<u64> {
        let text = fs::read_to_string(path).ok()?;
        let line = text.lines().find(|l| l.starts_with(key))?;
        line[key.len()..].split_whitespace().next()?.parse().ok()
    }

    /// Host memory committed (`st_blocks`) across this process's memfds, one count per inode.
    fn memfd_committed_kib() -> u64 {
        let mut inodes = HashMap::new();
        for entry in fs::read_dir("/proc/self/fd")
            .into_iter()
            .flatten()
            .flatten()
        {
            let path = entry.path();
            let is_memfd =
                fs::read_link(&path).is_ok_and(|t| t.to_string_lossy().starts_with("/memfd:"));
            if let Some(m) = is_memfd.then(|| fs::metadata(&path).ok()).flatten() {
                inodes.insert((m.dev(), m.ino()), m.blocks() / 2);
            }
        }
        inodes.values().sum()
    }

    fn capture_full<P: Platform>(
        mm: &MmManager<P>,
        as_h: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::AddressSpace>,
        discard_zero_pages: bool,
    ) -> Result<CaptureSample, String> {
        let tasks = TaskTables::new(Arc::clone(mm.quiescence())).map_err(|e| format!("{e:?}"))?;
        let stw = StopTheWorldCoordinator::new();
        let input = CaptureInput {
            tasks: &tasks,
            stw: &stw,
            quiescence: mm.quiescence(),
            clock_rebase: None,
            mm: Some(mm),
            address_spaces: &[(1, as_h)],
            file_contents: &[],
            tables: &[],
            secrets_provider: None,
        };
        let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
        let mut options = CaptureOptions::durable_full(JobId::new(1, 1), HostArch::X86_64);
        options.discard_zero_pages = discard_zero_pages;
        let memfd_before_kib = memfd_committed_kib();
        let shmem_before = proc_kib("/proc/self/status", "RssShmem:").unwrap_or(0) as i64;
        let t = Instant::now();
        let snap = SnapshotEngine::capture_snapshot(
            &input,
            &store,
            options,
            &mut SnapshotLineage::new(),
            |_| {},
        )
        .map_err(|e| format!("capture: {e:?}"))?;
        let capture_us = t.elapsed().as_micros() as u64;
        let shmem_after = proc_kib("/proc/self/status", "RssShmem:").unwrap_or(0) as i64;
        Ok(CaptureSample {
            capture_us,
            scanned: snap.stats.dirty_pages_scanned,
            zero_folded: snap.stats.zero_pages_folded,
            zero_discarded: snap.stats.zero_pages_discarded,
            memfd_before_kib,
            memfd_after_kib: memfd_committed_kib(),
            shmem_delta_kib: shmem_after - shmem_before,
        })
    }

    fn run_once<P: Platform>(
        platform: &Arc<P>,
        (fault_around, fault_around_max): (u32, u32),
        pages: u64,
        stride_pages: u64,
        capture_discarding: Option<bool>,
        stub_pid: &dyn Fn(&P, rvisor_kernel_core::SpaceId) -> Option<i32>,
    ) -> Result<Sample, String> {
        let pool = Arc::new(ExtentPool::with_min_slab_pages(SLAB_PAGES));
        let tables = TableSet::new(QuiescenceDomain::new());
        let config = MmConfig {
            fault_around_pages: fault_around,
            fault_around_max_pages: fault_around_max,
            ..MmConfig::default()
        };
        let mm = MmManager::new(&tables, Arc::clone(&pool), Arc::clone(platform), config)
            .map_err(|e| format!("MmManager::new: {e:?}"))?;
        let thread = mm.quiescence().register();
        let as_h = mm
            .create_address_space(&thread)
            .map_err(|e| format!("create_address_space: {e:?}"))?;
        let space = mm.platform_space(as_h).map_err(|e| format!("{e:?}"))?;
        let result = (|| {
            mm.map_initial_segment(
                &thread,
                as_h,
                CODE_VA,
                PAGE,
                Prot::READ.union(Prot::EXEC),
                0,
                &GUEST,
                true,
            )
            .map_err(|e| format!("map code: {e:?}"))?;
            mm.map_stack(&thread, as_h, STACK_TOP, 4 * PAGE)
                .map_err(|e| format!("map stack: {e:?}"))?;
            let vcpu = platform
                .new_vcpu(&VcpuConfig {
                    id: VcpuId(0),
                    cpu_features: Default::default(),
                })
                .map_err(|e| format!("new_vcpu: {e:?}"))?;

            let shmem_before = proc_kib("/proc/self/status", "RssShmem:").unwrap_or(0) as i64;
            let t_mmap = Instant::now();
            mm.mmap_anonymous(
                &thread,
                as_h,
                DATA_VA,
                pages * PAGE,
                Prot::READ.union(Prot::WRITE),
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
            )
            .map_err(|e| format!("mmap: {e:?}"))?;
            let mmap_ns = t_mmap.elapsed().as_nanos() as u64;

            let mut regs = X86_64::init_user_regs(CODE_VA, STACK_TOP - 64);
            regs.rdi = DATA_VA;
            regs.rsi = pages / stride_pages;
            regs.rdx = stride_pages * PAGE;
            let mut faults = 0u64;
            let mut handle_ns = 0u64;
            let t_touch = Instant::now();
            let run_res = loop {
                match platform.run(vcpu, space, &mut regs) {
                    Ok(Exit::Fault { addr, access }) => {
                        faults += 1;
                        let t = Instant::now();
                        if let Err(e) = mm.handle_fault(as_h, addr, access) {
                            break Err(format!("handle_fault {addr:#x}: {e:?}"));
                        }
                        handle_ns += t.elapsed().as_nanos() as u64;
                    }
                    Ok(Exit::Syscall) if regs.orig_rax == SYS_EXIT_GROUP => break Ok(()),
                    other => break Err(format!("unexpected exit {other:?}")),
                }
            };
            let touch_ns = t_touch.elapsed().as_nanos() as u64;
            let stub_rss_kib = stub_pid(platform, space)
                .and_then(|pid| proc_kib(&format!("/proc/{pid}/smaps_rollup"), "Rss:"));
            let shmem_after = proc_kib("/proc/self/status", "RssShmem:").unwrap_or(0) as i64;
            let _ = platform.destroy_vcpu(vcpu);
            run_res?;
            let capture = capture_discarding
                .map(|discard| capture_full(&mm, as_h, discard))
                .transpose()?;
            Ok(Sample {
                touch_ns,
                mmap_ns,
                handle_ns,
                faults,
                stub_rss_kib,
                warden_shmem_kib: shmem_after - shmem_before,
                live_frames: pool.live_frames(),
                capture,
            })
        })();
        let _ = mm.destroy_address_space(&thread, as_h);
        result
    }

    fn median(v: &mut [f64]) -> f64 {
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    }

    fn bench_platform<P: Platform>(
        name: &str,
        platform: &Arc<P>,
        windows: &[(u32, u32)],
        reps: usize,
        stub_pid: &dyn Fn(&P, rvisor_kernel_core::SpaceId) -> Option<i32>,
    ) {
        // Interleave windows within each repetition so drift hits every row alike.
        let mut dense: Vec<Vec<Sample>> = windows.iter().map(|_| Vec::new()).collect();
        let _ = run_once(platform, (1, 1), 64, 1, None, stub_pid);
        for _ in 0..reps {
            for (i, &w) in windows.iter().enumerate() {
                match run_once(platform, w, DENSE_PAGES, 1, None, stub_pid) {
                    Ok(s) => dense[i].push(s),
                    Err(e) => {
                        println!("{name:<11} fault_around={:>4}/{:<4} FAILED: {e}", w.0, w.1);
                        return;
                    }
                }
            }
        }
        for (i, &w) in windows.iter().enumerate() {
            let s = &dense[i];
            let mut touch: Vec<f64> = s
                .iter()
                .map(|x| x.touch_ns as f64 / 1000.0 / DENSE_PAGES as f64)
                .collect();
            let mut with_mmap: Vec<f64> = s
                .iter()
                .map(|x| (x.touch_ns + x.mmap_ns) as f64 / 1000.0 / DENSE_PAGES as f64)
                .collect();
            let mut handle: Vec<f64> = s
                .iter()
                .map(|x| x.handle_ns as f64 / 1000.0 / x.faults.max(1) as f64)
                .collect();
            let lo = touch.iter().copied().fold(f64::INFINITY, f64::min);
            let hi = touch.iter().copied().fold(0.0, f64::max);
            println!(
                "{name:<11} fault_around={:>4}/{:<4} touch={:7.3} us/page (min {lo:7.3}, max {hi:7.3}) | mmap+touch={:7.3} us/page | handle_fault={:7.3} us/fault | faults={}",
                w.0,
                w.1,
                median(&mut touch),
                median(&mut with_mmap),
                median(&mut handle),
                s[0].faults,
            );
        }
        for discard in [false, true] {
            for &w in windows {
                match run_once(
                    platform,
                    w,
                    SPARSE_PAGES,
                    SPARSE_STRIDE,
                    Some(discard),
                    stub_pid,
                ) {
                    Ok(s) => print_sparse(name, w, discard, &s),
                    Err(e) => println!(
                        "{name:<11} fault_around={:>4}/{:<4} sparse FAILED: {e}",
                        w.0, w.1
                    ),
                }
            }
        }
    }

    fn print_sparse(name: &str, w: (u32, u32), discard: bool, s: &Sample) {
        if !discard {
            println!(
                "{name:<11} fault_around={:>4}/{:<4} sparse {} touched / {SPARSE_PAGES} pages: faults={} backed_frames={} stub_rss={} KiB warden_rss_shmem_delta={} KiB",
                w.0,
                w.1,
                SPARSE_PAGES / SPARSE_STRIDE,
                s.faults,
                s.live_frames,
                s.stub_rss_kib
                    .map_or_else(|| "n/a".to_owned(), |k| k.to_string()),
                s.warden_shmem_kib,
            );
        }
        if let Some(c) = &s.capture {
            println!(
                "{name:<11} fault_around={:>4}/{:<4} sparse Full capture discard_zero_pages={discard:<5}: {:>6} us dirty_pages_scanned={} zero_pages_folded={} zero_pages_discarded={} memfd_committed={} -> {} KiB warden_rss_shmem_delta={} KiB",
                w.0,
                w.1,
                c.capture_us,
                c.scanned,
                c.zero_folded,
                c.zero_discarded,
                c.memfd_before_kib,
                c.memfd_after_kib,
                c.shmem_delta_kib,
            );
        }
    }

    /// Cost of one bare `Platform::map` of a fresh 4 KiB extent (no guest trap).
    fn bench_bare_map<P: Platform>(name: &str, platform: &Arc<P>) {
        let pool = ExtentPool::with_min_slab_pages(SLAB_PAGES);
        let Ok(space) = platform.new_address_space() else {
            println!("{name:<11} bare map: new_address_space failed");
            return;
        };
        let n = 2_000u64;
        let mut runs = Vec::new();
        let t_alloc = Instant::now();
        for _ in 0..n {
            let slice = pool.alloc_extent(1).expect("alloc_extent");
            let run: ExtentRun = pool.extent_run(slice).expect("extent_run");
            let _ = pool.mark_slice_dirty(slice);
            runs.push(run);
        }
        let alloc_ns = t_alloc.elapsed().as_nanos() as f64 / n as f64;
        let t_map = Instant::now();
        for (i, run) in runs.iter().enumerate() {
            let at = GuestRange::new(DATA_VA + i as u64 * PAGE, PAGE);
            platform
                .map(
                    space,
                    at,
                    MapSource::Extents(*run),
                    Prot::READ.union(Prot::WRITE),
                )
                .expect("map");
        }
        let map_ns = t_map.elapsed().as_nanos() as f64 / n as f64;
        let _ = platform.destroy_address_space(space);
        println!(
            "{name:<11} bare Platform::map 1 page = {:7.3} us | pool alloc+extent_run+mark_dirty 1 page = {:7.3} us",
            map_ns / 1000.0,
            alloc_ns / 1000.0
        );
    }

    pub fn run() {
        let reps = std::env::args()
            .skip_while(|a| a != "--reps")
            .nth(1)
            .and_then(|v| v.parse().ok())
            .unwrap_or(7usize);
        let registry = Arc::new(BackingRegistry::new());
        let host: &'static LinuxHost =
            Box::leak(Box::new(LinuxHost::with_registry(Arc::clone(&registry))));
        let _ = init_host(host);
        let eager = DENSE_PAGES as u32;
        let windows = [(1, 1), (16, 16), (64, 64), (16, 512), (eager, eager)];
        println!(
            "fault_path: {DENSE_PAGES} dense 4 KiB pages per run, reps={reps}, fault_around=base/max pages; {eager}/{eager} = whole VMA (eager on first touch)"
        );

        match SeccompTrapPlatform::with_registry(Arc::clone(&registry)) {
            Ok(p) => {
                let p = Arc::new(p);
                bench_bare_map("systrap", &p);
                bench_platform("systrap", &p, &windows, reps, &|p, s| p.stub_pid(s));
            }
            Err(e) => println!("systrap     unavailable: {e:?}"),
        }
        match PtracePlatform::with_registry(Arc::clone(&registry)) {
            Ok(p) => {
                let p = Arc::new(p);
                bench_platform("ptrace", &p, &windows, reps.min(3), &|_, _| None);
            }
            Err(e) => println!("ptrace      unavailable: {e:?}"),
        }
        match KvmPlatform::with_registry(Arc::clone(&registry)) {
            Ok(p) => {
                let p = Arc::new(p);
                bench_platform("kvm", &p, &windows, reps.min(3), &|_, _| None);
            }
            Err(e) => println!("kvm         unavailable: {e:?}"),
        }
    }
}

fn main() {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    live::run();
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    println!("fault_path: live platforms only on x86-64 Linux; skipped");
}
