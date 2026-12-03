//! Benchmark comparing virtio console receive queue sizes (256 vs 16) on x86-64 Linux KVM.
//!
//! Run in an optimised build with:
//! `cargo bench -p rvisor-vivid --bench console_probe`

#![forbid(unsafe_code)]

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    println!("console_probe: requires x86-64 Linux");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    bench::run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod bench {
    use core::sync::atomic::{AtomicU64, Ordering};
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs::{self, File, OpenOptions};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use rvisor_kernel_core::PlatformError;
    use rvisor_kernel_platform::Kvm;
    use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
    use rvisor_vivid::console;
    use rvisor_vivid::x86_64::{
        ConsoleConfig, ExitCounters, MachineConfig, MachineExit, X86_64Machine,
    };

    const LARGE_QUEUE_SIZE: u16 = console::QUEUE_MAX_SIZE;
    const SMALL_QUEUE_SIZE: u16 = console::DEFAULT_INPUT_QUEUE_SIZE;
    const DEFAULT_PAIRS: usize = 12;
    const PAIRS_ENV: &str = "RVISOR_VIVID_PAIRS";
    const GUEST_RAM_BYTES: u64 = 256 * 1024 * 1024;
    const CAPTURE_CAPACITY: usize = 1024 * 1024;
    const BOOT_DEADLINE: Duration = Duration::from_secs(30);
    const EXTRA_CMDLINE: &str = "init=/sbin/vivid-init initcall_debug ignore_loglevel";

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rvisor-vivid-console-probe-{tag}-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct MachineGuard(X86_64Machine);

    impl MachineGuard {
        fn machine(&self) -> &X86_64Machine {
            &self.0
        }

        fn stop(&mut self) -> MachineExit {
            self.0.stop()
        }
    }

    impl Drop for MachineGuard {
        fn drop(&mut self) {
            let _ = self.0.stop();
        }
    }

    struct BootSample {
        wall: Duration,
        initcalls: BTreeMap<String, u64>,
        initcall_sum_us: u64,
        exits: ExitCounters,
    }

    struct InitcallDiff<'a> {
        key: &'a str,
        large_med: f64,
        large_min: u64,
        large_max: u64,
        small_med: f64,
        small_min: u64,
        small_max: u64,
        abs_delta: f64,
    }

    fn parse_pairs() -> usize {
        let mut pairs = match std::env::var(PAIRS_ENV) {
            Ok(val) => parse_positive_usize(&val, PAIRS_ENV),
            Err(std::env::VarError::NotPresent) => DEFAULT_PAIRS,
            Err(err) => panic!("failed to read {PAIRS_ENV}: {err}"),
        };

        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            if arg == "--bench" {
                continue;
            }
            if arg == "--pairs" {
                let val = args
                    .next()
                    .unwrap_or_else(|| panic!("--pairs requires a positive integer value"));
                pairs = parse_positive_usize(&val, "--pairs");
            } else if let Some(val) = arg.strip_prefix("--pairs=") {
                pairs = parse_positive_usize(val, "--pairs");
            } else {
                panic!("unrecognized argument: {arg} (use --pairs <n> or {PAIRS_ENV}=<n>)");
            }
        }
        pairs
    }

    fn parse_positive_usize(raw: &str, source: &str) -> usize {
        let n: usize = raw
            .trim()
            .parse()
            .unwrap_or_else(|err| panic!("invalid {source} value {raw:?}: {err}"));
        assert!(n > 0, "{source} must be at least 1");
        n
    }

    fn locate_fixture() -> Option<(PathBuf, PathBuf)> {
        if let Some(dir) = std::env::var_os("RVISOR_VIVID_FIXTURE") {
            let base = PathBuf::from(dir);
            let vmlinux = base.join("vmlinux");
            let rootfs = base.join("rootfs.ext4");
            if vmlinux.is_file() && rootfs.is_file() {
                return Some((vmlinux, rootfs));
            }
            println!(
                "console_probe: RVISOR_VIVID_FIXTURE does not contain vmlinux and rootfs.ext4"
            );
            return None;
        }
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/fixtures/x86_64-vivid");
        let vmlinux = base.join("vmlinux");
        let rootfs = base.join("rootfs.ext4");
        if vmlinux.is_file() && rootfs.is_file() {
            Some((vmlinux, rootfs))
        } else {
            println!(
                "console_probe: Linux fixture missing (set RVISOR_VIVID_FIXTURE or build target/fixtures/x86_64-vivid)"
            );
            None
        }
    }

    fn parse_initcalls(console_text: &str) -> BTreeMap<String, u64> {
        let mut out = BTreeMap::new();
        for raw_line in console_text.lines() {
            let mut line = raw_line.trim();
            if line.starts_with('[')
                && let Some(end) = line.find(']')
            {
                line = line[end + 1..].trim_start();
            }
            let Some(rest) = line.strip_prefix("initcall ") else {
                continue;
            };
            let Some((key, rest)) = rest.split_once(" returned ") else {
                continue;
            };
            let key = key.trim();
            if key.is_empty() {
                continue;
            }
            let Some((ret_str, after_rest)) = rest.split_once(" after ") else {
                continue;
            };
            if ret_str.trim().parse::<i64>().is_err() {
                continue;
            }
            let Some(usecs_str) = after_rest.trim().strip_suffix(" usecs") else {
                continue;
            };
            let Ok(usecs) = usecs_str.trim().parse::<u64>() else {
                continue;
            };
            *out.entry(key.to_owned()).or_insert(0) += usecs;
        }
        out
    }

    fn run_one_boot(
        vmlinux_path: &Path,
        rootfs_path: &Path,
        input_queue_size: u16,
        pair: usize,
    ) -> BootSample {
        let tmp = TempDir::new(&format!("q{input_queue_size}-p{pair}"));
        let dst = tmp.path().join("rootfs.ext4");
        fs::copy(rootfs_path, &dst).expect("copy rootfs.ext4 into temp dir");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&dst)
            .expect("open private rootfs copy");
        let backend = FileBlockBackend::new(file).expect("FileBlockBackend::new");
        let block =
            Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
        let mut kernel = File::open(vmlinux_path).expect("open vmlinux");

        let t0 = Instant::now();
        let machine = X86_64Machine::start(
            MachineConfig {
                ram_bytes: GUEST_RAM_BYTES,
                vcpus: 1,
                initrd: None,
                extra_cmdline: String::from(EXTRA_CMDLINE),
                console: ConsoleConfig {
                    output_capacity: 64 * 1024,
                    input_capacity: 4096,
                    input_queue_size,
                },
                root_disk: Some(block),
                output_capacity: CAPTURE_CAPACITY,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut kernel,
        )
        .unwrap_or_else(|err| {
            panic!("X86_64Machine::start failed (q={input_queue_size}, pair={pair}): {err}")
        });
        let mut guard = MachineGuard(machine);

        let saw_ready = guard
            .machine()
            .wait_console(b"VIVID-FIXTURE-READY", t0 + BOOT_DEADLINE);
        let wall = t0.elapsed();
        let exit = guard.stop();
        let hvc_bytes = guard.machine().console_output().snapshot();
        let ser_bytes = guard.machine().serial_output().snapshot();
        let exits = guard.machine().exit_counters();
        drop(guard);

        if !saw_ready || exit != MachineExit::Stopped {
            let hvc = String::from_utf8_lossy(&hvc_bytes);
            let ser = String::from_utf8_lossy(&ser_bytes);
            panic!(
                "boot failed (q={input_queue_size}, pair={pair}, saw_ready={saw_ready}, \
                 elapsed={wall:?}, exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}"
            );
        }

        let hvc = String::from_utf8_lossy(&hvc_bytes);
        let initcalls = parse_initcalls(&hvc);
        if initcalls.is_empty() {
            let ser = String::from_utf8_lossy(&ser_bytes);
            panic!(
                "no initcall_debug lines captured (q={input_queue_size}, pair={pair})\n\
                 --- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}"
            );
        }
        let initcall_sum_us = initcalls.values().copied().sum();
        BootSample {
            wall,
            initcalls,
            initcall_sum_us,
            exits,
        }
    }

    fn median_f64(values: &[f64]) -> f64 {
        let mut sorted = values.to_vec();
        sorted.sort_by(f64::total_cmp);
        let n = sorted.len();
        if !n.is_multiple_of(2) {
            sorted[n / 2]
        } else {
            0.5 * (sorted[n / 2 - 1] + sorted[n / 2])
        }
    }

    fn min_max_f64(values: &[f64]) -> (f64, f64) {
        let mut lo = f64::INFINITY;
        let mut hi = f64::NEG_INFINITY;
        for &v in values {
            if v < lo {
                lo = v;
            }
            if v > hi {
                hi = v;
            }
        }
        (lo, hi)
    }

    fn min_max_u64(values: &[u64]) -> (u64, u64) {
        let mut lo = u64::MAX;
        let mut hi = 0u64;
        for &v in values {
            lo = lo.min(v);
            hi = hi.max(v);
        }
        (lo, hi)
    }

    fn median_u64_as_f64(values: &[u64]) -> f64 {
        let f: Vec<f64> = values.iter().map(|&v| v as f64).collect();
        median_f64(&f)
    }

    pub fn run() {
        match Kvm::open() {
            Ok(_) => {}
            Err(PlatformError::Unsupported) => {
                println!("console_probe: /dev/kvm is not available");
                return;
            }
            Err(err) => panic!("Kvm::open failed: {err:?}"),
        }
        let Some((vmlinux, rootfs)) = locate_fixture() else {
            return;
        };
        let pairs = parse_pairs();

        let mut large_samples = Vec::with_capacity(pairs);
        let mut small_samples = Vec::with_capacity(pairs);
        for pair in 0..pairs {
            // Odd pairs boot the small queue first, so neither size always runs second.
            if pair.is_multiple_of(2) {
                large_samples.push(run_one_boot(&vmlinux, &rootfs, LARGE_QUEUE_SIZE, pair));
                small_samples.push(run_one_boot(&vmlinux, &rootfs, SMALL_QUEUE_SIZE, pair));
            } else {
                small_samples.push(run_one_boot(&vmlinux, &rootfs, SMALL_QUEUE_SIZE, pair));
                large_samples.push(run_one_boot(&vmlinux, &rootfs, LARGE_QUEUE_SIZE, pair));
            }
        }

        let large_wall_ms: Vec<f64> = large_samples
            .iter()
            .map(|s| s.wall.as_secs_f64() * 1e3)
            .collect();
        let small_wall_ms: Vec<f64> = small_samples
            .iter()
            .map(|s| s.wall.as_secs_f64() * 1e3)
            .collect();
        let pair_diff_ms: Vec<f64> = large_wall_ms
            .iter()
            .zip(small_wall_ms.iter())
            .map(|(l, s)| l - s)
            .collect();
        let favoured_small = large_samples
            .iter()
            .zip(small_samples.iter())
            .filter(|(l, s)| s.wall < l.wall)
            .count();

        let (large_wall_min, large_wall_max) = min_max_f64(&large_wall_ms);
        let (small_wall_min, small_wall_max) = min_max_f64(&small_wall_ms);
        let (diff_min, diff_max) = min_max_f64(&pair_diff_ms);

        let common_keys: BTreeSet<&str> = large_samples
            .iter()
            .flat_map(|s| s.initcalls.keys().map(String::as_str))
            .filter(|k| small_samples.iter().any(|s| s.initcalls.contains_key(*k)))
            .collect();

        let mut top_key: Option<InitcallDiff<'_>> = None;
        for key in common_keys {
            let l_vals: Vec<u64> = large_samples
                .iter()
                .filter_map(|s| s.initcalls.get(key).copied())
                .collect();
            let s_vals: Vec<u64> = small_samples
                .iter()
                .filter_map(|s| s.initcalls.get(key).copied())
                .collect();
            if l_vals.len() != pairs || s_vals.len() != pairs {
                continue;
            }
            let large_med = median_u64_as_f64(&l_vals);
            let small_med = median_u64_as_f64(&s_vals);
            let abs_delta = (large_med - small_med).abs();
            let (large_min, large_max) = min_max_u64(&l_vals);
            let (small_min, small_max) = min_max_u64(&s_vals);
            let replace = match &top_key {
                None => true,
                Some(best) => abs_delta > best.abs_delta,
            };
            if replace {
                top_key = Some(InitcallDiff {
                    key,
                    large_med,
                    large_min,
                    large_max,
                    small_med,
                    small_min,
                    small_max,
                    abs_delta,
                });
            }
        }

        let large_sum_us: Vec<u64> = large_samples.iter().map(|s| s.initcall_sum_us).collect();
        let small_sum_us: Vec<u64> = small_samples.iter().map(|s| s.initcall_sum_us).collect();
        let (large_sum_min, large_sum_max) = min_max_u64(&large_sum_us);
        let (small_sum_min, small_sum_max) = min_max_u64(&small_sum_us);

        let large_mmio: Vec<u64> = large_samples.iter().map(|s| s.exits.mmio_exits).collect();
        let small_mmio: Vec<u64> = small_samples.iter().map(|s| s.exits.mmio_exits).collect();
        let large_notify: Vec<u64> = large_samples
            .iter()
            .map(|s| s.exits.queue_notify_exits)
            .collect();
        let small_notify: Vec<u64> = small_samples
            .iter()
            .map(|s| s.exits.queue_notify_exits)
            .collect();

        println!(
            "console_probe: input_queue_size {LARGE_QUEUE_SIZE} vs {SMALL_QUEUE_SIZE}, \
             pairs={pairs} (override with {PAIRS_ENV}=<n> or --pairs <n>)"
        );
        println!(
            "wall_time_ms[{LARGE_QUEUE_SIZE}]: median={:.2} min={:.2} max={:.2}",
            median_f64(&large_wall_ms),
            large_wall_min,
            large_wall_max
        );
        println!(
            "wall_time_ms[{SMALL_QUEUE_SIZE}]: median={:.2} min={:.2} max={:.2}",
            median_f64(&small_wall_ms),
            small_wall_min,
            small_wall_max
        );
        println!(
            "wall_time_pair_diff_ms[{LARGE_QUEUE_SIZE}-{SMALL_QUEUE_SIZE}]: \
             median={:+.2} min={:+.2} max={:+.2} favoured_{SMALL_QUEUE_SIZE}={favoured_small}/{pairs}",
            median_f64(&pair_diff_ms),
            diff_min,
            diff_max
        );
        if let Some(top) = top_key {
            let delta = top.large_med - top.small_med;
            println!(
                "largest_initcall_diff: {} | \
                 [{LARGE_QUEUE_SIZE}] median={:.1} us ({}..{}) | \
                 [{SMALL_QUEUE_SIZE}] median={:.1} us ({}..{}) | \
                 delta={delta:+.1} us ({:+.2} ms)",
                top.key,
                top.large_med,
                top.large_min,
                top.large_max,
                top.small_med,
                top.small_min,
                top.small_max,
                delta / 1e3
            );
        } else {
            panic!("no common initcall appeared in every boot of both arms");
        }
        let l_sum_med = median_u64_as_f64(&large_sum_us);
        let s_sum_med = median_u64_as_f64(&small_sum_us);
        println!(
            "initcall_sum_us[{LARGE_QUEUE_SIZE}]: median={l_sum_med:.1} ({:.2} ms, range {large_sum_min}..{large_sum_max})",
            l_sum_med / 1e3
        );
        println!(
            "initcall_sum_us[{SMALL_QUEUE_SIZE}]: median={s_sum_med:.1} ({:.2} ms, range {small_sum_min}..{small_sum_max})",
            s_sum_med / 1e3
        );
        println!(
            "exit_counters[{LARGE_QUEUE_SIZE}]: mmio_exits_median={:.1} queue_notify_exits_median={:.1}",
            median_u64_as_f64(&large_mmio),
            median_u64_as_f64(&large_notify)
        );
        println!(
            "exit_counters[{SMALL_QUEUE_SIZE}]: mmio_exits_median={:.1} queue_notify_exits_median={:.1}",
            median_u64_as_f64(&small_mmio),
            median_u64_as_f64(&small_notify)
        );
    }
}
