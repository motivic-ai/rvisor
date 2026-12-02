#![forbid(unsafe_code)]

//! Parallel, isolated test runner supporting `native`, `rvisor`, and `runsc`
//! execution backends.
//!
//! Shared-machine isolation guarantees:
//! - Every test execution gets a fresh unique temporary directory (for
//!   `TEST_TMPDIR`, `TMPDIR`, stdout/stderr logs, and warden sockets/blobs), cleaned up automatically via RAII [`Drop`].
//! - Every spawned child is tracked by explicit `std::process::Child` handle
//!   inside an RAII drop guard; on timeout or drop, descendants discovered
//!   exclusively via `/proc/<child_pid>/task/*/children` and the tracked child
//!   itself are terminated and reaped (never killing by process name).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};
#[cfg(unix)]
use rvisor_protocol::{
    Attempt, ExitReason, FrameHeader, JobId, MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION,
    PlacementEpoch, WardenControlMessage, WardenStartColdBoot, WardenTerminate,
    is_supported_version,
};

use crate::catalog::{Category, Preset, Tier};
use crate::elf::verify_static_elf;
use crate::gtest::{
    ParsedGtestOutput, SubtestResult, SubtestStatus, parse_gtest_list, parse_gtest_stdout,
};
use crate::json::{self, JsonValue};

/// Execution mode for `--runner rvisor`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum WardenMode {
    /// Direct standalone execution agreed on Issue #6:
    /// `rvisor-warden --run <elf-path> [-- <guest-args...>]`.
    #[default]
    Direct,
    /// Control-socket execution: `--control-socket <sock> --blob-dir <dir> --exit-journal <file>`,
    /// populating `LocalDirStore` with the image + `ColdBootSpec` blobs and speaking
    /// framed `WardenControlMessage` (`Hello`/`HelloAck` + `StartColdBoot` + `Exited`).
    ControlSocket,
}

impl WardenMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::ControlSocket => "control-socket",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "direct" | "run" => Ok(Self::Direct),
            "control-socket" | "socket" | "control" => Ok(Self::ControlSocket),
            other => Err(format!(
                "unknown warden mode `{other}` (expected `direct` or `control-socket`)"
            )),
        }
    }
}

impl fmt::Display for WardenMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Execution backend for running static conformance test binaries.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RunnerKind {
    /// Run static binaries directly on host Linux.
    Native,
    /// Run static binaries inside `rvisor-warden` via direct `--run` mode or
    /// framed `WardenControlMessage` over a fresh Unix control socket.
    Rvisor {
        warden_bin: PathBuf,
        mode: WardenMode,
        /// `RVISOR_PLATFORM` passed to the warden (`systrap`, `kvm`, `ptrace`, `auto`);
        /// `None` inherits the caller's environment.
        platform: Option<String>,
        /// Static `busybox` staged as `/bin/{sh,true,...}` in the direct-mode guest root.
        busybox: Option<PathBuf>,
    },
    /// Run static binaries via gVisor's `runsc` runtime if installed.
    Runsc {
        runsc_bin: PathBuf,
        platform: Option<String>,
    },
}

impl RunnerKind {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Rvisor { .. } => "rvisor",
            Self::Runsc { .. } => "runsc",
        }
    }

    /// Optional platform/mode descriptor recorded in [`crate::matrix::HostMetadata`].
    pub fn platform_label(&self) -> Option<String> {
        match self {
            Self::Native => Some("host".into()),
            Self::Rvisor { mode, platform, .. } => Some(format!(
                "{}, warden-mode={mode}",
                resolve_rvisor_platform(platform.as_deref()).unwrap_or("unresolved")
            )),
            Self::Runsc { platform, .. } => {
                Some(platform.clone().unwrap_or_else(|| "systrap".into()))
            }
        }
    }

    /// Detect the runner version string when available (e.g. `runsc --version`).
    pub fn detect_version(&self) -> Option<String> {
        match self {
            Self::Native => None,
            Self::Rvisor { warden_bin, .. } => detect_binary_version(warden_bin),
            Self::Runsc { runsc_bin, .. } => detect_runsc_version(runsc_bin),
        }
    }
}

/// Backend `rvisor-warden` resolves for `RVISOR_PLATFORM` (explicit value, else the
/// inherited environment, else `auto`), matching its `resolve_auto_backend` per arch.
pub fn resolve_rvisor_platform(explicit: Option<&str>) -> Result<&'static str, String> {
    let raw = explicit
        .map(str::to_owned)
        .or_else(|| std::env::var("RVISOR_PLATFORM").ok())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let arch = std::env::consts::ARCH;
    match (arch, raw.as_str()) {
        ("x86_64" | "aarch64", "" | "auto" | "systrap" | "seccomp-trap") => Ok("systrap"),
        ("x86_64", "kvm") => Ok("kvm"),
        ("x86_64" | "aarch64", "ptrace") => Ok("ptrace"),
        ("x86_64" | "aarch64", other) => Err(format!(
            "unsupported rvisor platform `{other}` on {arch} (expected auto, systrap, {}ptrace)",
            if arch == "x86_64" { "kvm, " } else { "" }
        )),
        _ => Ok("ptrace"),
    }
}

/// Parse a comma-separated `--rvisor-platforms` list (`systrap|kvm|ptrace|auto`),
/// deduplicating while preserving user order. Rejects empty lists, empty segments,
/// and unknown or architecture-unsupported platform names.
pub fn parse_rvisor_platforms(spec: &str) -> Result<Vec<String>, String> {
    if spec.trim().is_empty() {
        return Err(
            "`--rvisor-platforms` requires at least one platform (expected comma-separated `systrap`, `kvm`, `ptrace`, or `auto`)"
                .into(),
        );
    }
    let mut out = Vec::new();
    for raw in spec.split(',') {
        let norm = raw.trim().to_ascii_lowercase();
        if norm.is_empty() {
            return Err("empty platform segment in `--rvisor-platforms`".into());
        }
        match norm.as_str() {
            "systrap" | "kvm" | "ptrace" | "auto" => {
                resolve_rvisor_platform(Some(&norm))?;
            }
            other => {
                return Err(format!(
                    "unknown rvisor platform `{other}` in `--rvisor-platforms` (expected `systrap`, `kvm`, `ptrace`, or `auto`)"
                ));
            }
        }
        if !out.iter().any(|existing| existing == &norm) {
            out.push(norm);
        }
    }
    Ok(out)
}

/// Check host prerequisites for a resolved rvisor platform backend before running tests.
pub fn check_rvisor_platform_prereqs(resolved_platform: &str) -> Result<(), String> {
    if resolved_platform == "kvm" {
        check_dev_kvm(Path::new("/dev/kvm"))?;
    }
    Ok(())
}

fn check_dev_kvm(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err(format!(
            "rvisor kvm platform unavailable: {} does not exist",
            path.display()
        ));
    }
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map(drop)
        .map_err(|e| {
            format!(
                "rvisor kvm platform unavailable: cannot open {} read-write: {e}",
                path.display()
            )
        })
}

/// Configuration for executing a suite of static test binaries.
#[derive(Clone, Debug)]
pub struct RunConfig {
    pub bins_dir: PathBuf,
    pub runner: RunnerKind,
    pub jobs: usize,
    pub timeout: Duration,
    pub filter: Option<String>,
    pub tier: Option<Tier>,
    pub preset: Option<Preset>,
    pub category: Option<Category>,
    pub gtest_filter: Option<String>,
    pub verify_static: bool,
    pub extra_args: Vec<String>,
}

/// High-level outcome for one test binary.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum BinaryStatus {
    Passed,
    Failed,
    Skipped,
    Crashed,
    TimedOut,
    Error,
}

impl BinaryStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::Crashed => "crashed",
            Self::TimedOut => "timed_out",
            Self::Error => "error",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "passed" => Ok(Self::Passed),
            "failed" => Ok(Self::Failed),
            "skipped" => Ok(Self::Skipped),
            "crashed" => Ok(Self::Crashed),
            "timed_out" => Ok(Self::TimedOut),
            "error" => Ok(Self::Error),
            other => Err(format!("unknown binary status `{other}`")),
        }
    }
}

/// Detailed execution result for a single conformance test binary.
#[derive(Clone, Debug)]
pub struct BinaryRunResult {
    pub name: String,
    pub tier: Option<Tier>,
    pub categories: Vec<Category>,
    pub status: BinaryStatus,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub crashed: usize,
    /// Cases in the binary's list that the top-level test process never reported.
    pub not_run: usize,
    pub subtests: Vec<SubtestResult>,
    pub parser_source: String,
    pub diagnostics: Option<String>,
}

impl BinaryRunResult {
    pub fn total_subtests(&self) -> usize {
        self.subtests.len()
    }

    pub fn to_json(&self) -> JsonValue {
        let mut obj = BTreeMap::new();
        obj.insert("name".into(), JsonValue::Str(self.name.clone()));
        if let Some(t) = self.tier {
            obj.insert("tier".into(), JsonValue::Str(t.as_str().into()));
        }
        obj.insert(
            "categories".into(),
            JsonValue::Array(
                self.categories
                    .iter()
                    .map(|c| JsonValue::Str(c.as_str().into()))
                    .collect(),
            ),
        );
        obj.insert("status".into(), JsonValue::Str(self.status.as_str().into()));
        if let Some(code) = self.exit_code {
            obj.insert("exit_code".into(), JsonValue::Int(code as i64));
        }
        if let Some(sig) = self.signal {
            obj.insert("signal".into(), JsonValue::Int(sig as i64));
        }
        obj.insert("timed_out".into(), JsonValue::Bool(self.timed_out));
        obj.insert(
            "duration_ms".into(),
            JsonValue::Int(self.duration_ms as i64),
        );
        obj.insert("passed".into(), JsonValue::Int(self.passed as i64));
        obj.insert("failed".into(), JsonValue::Int(self.failed as i64));
        obj.insert("skipped".into(), JsonValue::Int(self.skipped as i64));
        obj.insert("crashed".into(), JsonValue::Int(self.crashed as i64));
        obj.insert("not_run".into(), JsonValue::Int(self.not_run as i64));
        obj.insert(
            "parser_source".into(),
            JsonValue::Str(self.parser_source.clone()),
        );
        if let Some(diag) = &self.diagnostics {
            obj.insert("diagnostics".into(), JsonValue::Str(diag.clone()));
        }
        obj.insert(
            "subtests".into(),
            JsonValue::Array(self.subtests.iter().map(SubtestResult::to_json).collect()),
        );
        JsonValue::Object(obj)
    }

    pub fn from_json(v: &JsonValue) -> Result<Self, String> {
        let name = v
            .get("name")
            .and_then(JsonValue::as_str)
            .ok_or("missing binary `name`")?
            .to_string();
        let tier = v
            .get("tier")
            .and_then(JsonValue::as_str)
            .map(Tier::parse)
            .transpose()?;
        let categories = v
            .get("categories")
            .and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(JsonValue::as_str)
                    .filter_map(|s| Category::parse(s).ok())
                    .collect()
            })
            .unwrap_or_default();
        let status = BinaryStatus::parse(
            v.get("status")
                .and_then(JsonValue::as_str)
                .ok_or("missing binary `status`")?,
        )?;
        let exit_code = v
            .get("exit_code")
            .and_then(JsonValue::as_i64)
            .map(|n| n as i32);
        let signal = v
            .get("signal")
            .and_then(JsonValue::as_i64)
            .map(|n| n as i32);
        let timed_out = v
            .get("timed_out")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let duration_ms = v
            .get("duration_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        let passed = v.get("passed").and_then(JsonValue::as_u64).unwrap_or(0) as usize;
        let failed = v.get("failed").and_then(JsonValue::as_u64).unwrap_or(0) as usize;
        let skipped = v.get("skipped").and_then(JsonValue::as_u64).unwrap_or(0) as usize;
        let crashed = v.get("crashed").and_then(JsonValue::as_u64).unwrap_or(0) as usize;
        let not_run = v.get("not_run").and_then(JsonValue::as_u64).unwrap_or(0) as usize;
        let parser_source = v
            .get("parser_source")
            .and_then(JsonValue::as_str)
            .unwrap_or("unknown")
            .to_string();
        let diagnostics = v
            .get("diagnostics")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let subtests = v
            .get("subtests")
            .and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .map(SubtestResult::from_json)
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            name,
            tier,
            categories,
            status,
            exit_code,
            signal,
            timed_out,
            duration_ms,
            passed,
            failed,
            skipped,
            crashed,
            not_run,
            subtests,
            parser_source,
            diagnostics,
        })
    }
}

/// Discovered test binary plus optional catalog metadata loaded from `manifest.json`.
#[derive(Clone, Debug)]
pub struct DiscoveredBinary {
    pub name: String,
    pub path: PathBuf,
    pub tier: Option<Tier>,
    pub categories: Vec<Category>,
}

/// Unique temporary directory deleted on drop.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(prefix: &str) -> Result<Self, String> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir)
            .map_err(|e| format!("failed to create temp dir {}: {e}", dir.display()))?;
        Ok(Self { path: dir })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// RAII child-process guard that kills and reaps the tracked child (and any
/// descendants recorded in `/proc/<pid>/task/*/children`) on drop or timeout.
pub(crate) struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    pub(crate) fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn wait_until(
        &mut self,
        deadline: Instant,
    ) -> Result<Option<std::process::ExitStatus>, String> {
        loop {
            let Some(child) = self.child.as_mut() else {
                return Ok(None);
            };
            match child.try_wait() {
                Ok(Some(status)) => {
                    self.child = None;
                    return Ok(Some(status));
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        return Ok(None);
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(format!("wait error: {e}")),
            }
        }
    }

    fn wait_with_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<std::process::ExitStatus>, String> {
        let status = self.wait_until(Instant::now() + timeout)?;
        if status.is_none() {
            self.terminate_tree();
        }
        Ok(status)
    }

    /// On timeout, kill only the descendants and give the root `grace` to exit on
    /// its own (so a tracer root such as `strace -c` flushes its summary).
    /// Returns `true` if the timeout was hit.
    pub(crate) fn wait_descendants_first(
        &mut self,
        timeout: Duration,
        grace: Duration,
    ) -> Result<bool, String> {
        if self.wait_until(Instant::now() + timeout)?.is_some() {
            return Ok(false);
        }
        if let Some(child) = &self.child {
            for (pid, starttime) in collect_descendant_pids(child.id()).into_iter().rev() {
                kill_pid_sigkill_verified(pid, starttime);
            }
        }
        if self.wait_until(Instant::now() + grace)?.is_none() {
            self.terminate_tree();
        }
        Ok(true)
    }

    fn terminate_tree(&mut self) {
        if let Some(mut child) = self.child.take() {
            let root_pid = child.id();
            let descendants = collect_descendant_pids(root_pid);
            let _ = child.kill();
            // Terminate descendants leaves-first after verifying PID identity (`starttime`).
            for (pid, starttime) in descendants.into_iter().rev() {
                kill_pid_sigkill_verified(pid, starttime);
            }
            let _ = child.wait();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.terminate_tree();
    }
}

/// Read field 22 (`starttime` in clock ticks) from `/proc/<pid>/stat` to guard against PID reuse.
fn read_proc_starttime(pid: u32) -> Option<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = text.rfind(')')?;
    let after = text.get(rparen + 2..)?;
    // Fields after `(comm) ` start at field 3 (`state`); field 22 (`starttime`) is index 19.
    after.split_whitespace().nth(19)?.parse::<u64>().ok()
}

/// Recursively collect descendant `(pid, starttime)` pairs strictly from
/// `/proc/<pid>/task/*/children` of a tracked child PID (never by process name).
fn collect_descendant_pids(root_pid: u32) -> Vec<(u32, u64)> {
    let self_pid = std::process::id();
    let mut visited = BTreeSet::new();
    let mut queue = vec![root_pid];
    let mut out = Vec::new();
    while let Some(pid) = queue.pop() {
        let task_dir = PathBuf::from(format!("/proc/{pid}/task"));
        let Ok(entries) = fs::read_dir(&task_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let children_file = entry.path().join("children");
            let Ok(text) = fs::read_to_string(&children_file) else {
                continue;
            };
            for tok in text.split_whitespace() {
                if let Ok(child_pid) = tok.parse::<u32>()
                    && child_pid > 1
                    && child_pid != root_pid
                    && child_pid != self_pid
                    && visited.insert(child_pid)
                    && let Some(starttime) = read_proc_starttime(child_pid)
                {
                    out.push((child_pid, starttime));
                    queue.push(child_pid);
                }
            }
        }
    }
    out
}

fn kill_pid_sigkill_verified(pid: u32, expected_starttime: u64) {
    if pid <= 1 || pid == std::process::id() {
        return;
    }
    if read_proc_starttime(pid) != Some(expected_starttime) {
        return;
    }
    let _ = Command::new("kill")
        .arg("-9")
        .arg(pid.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Discover executable test binaries under `bins_dir`, enriching with
/// tier/category metadata from `manifest.json` if present.
pub fn discover_binaries(
    bins_dir: &Path,
    tier_filter: Option<Tier>,
    preset_filter: Option<Preset>,
    cat_filter: Option<Category>,
    name_filter: Option<&str>,
) -> Result<Vec<DiscoveredBinary>, String> {
    let meta_map = load_manifest_metadata(&bins_dir.join("manifest.json"));
    let entries = fs::read_dir(bins_dir)
        .map_err(|e| format!("failed to read bins dir {}: {e}", bins_dir.display()))?;

    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.starts_with('.') || name.ends_with(".json") || name.ends_with(".md") {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if meta.permissions().mode() & 0o111 == 0 {
                continue;
            }
        }

        let (tier, categories) = meta_map.get(name).cloned().unwrap_or((None, Vec::new()));

        if let Some(want_tier) = tier_filter
            && tier != Some(want_tier)
        {
            continue;
        }
        if let Some(want_preset) = preset_filter
            && !want_preset.matches_binary(name)
        {
            continue;
        }
        if let Some(want_cat) = cat_filter
            && !categories.contains(&want_cat)
        {
            continue;
        }
        if let Some(sub) = name_filter
            && !name.contains(sub)
        {
            continue;
        }

        found.push(DiscoveredBinary {
            name: name.to_string(),
            path,
            tier,
            categories,
        });
    }

    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found)
}

fn load_manifest_metadata(manifest_path: &Path) -> BTreeMap<String, (Option<Tier>, Vec<Category>)> {
    let mut map = BTreeMap::new();
    let Ok(text) = fs::read_to_string(manifest_path) else {
        return map;
    };
    let Ok(root) = json::parse(&text) else {
        return map;
    };
    let Some(targets) = root.get("targets").and_then(JsonValue::as_array) else {
        return map;
    };
    for item in targets {
        let Some(name) = item.get("name").and_then(JsonValue::as_str) else {
            continue;
        };
        let tier = item
            .get("tier")
            .and_then(JsonValue::as_str)
            .and_then(|s| Tier::parse(s).ok());
        let cats = item
            .get("categories")
            .and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(JsonValue::as_str)
                    .filter_map(|s| Category::parse(s).ok())
                    .collect()
            })
            .unwrap_or_default();
        map.insert(name.to_string(), (tier, cats));
    }
    map
}

/// Query `runsc --version` and return the first non-empty line, if available.
pub fn detect_runsc_version(runsc_bin: &Path) -> Option<String> {
    detect_binary_version(runsc_bin)
}

fn detect_binary_version(bin: &Path) -> Option<String> {
    let output = Command::new(bin)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let first = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(ToOwned::to_owned);
    first.or_else(|| {
        String::from_utf8_lossy(&output.stderr)
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(ToOwned::to_owned)
    })
}

/// Validate that the selected runner backend is available before launching tests.
pub fn validate_runner(runner: &RunnerKind) -> Result<(), String> {
    match runner {
        RunnerKind::Native => Ok(()),
        RunnerKind::Rvisor {
            warden_bin,
            platform,
            mode,
            busybox,
        } => {
            let resolved = resolve_rvisor_platform(platform.as_deref())?;
            if !warden_bin.is_file() {
                return Err(format!(
                    "rvisor runner: warden binary not found at {}",
                    warden_bin.display()
                ));
            }
            if *mode == WardenMode::Direct && !busybox.as_deref().is_some_and(Path::is_file) {
                return Err(format!(
                    "rvisor runner: no static busybox for the guest's /bin at {} (run `cargo xtask fixtures` or pass `--busybox <path>`)",
                    busybox
                        .as_deref()
                        .map_or("<none>".into(), |p| p.display().to_string())
                ));
            }
            check_rvisor_platform_prereqs(resolved)?;
            Ok(())
        }
        RunnerKind::Runsc { runsc_bin, .. } => {
            let status = Command::new(runsc_bin)
                .arg("--version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            match status {
                Ok(s) if s.success() => Ok(()),
                Ok(s) => Err(format!(
                    "runsc runner: `{}` --version exited with {s}",
                    runsc_bin.display()
                )),
                Err(e) => Err(format!(
                    "runsc runner: `{}` is not installed or not executable: {e}",
                    runsc_bin.display()
                )),
            }
        }
    }
}

/// Execute all matching test binaries in parallel and return sorted results.
pub fn run_suite(cfg: &RunConfig) -> Result<(Vec<BinaryRunResult>, u64), String> {
    validate_runner(&cfg.runner)?;
    let binaries = discover_binaries(
        &cfg.bins_dir,
        cfg.tier,
        cfg.preset,
        cfg.category,
        cfg.filter.as_deref(),
    )?;
    if binaries.is_empty() {
        return Err(format!(
            "no executable test binaries matched under {}",
            cfg.bins_dir.display()
        ));
    }

    let total_start = Instant::now();
    let total = binaries.len();
    let next_idx = AtomicUsize::new(0);
    let completed = AtomicUsize::new(0);
    let results = Mutex::new(Vec::with_capacity(total));
    let jobs = cfg.jobs.max(1).min(total);

    thread::scope(|scope| {
        for _ in 0..jobs {
            scope.spawn(|| {
                loop {
                    let i = next_idx.fetch_add(1, Ordering::Relaxed);
                    if i >= total {
                        break;
                    }
                    let bin = &binaries[i];
                    let res = run_one_binary(bin, cfg);
                    let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
                    if done.is_multiple_of(20)
                        || done == total
                        || !matches!(res.status, BinaryStatus::Passed | BinaryStatus::Skipped)
                    {
                        eprintln!(
                            "[run {done}/{total}] {} -> {} (pass={} fail={} skip={} crash={} not_run={} {}ms)",
                            res.name,
                            res.status.as_str(),
                            res.passed,
                            res.failed,
                            res.skipped,
                            res.crashed,
                            res.not_run,
                            res.duration_ms
                        );
                    }
                    results.lock().unwrap().push(res);
                }
            });
        }
    });

    let mut out = results.into_inner().unwrap();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((out, total_start.elapsed().as_millis() as u64))
}

/// Run a single test binary with full isolation and parse its GoogleTest results.
pub fn run_one_binary(bin: &DiscoveredBinary, cfg: &RunConfig) -> BinaryRunResult {
    let start = Instant::now();

    if cfg.verify_static
        && let Err(e) = verify_static_elf(&bin.path, None)
    {
        return BinaryRunResult {
            name: bin.name.clone(),
            tier: bin.tier,
            categories: bin.categories.clone(),
            status: BinaryStatus::Error,
            exit_code: None,
            signal: None,
            timed_out: false,
            duration_ms: start.elapsed().as_millis() as u64,
            passed: 0,
            failed: 0,
            skipped: 0,
            crashed: 0,
            not_run: 0,
            subtests: Vec::new(),
            parser_source: "elf_verify".into(),
            diagnostics: Some(e),
        };
    }

    let tmp = match TempDir::new(&format!("rvisor-conform-{}", sanitize_prefix(&bin.name))) {
        Ok(t) => t,
        Err(e) => {
            return error_result(bin, start, e);
        }
    };
    let test_tmpdir = tmp.path().join("tmpdir");
    if let Err(e) = fs::create_dir_all(&test_tmpdir) {
        return error_result(bin, start, format!("create TEST_TMPDIR failed: {e}"));
    }

    let stdout_path = tmp.path().join("stdout.log");
    let stderr_path = tmp.path().join("stderr.log");

    let mut args = Vec::new();
    if let Some(gf) = &cfg.gtest_filter {
        args.push(format!("--gtest_filter={gf}"));
    }
    args.extend(cfg.extra_args.iter().cloned());

    let abs_binary = fs::canonicalize(&bin.path).unwrap_or_else(|_| bin.path.clone());
    let listed = list_cases(&abs_binary, &args, tmp.path(), cfg.timeout);
    if listed.is_none() {
        eprintln!(
            "[run] {}: --gtest_list_tests failed; its total is only what the run reported",
            bin.name
        );
    }
    let cases = listed.as_deref().unwrap_or_default();
    let abs_bins_dir = fs::canonicalize(&cfg.bins_dir).unwrap_or_else(|_| cfg.bins_dir.clone());

    let exec_outcome = match &cfg.runner {
        RunnerKind::Native => run_native(
            &abs_binary,
            &args,
            &test_tmpdir,
            &abs_bins_dir,
            &stdout_path,
            &stderr_path,
            cfg.timeout,
        ),
        RunnerKind::Rvisor {
            warden_bin,
            mode: WardenMode::Direct,
            platform,
            busybox,
        } => {
            let abs_warden = fs::canonicalize(warden_bin).unwrap_or_else(|_| warden_bin.clone());
            let root = tmp.path().join("root");
            let helpers = bin
                .categories
                .contains(&Category::NeedsHelpers)
                .then(|| abs_bins_dir.join("helpers"));
            stage_guest_root(&root, &abs_binary, helpers.as_deref(), busybox.as_deref()).and_then(
                |guest_binary| {
                    run_rvisor_direct(
                        &abs_warden,
                        platform.as_deref(),
                        &root,
                        &guest_binary,
                        &args,
                        &test_tmpdir,
                        &stdout_path,
                        &stderr_path,
                        cfg.timeout,
                    )
                },
            )
        }
        RunnerKind::Rvisor {
            warden_bin,
            mode: WardenMode::ControlSocket,
            platform,
            ..
        } => {
            let abs_warden = fs::canonicalize(warden_bin).unwrap_or_else(|_| warden_bin.clone());
            run_rvisor_control_socket(
                &abs_warden,
                platform.as_deref(),
                &abs_binary,
                &bin.name,
                &args,
                &test_tmpdir,
                &abs_bins_dir,
                tmp.path(),
                &stdout_path,
                &stderr_path,
                cfg.timeout,
            )
        }
        RunnerKind::Runsc {
            runsc_bin,
            platform,
        } => run_runsc(
            runsc_bin,
            platform.as_deref(),
            &abs_binary,
            &args,
            &test_tmpdir,
            &abs_bins_dir,
            tmp.path(),
            &stdout_path,
            &stderr_path,
            cfg.timeout,
        ),
    };

    let duration_ms = start.elapsed().as_millis() as u64;
    let exec = match exec_outcome {
        Ok(e) => e,
        Err(err) => {
            let parsed = parse_gtest_stdout(cases, "", false, None);
            return BinaryRunResult {
                not_run: parsed.not_run,
                subtests: parsed.subtests,
                ..error_result(bin, start, err)
            };
        }
    };

    let stdout_text = read_capped(&stdout_path, STDOUT_CAP);
    if stdout_text.len() >= STDOUT_CAP {
        eprintln!(
            "[run] {}: stdout cut at {STDOUT_CAP} bytes; cases after that count as not run",
            bin.name
        );
    }
    let stderr_text = read_capped(&stderr_path, 512 * 1024);

    let parsed = parse_gtest_stdout(cases, &stdout_text, exec.timed_out, exec.signal);

    let status = classify_binary_status(&exec, &parsed);
    let diagnostics = build_diagnostics(&exec, &parsed, &stdout_text, &stderr_text, status);

    BinaryRunResult {
        name: bin.name.clone(),
        tier: bin.tier,
        categories: bin.categories.clone(),
        status,
        exit_code: exec.exit_code,
        signal: exec.signal,
        timed_out: exec.timed_out,
        duration_ms,
        passed: parsed.passed,
        failed: parsed.failed,
        skipped: parsed.skipped,
        crashed: parsed.crashed + parsed.timed_out,
        not_run: parsed.not_run,
        subtests: parsed.subtests,
        parser_source: match listed {
            Some(_) => parsed.source.to_string(),
            None => format!("{}_unlisted", parsed.source),
        },
        diagnostics,
    }
}

const STDOUT_CAP: usize = 16 * 1024 * 1024;

/// The binary's case list, from `--gtest_list_tests` run natively with the same
/// arguments. It is the same for every runner, so the columns share one total per
/// binary. `None` when the binary cannot list (the total is then what was reported).
fn list_cases(
    binary: &Path,
    args: &[String],
    work_dir: &Path,
    timeout: Duration,
) -> Option<Vec<String>> {
    let list_path = work_dir.join("cases.list");
    let list_file = File::create(&list_path).ok()?;
    let child = Command::new(binary)
        .arg("--gtest_list_tests")
        .args(args)
        .current_dir(work_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(list_file))
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let listed = ChildGuard::new(child).wait_with_timeout(timeout.min(Duration::from_secs(10)));
    match listed {
        Ok(Some(status)) if status.success() => {
            Some(parse_gtest_list(&read_capped(&list_path, STDOUT_CAP)))
        }
        _ => None,
    }
}

struct ExecOutcome {
    exit_code: Option<i32>,
    signal: Option<i32>,
    timed_out: bool,
    extra_diag: Option<String>,
}

fn run_native(
    binary: &Path,
    args: &[String],
    test_tmpdir: &Path,
    bins_dir: &Path,
    stdout_path: &Path,
    stderr_path: &Path,
    timeout: Duration,
) -> Result<ExecOutcome, String> {
    let stdout_file = File::create(stdout_path).map_err(|e| format!("create stdout log: {e}"))?;
    let stderr_file = File::create(stderr_path).map_err(|e| format!("create stderr log: {e}"))?;

    let mut cmd = Command::new(binary);
    cmd.args(args)
        .current_dir(test_tmpdir)
        .env("TEST_TMPDIR", test_tmpdir)
        .env("TMPDIR", test_tmpdir)
        .env("RVISOR_RUNFILES_DIR", bins_dir)
        .env("TEST_SRCDIR", bins_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn {}: {e}", binary.display()))?;
    let mut guard = ChildGuard::new(child);

    match guard.wait_with_timeout(timeout)? {
        Some(status) => Ok(exit_status_to_outcome(status)),
        None => Ok(ExecOutcome {
            exit_code: None,
            signal: Some(9),
            timed_out: true,
            extra_diag: Some(format!("killed after timeout of {}s", timeout.as_secs())),
        }),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_runsc(
    runsc_bin: &Path,
    platform: Option<&str>,
    binary: &Path,
    args: &[String],
    test_tmpdir: &Path,
    bins_dir: &Path,
    work_dir: &Path,
    stdout_path: &Path,
    stderr_path: &Path,
    timeout: Duration,
) -> Result<ExecOutcome, String> {
    let stdout_file = File::create(stdout_path).map_err(|e| format!("create stdout log: {e}"))?;
    let stderr_file = File::create(stderr_path).map_err(|e| format!("create stderr log: {e}"))?;
    let runsc_root = work_dir.join("runsc-root");
    fs::create_dir_all(&runsc_root).map_err(|e| format!("create runsc root: {e}"))?;

    let effective_platform = platform.unwrap_or("systrap");
    let mut cmd = Command::new(runsc_bin);
    cmd.arg("--root")
        .arg(&runsc_root)
        .arg("--rootless")
        .arg("--ignore-cgroups")
        .arg("--network=none")
        .arg(format!("--platform={effective_platform}"))
        .arg("do")
        .arg("-quiet")
        .arg("-cwd")
        .arg(test_tmpdir)
        .arg("--")
        .arg(binary)
        .args(args)
        .current_dir(test_tmpdir)
        .env("TEST_TMPDIR", test_tmpdir)
        .env("TMPDIR", test_tmpdir)
        .env("RVISOR_RUNFILES_DIR", bins_dir)
        .env("TEST_SRCDIR", bins_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn {}: {e}", runsc_bin.display()))?;
    let mut guard = ChildGuard::new(child);
    match guard.wait_with_timeout(timeout)? {
        Some(status) => Ok(exit_status_to_outcome(status)),
        None => Ok(ExecOutcome {
            exit_code: None,
            signal: Some(9),
            timed_out: true,
            extra_diag: Some(format!(
                "runsc killed after timeout of {}s",
                timeout.as_secs()
            )),
        }),
    }
}

/// Guest directory holding the staged test binary and `helpers/`.
const GUEST_BINS: &str = "/conformance";
const BUSYBOX_APPLETS: [&str; 8] = ["sh", "true", "false", "sleep", "echo", "cat", "env", "ls"];

/// Lays out the direct-mode guest root under `root`: the test binary in
/// [`GUEST_BINS`], `helpers` (only for binaries that need them: the warden copies the
/// root into memory at every start) in its `helpers/`, and `busybox` as `/bin/busybox`
/// with the applets linked to it, and a one-line `/etc/passwd` (`lseek_test` reads
/// it). `/tmp` needs nothing: the warden mounts a tmpfs there. Returns the test
/// binary's guest path.
fn stage_guest_root(
    root: &Path,
    binary: &Path,
    helpers_dir: Option<&Path>,
    busybox: Option<&Path>,
) -> Result<PathBuf, String> {
    let guest_bins = Path::new(GUEST_BINS);
    let bins = root.join(guest_bins.strip_prefix("/").unwrap_or(guest_bins));
    let helpers = bins.join("helpers");
    fs::create_dir_all(&helpers).map_err(|e| format!("create guest root: {e}"))?;
    let name = binary.file_name().ok_or("test binary has no file name")?;
    link_or_copy(binary, &bins.join(name))?;
    if let Some(entries) = helpers_dir.and_then(|dir| fs::read_dir(dir).ok()) {
        for entry in entries.flatten() {
            link_or_copy(&entry.path(), &helpers.join(entry.file_name()))?;
        }
    }
    fs::create_dir_all(root.join("etc")).map_err(|e| format!("create guest /etc: {e}"))?;
    fs::write(root.join("etc/passwd"), "root:x:0:0:root:/root:/bin/sh\n")
        .map_err(|e| format!("write guest /etc/passwd: {e}"))?;
    if let Some(busybox) = busybox {
        let bin = root.join("bin");
        fs::create_dir_all(&bin).map_err(|e| format!("create guest /bin: {e}"))?;
        link_or_copy(busybox, &bin.join("busybox"))?;
        for applet in BUSYBOX_APPLETS {
            std::os::unix::fs::symlink("busybox", bin.join(applet))
                .map_err(|e| format!("link guest /bin/{applet}: {e}"))?;
        }
    }
    Ok(guest_bins.join(name))
}

fn link_or_copy(src: &Path, dst: &Path) -> Result<(), String> {
    fs::hard_link(src, dst)
        .or_else(|_| fs::copy(src, dst).map(drop))
        .map_err(|e| format!("stage {} into guest root: {e}", src.display()))
}

/// Direct standalone execution mode agreed on Issue #6:
/// `rvisor-warden --rootfs <root> --run <guest-path> [-- <guest-args...>]`, with
/// the root from [`stage_guest_root`] and the temporary directory at the guest's `/tmp`.
///
/// The warden exits with the guest exit code, or `128 + signo` if killed by an
/// uncaught signal.
#[allow(clippy::too_many_arguments)]
fn run_rvisor_direct(
    warden_bin: &Path,
    platform: Option<&str>,
    root: &Path,
    guest_binary: &Path,
    args: &[String],
    host_dir: &Path,
    stdout_path: &Path,
    stderr_path: &Path,
    timeout: Duration,
) -> Result<ExecOutcome, String> {
    let stdout_file = File::create(stdout_path).map_err(|e| format!("create stdout log: {e}"))?;
    let stderr_file = File::create(stderr_path).map_err(|e| format!("create stderr log: {e}"))?;

    let mut cmd = Command::new(warden_bin);
    if let Some(p) = platform {
        cmd.env("RVISOR_PLATFORM", p);
    }
    cmd.arg("--rootfs").arg(root).arg("--run").arg(guest_binary);
    if !args.is_empty() {
        cmd.arg("--").args(args);
    }
    cmd.current_dir(host_dir)
        .env("TEST_TMPDIR", "/tmp")
        .env("TMPDIR", "/tmp")
        .env("RVISOR_RUNFILES_DIR", GUEST_BINS)
        .env("TEST_SRCDIR", GUEST_BINS)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn {}: {e}", warden_bin.display()))?;
    let mut guard = ChildGuard::new(child);

    match guard.wait_with_timeout(timeout)? {
        Some(status) => {
            let mut outcome = exit_status_to_outcome(status);
            if outcome.signal.is_none()
                && let Some(code) = outcome.exit_code
                && (129..=192).contains(&code)
            {
                let sig = code - 128;
                outcome.signal = Some(sig);
                outcome.extra_diag = Some(format!(
                    "guest terminated by signal {sig} (warden exit code {code})"
                ));
            }
            Ok(outcome)
        }
        None => Ok(ExecOutcome {
            exit_code: None,
            signal: Some(9),
            timed_out: true,
            extra_diag: Some(format!(
                "rvisor-warden --run timed out after {}s",
                timeout.as_secs()
            )),
        }),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_rvisor_control_socket(
    warden_bin: &Path,
    platform: Option<&str>,
    binary: &Path,
    binary_name: &str,
    args: &[String],
    test_tmpdir: &Path,
    bins_dir: &Path,
    work_dir: &Path,
    stdout_path: &Path,
    stderr_path: &Path,
    timeout: Duration,
) -> Result<ExecOutcome, String> {
    #[cfg(not(unix))]
    {
        let _ = (
            warden_bin,
            platform,
            binary,
            binary_name,
            args,
            test_tmpdir,
            bins_dir,
            work_dir,
            stdout_path,
            stderr_path,
            timeout,
        );
        return Err("rvisor warden control-socket runner requires Unix domain sockets".into());
    }

    #[cfg(unix)]
    {
        use std::os::unix::net::UnixStream;

        let sock_path = work_dir.join("warden.sock");
        let blob_dir = work_dir.join("blobs");
        let journal_path = work_dir.join("exit.journal");

        // Populate a B0 `LocalDirStore` with the static ELF image data blob and
        // its `ColdBootSpec` index blob naming the image blob, argv, and env.
        let store = LocalDirStore::open(&blob_dir)
            .map_err(|e| format!("open local blob store {}: {e}", blob_dir.display()))?;
        let image_bytes =
            fs::read(binary).map_err(|e| format!("read binary {}: {e}", binary.display()))?;
        let (image_blob, _) = store
            .put_data(&image_bytes)
            .map_err(|e| format!("store image blob: {e}"))?;
        let mut argv = vec![binary_name.to_string()];
        argv.extend(args.iter().cloned());
        let env = vec![
            format!("TEST_TMPDIR={}", test_tmpdir.display()),
            format!("TMPDIR={}", test_tmpdir.display()),
            format!("RVISOR_RUNFILES_DIR={}", bins_dir.display()),
            format!("TEST_SRCDIR={}", bins_dir.display()),
        ];
        let spec = ColdBootSpec {
            image: image_blob,
            argv,
            env,
            tty: false,
            options: Default::default(),
        };
        let (spec_blob, _) = store
            .put_cold_boot_spec(&spec)
            .map_err(|e| format!("store cold-boot Spec blob: {e}"))?;

        let stdout_file =
            File::create(stdout_path).map_err(|e| format!("create stdout log: {e}"))?;
        let stderr_file =
            File::create(stderr_path).map_err(|e| format!("create stderr log: {e}"))?;

        let mut cmd = Command::new(warden_bin);
        if let Some(p) = platform {
            cmd.env("RVISOR_PLATFORM", p);
        }
        let child = cmd
            .arg("--control-socket")
            .arg(&sock_path)
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--exit-journal")
            .arg(&journal_path)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .map_err(|e| format!("failed to spawn {}: {e}", warden_bin.display()))?;
        let mut guard = ChildGuard::new(child);

        // Wait for warden to bind its listening Unix control socket.
        let connect_deadline = Instant::now() + Duration::from_secs(3).min(timeout);
        let mut stream = loop {
            match UnixStream::connect(&sock_path) {
                Ok(s) => break s,
                Err(_) if Instant::now() < connect_deadline => {
                    if let Some(child) = guard.child.as_mut()
                        && let Ok(Some(st)) = child.try_wait()
                    {
                        guard.child = None;
                        let stderr_tail = read_capped(stderr_path, 1024);
                        return Err(format!(
                            "rvisor-warden exited before binding control socket ({st}): {}",
                            stderr_tail.trim()
                        ));
                    }
                    thread::sleep(Duration::from_millis(15));
                }
                Err(e) => {
                    return Err(format!(
                        "rvisor-warden did not bind control socket {}: {e}",
                        sock_path.display()
                    ));
                }
            }
        };

        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let deadline = Instant::now() + timeout;

        // 1. Negotiate wire protocol version via Hello / HelloAck (PR #44).
        let hello = WardenControlMessage::Hello {
            min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
        };
        let hello_frame = hello
            .encode_frame(1)
            .map_err(|e| format!("encode Hello: {e}"))?;
        stream
            .write_all(&hello_frame)
            .map_err(|e| format!("write Hello: {e}"))?;

        let negotiated_version = match read_warden_frame_until(&mut stream, deadline)? {
            Some(WardenControlMessage::HelloAck {
                negotiated_protocol_version,
            }) => {
                if !is_supported_version(negotiated_protocol_version) {
                    return Err(format!(
                        "warden negotiated unsupported protocol version {negotiated_protocol_version}"
                    ));
                }
                negotiated_protocol_version
            }
            Some(WardenControlMessage::Error { code, message }) => {
                return Err(format!(
                    "warden rejected Hello with Error({code}): {message}"
                ));
            }
            Some(other) => {
                return Err(format!("unexpected warden response to Hello: {other:?}"));
            }
            None => {
                return Ok(ExecOutcome {
                    exit_code: None,
                    signal: Some(9),
                    timed_out: true,
                    extra_diag: Some(format!(
                        "warden timed out during Hello handshake after {}s",
                        timeout.as_secs()
                    )),
                });
            }
        };

        // 2. Send spec-only StartColdBoot using the negotiated wire version.
        static JOB_SEQ: AtomicU64 = AtomicU64::new(1);
        let seq = JOB_SEQ.fetch_add(1, Ordering::Relaxed);
        let start_msg = WardenControlMessage::StartColdBoot(WardenStartColdBoot {
            job_id: JobId::new(1, seq),
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob,
            lease_deadline_ms: timeout.as_millis().min(u64::MAX as u128) as u64,
        });
        let frame = start_msg
            .encode_frame_with_version(negotiated_version, 2)
            .map_err(|e| format!("encode StartColdBoot: {e}"))?;
        stream
            .write_all(&frame)
            .map_err(|e| format!("write StartColdBoot: {e}"))?;

        // 3. Expect Ready (or immediate Exited/Error).
        let first = read_warden_frame_until(&mut stream, deadline)?;
        let exit_record = match first {
            Some(WardenControlMessage::Ready) => {
                // 4. Wait for Exited (or Error) until deadline.
                loop {
                    match read_warden_frame_until(&mut stream, deadline)? {
                        Some(WardenControlMessage::GuestReady) => continue,
                        Some(WardenControlMessage::Exited(rec)) => break Some(rec),
                        Some(WardenControlMessage::Error { code, message }) => {
                            return Err(format!("warden returned Error({code}): {message}"));
                        }
                        Some(other) => {
                            return Err(format!(
                                "unexpected warden message after Ready: {other:?}"
                            ));
                        }
                        None => break None,
                    }
                }
            }
            Some(WardenControlMessage::Exited(rec)) => Some(rec),
            Some(WardenControlMessage::Error { code, message }) => {
                return Err(format!("warden returned Error({code}): {message}"));
            }
            Some(other) => {
                return Err(format!(
                    "unexpected warden response to StartColdBoot: {other:?}"
                ));
            }
            None => None,
        };

        if let Some(rec) = exit_record {
            let _ = guard.wait_with_timeout(Duration::from_secs(2));
            let (exit_code, signal, extra_diag) = match rec.reason {
                ExitReason::Exited => (Some(rec.exit_code), None, None),
                ExitReason::Signaled => (None, Some(rec.exit_code), None),
                ExitReason::Killed => (
                    None,
                    Some(9),
                    Some(format!("warden reported Killed (code={})", rec.exit_code)),
                ),
                ExitReason::Failed => (
                    Some(if rec.exit_code == 0 {
                        -1
                    } else {
                        rec.exit_code
                    }),
                    None,
                    Some(format!("warden reported Failed (code={})", rec.exit_code)),
                ),
                ExitReason::Moved => (None, None, Some("warden reported Moved".into())),
            };
            Ok(ExecOutcome {
                exit_code,
                signal,
                timed_out: false,
                extra_diag,
            })
        } else {
            // Timed out: politely ask warden to terminate, then RAII guard reaps.
            if let Ok(term_frame) =
                WardenControlMessage::Terminate(WardenTerminate { grace_ms: 500 })
                    .encode_frame_with_version(negotiated_version, 3)
            {
                let _ = stream.write_all(&term_frame);
            }
            let _ = guard.wait_with_timeout(Duration::from_secs(1));
            Ok(ExecOutcome {
                exit_code: None,
                signal: Some(9),
                timed_out: true,
                extra_diag: Some(format!("warden timed out after {}s", timeout.as_secs())),
            })
        }
    }
}

#[cfg(unix)]
fn read_warden_frame_until(
    stream: &mut std::os::unix::net::UnixStream,
    deadline: Instant,
) -> Result<Option<WardenControlMessage>, String> {
    let now = Instant::now();
    if now >= deadline {
        return Ok(None);
    }
    let _ = stream.set_read_timeout(Some(deadline.saturating_duration_since(now)));
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    if let Err(e) = stream.read_exact(&mut hdr_buf) {
        if matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ) {
            return Ok(None);
        }
        return Err(format!("read warden frame header failed: {e}"));
    }
    let hdr = FrameHeader::decode(&hdr_buf).map_err(|e| format!("decode frame header: {e}"))?;
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    if hdr.payload_len > 0 {
        let mut payload = vec![0u8; hdr.payload_len as usize];
        let now = Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        let _ = stream.set_read_timeout(Some(deadline.saturating_duration_since(now)));
        if let Err(e) = stream.read_exact(&mut payload) {
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) {
                return Ok(None);
            }
            return Err(format!("read warden frame payload failed: {e}"));
        }
        full.extend_from_slice(&payload);
    }
    let (_, msg) = WardenControlMessage::decode_frame(&full)
        .map_err(|e| format!("decode warden frame: {e}"))?;
    Ok(Some(msg))
}

fn exit_status_to_outcome(status: std::process::ExitStatus) -> ExecOutcome {
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
    };
    #[cfg(not(unix))]
    let signal = None;
    ExecOutcome {
        exit_code: status.code(),
        signal,
        timed_out: false,
        extra_diag: None,
    }
}

fn classify_binary_status(exec: &ExecOutcome, parsed: &ParsedGtestOutput) -> BinaryStatus {
    if exec.timed_out {
        return BinaryStatus::TimedOut;
    }
    if exec.signal.is_some() {
        return BinaryStatus::Crashed;
    }
    if parsed.crashed > 0 {
        return BinaryStatus::Crashed;
    }
    if parsed.failed > 0 || parsed.not_run > 0 {
        return BinaryStatus::Failed;
    }
    if exec.exit_code == Some(0) {
        if parsed.passed == 0 && parsed.skipped == parsed.total() {
            BinaryStatus::Skipped
        } else {
            BinaryStatus::Passed
        }
    } else {
        BinaryStatus::Failed
    }
}

fn build_diagnostics(
    exec: &ExecOutcome,
    parsed: &ParsedGtestOutput,
    stdout: &str,
    stderr: &str,
    status: BinaryStatus,
) -> Option<String> {
    if matches!(status, BinaryStatus::Passed | BinaryStatus::Skipped) {
        return None;
    }
    let mut parts = Vec::new();
    if let Some(d) = &exec.extra_diag {
        parts.push(d.clone());
    }
    if let Some(sig) = exec.signal {
        parts.push(format!("signal={sig}"));
    }
    if let Some(code) = exec.exit_code
        && code != 0
    {
        parts.push(format!("exit_code={code}"));
    }
    let failed_names: Vec<&str> = parsed
        .subtests
        .iter()
        .filter(|s| {
            matches!(
                s.status,
                SubtestStatus::Failed | SubtestStatus::Crashed | SubtestStatus::TimedOut
            )
        })
        .take(5)
        .map(|s| s.full_name.as_str())
        .collect();
    if !failed_names.is_empty() {
        parts.push(format!("failed_subtests=[{}]", failed_names.join(", ")));
    } else {
        let tail = if !stderr.trim().is_empty() {
            last_nonempty_lines(stderr, 3)
        } else {
            last_nonempty_lines(stdout, 3)
        };
        if !tail.is_empty() {
            parts.push(tail);
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("; "))
    }
}

fn error_result(bin: &DiscoveredBinary, start: Instant, msg: String) -> BinaryRunResult {
    BinaryRunResult {
        name: bin.name.clone(),
        tier: bin.tier,
        categories: bin.categories.clone(),
        status: BinaryStatus::Error,
        exit_code: None,
        signal: None,
        timed_out: false,
        duration_ms: start.elapsed().as_millis() as u64,
        passed: 0,
        failed: 0,
        skipped: 0,
        crashed: 0,
        not_run: 0,
        subtests: Vec::new(),
        parser_source: "runner_error".into(),
        diagnostics: Some(msg),
    }
}

fn read_capped(path: &Path, max_bytes: usize) -> String {
    let Ok(mut f) = File::open(path) else {
        return String::new();
    };
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    while buf.len() < max_bytes {
        let to_read = chunk.len().min(max_bytes - buf.len());
        match f.read(&mut chunk[..to_read]) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn last_nonempty_lines(s: &str, count: usize) -> String {
    let lines: Vec<&str> = s.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let start = lines.len().saturating_sub(count);
    let joined = lines[start..].join(" | ");
    if joined.len() <= 300 {
        joined
    } else {
        let end = joined.floor_char_boundary(300);
        format!("{}...", &joined[..end])
    }
}

fn sanitize_prefix(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(32)
        .collect()
}
