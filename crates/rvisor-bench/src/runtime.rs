//! Three-column runtime comparison scoreboard (`native` | `runsc` | `rvisor`).
//!
//! Per `AGENTS.md` ("gVisor is the comparison point"), measures the exact same
//! static workload binary in the same run on the same machine across:
//! 1. **native Linux** (host kernel directly)
//! 2. **`runsc`** (gVisor comparator, recording exact `runsc --version` and `--platform`)
//! 3. **`rvisor`** (`rvisor-warden --run <elf>`, or empty with reason when not supplied)
//!
//! Covers all required dimensions:
//! - Start-up latency (`startup_ms`)
//! - Syscall cost (`getpid` tight loop, `syscall_ns`)
//! - Page-fault cost (`mmap` anonymous + touch 4 KiB pages, `page_fault_us`)
//! - Memory per sandbox (`VmRSS` KiB inside guest + host-side sandbox footprint note)
//! - Snapshot and restore (`snapshot_ms`, `restore_ms` — empty/N/A for native, explicit reason when unavailable)

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::drain::{
    ChildGuard, escape_json, extract_json_f64, extract_json_object, percentile, write_atomic,
};

/// Tiny, self-contained C workload compiled statically (`-O2 -static`) so the exact
/// same static ELF binary runs under native Linux, `runsc`, and `rvisor-warden --run`.
const PROBE_WORKLOAD_C: &str = r#"
#define _GNU_SOURCE
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

static uint64_t now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static long read_vmrss_kib(void) {
    FILE *f = fopen("/proc/self/status", "r");
    if (!f) {
        struct rusage ru;
        if (getrusage(RUSAGE_SELF, &ru) == 0) {
#ifdef __APPLE__
            return ru.ru_maxrss / 1024;
#else
            return ru.ru_maxrss;
#endif
        }
        return -1;
    }
    char line[256];
    long rss = -1;
    while (fgets(line, sizeof(line), f)) {
        if (strncmp(line, "VmRSS:", 6) == 0) {
            rss = strtol(line + 6, NULL, 10);
            break;
        }
    }
    fclose(f);
    return rss;
}

int main(int argc, char **argv) {
    if (argc < 2 || strcmp(argv[1], "noop") == 0) {
        return 0;
    }
    if (strcmp(argv[1], "syscall") == 0) {
        long iters = (argc >= 3) ? strtol(argv[2], NULL, 10) : 200000;
        if (iters < 1) iters = 1;
        volatile long sink = 0;
        uint64_t t0 = now_ns();
        for (long i = 0; i < iters; i++) {
            sink += syscall(SYS_getpid);
        }
        uint64_t dt = now_ns() - t0;
        (void)sink;
        printf("syscall_ns=%.2f\n", (double)dt / (double)iters);
        return 0;
    }
    if (strcmp(argv[1], "pagefault") == 0) {
        long pages = (argc >= 3) ? strtol(argv[2], NULL, 10) : 1024;
        if (pages < 1) pages = 1;
        size_t len = (size_t)pages * 4096ULL;
        uint64_t t0 = now_ns();
        char *buf = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (buf == MAP_FAILED) {
            fprintf(stderr, "mmap failed: %d\n", errno);
            return 2;
        }
        volatile char *vbuf = (volatile char *)buf;
        for (long i = 0; i < pages; i++) {
            vbuf[(size_t)i * 4096ULL] = (char)(i & 0xff);
        }
        uint64_t dt = now_ns() - t0;
        munmap(buf, len);
        printf("page_fault_us=%.3f\n", ((double)dt / 1000.0) / (double)pages);
        return 0;
    }
    if (strcmp(argv[1], "memory") == 0) {
        long rss = read_vmrss_kib();
        printf("rss_kib=%ld\n", rss);
        return 0;
    }
    if (strcmp(argv[1], "hold") == 0) {
        long rss = read_vmrss_kib();
        printf("ready rss_kib=%ld\n", rss);
        fflush(stdout);
        char buf[16];
        (void)read(0, buf, sizeof(buf));
        return 0;
    }
    return 1;
}
"#;

/// Configuration for the 3-column runtime scoreboard (`rvisor-bench runtime`).
#[derive(Clone, Debug)]
pub struct RuntimeBenchConfig {
    /// Number of startup iterations per runner.
    pub startup_iters: usize,
    /// Number of `getpid` iterations for syscall cost.
    pub syscall_iters: usize,
    /// Number of 4 KiB pages touched for page-fault cost.
    pub pagefault_pages: usize,
    /// Path to `runsc` binary (auto-detected from PATH if None).
    pub runsc_bin: Option<PathBuf>,
    /// `runsc --platform=<name>` (default `"systrap"`).
    pub runsc_platform: String,
    /// Optional path to `rvisor-warden` binary (`--run <elf>`).
    pub warden_bin: Option<PathBuf>,
    /// Optional prebuilt static probe binary (otherwise compiled into a fresh temp dir).
    pub probe_bin: Option<PathBuf>,
    /// Skip `runsc` execution (useful in unit tests or hosts without gVisor).
    pub skip_runsc: bool,
}

impl Default for RuntimeBenchConfig {
    fn default() -> Self {
        Self {
            startup_iters: 10,
            syscall_iters: 200_000,
            pagefault_pages: 1_024,
            runsc_bin: None,
            runsc_platform: "systrap".to_owned(),
            warden_bin: None,
            probe_bin: None,
            skip_runsc: false,
        }
    }
}

/// Measurement cell for one metric under one runtime column.
#[derive(Clone, Debug, PartialEq)]
pub enum MetricCell {
    Measured {
        value: f64,
        unit: &'static str,
        detail: Option<String>,
    },
    Empty {
        reason: String,
    },
}

impl MetricCell {
    pub fn measured(value: f64, unit: &'static str, detail: Option<String>) -> Self {
        Self::Measured {
            value,
            unit,
            detail,
        }
    }

    pub fn empty(reason: impl Into<String>) -> Self {
        Self::Empty {
            reason: reason.into(),
        }
    }

    pub fn display(&self) -> String {
        match self {
            Self::Measured {
                value,
                unit,
                detail: Some(d),
            } => format!("{value:.2} {unit} ({d})"),
            Self::Measured {
                value,
                unit,
                detail: None,
            } => format!("{value:.2} {unit}"),
            Self::Empty { reason } => format!("({reason})"),
        }
    }

    pub fn json_value(&self) -> String {
        match self {
            Self::Measured {
                value,
                unit,
                detail,
            } => {
                let extra = match detail {
                    Some(d) => format!(",\"detail\":\"{}\"", escape_json(d)),
                    None => String::new(),
                };
                format!(
                    "{{\"status\":\"measured\",\"value\":{value:.3},\"unit\":\"{unit}\"{extra}}}"
                )
            }
            Self::Empty { reason } => {
                format!(
                    "{{\"status\":\"empty\",\"reason\":\"{}\"}}",
                    escape_json(reason)
                )
            }
        }
    }

    pub fn value_opt(&self) -> Option<f64> {
        match self {
            Self::Measured { value, .. } => Some(*value),
            Self::Empty { .. } => None,
        }
    }
}

/// Complete column results for one runtime (`native`, `runsc`, or `rvisor`).
#[derive(Clone, Debug, PartialEq)]
pub struct RuntimeColumn {
    pub name: &'static str,
    pub release: Option<String>,
    pub platform: Option<String>,
    pub startup_ms: MetricCell,
    pub syscall_ns: MetricCell,
    pub page_fault_us: MetricCell,
    pub memory_kib: MetricCell,
    pub snapshot_ms: MetricCell,
    pub restore_ms: MetricCell,
}

impl RuntimeColumn {
    pub fn unavailable(
        name: &'static str,
        release: Option<String>,
        platform: Option<String>,
        reason: impl Into<String>,
    ) -> Self {
        let r = reason.into();
        Self {
            name,
            release,
            platform,
            startup_ms: MetricCell::empty(r.clone()),
            syscall_ns: MetricCell::empty(r.clone()),
            page_fault_us: MetricCell::empty(r.clone()),
            memory_kib: MetricCell::empty(r.clone()),
            snapshot_ms: MetricCell::empty(r.clone()),
            restore_ms: MetricCell::empty(r),
        }
    }

    fn format_json(&self) -> String {
        let rel = match &self.release {
            Some(r) => format!("\"{}\"", escape_json(r)),
            None => "null".to_owned(),
        };
        let plat = match &self.platform {
            Some(p) => format!("\"{}\"", escape_json(p)),
            None => "null".to_owned(),
        };
        format!(
            "{{\"name\":\"{}\",\"release\":{rel},\"platform\":{plat},\"startup_ms\":{},\"syscall_ns\":{},\"page_fault_us\":{},\"memory_kib\":{},\"snapshot_ms\":{},\"restore_ms\":{}}}",
            self.name,
            self.startup_ms.json_value(),
            self.syscall_ns.json_value(),
            self.page_fault_us.json_value(),
            self.memory_kib.json_value(),
            self.snapshot_ms.json_value(),
            self.restore_ms.json_value(),
        )
    }
}

/// Full 3-column runtime scoreboard report.
#[derive(Clone, Debug, PartialEq)]
pub struct RuntimeBenchReport {
    pub host_os: &'static str,
    pub host_arch: &'static str,
    pub host_cpus: usize,
    pub workload_kind: String,
    pub startup_iters: usize,
    pub syscall_iters: usize,
    pub pagefault_pages: usize,
    pub native: RuntimeColumn,
    pub runsc: RuntimeColumn,
    pub rvisor: RuntimeColumn,
}

impl RuntimeBenchReport {
    /// Format a Markdown/ASCII 3-column comparison table (`native | runsc | rvisor`).
    pub fn format_table(&self) -> String {
        let runsc_hdr = match (&self.runsc.release, &self.runsc.platform) {
            (Some(rel), Some(plat)) => format!("runsc ({rel}, --platform={plat})"),
            (None, Some(plat)) => format!("runsc (--platform={plat})"),
            _ => "runsc".to_owned(),
        };
        let mut out = String::new();
        out.push_str("=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===\n");
        out.push_str(&format!(
            "host: {}/{} ({} CPUs) | workload: {} | startup_iters={} | syscall_iters={} | pagefault_pages={}\n\n",
            self.host_os,
            self.host_arch,
            self.host_cpus,
            self.workload_kind,
            self.startup_iters,
            self.syscall_iters,
            self.pagefault_pages
        ));
        out.push_str(&format!(
            "| Metric | native (host) | {runsc_hdr} | rvisor |\n"
        ));
        out.push_str("|---|---|---|---|\n");
        let rows = [
            (
                "Start-up (p50)",
                &self.native.startup_ms,
                &self.runsc.startup_ms,
                &self.rvisor.startup_ms,
            ),
            (
                "Syscall (`getpid`)",
                &self.native.syscall_ns,
                &self.runsc.syscall_ns,
                &self.rvisor.syscall_ns,
            ),
            (
                "Page fault (4 KiB anon)",
                &self.native.page_fault_us,
                &self.runsc.page_fault_us,
                &self.rvisor.page_fault_us,
            ),
            (
                "Memory per sandbox (host PSS)",
                &self.native.memory_kib,
                &self.runsc.memory_kib,
                &self.rvisor.memory_kib,
            ),
            (
                "Snapshot",
                &self.native.snapshot_ms,
                &self.runsc.snapshot_ms,
                &self.rvisor.snapshot_ms,
            ),
            (
                "Restore",
                &self.native.restore_ms,
                &self.runsc.restore_ms,
                &self.rvisor.restore_ms,
            ),
        ];
        for (label, n, g, r) in rows {
            out.push_str(&format!(
                "| {label} | {} | {} | {} |\n",
                n.display(),
                g.display(),
                r.display()
            ));
        }
        out
    }

    pub fn format_json(&self) -> String {
        format!(
            "{{\"scoreboard\":\"runtime\",\"host_os\":\"{}\",\"host_arch\":\"{}\",\"host_cpus\":{},\"workload_kind\":\"{}\",\"startup_iters\":{},\"syscall_iters\":{},\"pagefault_pages\":{},\"columns\":{{\"native\":{},\"runsc\":{},\"rvisor\":{}}}}}",
            self.host_os,
            self.host_arch,
            self.host_cpus,
            escape_json(&self.workload_kind),
            self.startup_iters,
            self.syscall_iters,
            self.pagefault_pages,
            self.native.format_json(),
            self.runsc.format_json(),
            self.rvisor.format_json(),
        )
    }

    pub fn save_json(&self, path: &Path) -> Result<(), String> {
        write_atomic(path, &(self.format_json() + "\n"))
    }

    pub fn compare_baseline_file(&self, baseline_path: &Path) -> Result<String, String> {
        let raw = fs::read_to_string(baseline_path).map_err(|e| {
            format!(
                "failed to read runtime baseline `{}`: {e}",
                baseline_path.display()
            )
        })?;
        let columns_obj = extract_json_object(&raw, "\"columns\":")
            .ok_or_else(|| "baseline JSON missing `columns` object".to_owned())?;
        let mut out = format!(
            "--- Runtime Comparison vs Baseline ({}) ---\n",
            baseline_path.display()
        );
        for (col_name, col) in [
            ("native", &self.native),
            ("runsc", &self.runsc),
            ("rvisor", &self.rvisor),
        ] {
            let section_key = format!("\"{col_name}\":");
            let Some(col_obj) = extract_json_object(columns_obj, &section_key) else {
                continue;
            };
            for (field, current_cell, unit) in [
                ("startup_ms", &col.startup_ms, "ms"),
                ("syscall_ns", &col.syscall_ns, "ns"),
                ("page_fault_us", &col.page_fault_us, "us"),
                ("memory_kib", &col.memory_kib, "KiB"),
            ] {
                let field_key = format!("\"{field}\":");
                let Some(metric_obj) = extract_json_object(col_obj, &field_key) else {
                    continue;
                };
                if !metric_obj.contains("\"status\":\"measured\"") {
                    continue;
                }
                if let (Some(cur), Some(base)) = (
                    current_cell.value_opt(),
                    extract_json_f64(metric_obj, "\"value\":"),
                ) {
                    let pct = if base > 0.0 {
                        ((cur - base) / base) * 100.0
                    } else {
                        0.0
                    };
                    out.push_str(&format!(
                        "  {col_name}.{field:<14}: {cur:.3} {unit} vs {base:.3} {unit} ({:+.3} {unit} / {:+.1}%)\n",
                        cur - base,
                        pct
                    ));
                }
            }
        }
        Ok(out)
    }
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, String> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&dir)
            .map_err(|e| format!("failed to create temp dir `{}`: {e}", dir.display()))?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

enum ProbeArtifact {
    FullStatic(PathBuf),
    NoopOnly(PathBuf),
}

/// Run the 3-column runtime scoreboard (`native | runsc | rvisor`).
pub fn run_runtime_scoreboard(cfg: &RuntimeBenchConfig) -> Result<RuntimeBenchReport, String> {
    if cfg.startup_iters == 0 {
        return Err("--startup-iters must be >= 1".to_owned());
    }
    if cfg.syscall_iters == 0 {
        return Err("--syscall-iters must be >= 1".to_owned());
    }
    if cfg.pagefault_pages == 0 {
        return Err("--pagefault-pages must be >= 1".to_owned());
    }

    let tmp = TempDirGuard::new("rvisor-runtime-bench")?;
    let probe = prepare_probe_binary(cfg, tmp.path())?;
    let workload_kind = match &probe {
        ProbeArtifact::FullStatic(_) => {
            "static-elf-probe (noop, getpid, mmap-fault, VmRSS)".to_owned()
        }
        ProbeArtifact::NoopOnly(p) => format!("fallback-binary ({})", p.display()),
    };

    // 1. Native Linux column
    let native = measure_runner(
        "native",
        None,
        None,
        &probe,
        cfg,
        tmp.path(),
        |bin, args| {
            let mut cmd = Command::new(bin);
            cmd.args(args);
            cmd
        },
    );

    // 2. gVisor `runsc` column
    let runsc = if cfg.skip_runsc {
        RuntimeColumn::unavailable(
            "runsc",
            None,
            Some(cfg.runsc_platform.clone()),
            "skipped via --skip-runsc",
        )
    } else if let Some(runsc_path) = resolve_runsc_bin(cfg.runsc_bin.as_deref()) {
        let version = probe_runsc_version(&runsc_path);
        let runsc_root = tmp.path().join("runsc-root");
        let _ = fs::create_dir_all(&runsc_root);
        let platform = cfg.runsc_platform.clone();
        let mut col = measure_runner(
            "runsc",
            version,
            Some(platform.clone()),
            &probe,
            cfg,
            tmp.path(),
            |bin, args| {
                let mut cmd = Command::new(&runsc_path);
                cmd.arg(format!("--root={}", runsc_root.display()))
                    .arg(format!("--platform={platform}"))
                    .arg("--rootless")
                    .arg("--ignore-cgroups")
                    .arg("--network=none")
                    .arg("do")
                    .arg("-quiet")
                    .arg(bin)
                    .args(args);
                cmd
            },
        );
        col.snapshot_ms = MetricCell::empty(
            "unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)",
        );
        col.restore_ms = MetricCell::empty(
            "unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)",
        );
        col
    } else {
        RuntimeColumn::unavailable(
            "runsc",
            None,
            Some(cfg.runsc_platform.clone()),
            "runsc not found in PATH",
        )
    };

    // 3. `rvisor` column (`rvisor-warden --run <elf>`)
    let rvisor = if let Some(ref warden_bin) = cfg.warden_bin {
        if !warden_bin.is_file() {
            RuntimeColumn::unavailable(
                "rvisor",
                None,
                Some("warden".to_owned()),
                format!("warden binary not found at {}", warden_bin.display()),
            )
        } else {
            let mut col = measure_runner(
                "rvisor",
                Some("rvisor-warden".to_owned()),
                Some("warden-direct".to_owned()),
                &probe,
                cfg,
                tmp.path(),
                |bin, args| {
                    let mut cmd = Command::new(warden_bin);
                    cmd.arg("--run").arg(bin);
                    if !args.is_empty() {
                        cmd.arg("--").args(args);
                    }
                    cmd
                },
            );
            col.snapshot_ms = MetricCell::empty("warden snapshot CLI not wired in --run mode");
            col.restore_ms = MetricCell::empty("warden restore CLI not wired in --run mode");
            col
        }
    } else {
        RuntimeColumn::unavailable(
            "rvisor",
            None,
            None,
            "rvisor-warden not supplied (pass --warden-bin once R8 lands)",
        )
    };

    Ok(RuntimeBenchReport {
        host_os: std::env::consts::OS,
        host_arch: std::env::consts::ARCH,
        host_cpus: std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1),
        workload_kind,
        startup_iters: cfg.startup_iters,
        syscall_iters: cfg.syscall_iters,
        pagefault_pages: cfg.pagefault_pages,
        native,
        runsc,
        rvisor,
    })
}

fn prepare_probe_binary(cfg: &RuntimeBenchConfig, tmp_dir: &Path) -> Result<ProbeArtifact, String> {
    if let Some(ref explicit) = cfg.probe_bin {
        if !explicit.is_file() {
            return Err(format!("probe binary not found: {}", explicit.display()));
        }
        return Ok(ProbeArtifact::FullStatic(
            fs::canonicalize(explicit).unwrap_or_else(|_| explicit.clone()),
        ));
    }

    // Try compiling the self-contained C probe statically so the exact same ELF runs
    // on native Linux, `runsc`, and `rvisor-warden`.
    let src_path = tmp_dir.join("probe.c");
    let out_bin = tmp_dir.join("rvisor_runtime_probe");
    fs::write(&src_path, PROBE_WORKLOAD_C)
        .map_err(|e| format!("failed to write probe source: {e}"))?;

    for cc in ["gcc", "cc", "clang"] {
        let status = Command::new(cc)
            .args(["-O2", "-static", "-o"])
            .arg(&out_bin)
            .arg(&src_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if status.is_ok_and(|s| s.success()) && out_bin.is_file() {
            return Ok(ProbeArtifact::FullStatic(
                fs::canonicalize(&out_bin).unwrap_or(out_bin),
            ));
        }
    }

    // Graceful fallback if no static C compiler is installed on the host.
    for candidate in ["/bin/true", "/usr/bin/true"] {
        let p = PathBuf::from(candidate);
        if p.is_file() {
            return Ok(ProbeArtifact::NoopOnly(p));
        }
    }
    Err("could not compile static C probe and `/bin/true` was not found".to_owned())
}

fn resolve_runsc_bin(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return p.is_file().then(|| p.to_path_buf());
    }
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join("runsc");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let default = PathBuf::from("/usr/local/bin/runsc");
    default.is_file().then_some(default)
}

fn probe_runsc_version(runsc_bin: &Path) -> Option<String> {
    let out = Command::new(runsc_bin)
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .next()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn run_cmd_capture(mut cmd: Command, timeout: Duration) -> Result<(String, Duration), String> {
    use std::io::Read;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let start = Instant::now();
    let child = cmd.spawn().map_err(|e| format!("spawn failed: {e}"))?;
    let mut child_guard = ChildGuard::new(child);
    let mut stdout_pipe = child_guard.inner_mut().stdout.take();
    let mut stderr_pipe = child_guard.inner_mut().stderr.take();
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = start + timeout;
    let mut polls = 0u32;
    let status = loop {
        match child_guard.inner_mut().try_wait() {
            Ok(Some(status)) => {
                child_guard.mark_reaped();
                break status;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    child_guard.kill_and_wait();
                    // Detach reader threads on timeout so a lingering grandchild holding
                    // the inherited pipe write end cannot hang the benchmark harness.
                    return Err(format!("timed out after {:?}", timeout));
                }
                polls = polls.saturating_add(1);
                if polls <= 20 {
                    std::thread::yield_now();
                } else if polls <= 60 {
                    std::thread::sleep(Duration::from_micros(50));
                } else if polls <= 100 {
                    std::thread::sleep(Duration::from_micros(250));
                } else {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            Err(e) => {
                child_guard.kill_and_wait();
                return Err(format!("try_wait failed: {e}"));
            }
        }
    };
    let elapsed = start.elapsed();
    let stdout_bytes = out_handle.join().unwrap_or_default();
    let stderr_bytes = err_handle.join().unwrap_or_default();
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        return Err(format!("exited with {status}: {}", stderr.trim()));
    }
    Ok((String::from_utf8_lossy(&stdout_bytes).into_owned(), elapsed))
}

/// Measure host-side process-tree VmRSS (KiB) of a live idle sandbox by running
/// `probe hold`, waiting for its `ready rss_kib=<n>` line, summing `VmRSS` across
/// the spawned PID and all Linux descendants via `/proc`, then closing stdin.
fn measure_host_sandbox_rss<F>(bin_path: &Path, make_cmd: &F) -> Option<MetricCell>
where
    F: Fn(&Path, &[&str]) -> Command,
{
    if !cfg!(target_os = "linux") {
        return None;
    }
    use std::io::{BufRead, BufReader};
    let mut cmd = make_cmd(bin_path, &["hold"]);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let child = cmd.spawn().ok()?;
    let mut child_guard = ChildGuard::new(child);
    let root_pid = child_guard.inner_mut().id();
    let stdin_pipe = child_guard.inner_mut().stdin.take();
    let stdout_pipe = child_guard.inner_mut().stdout.take()?;

    let (tx, rx) = std::sync::mpsc::channel::<Option<String>>();
    let reader_thread = std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout_pipe);
        let mut line = String::new();
        let res = reader.read_line(&mut line).ok().map(|_| line);
        let _ = tx.send(res);
    });

    let recv_res = rx.recv_timeout(Duration::from_secs(10));
    let reader_finished = recv_res.is_ok();
    let ready_line = recv_res.ok().flatten();
    let result = if let Some(line) = ready_line
        && line.trim_start().starts_with("ready")
    {
        let guest_rss = line
            .split_whitespace()
            .find_map(|tok| tok.strip_prefix("rss_kib="))
            .and_then(|v| v.parse::<i64>().ok());
        // Sample host PSS / RssAnon / VmRSS across child + all Linux descendants while live.
        let mem = sum_linux_process_tree_memory_kib(root_pid);
        if mem.headline_kib > 0 {
            let mut parts = vec![format!(
                "procs={}, anon={} KiB, rss={} KiB",
                mem.proc_count, mem.anon_kib, mem.rss_kib
            )];
            if !mem.used_pss {
                parts.push("VmRSS fallback".to_owned());
            }
            if let Some(g) = guest_rss
                && g >= 0
            {
                parts.push(format!("guest_rss={g} KiB"));
            }
            Some(MetricCell::measured(
                mem.headline_kib as f64,
                "KiB",
                Some(parts.join(", ")),
            ))
        } else {
            None
        }
    } else {
        None
    };

    // Closing stdin lets `probe hold` exit cleanly; kill if it does not exit quickly.
    drop(stdin_pipe);
    let wait_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child_guard.inner_mut().try_wait() {
            Ok(Some(_)) => {
                child_guard.mark_reaped();
                break;
            }
            Ok(None) if Instant::now() < wait_deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            _ => {
                child_guard.kill_and_wait();
                break;
            }
        }
    }
    if reader_finished {
        let _ = reader_thread.join();
    }
    result
}

struct ProcessTreeMemory {
    headline_kib: u64,
    rss_kib: u64,
    anon_kib: u64,
    proc_count: usize,
    used_pss: bool,
}

fn sum_linux_process_tree_memory_kib(root_pid: u32) -> ProcessTreeMemory {
    use std::collections::{HashMap, HashSet, VecDeque};
    let mut children_by_ppid: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut mem_by_pid: HashMap<u32, (u64, u64)> = HashMap::new();

    let Ok(entries) = fs::read_dir("/proc") else {
        return ProcessTreeMemory {
            headline_kib: 0,
            rss_kib: 0,
            anon_kib: 0,
            proc_count: 0,
            used_pss: false,
        };
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let Ok(status) = fs::read_to_string(entry.path().join("status")) else {
            continue;
        };
        let mut ppid: Option<u32> = None;
        let mut rss: u64 = 0;
        let mut anon: u64 = 0;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("PPid:") {
                ppid = rest.trim().parse::<u32>().ok();
            } else if let Some(rest) = line.strip_prefix("VmRSS:") {
                rss = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
            } else if let Some(rest) = line.strip_prefix("RssAnon:") {
                anon = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
            }
        }
        if let Some(p) = ppid {
            children_by_ppid.entry(p).or_default().push(pid);
        }
        mem_by_pid.insert(pid, (rss, anon));
    }

    let mut seen = HashSet::new();
    let mut queue = VecDeque::new();
    if mem_by_pid.contains_key(&root_pid) {
        seen.insert(root_pid);
        queue.push_back(root_pid);
    }
    let mut total_headline = 0u64;
    let mut total_rss = 0u64;
    let mut total_anon = 0u64;
    let mut count = 0usize;
    let mut all_pss = true;
    while let Some(pid) = queue.pop_front() {
        if let Some(&(rss, anon)) = mem_by_pid.get(&pid) {
            total_rss = total_rss.saturating_add(rss);
            total_anon = total_anon.saturating_add(anon);
            let pss = fs::read_to_string(format!("/proc/{pid}/smaps_rollup"))
                .ok()
                .and_then(|rollup| {
                    rollup.lines().find_map(|line| {
                        line.strip_prefix("Pss:")?
                            .split_whitespace()
                            .next()?
                            .parse::<u64>()
                            .ok()
                    })
                });
            match pss {
                Some(p) => total_headline = total_headline.saturating_add(p),
                None => {
                    all_pss = false;
                    total_headline = total_headline.saturating_add(rss);
                }
            }
        }
        count += 1;
        if let Some(kids) = children_by_ppid.get(&pid) {
            for &kid in kids {
                if seen.insert(kid) {
                    queue.push_back(kid);
                }
            }
        }
    }
    ProcessTreeMemory {
        headline_kib: total_headline,
        rss_kib: total_rss,
        anon_kib: total_anon,
        proc_count: count,
        used_pss: all_pss && count > 0,
    }
}

fn measure_runner<F>(
    name: &'static str,
    release: Option<String>,
    platform: Option<String>,
    probe: &ProbeArtifact,
    cfg: &RuntimeBenchConfig,
    _tmp_dir: &Path,
    make_cmd: F,
) -> RuntimeColumn
where
    F: Fn(&Path, &[&str]) -> Command,
{
    let (bin_path, has_full_probe) = match probe {
        ProbeArtifact::FullStatic(p) => (p.as_path(), true),
        ProbeArtifact::NoopOnly(p) => (p.as_path(), false),
    };

    // 1. Start-up latency (`noop` or `/bin/true`).
    let noop_args: &[&str] = if has_full_probe { &["noop"] } else { &[] };
    // Warmup once so executable pages are hot in page cache across all runners.
    if let Err(err) = run_cmd_capture(make_cmd(bin_path, noop_args), Duration::from_secs(15)) {
        return RuntimeColumn::unavailable(name, release, platform, err);
    }

    let mut startup_ms_samples = Vec::with_capacity(cfg.startup_iters);
    let mut startup_err = None;
    for _ in 0..cfg.startup_iters {
        match run_cmd_capture(make_cmd(bin_path, noop_args), Duration::from_secs(15)) {
            Ok((_, dt)) => startup_ms_samples.push(dt.as_secs_f64() * 1000.0),
            Err(e) => {
                startup_err = Some(e);
                break;
            }
        }
    }
    let startup_ms = if let Some(err) = startup_err {
        MetricCell::empty(err)
    } else {
        startup_ms_samples.sort_by(|a, b| a.total_cmp(b));
        let p50 = percentile(&startup_ms_samples, 50.0);
        let min = startup_ms_samples.first().copied().unwrap_or(0.0);
        let max = startup_ms_samples.last().copied().unwrap_or(0.0);
        MetricCell::measured(p50, "ms", Some(format!("min={min:.2}, max={max:.2}")))
    };

    let (syscall_ns, page_fault_us, memory_kib) = if !has_full_probe {
        let reason = "requires static C compiler (`gcc`/`cc`) to build micro-probe";
        (
            MetricCell::empty(reason),
            MetricCell::empty(reason),
            MetricCell::empty(reason),
        )
    } else {
        let iters_s = cfg.syscall_iters.to_string();
        let syscall_cell = match run_cmd_capture(
            make_cmd(bin_path, &["syscall", &iters_s]),
            Duration::from_secs(30),
        ) {
            Ok((out, _)) => match parse_kv_f64(&out, "syscall_ns=") {
                Some(v) => MetricCell::measured(v, "ns/call", None),
                None => MetricCell::empty(format!("unexpected probe output: {}", out.trim())),
            },
            Err(e) => MetricCell::empty(e),
        };

        let pages_s = cfg.pagefault_pages.to_string();
        let pf_cell = match run_cmd_capture(
            make_cmd(bin_path, &["pagefault", &pages_s]),
            Duration::from_secs(30),
        ) {
            Ok((out, _)) => match parse_kv_f64(&out, "page_fault_us=") {
                Some(v) => MetricCell::measured(v, "us/4KiB", None),
                None => MetricCell::empty(format!("unexpected probe output: {}", out.trim())),
            },
            Err(e) => MetricCell::empty(e),
        };

        let mem_cell = if let Some(host_rss) = measure_host_sandbox_rss(bin_path, &make_cmd) {
            host_rss
        } else {
            match run_cmd_capture(make_cmd(bin_path, &["memory"]), Duration::from_secs(15)) {
                Ok((out, _)) => match parse_kv_f64(&out, "rss_kib=") {
                    Some(v) if v >= 0.0 => {
                        MetricCell::measured(v, "KiB", Some("guest-only fallback".to_owned()))
                    }
                    _ => MetricCell::empty(format!("VmRSS unavailable: {}", out.trim())),
                },
                Err(e) => MetricCell::empty(e),
            }
        };

        (syscall_cell, pf_cell, mem_cell)
    };

    let (snapshot_ms, restore_ms) = if name == "native" {
        (
            MetricCell::empty("no meaning for native host process"),
            MetricCell::empty("no meaning for native host process"),
        )
    } else {
        (
            MetricCell::empty("not measured"),
            MetricCell::empty("not measured"),
        )
    };

    RuntimeColumn {
        name,
        release,
        platform,
        startup_ms,
        syscall_ns,
        page_fault_us,
        memory_kib,
        snapshot_ms,
        restore_ms,
    }
}

fn parse_kv_f64(stdout: &str, prefix: &str) -> Option<f64> {
    for line in stdout.lines() {
        if let Some(val) = line.trim().strip_prefix(prefix) {
            return val.trim().parse::<f64>().ok();
        }
    }
    None
}
