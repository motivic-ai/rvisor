//! Systrap `Platform::protect` and `Platform::unmap` latency for one MM range piece
//! at controlled mapping density, page residency, and sibling-vCPU concurrency.
//!
//! Measures, across `(piece_mib) x (mapping_kib) x (touched) x (siblings)`, the time
//! of one `Platform::protect` (read-write to read-only) and one `Platform::unmap` of
//! the whole piece, after filling the range with non-mergeable mappings (alternating
//! two distinct `memfd` backings so adjacent VMAs have different files) and verifying
//! VMA count via `/proc/<stub_pid>/maps`, residency via `/proc/<stub_pid>/smaps`, and
//! post-unmap emptiness via `/proc/<stub_pid>/maps`.
//!
//! `cargo bench -p rvisor-kernel-platform --bench mm_range_piece`
//!
//! Environment variables:
//! - `MM_RANGE_PIECE_MIB`: comma-separated piece lengths in MiB (default `8,16,32,64`, max `64`)
//! - `MM_RANGE_PIECE_MAPPING_KIB`: comma-separated mapping sizes in KiB
//!   (default: 1 host page, 4 host pages, 64, 256; minimum 1 host page)
//! - `MM_RANGE_PIECE_SIBLINGS`: spinning sibling vCPU count for the concurrent arm (default `2`)
//! - `MM_RANGE_PIECE_ROUNDS`: measured rounds after one unmeasured pass (default `10`)

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
fn main() {
    eprintln!("mm_range_piece benchmark requires Linux x86_64 or aarch64");
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn main() {
    bench::run();
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod bench {
    use std::fs::{self, File};
    use std::io::{BufRead, BufReader};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier};
    use std::time::{Duration, Instant};

    use rvisor_kernel_abi::errno::Errno;
    use rvisor_kernel_arch::Arch as _;
    use rvisor_kernel_core::{
        Exit, ExtentRun, GuestRange, Host, MapSource, Platform, PlatformError, Prot, RegionId,
        SpaceId, VcpuConfig, VcpuId,
    };
    use rvisor_kernel_platform::{LinuxHost, SeccompTrapPlatform};

    const STUB_RPC_DEADLINE_MS: u64 = 500;
    const MAX_PIECE_MIB: u64 = 64;
    const STUB_VMA_HEADROOM: u64 = 256;
    const TOUCH_VA: u64 = 0x0040_0000;
    const SPIN_VA: u64 = 0x0041_0000;
    const STACK_TOP: u64 = 0x0050_0000;
    const PIECE_VA: u64 = 0x1000_0000;
    const SPIN_ITERS: u32 = 2_000_000;
    const SIBLING_SETTLE: Duration = Duration::from_millis(2);

    #[cfg(target_arch = "x86_64")]
    mod arch {
        pub use rvisor_kernel_arch::x86_64::{UserRegs as Regs, X86_64 as A};

        pub fn touch_loop() -> Vec<u8> {
            vec![
                0xc6, 0x07, 0x01, 0x48, 0x01, 0xd7, 0x48, 0x39, 0xf7, 0x72, 0xf5, 0xb8, 0x27, 0x00,
                0x00, 0x00, 0x0f, 0x05,
            ]
        }

        pub fn init_touch_regs(regs: &mut Regs, start: u64, end: u64, step: u64) {
            regs.rdi = start;
            regs.rsi = end;
            regs.rdx = step;
        }

        pub fn spin_loop(iters: u32) -> Vec<u8> {
            let mut code = vec![0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05, 0xb9];
            code.extend_from_slice(&iters.to_le_bytes());
            code.extend_from_slice(&[0x48, 0xff, 0xc9, 0x75, 0xfb, 0xeb, 0xed]);
            code
        }
    }

    #[cfg(target_arch = "aarch64")]
    mod arch {
        pub use rvisor_kernel_arch::arm64::{Arm64 as A, Regs};

        fn words(w: &[u32]) -> Vec<u8> {
            w.iter().flat_map(|x| x.to_le_bytes()).collect()
        }

        pub fn touch_loop() -> Vec<u8> {
            words(&[
                0x3900_007f,
                0x8b05_0063,
                0xeb04_007f,
                0x54ff_ffa3,
                0xd280_1588,
                0xd400_0001,
            ])
        }

        pub fn init_touch_regs(regs: &mut Regs, start: u64, end: u64, step: u64) {
            regs.pt.x[3] = start;
            regs.pt.x[4] = end;
            regs.pt.x[5] = step;
        }

        pub fn spin_loop(iters: u32) -> Vec<u8> {
            let movz = |rd: u32, v: u32| 0x5280_0000 | ((v & 0xffff) << 5) | rd;
            let movk = |rd: u32, v: u32| 0x72a0_0000 | ((v >> 16) << 5) | rd;
            words(&[
                0xd280_1588,
                0xd400_0001,
                movz(1, iters),
                movk(1, iters),
                0xf100_0421,
                0x54ff_ffe1,
                0x17ff_fffa,
            ])
        }
    }

    struct Config {
        piece_mibs: Vec<u64>,
        mapping_kibs: Vec<u64>,
        sibling_counts: Vec<usize>,
        rounds: usize,
    }

    #[derive(Clone, Copy)]
    struct CellSpec {
        piece_mib: u64,
        mapping_kib: u64,
        touched: bool,
        siblings: usize,
    }

    impl CellSpec {
        fn piece_bytes(self) -> u64 {
            self.piece_mib * 1024 * 1024
        }

        fn mapping_bytes(self) -> u64 {
            self.mapping_kib * 1024
        }

        fn num_mappings(self) -> u64 {
            self.piece_bytes() / self.mapping_bytes()
        }
    }

    #[derive(Default)]
    struct OpStats {
        attempts: usize,
        ok_ns: Vec<u64>,
        timeout_ns: Vec<u64>,
    }

    struct CellStats {
        spec: CellSpec,
        skip_reason: Option<String>,
        protect: OpStats,
        unmap: OpStats,
        map_setup_ns: Vec<u64>,
        touch_setup_ns: Vec<u64>,
    }

    impl CellStats {
        fn new(spec: CellSpec, skip_reason: Option<String>) -> Self {
            Self {
                spec,
                skip_reason,
                protect: OpStats::default(),
                unmap: OpStats::default(),
                map_setup_ns: Vec::new(),
                touch_setup_ns: Vec::new(),
            }
        }
    }

    struct CellSample {
        map_setup_ns: u64,
        touch_setup_ns: u64,
        protect_ns: u64,
        protect_timeout: bool,
        unmap: Option<(u64, bool)>,
    }

    struct SiblingGroup {
        plat: Arc<SeccompTrapPlatform>,
        stop: Arc<AtomicBool>,
        vcpus: Vec<VcpuId>,
        handles: Vec<std::thread::JoinHandle<()>>,
    }

    impl SiblingGroup {
        fn start(plat: &Arc<SeccompTrapPlatform>, space: SpaceId, count: usize) -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let ready = Arc::new(Barrier::new(count + 1));
            let mut vcpus = Vec::with_capacity(count);
            let mut handles = Vec::with_capacity(count);
            for _ in 0..count {
                let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("sibling vcpu");
                vcpus.push(vcpu);
                let plat_c = Arc::clone(plat);
                let stop_c = Arc::clone(&stop);
                let ready_c = Arc::clone(&ready);
                handles.push(std::thread::spawn(move || {
                    let mut regs = arch::A::init_user_regs(SPIN_VA, STACK_TOP);
                    match plat_c.run(vcpu, space, &mut regs) {
                        Ok(Exit::Syscall) => {}
                        Ok(other) => panic!("sibling initial run unexpected exit: {other:?}"),
                        Err(e) => panic!("sibling initial run failed: {e:?}"),
                    }
                    ready_c.wait();
                    while !stop_c.load(Ordering::Acquire) {
                        match plat_c.run(vcpu, space, &mut regs) {
                            Ok(Exit::Syscall) | Ok(Exit::Kicked) => {}
                            Ok(other) => panic!("sibling spin unexpected exit: {other:?}"),
                            Err(_) => break,
                        }
                    }
                }));
            }
            ready.wait();
            std::thread::sleep(SIBLING_SETTLE);
            Self {
                plat: Arc::clone(plat),
                stop,
                vcpus,
                handles,
            }
        }

        fn shutdown(mut self) {
            self.stop_inner();
        }

        fn stop_inner(&mut self) {
            self.stop.store(true, Ordering::Release);
            for &vcpu in &self.vcpus {
                let _ = self.plat.kick(vcpu);
            }
            for handle in self.handles.drain(..) {
                handle.join().expect("sibling thread panicked");
            }
            for vcpu in self.vcpus.drain(..) {
                let _ = self.plat.destroy_vcpu(vcpu);
            }
        }
    }

    impl Drop for SiblingGroup {
        fn drop(&mut self) {
            self.stop_inner();
        }
    }

    fn fail_config(msg: &str) -> ! {
        eprintln!("mm_range_piece: {msg}");
        std::process::exit(1);
    }

    fn parse_u64_list(var: &str) -> Option<Vec<u64>> {
        let raw = std::env::var(var).ok()?;
        let mut out = Vec::new();
        for tok in raw.split(',') {
            let trimmed = tok.trim();
            if trimmed.is_empty() {
                fail_config(&format!("empty entry in {var}={raw:?}"));
            }
            let val = trimmed
                .parse::<u64>()
                .unwrap_or_else(|_| fail_config(&format!("invalid integer {trimmed:?} in {var}")));
            out.push(val);
        }
        if out.is_empty() {
            fail_config(&format!("{var} must not be empty"));
        }
        Some(out)
    }

    fn load_config(host_page_bytes: u64) -> Config {
        assert!(
            host_page_bytes >= 1024 && host_page_bytes.is_multiple_of(1024),
            "unexpected host page size {host_page_bytes}"
        );
        let host_page_kib = host_page_bytes / 1024;

        let piece_mibs =
            parse_u64_list("MM_RANGE_PIECE_MIB").unwrap_or_else(|| vec![8, 16, 32, 64]);
        for &mib in &piece_mibs {
            if mib == 0 || mib > MAX_PIECE_MIB {
                fail_config(&format!(
                    "MM_RANGE_PIECE_MIB value {mib} out of range (must be 1..={MAX_PIECE_MIB})"
                ));
            }
        }

        let mapping_kibs = match parse_u64_list("MM_RANGE_PIECE_MAPPING_KIB") {
            Some(list) => {
                for &kib in &list {
                    if kib < host_page_kib {
                        fail_config(&format!(
                            "MM_RANGE_PIECE_MAPPING_KIB value {kib} KiB is below host page size ({host_page_kib} KiB)"
                        ));
                    }
                    if !kib.is_multiple_of(host_page_kib) {
                        fail_config(&format!(
                            "MM_RANGE_PIECE_MAPPING_KIB value {kib} KiB is not a multiple of host page size ({host_page_kib} KiB)"
                        ));
                    }
                }
                list
            }
            None => {
                let mut defaults = vec![host_page_kib, 4 * host_page_kib, 64, 256];
                defaults.sort_unstable();
                defaults.dedup();
                defaults
            }
        };

        for &mib in &piece_mibs {
            let piece_kib = mib * 1024;
            for &map_kib in &mapping_kibs {
                if !piece_kib.is_multiple_of(map_kib) {
                    fail_config(&format!(
                        "MM_RANGE_PIECE_MIB={mib} ({piece_kib} KiB) is not divisible by MM_RANGE_PIECE_MAPPING_KIB={map_kib}"
                    ));
                }
            }
        }

        let siblings_max = match std::env::var("MM_RANGE_PIECE_SIBLINGS") {
            Ok(raw) => raw.trim().parse::<usize>().unwrap_or_else(|_| {
                fail_config(&format!("invalid MM_RANGE_PIECE_SIBLINGS={raw:?}"))
            }),
            Err(_) => 2,
        };
        let sibling_counts = if siblings_max == 0 {
            vec![0]
        } else {
            vec![0, siblings_max]
        };

        let rounds = match std::env::var("MM_RANGE_PIECE_ROUNDS") {
            Ok(raw) => {
                let val = raw.trim().parse::<usize>().unwrap_or_else(|_| {
                    fail_config(&format!("invalid MM_RANGE_PIECE_ROUNDS={raw:?}"))
                });
                if val == 0 {
                    fail_config("MM_RANGE_PIECE_ROUNDS must be >= 1");
                }
                val
            }
            Err(_) => 10,
        };

        Config {
            piece_mibs,
            mapping_kibs,
            sibling_counts,
            rounds,
        }
    }

    fn read_max_map_count() -> Option<u64> {
        fs::read_to_string("/proc/sys/vm/max_map_count")
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    fn read_loadavg_1m() -> String {
        fs::read_to_string("/proc/loadavg")
            .ok()
            .and_then(|s| s.split_whitespace().next().map(str::to_owned))
            .unwrap_or_else(|| "unknown".to_owned())
    }

    fn parse_vma_range(line: &str) -> Option<(u64, u64)> {
        let first = line.split_whitespace().next()?;
        let (lo, hi) = first.split_once('-')?;
        Some((
            u64::from_str_radix(lo, 16).ok()?,
            u64::from_str_radix(hi, 16).ok()?,
        ))
    }

    fn verify_maps_layout(
        pid: i32,
        range_start: u64,
        range_end: u64,
        expected_count: u64,
        expected_mapping_bytes: u64,
    ) {
        let path = format!("/proc/{pid}/maps");
        let file = File::open(&path).unwrap_or_else(|e| panic!("open {path}: {e}"));
        let reader = BufReader::new(file);
        let mut count = 0u64;
        let mut covered = 0u64;
        for line in reader.lines() {
            let line = line.unwrap_or_else(|e| panic!("read {path}: {e}"));
            let Some((lo, hi)) = parse_vma_range(&line) else {
                continue;
            };
            if lo < range_end && hi > range_start {
                assert!(
                    lo >= range_start && hi <= range_end,
                    "{path}: VMA {lo:#x}-{hi:#x} crosses range {range_start:#x}-{range_end:#x}"
                );
                let len = hi - lo;
                if expected_mapping_bytes > 0 {
                    assert_eq!(
                        len, expected_mapping_bytes,
                        "{path}: VMA {lo:#x}-{hi:#x} len {len} != expected {expected_mapping_bytes} (merged or split)"
                    );
                }
                count += 1;
                covered += len;
            }
        }
        assert_eq!(
            count, expected_count,
            "{path}: found {count} mappings in {range_start:#x}-{range_end:#x}, expected {expected_count}"
        );
        let expected_covered = expected_count * expected_mapping_bytes;
        assert_eq!(
            covered, expected_covered,
            "{path}: covered {covered} bytes in {range_start:#x}-{range_end:#x}, expected {expected_covered}"
        );
    }

    fn verify_smaps_rss(pid: i32, range_start: u64, range_end: u64, expected_rss_bytes: u64) {
        let path = format!("/proc/{pid}/smaps");
        let file = File::open(&path).unwrap_or_else(|e| panic!("open {path}: {e}"));
        let reader = BufReader::new(file);
        let mut in_range = false;
        let mut rss_kib = 0u64;
        for line in reader.lines() {
            let line = line.unwrap_or_else(|e| panic!("read {path}: {e}"));
            if let Some((lo, hi)) = parse_vma_range(&line) {
                in_range = lo < range_end && hi > range_start;
                if in_range {
                    assert!(
                        lo >= range_start && hi <= range_end,
                        "{path}: VMA {lo:#x}-{hi:#x} crosses range {range_start:#x}-{range_end:#x}"
                    );
                }
                continue;
            }
            if in_range && let Some(rest) = line.strip_prefix("Rss:") {
                let val = rest
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or_else(|| panic!("{path}: unparseable Rss line: {line:?}"));
                rss_kib += val;
            }
        }
        let rss_bytes = rss_kib * 1024;
        assert_eq!(
            rss_bytes, expected_rss_bytes,
            "{path}: range {range_start:#x}-{range_end:#x} Rss={rss_bytes} bytes, expected {expected_rss_bytes}"
        );
    }

    fn map_region(
        plat: &dyn Platform,
        space: SpaceId,
        va: u64,
        region: RegionId,
        offset: u64,
        len: u64,
        prot: Prot,
    ) {
        plat.map(
            space,
            GuestRange::new(va, len),
            MapSource::Extents(ExtentRun {
                region,
                offset,
                len,
            }),
            prot,
        )
        .expect("Platform::map");
    }

    fn is_stub_timeout_error(err: PlatformError) -> bool {
        matches!(
            err,
            PlatformError::Backend(e) if e == Errno::EIO.raw() || e == Errno::ESRCH.raw()
        )
    }

    fn run_cell_once(
        plat: &Arc<SeccompTrapPlatform>,
        host_page_bytes: u64,
        code_region: RegionId,
        backing_a: RegionId,
        backing_b: RegionId,
        spec: CellSpec,
    ) -> CellSample {
        let piece_bytes = spec.piece_bytes();
        let mapping_bytes = spec.mapping_bytes();
        let num_mappings = spec.num_mappings();
        let piece_end = PIECE_VA + piece_bytes;
        let piece_range = GuestRange::new(PIECE_VA, piece_bytes);
        let rw = Prot::READ.union(Prot::WRITE);
        let rx = Prot::READ.union(Prot::EXEC);

        let space = plat.new_address_space().expect("new_address_space");
        let stub_pid = plat.stub_pid(space).expect("stub_pid for live space");

        if spec.touched {
            map_region(
                plat.as_ref(),
                space,
                TOUCH_VA,
                code_region,
                0,
                host_page_bytes,
                rx,
            );
        }
        if spec.siblings > 0 {
            map_region(
                plat.as_ref(),
                space,
                SPIN_VA,
                code_region,
                host_page_bytes,
                host_page_bytes,
                rx,
            );
        }

        let t_map = Instant::now();
        for i in 0..num_mappings {
            let va = PIECE_VA + i * mapping_bytes;
            let region = if i % 2 == 0 { backing_a } else { backing_b };
            let offset = (i / 2) * mapping_bytes;
            map_region(plat.as_ref(), space, va, region, offset, mapping_bytes, rw);
        }
        let map_setup_ns = t_map.elapsed().as_nanos() as u64;

        let touch_setup_ns = if spec.touched {
            let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("touch vcpu");
            let mut regs = arch::A::init_user_regs(TOUCH_VA, STACK_TOP);
            arch::init_touch_regs(&mut regs, PIECE_VA, piece_end, host_page_bytes);
            let t_touch = Instant::now();
            let exit = plat.run(vcpu, space, &mut regs).expect("touch run");
            let dt = t_touch.elapsed().as_nanos() as u64;
            assert_eq!(exit, Exit::Syscall, "touch loop did not end in syscall");
            plat.destroy_vcpu(vcpu).expect("destroy touch vcpu");
            dt
        } else {
            0
        };

        verify_maps_layout(stub_pid, PIECE_VA, piece_end, num_mappings, mapping_bytes);
        verify_smaps_rss(
            stub_pid,
            PIECE_VA,
            piece_end,
            if spec.touched { piece_bytes } else { 0 },
        );

        let siblings = if spec.siblings > 0 {
            Some(SiblingGroup::start(plat, space, spec.siblings))
        } else {
            None
        };

        let t_prot = Instant::now();
        let prot_res = plat.protect(space, piece_range, Prot::READ);
        let protect_ns = t_prot.elapsed().as_nanos() as u64;
        let protect_timeout = match prot_res {
            Ok(()) => false,
            Err(e) if is_stub_timeout_error(e) => true,
            Err(e) => panic!("unexpected Platform::protect error: {e:?}"),
        };

        let unmap = if protect_timeout {
            None
        } else {
            let t_unmap = Instant::now();
            let unmap_res = plat.unmap(space, piece_range);
            let unmap_ns = t_unmap.elapsed().as_nanos() as u64;
            let unmap_timeout = match unmap_res {
                Ok(()) => false,
                Err(e) if is_stub_timeout_error(e) => true,
                Err(e) => panic!("unexpected Platform::unmap error: {e:?}"),
            };
            Some((unmap_ns, unmap_timeout))
        };

        if let Some(group) = siblings {
            group.shutdown();
        }

        if let Some((_, false)) = unmap {
            verify_maps_layout(stub_pid, PIECE_VA, piece_end, 0, 0);
        }

        let _ = plat.destroy_address_space(space);

        CellSample {
            map_setup_ns,
            touch_setup_ns,
            protect_ns,
            protect_timeout,
            unmap,
        }
    }

    fn stats_us(samples_ns: &[u64]) -> (f64, f64, f64) {
        let mut sorted = samples_ns.to_vec();
        sorted.sort_unstable();
        let n = sorted.len();
        let min_us = sorted[0] as f64 / 1e3;
        let max_us = sorted[n - 1] as f64 / 1e3;
        let med_ns = if n % 2 == 1 {
            sorted[n / 2] as f64
        } else {
            (sorted[n / 2 - 1] as f64 + sorted[n / 2] as f64) / 2.0
        };
        (min_us, med_ns / 1e3, max_us)
    }

    fn format_op(op: &OpStats) -> String {
        if op.attempts == 0 {
            return format!("{:>9} {:>9} {:>9} {:>6}", "-", "-", "-", "-");
        }
        if op.timeout_ns.is_empty() {
            let (min_us, med_us, max_us) = stats_us(&op.ok_ns);
            let pct = max_us / (STUB_RPC_DEADLINE_MS as f64 * 10.0);
            return format!("{min_us:>9.1} {med_us:>9.1} {max_us:>9.1} {pct:>5.1}%");
        }
        let mut all = op.ok_ns.clone();
        all.extend_from_slice(&op.timeout_ns);
        let (_, _, max_us) = stats_us(&all);
        let pct = max_us / (STUB_RPC_DEADLINE_MS as f64 * 10.0);
        let tag = format!("TIMEOUT({}/{})", op.timeout_ns.len(), op.attempts);
        format!("{tag:<19} {max_us:>9.1} {pct:>5.1}%")
    }

    fn format_list_u64(vals: &[u64]) -> String {
        vals.iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(",")
    }

    fn format_list_usize(vals: &[usize]) -> String {
        vals.iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(",")
    }

    pub fn run() {
        let host = LinuxHost::new();
        let host_page_bytes = host.page_size() as u64;
        let cfg = load_config(host_page_bytes);
        let max_map_count = read_max_map_count();
        let cpus = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(0);

        let mut cells = Vec::new();
        for &piece_mib in &cfg.piece_mibs {
            for &mapping_kib in &cfg.mapping_kibs {
                for touched in [false, true] {
                    for &siblings in &cfg.sibling_counts {
                        let spec = CellSpec {
                            piece_mib,
                            mapping_kib,
                            touched,
                            siblings,
                        };
                        let needed = spec.num_mappings().saturating_add(STUB_VMA_HEADROOM);
                        let skip_reason = max_map_count.and_then(|limit| {
                            if needed > limit {
                                Some(format!(
                                    "{} mappings + {STUB_VMA_HEADROOM} headroom > vm.max_map_count ({limit})",
                                    spec.num_mappings()
                                ))
                            } else {
                                None
                            }
                        });
                        cells.push(CellStats::new(spec, skip_reason));
                    }
                }
            }
        }

        let max_a_bytes = cells
            .iter()
            .filter(|c| c.skip_reason.is_none())
            .map(|c| c.spec.num_mappings().div_ceil(2) * c.spec.mapping_bytes())
            .max()
            .unwrap_or(host_page_bytes)
            .max(host_page_bytes);
        let max_b_bytes = cells
            .iter()
            .filter(|c| c.skip_reason.is_none())
            .map(|c| (c.spec.num_mappings() / 2) * c.spec.mapping_bytes())
            .max()
            .unwrap_or(host_page_bytes)
            .max(host_page_bytes);

        let code_region = host
            .alloc_backing((2 * host_page_bytes) as usize)
            .expect("alloc code backing");
        let touch_code = arch::touch_loop();
        let spin_code = arch::spin_loop(SPIN_ITERS);
        assert!(touch_code.len() <= host_page_bytes as usize);
        assert!(spin_code.len() <= host_page_bytes as usize);
        // SAFETY: `code_region` is two writable host pages that nothing else refers to yet, each
        // loop fits in one page (asserted above), and the sources are local buffers.
        unsafe {
            core::ptr::copy_nonoverlapping(
                touch_code.as_ptr(),
                code_region.base as *mut u8,
                touch_code.len(),
            );
            core::ptr::copy_nonoverlapping(
                spin_code.as_ptr(),
                (code_region.base + host_page_bytes as usize) as *mut u8,
                spin_code.len(),
            );
        }

        let backing_a = host
            .alloc_backing(max_a_bytes as usize)
            .expect("alloc backing A");
        let backing_b = host
            .alloc_backing(max_b_bytes as usize)
            .expect("alloc backing B");

        let plat = Arc::new(
            SeccompTrapPlatform::with_registry(host.registry())
                .expect("SeccompTrapPlatform::with_registry"),
        );

        let loadavg_before = read_loadavg_1m();
        let t_total = Instant::now();

        for cell in &cells {
            if cell.skip_reason.is_some() {
                continue;
            }
            let _ = run_cell_once(
                &plat,
                host_page_bytes,
                code_region.id,
                backing_a.id,
                backing_b.id,
                cell.spec,
            );
        }

        for round in 0..cfg.rounds {
            let mut order: Vec<usize> = (0..cells.len()).collect();
            if round % 2 == 1 {
                order.reverse();
            }
            for idx in order {
                if cells[idx].skip_reason.is_some() {
                    continue;
                }
                let sample = run_cell_once(
                    &plat,
                    host_page_bytes,
                    code_region.id,
                    backing_a.id,
                    backing_b.id,
                    cells[idx].spec,
                );
                let cell = &mut cells[idx];
                cell.map_setup_ns.push(sample.map_setup_ns);
                cell.touch_setup_ns.push(sample.touch_setup_ns);
                cell.protect.attempts += 1;
                if sample.protect_timeout {
                    cell.protect.timeout_ns.push(sample.protect_ns);
                } else {
                    cell.protect.ok_ns.push(sample.protect_ns);
                }
                if let Some((unmap_ns, unmap_timeout)) = sample.unmap {
                    cell.unmap.attempts += 1;
                    if unmap_timeout {
                        cell.unmap.timeout_ns.push(unmap_ns);
                    } else {
                        cell.unmap.ok_ns.push(unmap_ns);
                    }
                }
            }
        }

        let total_elapsed = t_total.elapsed();
        let loadavg_after = read_loadavg_1m();

        drop(plat);
        host.release_region(backing_b.id)
            .expect("release backing B");
        host.release_region(backing_a.id)
            .expect("release backing A");
        host.release_region(code_region.id)
            .expect("release code backing");

        println!("=== mm_range_piece (SeccompTrapPlatform) ===");
        println!("arch={}", std::env::consts::ARCH);
        println!("host_page_bytes={host_page_bytes}");
        println!("cpus={cpus}");
        match max_map_count {
            Some(v) => println!("vm.max_map_count={v}"),
            None => println!("vm.max_map_count=unknown"),
        }
        println!("loadavg_1m_before={loadavg_before}");
        println!("loadavg_1m_after={loadavg_after}");
        println!("STUB_RPC_DEADLINE_MS={STUB_RPC_DEADLINE_MS}");
        println!(
            "config: piece_mib={} mapping_kib={} siblings={} rounds={} warmup=1 wall_s={:.2}",
            format_list_u64(&cfg.piece_mibs),
            format_list_u64(&cfg.mapping_kibs),
            format_list_usize(&cfg.sibling_counts),
            cfg.rounds,
            total_elapsed.as_secs_f64(),
        );
        println!(
            "{:>5} {:>5} {:>6} {:>5} {:>3} | {:>9} {:>9} {:>9} {:>6} | {:>9} {:>9} {:>9} {:>6} | {:>9} {:>9}",
            "piece",
            "map",
            "maps",
            "touch",
            "sib",
            "prot_min",
            "prot_med",
            "prot_max",
            "prot%",
            "unmp_min",
            "unmp_med",
            "unmp_max",
            "unmp%",
            "map_med",
            "tch_med",
        );
        println!(
            "{:>5} {:>5} {:>6} {:>5} {:>3} | {:>9} {:>9} {:>9} {:>6} | {:>9} {:>9} {:>9} {:>6} | {:>9} {:>9}",
            "(MiB)",
            "(KiB)",
            "(cnt)",
            "",
            "",
            "(us)",
            "(us)",
            "(us)",
            "(500m)",
            "(us)",
            "(us)",
            "(us)",
            "(500m)",
            "(us)",
            "(us)",
        );

        for cell in &cells {
            let s = cell.spec;
            let touch_str = if s.touched { "yes" } else { "no" };
            if let Some(reason) = &cell.skip_reason {
                println!(
                    "{:>5} {:>5} {:>6} {:>5} {:>3} | SKIP ({reason})",
                    s.piece_mib,
                    s.mapping_kib,
                    s.num_mappings(),
                    touch_str,
                    s.siblings,
                );
                continue;
            }
            let prot_str = format_op(&cell.protect);
            let unmap_str = format_op(&cell.unmap);
            let (_, map_med_us, _) = stats_us(&cell.map_setup_ns);
            let touch_col = if s.touched {
                let (_, tch_med_us, _) = stats_us(&cell.touch_setup_ns);
                format!("{tch_med_us:>9.1}")
            } else {
                format!("{:>9}", "-")
            };
            println!(
                "{:>5} {:>5} {:>6} {:>5} {:>3} | {prot_str} | {unmap_str} | {map_med_us:>9.1} {touch_col}",
                s.piece_mib,
                s.mapping_kib,
                s.num_mappings(),
                touch_str,
                s.siblings,
            );
        }
    }
}
