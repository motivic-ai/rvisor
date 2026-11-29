#![forbid(unsafe_code)]

//! Kernel work queue from conformance failures: run each binary natively under
//! `strace -f -c`, subtract the syscalls registered in `rvisor-kernel-sys` for the
//! host architecture, and rank the missing ones by how many failing binaries use them.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use crate::catalog::{Category, Preset, Tier};
use crate::json::{self, JsonValue};
use crate::matrix::PassMatrix;
use crate::runner::{BinaryStatus, ChildGuard, TempDir, discover_binaries};

#[derive(Clone, Debug)]
pub struct TriageConfig {
    pub bins_dir: PathBuf,
    pub tier: Option<Tier>,
    pub preset: Option<Preset>,
    pub category: Option<Category>,
    pub filter: Option<String>,
    pub jobs: usize,
    pub timeout: Duration,
    pub rvisor_json: Option<PathBuf>,
    pub top: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RankRow {
    pub syscall: String,
    pub binaries: usize,
    /// Binaries whose every missing syscall is within ranks `1..=this row`.
    pub cumulative_covered: usize,
}

/// Names of syscalls with a handler in the host architecture's dispatch table.
pub fn registered_syscalls() -> BTreeSet<&'static str> {
    (0..rvisor_kernel_sys::MAX_SYSCALL_NR)
        .filter(|&nr| nr != rvisor_kernel_sys::PLACEHOLDER_SYSCALL_NR)
        .filter_map(lookup_host)
        .map(|e| e.name)
        .collect()
}

fn lookup_host(nr: usize) -> Option<rvisor_kernel_sys::SyscallEntry> {
    if cfg!(target_arch = "x86_64") {
        rvisor_kernel_sys::lookup_syscall_x86_64(nr)
    } else {
        rvisor_kernel_sys::lookup_syscall_arm64(nr)
    }
}

/// Syscall names from an `strace -c` summary table, minus the one `execve` strace
/// itself makes to start the tracee (the warden loads the ELF without one).
pub fn parse_strace_summary(text: &str) -> BTreeSet<String> {
    text.lines()
        .filter(|l| l.trim_start().starts_with(|c: char| c.is_ascii_digit()))
        .filter_map(|l| {
            let cols: Vec<&str> = l.split_whitespace().collect();
            let name = *cols.last()?;
            let calls: u64 = cols.get(3)?.parse().ok()?;
            let own = u64::from(name == "execve");
            (name != "total" && calls > own).then(|| name.to_owned())
        })
        .collect()
}

/// Rank missing syscalls by binary count (ties by name) with a greedy coverage column.
pub fn rank_missing(missing: &[BTreeSet<String>]) -> Vec<RankRow> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for set in missing {
        for name in set {
            *counts.entry(name).or_default() += 1;
        }
    }
    let mut order: Vec<(&str, usize)> = counts.into_iter().collect();
    order.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));

    let mut done: BTreeSet<&str> = BTreeSet::new();
    order
        .into_iter()
        .map(|(name, binaries)| {
            done.insert(name);
            let cumulative_covered = missing
                .iter()
                .filter(|s| !s.is_empty() && s.iter().all(|n| done.contains(n.as_str())))
                .count();
            RankRow {
                syscall: name.to_owned(),
                binaries,
                cumulative_covered,
            }
        })
        .collect()
}

struct Traced {
    name: String,
    used: BTreeSet<String>,
    timed_out: bool,
    error: Option<String>,
}

fn trace_native(binary: &Path, name: &str, bins_dir: &Path, timeout: Duration) -> Traced {
    trace_native_inner(binary, name, bins_dir, timeout).unwrap_or_else(|e| Traced {
        name: name.to_owned(),
        used: BTreeSet::new(),
        timed_out: false,
        error: Some(e),
    })
}

fn trace_native_inner(
    binary: &Path,
    name: &str,
    bins_dir: &Path,
    timeout: Duration,
) -> Result<Traced, String> {
    let tmp = TempDir::new("rvisor-triage")?;
    let test_tmpdir = tmp.path().join("tmpdir");
    let summary = tmp.path().join("strace.txt");
    fs::create_dir_all(&test_tmpdir).map_err(|e| format!("create TEST_TMPDIR: {e}"))?;
    let out = File::create(tmp.path().join("out.log")).map_err(|e| format!("create log: {e}"))?;
    let child = Command::new("strace")
        .args(["-f", "-qq", "--kill-on-exit", "-c", "-o"])
        .arg(&summary)
        .arg(binary)
        .current_dir(&test_tmpdir)
        .env("TEST_TMPDIR", &test_tmpdir)
        .env("TMPDIR", &test_tmpdir)
        .env("RVISOR_RUNFILES_DIR", bins_dir)
        .env("TEST_SRCDIR", bins_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn strace: {e}"))?;
    let mut guard = ChildGuard::new(child);
    let timed_out = guard.wait_descendants_first(timeout, Duration::from_secs(5))?;
    drop(guard);
    Ok(Traced {
        name: name.to_owned(),
        used: parse_strace_summary(&fs::read_to_string(&summary).unwrap_or_default()),
        timed_out,
        error: None,
    })
}

/// Fail fast when `strace` is missing or cannot trace on this host (ptrace denied).
fn probe_strace() -> Result<(), String> {
    let tmp = TempDir::new("rvisor-triage-probe")?;
    let summary = tmp.path().join("probe.txt");
    let out = Command::new("strace")
        .args(["-f", "-qq", "--kill-on-exit", "-c", "-o"])
        .arg(&summary)
        .arg("true")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("`strace` is required for triage: {e}"))?;
    if !out.status.success()
        || parse_strace_summary(&fs::read_to_string(&summary).unwrap_or_default()).is_empty()
    {
        return Err(format!(
            "`strace -f -c true` traced nothing ({}): is ptrace denied on this host? {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

fn load_rvisor_matrix(path: &Path) -> Result<PassMatrix, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let root = json::parse(&text).map_err(|e| e.to_string())?;
    match root.get("runners").and_then(|r| r.get("rvisor")) {
        Some(col) => {
            let m = col
                .get("matrix")
                .ok_or("comparison JSON has no measured `rvisor` column")?;
            PassMatrix::from_json_str(&JsonValue::to_json_compact(m))
        }
        None => PassMatrix::from_json_str(&text),
    }
}

/// Run the census and return the report text.
pub fn run_triage(cfg: &TriageConfig) -> Result<String, String> {
    probe_strace()?;

    let rvisor = cfg
        .rvisor_json
        .as_deref()
        .map(load_rvisor_matrix)
        .transpose()?;
    let failing: Option<BTreeMap<&str, String>> = rvisor.as_ref().map(|m| {
        m.results
            .iter()
            .filter(|r| !matches!(r.status, BinaryStatus::Passed | BinaryStatus::Skipped))
            .map(|r| {
                let tail = r
                    .diagnostics
                    .as_deref()
                    .and_then(|d| d.rsplit("; ").next())
                    .unwrap_or("");
                (r.name.as_str(), format!("{}: {tail}", r.status.as_str()))
            })
            .collect()
    });

    let binaries: Vec<_> = discover_binaries(
        &cfg.bins_dir,
        cfg.tier,
        cfg.preset,
        cfg.category,
        cfg.filter.as_deref(),
    )?
    .into_iter()
    .filter(|b| {
        failing
            .as_ref()
            .is_none_or(|f| f.contains_key(b.name.as_str()))
    })
    .collect();
    if binaries.is_empty() {
        return Err("no failing binaries to triage".into());
    }
    let bins_dir = fs::canonicalize(&cfg.bins_dir).unwrap_or_else(|_| cfg.bins_dir.clone());

    let next = AtomicUsize::new(0);
    let traced = Mutex::new(Vec::with_capacity(binaries.len()));
    thread::scope(|s| {
        for _ in 0..cfg.jobs.clamp(1, binaries.len()) {
            s.spawn(|| {
                while let Some(b) = binaries.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let path = fs::canonicalize(&b.path).unwrap_or_else(|_| b.path.clone());
                    let t = trace_native(&path, &b.name, &bins_dir, cfg.timeout);
                    traced.lock().unwrap_or_else(|e| e.into_inner()).push(t);
                }
            });
        }
    });
    let mut traced = traced.into_inner().unwrap_or_else(|e| e.into_inner());
    traced.sort_by(|a, b| a.name.cmp(&b.name));

    let registered = registered_syscalls();
    let missing: Vec<BTreeSet<String>> = traced
        .iter()
        .map(|t| {
            t.used
                .iter()
                .filter(|n| !registered.contains(n.as_str()))
                .cloned()
                .collect()
        })
        .collect();
    let rows = rank_missing(&missing);

    let untraced: Vec<&str> = traced
        .iter()
        .filter(|t| t.used.is_empty() && t.error.is_none())
        .map(|t| t.name.as_str())
        .collect();
    let errors: Vec<String> = traced
        .iter()
        .filter_map(|t| t.error.as_ref().map(|e| format!("{}: {e}", t.name)))
        .collect();
    if untraced.len() + errors.len() == traced.len() {
        return Err(format!(
            "no binary produced a trace; harness errors: [{}]",
            errors.join("; ")
        ));
    }
    let timed_out = traced.iter().filter(|t| t.timed_out).count();
    let semantic = traced
        .iter()
        .zip(&missing)
        .filter(|(t, m)| !t.used.is_empty() && m.is_empty())
        .count();

    let mut out = format!(
        "Conformance triage ({} binaries{}; native `strace -f -c` census vs {} syscalls registered in rvisor-kernel-sys for {}):\n\
         \x20 traced: {} ({} hit the {}s timeout, partial census; no trace from: [{}]; harness errors: [{}])\n\
         \x20 failing although every syscall they use natively is registered: {semantic}\n",
        traced.len(),
        if failing.is_some() {
            " not passing under rvisor"
        } else {
            ""
        },
        registered.len(),
        std::env::consts::ARCH,
        traced.len() - untraced.len() - errors.len(),
        timed_out,
        cfg.timeout.as_secs(),
        untraced.join(", "),
        errors.join("; "),
    );
    if let Some(f) = &failing {
        let mut sigs: BTreeMap<&str, usize> = BTreeMap::new();
        for b in &traced {
            if let Some(sig) = f.get(b.name.as_str()) {
                *sigs.entry(sig).or_default() += 1;
            }
        }
        let mut sigs: Vec<_> = sigs.into_iter().collect();
        sigs.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        out.push_str("\nrvisor failure signatures (status: last diagnostic line):\n");
        for (sig, n) in sigs.iter().take(cfg.top) {
            out.push_str(&format!("  {n:>4}  {sig}\n"));
        }
    }
    out.push_str(
        "\n| Rank | Missing syscall | Binaries using it | Binaries fully covered through this rank |\n\
         |---:|---|---:|---:|\n",
    );
    for (i, r) in rows.iter().take(cfg.top).enumerate() {
        out.push_str(&format!(
            "| {} | `{}` | {} | {} |\n",
            i + 1,
            r.syscall,
            r.binaries,
            r.cumulative_covered
        ));
    }
    Ok(out)
}
