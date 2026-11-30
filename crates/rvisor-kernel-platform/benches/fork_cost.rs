//! What a guest `fork` costs the platform, and what it costs end to end.
//!
//! Part 1, platform level, for `SeccompTrapPlatform` (default spin and `spin_ns = 0`),
//! `PtracePlatform` and (x86-64) `KvmPlatform` in one run: the life cycle of an address space
//! as a fork + exit uses it, each phase timed on its own:
//!   create (`new_address_space`) -> map 32 ranges of 4 shared backings -> `new_vcpu` ->
//!   first `run` (to a `getpid` trap) -> second `run` -> unmap the 32 ranges (as
//!   `rvisor-kernel-mm` does before destroying a space) -> `destroy_vcpu` ->
//!   `destroy_address_space`.
//!
//! Part 2, end to end: `benches/guests/fork_guest.c` (fork, child exits, parent waits,
//! N times, self-timed) as the same static binary on native Linux, under `runsc` and
//! under `rvisor-warden` on each backend, interleaved over several rounds. Each row gives
//! wall time per fork and CPU time per fork (user + system of the whole process tree, minus
//! a 0-fork run of the same command, so start-up cancels; 10 ms tick resolution), which a
//! busy host inflates far less than wall time. With
//! `FORK_COST_SHELL=<static shell>` a row for a 300-subshell loop in that shell is added.
//!
//! `cargo build --release -p rvisor-warden && cargo bench -p rvisor-kernel-platform --bench fork_cost`
//!
//! Environment: `FORK_COST_ITERS` (default 200 address spaces per backend),
//! `FORK_COST_ROUNDS` (default 5 end-to-end rounds), `FORK_COST_FORKS` (default 300),
//! `RVISOR_WARDEN` (default: `rvisor-warden` in the bench's own profile directory),
//! `RUNSC` (default: `runsc` on `PATH`), `FORK_COST_SHELL`.

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
fn main() {
    eprintln!("fork_cost benchmark requires Linux x86_64 or aarch64");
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
    use std::io::Read;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use rvisor_kernel_arch::Arch;
    #[cfg(target_arch = "aarch64")]
    use rvisor_kernel_arch::arm64::Arm64 as GuestArch;
    #[cfg(target_arch = "x86_64")]
    use rvisor_kernel_arch::x86_64::X86_64 as GuestArch;
    use rvisor_kernel_core::{
        Exit, ExtentRun, GuestRange, Host, MapSource, Platform, Prot, RegionId, VcpuConfig,
    };
    #[cfg(target_arch = "x86_64")]
    use rvisor_kernel_platform::KvmPlatform;
    use rvisor_kernel_platform::{
        LinuxHost, PtracePlatform, SeccompTrapConfig, SeccompTrapPlatform,
    };

    const PAGE: u64 = 4096;
    const WARMUP: usize = 10;
    const RANGES: usize = 32;
    const BACKING_PAGES: u64 = 64;
    const CODE_VA: u64 = 0x40_0000;
    const STACK_TOP: u64 = 0x7eff_ff00_0000;
    const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(120);

    /// `.l: mov eax, 39; syscall; jmp .l`
    #[cfg(target_arch = "x86_64")]
    const GETPID_LOOP: &[u8] = &[0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05, 0xeb, 0xf7];
    /// `.l: mov x8, #172; svc #0; b .l`
    #[cfg(target_arch = "aarch64")]
    const GETPID_LOOP: &[u8] = &[
        0x88, 0x15, 0x80, 0xd2, 0x01, 0x00, 0x00, 0xd4, 0xfe, 0xff, 0xff, 0x17,
    ];
    #[cfg(target_arch = "x86_64")]
    const WARDEN_BACKENDS: &[&str] = &["systrap", "kvm", "ptrace"];
    #[cfg(target_arch = "aarch64")]
    const WARDEN_BACKENDS: &[&str] = &["systrap", "ptrace"];

    const PHASES: [&str; 8] = [
        "new_address_space",
        "map x32",
        "new_vcpu",
        "first run (to trap)",
        "second run",
        "unmap x32",
        "destroy_vcpu",
        "destroy_address_space",
    ];

    fn env_usize(name: &str, default: usize) -> usize {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    }

    struct Range {
        va: u64,
        pages: u64,
        region: usize,
        offset: u64,
        prot: Prot,
    }

    /// 32 ranges shaped like a small process: text and data low, a heap above them,
    /// mapped files and libraries below `default_mmap_top`, a stack at the top.
    fn ranges() -> Vec<Range> {
        let rw = Prot::READ.union(Prot::WRITE);
        let rx = Prot::READ.union(Prot::EXEC);
        let mut out = vec![Range {
            va: CODE_VA,
            pages: 1,
            region: 0,
            offset: 0,
            prot: rx,
        }];
        let clusters: [(u64, usize, usize); 4] = [
            (0x60_0000, 7, 1),
            (0x0100_0000, 8, 2),
            (0x7efd_0000_0000, 12, 3),
            (STACK_TOP - 0x10_0000, 4, 2),
        ];
        for (base, count, region) in clusters {
            for i in 0..count as u64 {
                let pages = 1 + i % 4;
                out.push(Range {
                    va: base + i * 0x1_0000,
                    pages,
                    region,
                    offset: (i * 5 % (BACKING_PAGES - pages)) * PAGE,
                    prot: match i % 3 {
                        0 => rw,
                        1 => Prot::READ,
                        _ => rx,
                    },
                });
            }
        }
        assert_eq!(out.len(), RANGES);
        out
    }

    fn percentile(sorted: &[u64], pct: usize) -> f64 {
        sorted[(sorted.len() * pct / 100).min(sorted.len() - 1)] as f64 / 1e3
    }

    fn bench_platform(label: &str, plat: &dyn Platform, regions: &[RegionId], iters: usize) {
        let ranges = ranges();
        let mut samples: Vec<Vec<u64>> = (0..=PHASES.len())
            .map(|_| Vec::with_capacity(iters))
            .collect();
        for i in 0..(WARMUP + iters) {
            let mut t = [Instant::now(); PHASES.len() + 1];
            let space = plat.new_address_space().expect("new_address_space");
            t[1] = Instant::now();
            for r in &ranges {
                plat.map(
                    space,
                    GuestRange::new(r.va, r.pages * PAGE),
                    MapSource::Extents(ExtentRun {
                        region: regions[r.region],
                        offset: r.offset,
                        len: r.pages * PAGE,
                    }),
                    r.prot,
                )
                .expect("map");
            }
            t[2] = Instant::now();
            let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
            t[3] = Instant::now();
            let mut regs = GuestArch::init_user_regs(CODE_VA, STACK_TOP);
            assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
            t[4] = Instant::now();
            GuestArch::set_syscall_ret(&mut regs, 1);
            assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
            t[5] = Instant::now();
            for r in &ranges {
                plat.unmap(space, GuestRange::new(r.va, r.pages * PAGE))
                    .expect("unmap");
            }
            t[6] = Instant::now();
            plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
            t[7] = Instant::now();
            plat.destroy_address_space(space)
                .expect("destroy_address_space");
            let end = Instant::now();
            if i >= WARMUP {
                for p in 0..PHASES.len() {
                    let next = if p + 1 < PHASES.len() { t[p + 1] } else { end };
                    samples[p].push((next - t[p]).as_nanos() as u64);
                }
                samples[PHASES.len()].push((end - t[0]).as_nanos() as u64);
            }
        }
        println!("--- {label} (n={iters}, warmup={WARMUP}) ---");
        for (name, s) in PHASES.iter().chain(&["whole life cycle"]).zip(&mut samples) {
            s.sort_unstable();
            println!(
                "{name:<24} | p50={:9.1} us | p10={:9.1} | p90={:9.1} | min={:9.1} | max={:9.1}",
                percentile(s, 50),
                percentile(s, 10),
                percentile(s, 90),
                s[0] as f64 / 1e3,
                s[s.len() - 1] as f64 / 1e3,
            );
        }
    }

    fn platform_phases() {
        let iters = env_usize("FORK_COST_ITERS", 200);
        let host = LinuxHost::new();
        let regions: Vec<_> = (0..4)
            .map(|_| {
                host.alloc_backing((BACKING_PAGES * PAGE) as usize)
                    .expect("alloc backing")
            })
            .collect();
        // SAFETY: `regions[0].base` is a fresh writable backing of 64 pages.
        unsafe {
            core::ptr::copy_nonoverlapping(
                GETPID_LOOP.as_ptr(),
                regions[0].base as *mut u8,
                GETPID_LOOP.len(),
            );
        }
        let ids: Vec<RegionId> = regions.iter().map(|r| r.id).collect();

        println!("=== Part 1: address-space life cycle per backend, one phase per row ===");
        println!("load average at start: {}", loadavg());
        for (label, config) in [
            (
                "SeccompTrapPlatform (spin_ns=50us)",
                SeccompTrapConfig::default(),
            ),
            (
                "SeccompTrapPlatform (spin_ns=0)",
                SeccompTrapConfig::pure_futex(),
            ),
        ] {
            let systrap = SeccompTrapPlatform::with_config(config).expect("SeccompTrapPlatform");
            bench_platform(label, &systrap, &ids, iters);
        }
        let ptrace = PtracePlatform::new().expect("PtracePlatform::new");
        bench_platform("PtracePlatform", &ptrace, &ids, iters);
        drop(ptrace);
        #[cfg(target_arch = "x86_64")]
        match KvmPlatform::new() {
            Ok(kvm) => bench_platform("KvmPlatform", &kvm, &ids, iters),
            Err(e) => println!("--- KvmPlatform --- skipped ({e:?})"),
        }
        for r in regions {
            host.release_region(r.id).expect("release backing");
        }
        println!("load average at end: {}", loadavg());
    }

    fn loadavg() -> String {
        std::fs::read_to_string("/proc/loadavg")
            .map(|s| s.split_whitespace().take(3).collect::<Vec<_>>().join(" "))
            .unwrap_or_else(|_| "unknown".into())
    }

    // -----------------------------------------------------------------------
    // Part 2: the fork loop end to end
    // -----------------------------------------------------------------------

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "rvisor-fork-cost-{}-{}",
                std::process::id(),
                TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct ChildGuard(Option<Child>);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    /// Run `cmd` to completion; returns its stdout and wall time, or why it failed.
    fn run_bounded(cmd: &mut Command) -> Result<(String, Duration), String> {
        let start = Instant::now();
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("spawn failed: {e}"))?;
        let mut guard = ChildGuard(Some(child));
        let child = guard.0.as_mut().expect("child present");
        let mut stdout = child.stdout.take().expect("piped stdout");
        let reader = std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = stdout.read_to_string(&mut buf);
            buf
        });
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) if start.elapsed() >= SUBPROCESS_TIMEOUT => {
                    return Err(format!("timed out after {}s", SUBPROCESS_TIMEOUT.as_secs()));
                }
                Ok(None) => std::thread::sleep(Duration::from_micros(500)),
                Err(e) => return Err(format!("wait failed: {e}")),
            }
        };
        let wall = start.elapsed();
        guard.0 = None;
        let out = reader.join().unwrap_or_default();
        if status.success() {
            Ok((out, wall))
        } else {
            Err(format!("exit status {:?}", status.code()))
        }
    }

    fn compile_guest(dir: &Path) -> PathBuf {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("benches/guests/fork_guest.c");
        let bin = dir.join("fork_guest");
        run_bounded(
            Command::new("cc")
                .args([
                    "-O2",
                    "-static",
                    "-nostdlib",
                    "-no-pie",
                    "-fno-stack-protector",
                    "-fno-builtin",
                    "-o",
                ])
                .arg(&bin)
                .arg(&src),
        )
        .expect("compile fork_guest.c with cc");
        bin
    }

    fn find_warden() -> Option<PathBuf> {
        if let Some(p) = std::env::var_os("RVISOR_WARDEN") {
            return Some(PathBuf::from(p));
        }
        // The bench executable lives somewhere below `target/<profile>/`.
        let exe = std::env::current_exe().ok()?;
        exe.ancestors()
            .map(|dir| dir.join("rvisor-warden"))
            .find(|cand| cand.is_file())
    }

    fn find_runsc() -> Option<(PathBuf, String)> {
        let bin = PathBuf::from(std::env::var_os("RUNSC").unwrap_or_else(|| "runsc".into()));
        let (out, _) = run_bounded(Command::new(&bin).arg("--version")).ok()?;
        Some((
            bin,
            out.lines().next().unwrap_or_default().trim().to_owned(),
        ))
    }

    /// Builds the command that runs `argv` in a column's runtime.
    type MakeCommand = Box<dyn Fn(&[&str]) -> Command>;

    struct Column {
        label: String,
        make: MakeCommand,
    }

    fn columns(warden: Option<&Path>, runsc: Option<&Path>) -> Vec<Column> {
        let mut cols = vec![Column {
            label: "native Linux".into(),
            make: Box::new(|argv| {
                let mut c = Command::new(argv[0]);
                c.args(&argv[1..]);
                c
            }),
        }];
        if let Some(runsc) = runsc {
            let runsc = runsc.to_owned();
            cols.push(Column {
                label: "runsc --platform=systrap".into(),
                make: Box::new(move |argv| {
                    let mut c = Command::new(&runsc);
                    c.args(["--rootless", "--network=none", "--platform=systrap", "do"])
                        .args(argv);
                    c
                }),
            });
        }
        if let Some(warden) = warden {
            for &backend in WARDEN_BACKENDS {
                let warden = warden.to_owned();
                cols.push(Column {
                    label: format!("rvisor-warden {backend}"),
                    make: Box::new(move |argv| {
                        let mut c = Command::new(&warden);
                        c.env("RVISOR_PLATFORM", backend)
                            .args(["--run", argv[0], "--"])
                            .args(&argv[1..]);
                        c
                    }),
                });
            }
        }
        cols
    }

    fn kv_u64(out: &str, key: &str) -> Option<u64> {
        out.split_whitespace()
            .find_map(|tok| tok.strip_prefix(key)?.strip_prefix('=')?.parse().ok())
    }

    fn summary(values: &mut [f64]) -> String {
        if values.is_empty() {
            return "no successful run".into();
        }
        values.sort_by(f64::total_cmp);
        format!(
            "median={:9.1} | min={:9.1} | max={:9.1} | n={}",
            values[values.len() / 2],
            values[0],
            values[values.len() - 1],
            values.len()
        )
    }

    /// One measurement per column per round, columns interleaved within a round; `measure`
    /// returns one value per entry of `metrics`.
    fn rounds<const N: usize>(
        title: &str,
        metrics: [&str; N],
        cols: &[Column],
        rounds: usize,
        measure: impl Fn(&Column) -> Result<[f64; N], String>,
    ) {
        println!("--- {title} ---");
        let mut values: Vec<[Vec<f64>; N]> = cols
            .iter()
            .map(|_| std::array::from_fn(|_| Vec::new()))
            .collect();
        let mut errors: Vec<Option<String>> = cols.iter().map(|_| None).collect();
        for _ in 0..rounds {
            for (i, col) in cols.iter().enumerate() {
                match measure(col) {
                    Ok(v) => {
                        for (m, x) in v.into_iter().enumerate() {
                            values[i][m].push(x);
                        }
                    }
                    Err(e) => errors[i] = Some(e),
                }
            }
        }
        for (m, metric) in metrics.iter().enumerate() {
            for ((col, v), err) in cols.iter().zip(&mut values).zip(&errors) {
                let note = err
                    .as_ref()
                    .map(|e| format!(" | last error: {e}"))
                    .unwrap_or_default();
                println!(
                    "{:<26} | {metric:<12} | {}{note}",
                    col.label,
                    summary(&mut v[m])
                );
            }
        }
    }

    /// CPU time (user + system, in clock ticks) of this process's reaped children.
    fn children_cpu_ticks() -> u64 {
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
        let rest = stat.rsplit_once(')').map(|(_, r)| r).unwrap_or_default();
        // Fields 16 and 17 (`cutime`, `cstime`); `rest` starts at field 3.
        rest.split_whitespace()
            .skip(13)
            .take(2)
            .filter_map(|t| t.parse::<u64>().ok())
            .sum()
    }

    /// Linux `USER_HZ` (`sysconf(_SC_CLK_TCK)`), 100 on x86-64 and arm64.
    const TICK_US: f64 = 10_000.0;

    fn end_to_end() {
        let n_rounds = env_usize("FORK_COST_ROUNDS", 5);
        let forks = env_usize("FORK_COST_FORKS", 300).to_string();
        let tmp = TempDir::new();
        let guest = compile_guest(&tmp.0);
        let guest = guest.to_str().expect("utf-8 temp path");
        let warden = find_warden();
        let runsc = find_runsc();

        println!();
        println!(
            "=== Part 2: fork + child exit + wait, end to end (us per fork, {forks} forks per run, {n_rounds} rounds) ==="
        );
        println!("load average at start: {}", loadavg());
        match &runsc {
            Some((_, version)) => println!("runsc: {version}, --rootless --network=none do"),
            None => println!("runsc: not found, column left out"),
        }
        if warden.is_none() {
            println!(
                "rvisor-warden: not found (build it with the same profile or set RVISOR_WARDEN), columns left out"
            );
        }
        let cols = columns(warden.as_deref(), runsc.as_ref().map(|r| r.0.as_path()));

        let n_forks: f64 = forks.parse().expect("FORK_COST_FORKS");
        for (dirty, touch) in [("0", "0"), ("64", "4"), ("1024", "16")] {
            rounds(
                &format!(
                    "fork_guest: parent has {dirty} dirty private pages, child writes {touch}"
                ),
                ["wall us/fork", "cpu us/fork"],
                &cols,
                n_rounds,
                |col| {
                    // CPU per fork is the whole tree's CPU time minus that of a 0-fork run.
                    let t0 = children_cpu_ticks();
                    run_bounded(&mut (col.make)(&[guest, "0", dirty, touch]))?;
                    let t1 = children_cpu_ticks();
                    let (out, _) = run_bounded(&mut (col.make)(&[guest, &forks, dirty, touch]))?;
                    let t2 = children_cpu_ticks();
                    let wall = kv_u64(&out, "ns_per_fork")
                        .ok_or_else(|| format!("unexpected output {out:?}"))?;
                    let cpu = (t2 - t1).saturating_sub(t1 - t0) as f64 * TICK_US / n_forks;
                    Ok([wall as f64 / 1e3, cpu])
                },
            );
        }

        if let Some(shell) = std::env::var_os("FORK_COST_SHELL") {
            let shell = PathBuf::from(shell);
            let shell = shell.to_str().expect("utf-8 FORK_COST_SHELL");
            let wall_ms = |script: &'static str| {
                move |col: &Column| {
                    run_bounded(&mut (col.make)(&[shell, "-c", script]))
                        .map(|(_, wall)| [wall.as_secs_f64() * 1e3])
                }
            };
            rounds(
                "shell start-up: `:` (ms wall, whole run)",
                ["wall ms"],
                &cols,
                n_rounds,
                wall_ms(":"),
            );
            rounds(
                "shell: 300 subshells `(:)` (ms wall, whole run)",
                ["wall ms"],
                &cols,
                n_rounds,
                wall_ms("i=0; while [ $i -lt 300 ]; do (:); i=$((i+1)); done"),
            );
        }
        println!("load average at end: {}", loadavg());
    }

    pub fn run() {
        let only = std::env::var("FORK_COST_ONLY").unwrap_or_default();
        if only != "e2e" {
            platform_phases();
        }
        if only != "platform" {
            end_to_end();
        }
    }
}
