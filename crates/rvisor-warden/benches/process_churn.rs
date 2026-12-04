#![forbid(unsafe_code)]

//! Process creation benchmark (`fork` + `execve` + `exit` + `wait4`) across
//! native Linux (`unshare -Ur --root=<root>`) and every `rvisor-warden`
//! backend the host can run (`systrap`, `ptrace`, and `kvm` when `/dev/kvm`
//! is usable), all measured in one invocation.
//!
//! Run optimised from a clean checkout:
//! ```text
//! cargo bench -p rvisor-warden --bench process_churn
//! ```
//!
//! Options (pass after `--`):
//! - `--iters <a,b,c>`  Comma-separated iteration counts (default: `0,200,800`).
//! - `--runs <n>`       Timed runs per (column, N) after 1 warm-up (default: `5`).
//! - `--pool <modes>`   Comma-separated `RVISOR_TASK_POOL` modes (`off`, `threads`, `default`).
//! - `--json`           Emit one machine-readable JSON object to stdout.

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
fn main() {
    eprintln!("process_churn: skipped (requires Linux x86_64 or aarch64)");
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn main() {
    if let Err(err) = linux::run() {
        eprintln!("process_churn: error: {err}");
        std::process::exit(1);
    }
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod linux {
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    const DEFAULT_ITERS: [u64; 3] = [0, 200, 800];
    const DEFAULT_RUNS: usize = 5;
    const WARMUP_RUNS: usize = 1;
    const RUN_TIMEOUT: Duration = Duration::from_secs(120);
    const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

    const BUSYBOX_APPLETS: [&str; 6] = ["sh", "true", "mkdir", "tar", "rm", "echo"];
    const GUEST_ENV: [(&str, &str); 3] = [
        ("TERM", "xterm-256color"),
        ("HOME", "/root"),
        (
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        ),
    ];

    const WORKLOAD_DISPLAY: &str =
        "/bin/sh -c 'i=0; while [ $i -lt N ]; do /bin/true; i=$((i+1)); done'";

    struct Config {
        iters: Vec<u64>,
        runs: usize,
        pools: Vec<String>,
        json: bool,
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum ColumnKind {
        Native,
        Warden(&'static str),
    }

    impl ColumnKind {
        const ALL: [Self; 4] = [
            Self::Native,
            Self::Warden("systrap"),
            Self::Warden("ptrace"),
            Self::Warden("kvm"),
        ];

        fn name(self) -> &'static str {
            match self {
                Self::Native => "native",
                Self::Warden(b) => b,
            }
        }
    }

    struct BenchColumn {
        kind: ColumnKind,
        pool: Option<String>,
        label: String,
    }

    enum ColumnState {
        Ready { root: PathBuf },
        Skipped { reason: String },
    }

    #[derive(Clone, Copy, Debug)]
    struct Summary {
        median_ms: f64,
        min_ms: f64,
        max_ms: f64,
        median_us: f64,
    }

    enum ColumnReport {
        Measured {
            by_iter: BTreeMap<u64, Summary>,
            slope_us: f64,
            ratio_vs_native: Option<f64>,
        },
        Skipped {
            reason: String,
        },
    }

    struct Environment {
        arch: &'static str,
        kernel_release: String,
        cpu_model: String,
        logical_cpus: usize,
        virtualization: String,
        loadavg_before: String,
        loadavg_after: String,
        warden_version: String,
        build_profile: &'static str,
    }

    // -----------------------------------------------------------------------
    // Isolation helpers: unique TempDir & RAII ChildGuard
    // -----------------------------------------------------------------------

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Result<Self, String> {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
            fs::create_dir(&dir)
                .map_err(|e| format!("failed to create temp dir {}: {e}", dir.display()))?;
            Ok(Self(dir))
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

    struct ChildGuard {
        child: Child,
        reaped: bool,
    }

    impl ChildGuard {
        fn new(child: Child) -> Self {
            Self {
                child,
                reaped: false,
            }
        }

        fn kill_and_wait(&mut self) {
            if !self.reaped {
                let _ = self.child.kill();
                let _ = self.child.wait();
                self.reaped = true;
            }
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            self.kill_and_wait();
        }
    }

    // -----------------------------------------------------------------------
    // Argument parsing
    // -----------------------------------------------------------------------

    fn print_usage() {
        eprintln!(
            "Usage: process_churn [--iters <a,b,c>] [--runs <n>] [--pool <modes>] [--json]\n\
             \n\
             Options:\n\
             \x20 --iters <a,b,c>  Comma-separated iteration counts (default: 0,200,800)\n\
             \x20 --runs <n>       Timed runs per (column, N) after 1 warm-up (default: 5)\n\
             \x20 --pool <modes>   Comma-separated RVISOR_TASK_POOL modes (off, threads, default)\n\
             \x20 --json           Emit one JSON object to stdout\n\
             \x20 -h, --help       Show this help"
        );
    }

    fn parse_pool(raw: &str) -> Result<Vec<String>, String> {
        let mut modes = Vec::new();
        for part in raw.split(',') {
            let trimmed = part.trim();
            match trimmed {
                "off" | "threads" | "default" => {
                    if modes.iter().any(|m| m == trimmed) {
                        print_usage();
                        return Err(format!("duplicate --pool mode {trimmed:?}"));
                    }
                    modes.push(trimmed.to_owned());
                }
                _ => {
                    print_usage();
                    return Err(format!(
                        "invalid --pool value {trimmed:?} (expected `off`, `threads`, or `default`)"
                    ));
                }
            }
        }
        if modes.is_empty() {
            print_usage();
            return Err("--pool requires at least one mode".into());
        }
        Ok(modes)
    }

    fn parse_iters(raw: &str) -> Result<Vec<u64>, String> {
        let mut vals = Vec::new();
        for part in raw.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                return Err(format!("empty value in --iters {raw:?}"));
            }
            let n: u64 = trimmed
                .parse()
                .map_err(|e| format!("invalid --iters value {trimmed:?}: {e}"))?;
            vals.push(n);
        }
        vals.sort_unstable();
        vals.dedup();
        if vals.len() < 2 {
            return Err("--iters requires at least 2 distinct values for slope".into());
        }
        Ok(vals)
    }

    fn parse_runs(raw: &str) -> Result<usize, String> {
        let n: usize = raw
            .parse()
            .map_err(|e| format!("invalid --runs value {raw:?}: {e}"))?;
        if n == 0 {
            return Err("--runs must be >= 1".into());
        }
        Ok(n)
    }

    fn parse_args() -> Result<Option<Config>, String> {
        let mut iters = DEFAULT_ITERS.to_vec();
        let mut runs = DEFAULT_RUNS;
        let mut pools = Vec::new();
        let mut json = false;

        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            if arg == "--bench" {
                continue;
            } else if arg == "-h" || arg == "--help" {
                print_usage();
                return Ok(None);
            } else if arg == "--json" {
                json = true;
            } else if arg == "--iters" {
                let val = args.next().ok_or("--iters requires a value")?;
                iters = parse_iters(&val)?;
            } else if let Some(val) = arg.strip_prefix("--iters=") {
                iters = parse_iters(val)?;
            } else if arg == "--runs" {
                let val = args.next().ok_or("--runs requires a value")?;
                runs = parse_runs(&val)?;
            } else if let Some(val) = arg.strip_prefix("--runs=") {
                runs = parse_runs(val)?;
            } else if arg == "--pool" {
                let val = args.next().ok_or_else(|| {
                    print_usage();
                    "--pool requires a value".to_owned()
                })?;
                pools = parse_pool(&val)?;
            } else if let Some(val) = arg.strip_prefix("--pool=") {
                pools = parse_pool(val)?;
            } else {
                return Err(format!("unknown option {arg:?} (pass --help for usage)"));
            }
        }

        Ok(Some(Config {
            iters,
            runs,
            pools,
            json,
        }))
    }

    // -----------------------------------------------------------------------
    // Environment probing (never prints hostname, username, or host paths)
    // -----------------------------------------------------------------------

    fn read_trimmed(path: &str) -> Option<String> {
        let s = fs::read_to_string(path).ok()?;
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    }

    fn read_loadavg_1m() -> String {
        fs::read_to_string("/proc/loadavg")
            .ok()
            .and_then(|s| s.split_whitespace().next().map(str::to_owned))
            .unwrap_or_else(|| "unknown".into())
    }

    fn read_cpu_model() -> String {
        let Ok(cpuinfo) = fs::read_to_string("/proc/cpuinfo") else {
            return "unknown".into();
        };
        for prefix in ["model name", "Model", "Hardware"] {
            for line in cpuinfo.lines() {
                if let Some((key, val)) = line.split_once(':')
                    && key.trim() == prefix
                {
                    let model = val.trim();
                    if !model.is_empty() {
                        return model.to_owned();
                    }
                }
            }
        }
        "unknown".into()
    }

    fn detect_virtualization(kernel_release: &str) -> String {
        let mut indicators = Vec::new();
        let cpuinfo = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
        let has_hypervisor_flag = cpuinfo.lines().any(|line| {
            line.split_once(':').is_some_and(|(k, v)| {
                matches!(k.trim(), "flags" | "Features")
                    && v.split_whitespace().any(|f| f == "hypervisor")
            })
        });
        if has_hypervisor_flag {
            indicators.push("hypervisor flag".to_owned());
        }

        if kernel_release.contains("WSL") || kernel_release.contains("microsoft") {
            indicators.push("WSL2".to_owned());
        }

        if let Some(htype) = read_trimmed("/sys/hypervisor/type") {
            indicators.push(format!("sys/hypervisor={htype}"));
        }

        let vendor = read_trimmed("/sys/class/dmi/id/sys_vendor");
        let product = read_trimmed("/sys/class/dmi/id/product_name");
        match (vendor, product) {
            (Some(v), Some(p)) => indicators.push(format!("{v} {p}")),
            (Some(v), None) => indicators.push(v),
            (None, Some(p)) => indicators.push(p),
            (None, None) => {}
        }

        if has_hypervisor_flag
            || kernel_release.contains("WSL")
            || kernel_release.contains("microsoft")
            || indicators.iter().any(|s| {
                let lower = s.to_ascii_lowercase();
                lower.contains("kvm")
                    || lower.contains("qemu")
                    || lower.contains("vmware")
                    || lower.contains("virtualbox")
                    || lower.contains("xen")
                    || lower.contains("hyper-v")
                    || lower.contains("amazon ec2")
                    || lower.contains("google compute")
            })
        {
            format!("yes ({})", indicators.join("; "))
        } else if !indicators.is_empty() {
            format!("no hypervisor flag ({})", indicators.join("; "))
        } else {
            "unknown (unprivileged)".into()
        }
    }

    fn probe_warden_version(warden_bin: &Path, tmp_dir: &Path) -> Result<String, String> {
        let out_path = tmp_dir.join("warden-version.out");
        let err_path = tmp_dir.join("warden-version.err");
        let mut cmd = Command::new(warden_bin);
        cmd.arg("--version")
            .stdin(Stdio::null())
            .stdout(
                fs::File::create(&out_path)
                    .map_err(|e| format!("create version stdout file: {e}"))?,
            )
            .stderr(
                fs::File::create(&err_path)
                    .map_err(|e| format!("create version stderr file: {e}"))?,
            );
        let _ = run_guarded(cmd, PROBE_TIMEOUT, &err_path, "rvisor-warden --version")?;
        let text = fs::read_to_string(&out_path).unwrap_or_default();
        Ok(text
            .lines()
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
            .to_owned())
    }

    // -----------------------------------------------------------------------
    // Fixture, rootfs, and subprocess execution
    // -----------------------------------------------------------------------

    fn locate_warden_bin() -> Result<PathBuf, String> {
        if let Some(override_bin) = std::env::var_os("RVISOR_WARDEN_BIN") {
            let p = PathBuf::from(override_bin);
            if p.is_file() {
                return Ok(p);
            }
            return Err("RVISOR_WARDEN_BIN does not point to an existing file".into());
        }
        let bin = PathBuf::from(env!("CARGO_BIN_EXE_rvisor-warden"));
        if !bin.is_file() {
            return Err("rvisor-warden binary not built alongside bench target".into());
        }
        Ok(bin)
    }

    fn locate_busybox_fixture() -> (String, PathBuf) {
        let rel = format!(
            "target/fixtures/{}-linux-musl/busybox",
            std::env::consts::ARCH
        );
        let full = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(&rel);
        (rel, full)
    }

    fn make_busybox_root(busybox: &Path, root: &Path) -> Result<PathBuf, String> {
        let fail = |e: std::io::Error| format!("failed to build busybox root: {e}");
        for dir in ["bin", "tmp", "proc", "dev"] {
            fs::create_dir_all(root.join(dir)).map_err(fail)?;
        }
        let dst = root.join("bin/busybox");
        fs::copy(busybox, &dst).map_err(fail)?;
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).map_err(fail)?;
        for applet in BUSYBOX_APPLETS {
            std::os::unix::fs::symlink("busybox", root.join("bin").join(applet)).map_err(fail)?;
        }
        fs::canonicalize(root).map_err(fail)
    }

    fn build_script(n: u64) -> String {
        format!("i=0; while [ $i -lt {n} ]; do /bin/true; i=$((i+1)); done")
    }

    fn build_command(
        col: ColumnKind,
        warden_bin: &Path,
        root: &Path,
        script: &str,
        pool: Option<&str>,
        err_file: fs::File,
    ) -> Command {
        let mut cmd = match col {
            ColumnKind::Native => {
                let mut cmd = Command::new("unshare");
                cmd.arg("-Ur")
                    .arg(format!("--root={}", root.display()))
                    .args(["/bin/sh", "-c", script]);
                cmd
            }
            ColumnKind::Warden(backend) => {
                let mut cmd = Command::new(warden_bin);
                cmd.arg("--platform")
                    .arg(backend)
                    .arg("--rootfs")
                    .arg(root)
                    .arg("--run")
                    .arg("/bin/sh")
                    .args(["--", "-c", script]);
                cmd
            }
        };
        cmd.env_clear().envs(GUEST_ENV);
        if matches!(col, ColumnKind::Warden(_))
            && let Some(spec) = pool
        {
            cmd.env("RVISOR_TASK_POOL", spec);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(err_file);
        cmd
    }

    fn sanitize_stderr(raw: &str) -> String {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return String::new();
        }
        let excerpt: String = trimmed.chars().take(240).collect();
        excerpt.replace(['\r', '\n'], " ")
    }

    fn run_guarded(
        mut cmd: Command,
        timeout: Duration,
        err_path: &Path,
        context: &str,
    ) -> Result<Duration, String> {
        let start = Instant::now();
        let child = cmd
            .spawn()
            .map_err(|e| format!("{context}: spawn failed ({})", e.kind()))?;
        let mut guard = ChildGuard::new(child);
        let deadline = start + timeout;
        let mut polls = 0u32;

        let status = loop {
            match guard.child.try_wait() {
                Ok(Some(status)) => {
                    guard.reaped = true;
                    break status;
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        guard.kill_and_wait();
                        let stderr =
                            sanitize_stderr(&fs::read_to_string(err_path).unwrap_or_default());
                        return Err(if stderr.is_empty() {
                            format!("{context}: timed out after {timeout:?}")
                        } else {
                            format!("{context}: timed out after {timeout:?} ({stderr})")
                        });
                    }
                    polls = polls.saturating_add(1);
                    if polls <= 10 {
                        thread::yield_now();
                    } else if polls <= 50 {
                        thread::sleep(Duration::from_micros(50));
                    } else {
                        thread::sleep(Duration::from_micros(200));
                    }
                }
                Err(e) => {
                    guard.kill_and_wait();
                    return Err(format!("{context}: wait failed ({})", e.kind()));
                }
            }
        };

        let elapsed = start.elapsed();
        if !status.success() {
            let stderr = sanitize_stderr(&fs::read_to_string(err_path).unwrap_or_default());
            return Err(if stderr.is_empty() {
                format!("{context}: exited with {status}")
            } else {
                format!("{context}: exited with {status}: {stderr}")
            });
        }
        Ok(elapsed)
    }

    fn probe_columns(
        busybox: &Path,
        tmp_dir: &Path,
    ) -> Result<Vec<(ColumnKind, ColumnState)>, String> {
        let mut result = Vec::with_capacity(ColumnKind::ALL.len());
        let probe_err = tmp_dir.join("probe.err");

        for col in ColumnKind::ALL {
            match col {
                ColumnKind::Native => {
                    let root = make_busybox_root(busybox, &tmp_dir.join("root-native"))?;
                    let err_file = fs::File::create(&probe_err)
                        .map_err(|e| format!("create probe stderr file: {e}"))?;
                    let mut cmd = Command::new("unshare");
                    cmd.arg("-Ur")
                        .arg(format!("--root={}", root.display()))
                        .arg("/bin/true")
                        .env_clear()
                        .envs(GUEST_ENV)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(err_file);
                    match run_guarded(cmd, PROBE_TIMEOUT, &probe_err, "native probe") {
                        Ok(_) => result.push((col, ColumnState::Ready { root })),
                        Err(reason) => result.push((col, ColumnState::Skipped { reason })),
                    }
                }
                ColumnKind::Warden("kvm") => {
                    if !cfg!(target_arch = "x86_64") {
                        result.push((
                            col,
                            ColumnState::Skipped {
                                reason: format!(
                                    "kvm backend unsupported on {}",
                                    std::env::consts::ARCH
                                ),
                            },
                        ));
                        continue;
                    }
                    match fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open("/dev/kvm")
                    {
                        Ok(_) => {
                            let root = make_busybox_root(busybox, &tmp_dir.join("root-kvm"))?;
                            result.push((col, ColumnState::Ready { root }));
                        }
                        Err(e) => {
                            result.push((
                                col,
                                ColumnState::Skipped {
                                    reason: format!("/dev/kvm unavailable ({})", e.kind()),
                                },
                            ));
                        }
                    }
                }
                ColumnKind::Warden(backend) => {
                    let root =
                        make_busybox_root(busybox, &tmp_dir.join(format!("root-{backend}")))?;
                    result.push((col, ColumnState::Ready { root }));
                }
            }
        }
        Ok(result)
    }

    // -----------------------------------------------------------------------
    // Stats & formatting
    // -----------------------------------------------------------------------

    fn summarize(samples: &[Duration]) -> Summary {
        assert!(!samples.is_empty());
        let mut us: Vec<f64> = samples.iter().map(|d| d.as_secs_f64() * 1e6).collect();
        us.sort_by(f64::total_cmp);
        let len = us.len();
        let median_us = if len.is_multiple_of(2) {
            0.5 * (us[len / 2 - 1] + us[len / 2])
        } else {
            us[len / 2]
        };
        Summary {
            median_ms: median_us / 1_000.0,
            min_ms: us[0] / 1_000.0,
            max_ms: us[len - 1] / 1_000.0,
            median_us,
        }
    }

    fn escape_json(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for ch in s.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => {
                    out.push_str(&format!("\\u{:04x}", c as u32));
                }
                c => out.push(c),
            }
        }
        out
    }

    fn print_table(
        cfg: &Config,
        env: &Environment,
        reports: &[(String, ColumnReport)],
        n_min: u64,
        n_max: u64,
    ) {
        let iters_str = cfg
            .iters
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        let backends_str = reports
            .iter()
            .map(|(name, rep)| match rep {
                ColumnReport::Measured { .. } => name.clone(),
                ColumnReport::Skipped { reason } => format!("{name} (skipped: {reason})"),
            })
            .collect::<Vec<_>>()
            .join(", ");
        let pool_display = if cfg.pools.is_empty() {
            "default".to_owned()
        } else {
            cfg.pools.join(",")
        };

        println!("=== process_churn: BusyBox fork + execve + exit + wait4 ===");
        println!("workload:       {WORKLOAD_DISPLAY}");
        println!(
            "iters:          {iters_str}  (warmup={WARMUP_RUNS}, runs={})",
            cfg.runs
        );
        println!("warden_version: {}", env.warden_version);
        println!("task_pool:      {pool_display}");
        println!("build_profile:  {}", env.build_profile);
        println!("arch:           {}", env.arch);
        println!("kernel:         {}", env.kernel_release);
        println!("cpu:            {}", env.cpu_model);
        println!("logical_cpus:   {}", env.logical_cpus);
        println!("virtualization: {}", env.virtualization);
        println!(
            "loadavg_1m:     before={} after={}",
            env.loadavg_before, env.loadavg_after
        );
        println!("backends:       {backends_str}");
        println!();

        // Markdown table header
        print!("| Metric |");
        for (name, _) in reports {
            print!(" {name} |");
        }
        println!();
        print!("|---|");
        for _ in reports {
            print!("---:|");
        }
        println!();

        // Dedicated start-up row (N = 0), separate from the per-iteration slope.
        if cfg.iters.contains(&0) {
            print!("| Start-up (N=0), ms |");
            for (_, rep) in reports {
                match rep {
                    ColumnReport::Measured { by_iter, .. } => {
                        let s = by_iter[&0];
                        print!(" {:.2} ({:.2}..{:.2}) |", s.median_ms, s.min_ms, s.max_ms);
                    }
                    ColumnReport::Skipped { reason } => print!(" — ({reason}) |"),
                }
            }
            println!();
        }

        // Wall-time rows for each N > 0.
        for &n in &cfg.iters {
            if n == 0 {
                continue;
            }
            print!("| Wall time (N={n}), ms |");
            for (_, rep) in reports {
                match rep {
                    ColumnReport::Measured { by_iter, .. } => {
                        let s = by_iter[&n];
                        print!(" {:.2} ({:.2}..{:.2}) |", s.median_ms, s.min_ms, s.max_ms);
                    }
                    ColumnReport::Skipped { .. } => print!(" — |"),
                }
            }
            println!();
        }

        // Slope row
        print!("| Slope ({n_min}..{n_max}), us/iter |");
        for (_, rep) in reports {
            match rep {
                ColumnReport::Measured { slope_us, .. } => print!(" {:.1} |", slope_us),
                ColumnReport::Skipped { reason } => print!(" — ({reason}) |"),
            }
        }
        println!();

        // Ratio vs native row
        print!("| Slope ratio vs native |");
        for (_, rep) in reports {
            match rep {
                ColumnReport::Measured {
                    ratio_vs_native: Some(r),
                    ..
                } => print!(" {:.2}x |", r),
                ColumnReport::Measured {
                    ratio_vs_native: None,
                    ..
                } => print!(" — |"),
                ColumnReport::Skipped { .. } => print!(" — |"),
            }
        }
        println!();
    }

    fn format_json(
        cfg: &Config,
        env: &Environment,
        reports: &[(String, ColumnReport)],
        n_min: u64,
        n_max: u64,
    ) -> String {
        let iters_json = cfg
            .iters
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(",");

        let cols_json = reports
            .iter()
            .map(|(name, rep)| match rep {
                ColumnReport::Skipped { reason } => {
                    format!(
                        "\"{}\":{{\"status\":\"skipped\",\"reason\":\"{}\"}}",
                        escape_json(name),
                        escape_json(reason)
                    )
                }
                ColumnReport::Measured {
                    by_iter,
                    slope_us,
                    ratio_vs_native,
                } => {
                    let startup_json = match by_iter.get(&0) {
                        Some(s) => format!(
                            "{{\"median\":{:.3},\"min\":{:.3},\"max\":{:.3}}}",
                            s.median_ms, s.min_ms, s.max_ms
                        ),
                        None => "null".to_owned(),
                    };
                    let wall_json = by_iter
                        .iter()
                        .map(|(n, s)| {
                            format!(
                                "\"{n}\":{{\"median\":{:.3},\"min\":{:.3},\"max\":{:.3}}}",
                                s.median_ms, s.min_ms, s.max_ms
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(",");
                    let ratio_json = match ratio_vs_native {
                        Some(r) if r.is_finite() => format!("{r:.3}"),
                        _ => "null".to_owned(),
                    };
                    let slope_json = if slope_us.is_finite() {
                        format!("{slope_us:.2}")
                    } else {
                        "null".to_owned()
                    };
                    format!(
                        "\"{}\":{{\"status\":\"measured\",\"startup_ms\":{startup_json},\"wall_ms\":{{{wall_json}}},\"slope_us\":{slope_json},\"ratio_vs_native\":{ratio_json}}}",
                        escape_json(name)
                    )
                }
            })
            .collect::<Vec<_>>()
            .join(",");

        let pool_display = if cfg.pools.is_empty() {
            "default".to_owned()
        } else {
            cfg.pools.join(",")
        };
        format!(
            "{{\"benchmark\":\"process_churn\",\"workload\":\"{}\",\"task_pool\":\"{}\",\"iters\":[{iters_json}],\"warmup\":{WARMUP_RUNS},\"runs\":{},\"slope_range\":[{n_min},{n_max}],\"environment\":{{\"arch\":\"{}\",\"kernel_release\":\"{}\",\"cpu_model\":\"{}\",\"logical_cpus\":{},\"virtualization\":\"{}\",\"loadavg_1m_before\":\"{}\",\"loadavg_1m_after\":\"{}\",\"warden_version\":\"{}\",\"build_profile\":\"{}\"}},\"columns\":{{{cols_json}}}}}",
            escape_json(WORKLOAD_DISPLAY),
            escape_json(&pool_display),
            cfg.runs,
            env.arch,
            escape_json(&env.kernel_release),
            escape_json(&env.cpu_model),
            env.logical_cpus,
            escape_json(&env.virtualization),
            escape_json(&env.loadavg_before),
            escape_json(&env.loadavg_after),
            escape_json(&env.warden_version),
            escape_json(env.build_profile),
        )
    }

    // -----------------------------------------------------------------------
    // Main driver
    // -----------------------------------------------------------------------

    pub fn run() -> Result<(), String> {
        let Some(cfg) = parse_args()? else {
            return Ok(());
        };

        let (busybox_rel, busybox_path) = locate_busybox_fixture();
        if !busybox_path.is_file() {
            eprintln!(
                "process_churn: skipped; busybox fixture not found at {busybox_rel}. \
                 Build it with: cargo xtask fixtures --arch {}",
                if cfg!(target_arch = "aarch64") {
                    "arm64"
                } else {
                    "x86_64"
                }
            );
            return Ok(());
        }

        let warden_bin = locate_warden_bin()?;
        let tmp = TempDir::new("rvisor-process-churn")?;

        let kernel_release =
            read_trimmed("/proc/sys/kernel/osrelease").unwrap_or_else(|| "unknown".into());
        let cpu_model = read_cpu_model();
        let logical_cpus = thread::available_parallelism().map_or(1, |n| n.get());
        let virtualization = detect_virtualization(&kernel_release);
        let warden_version = probe_warden_version(&warden_bin, tmp.path())?;
        let build_profile = if cfg!(debug_assertions) {
            "debug"
        } else {
            "bench/release (optimised)"
        };

        let probed = probe_columns(&busybox_path, tmp.path())?;
        let multi_pool = cfg.pools.len() > 1;
        let mut columns: Vec<(BenchColumn, &ColumnState)> = Vec::new();
        for (kind, state) in &probed {
            match *kind {
                ColumnKind::Native => {
                    columns.push((
                        BenchColumn {
                            kind: *kind,
                            pool: None,
                            label: kind.name().to_owned(),
                        },
                        state,
                    ));
                }
                ColumnKind::Warden(backend) => {
                    if cfg.pools.is_empty() {
                        columns.push((
                            BenchColumn {
                                kind: *kind,
                                pool: None,
                                label: backend.to_owned(),
                            },
                            state,
                        ));
                    } else {
                        for mode in &cfg.pools {
                            let label = if multi_pool {
                                format!("{backend}/{mode}")
                            } else {
                                backend.to_owned()
                            };
                            columns.push((
                                BenchColumn {
                                    kind: *kind,
                                    pool: Some(mode.clone()),
                                    label,
                                },
                                state,
                            ));
                        }
                    }
                }
            }
        }
        let err_path = tmp.path().join("run.err");

        let scripts: BTreeMap<u64, String> =
            cfg.iters.iter().map(|&n| (n, build_script(n))).collect();

        // Storage for timed samples: column_index -> N -> Vec<Duration>
        let mut samples: Vec<BTreeMap<u64, Vec<Duration>>> = (0..columns.len())
            .map(|_| {
                cfg.iters
                    .iter()
                    .map(|&n| (n, Vec::with_capacity(cfg.runs)))
                    .collect()
            })
            .collect();

        let loadavg_before = read_loadavg_1m();

        // Warm-up: 1 untimed run per (column, N).
        for (col, state) in &columns {
            let ColumnState::Ready { root } = state else {
                continue;
            };
            for &n in &cfg.iters {
                let err_file =
                    fs::File::create(&err_path).map_err(|e| format!("create stderr file: {e}"))?;
                let cmd = build_command(
                    col.kind,
                    &warden_bin,
                    root,
                    &scripts[&n],
                    col.pool.as_deref(),
                    err_file,
                );
                let ctx = format!("column={} N={n} (warmup)", col.label);
                let _ = run_guarded(cmd, RUN_TIMEOUT, &err_path, &ctx)?;
            }
        }

        // Timed runs: interleaved across columns per run so all columns share the
        // same host load window.
        for run_idx in 0..cfg.runs {
            for &n in &cfg.iters {
                for (col_idx, (col, state)) in columns.iter().enumerate() {
                    let ColumnState::Ready { root } = state else {
                        continue;
                    };
                    let err_file = fs::File::create(&err_path)
                        .map_err(|e| format!("create stderr file: {e}"))?;
                    let cmd = build_command(
                        col.kind,
                        &warden_bin,
                        root,
                        &scripts[&n],
                        col.pool.as_deref(),
                        err_file,
                    );
                    let ctx = format!(
                        "column={} N={n} (run {}/{})",
                        col.label,
                        run_idx + 1,
                        cfg.runs
                    );
                    let elapsed = run_guarded(cmd, RUN_TIMEOUT, &err_path, &ctx)?;
                    samples[col_idx]
                        .get_mut(&n)
                        .expect("iter entry")
                        .push(elapsed);
                }
            }
        }

        let loadavg_after = read_loadavg_1m();

        let n_min = *cfg.iters.first().expect("iters non-empty");
        let n_max = *cfg.iters.last().expect("iters non-empty");
        let n_span = (n_max - n_min) as f64;

        let mut reports: Vec<(String, ColumnReport)> = Vec::with_capacity(columns.len());
        let mut native_slope_us: Option<f64> = None;

        for (col_idx, (col, state)) in columns.iter().enumerate() {
            match state {
                ColumnState::Skipped { reason } => {
                    reports.push((
                        col.label.clone(),
                        ColumnReport::Skipped {
                            reason: reason.clone(),
                        },
                    ));
                }
                ColumnState::Ready { .. } => {
                    let mut by_iter = BTreeMap::new();
                    for &n in &cfg.iters {
                        by_iter.insert(n, summarize(&samples[col_idx][&n]));
                    }
                    let slope_us = (by_iter[&n_max].median_us - by_iter[&n_min].median_us) / n_span;
                    if col.kind == ColumnKind::Native && slope_us > 0.0 {
                        native_slope_us = Some(slope_us);
                    }
                    reports.push((
                        col.label.clone(),
                        ColumnReport::Measured {
                            by_iter,
                            slope_us,
                            ratio_vs_native: None,
                        },
                    ));
                }
            }
        }

        if let Some(nat) = native_slope_us {
            for (_, rep) in &mut reports {
                if let ColumnReport::Measured {
                    slope_us,
                    ratio_vs_native,
                    ..
                } = rep
                {
                    *ratio_vs_native = Some(*slope_us / nat);
                }
            }
        }

        let env = Environment {
            arch: std::env::consts::ARCH,
            kernel_release,
            cpu_model,
            logical_cpus,
            virtualization,
            loadavg_before,
            loadavg_after,
            warden_version,
            build_profile,
        };

        if cfg.json {
            println!("{}", format_json(&cfg, &env, &reports, n_min, n_max));
        } else {
            print_table(&cfg, &env, &reports, n_min, n_max);
        }

        Ok(())
    }
}
