//! Host-cooperation helpers for nested per-job cgroup v2 (`<job_dir>/warden` vs
//! `<job_dir>/guest`).
//!
//! When `rvisor-worker` enables nested per-job cgroup v2 isolation, each sandbox
//! placement gets a deterministic directory pair under the host cgroup root:
//!
//! - `<cgroup_root>/job-<shard>-<sequence>-<attempt>-<epoch>/warden` — holds the
//!   warden process itself with its own memory reserve.
//! - `<cgroup_root>/job-<shard>-<sequence>-<attempt>-<epoch>/guest` — holds guest
//!   stub / vCPU processes with the guest's memory limit and telemetry.
//!
//! This module provides pure safe (`#![forbid(unsafe_code)]`) primitives for:
//! 1. Deterministic path construction and `/proc/self/cgroup` unified v2 discovery
//!    ([`NestedJobCgroupLayout`], [`parse_proc_self_cgroup_v2`]).
//! 2. Bounded parsing of host guest-cgroup limits, usage, `memory.events`, and
//!    `memory.pressure` PSI telemetry ([`HostCgroupSnapshot`]).
//! 3. Placing guest stub PIDs into `<job_dir>/guest/cgroup.procs` and inspecting
//!    cgroup membership ([`attach_pid_to_guest_cgroup`], [`read_cgroup_pids`]).

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};

use rvisor_protocol::{JobId, PlacementEpoch};

/// Default Linux cgroup v2 unified hierarchy mount point.
pub const DEFAULT_CGROUP_V2_MOUNT: &str = "/sys/fs/cgroup";

/// Child cgroup directory name holding the warden process.
pub const WARDEN_SUBGROUP_NAME: &str = "warden";

/// Child cgroup directory name holding guest stub / vCPU processes.
pub const GUEST_SUBGROUP_NAME: &str = "guest";

/// Maximum number of bytes read from any single cgroup v2 control or telemetry file.
///
/// Prevents a corrupt or synthetic oversized file from exhausting warden memory.
pub const MAX_CGROUP_FILE_BYTES: usize = 64 * 1024;

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

/// Errors returned by nested cgroup v2 discovery, telemetry parsing, and PID placement.
#[derive(Debug)]
pub enum CgroupError {
    /// Underlying filesystem I/O error on a specific path.
    Io { path: PathBuf, source: io::Error },
    /// Expected a cgroup directory, but the path is not a directory.
    NotADirectory { path: PathBuf },
    /// `cgroup.procs` does not exist in the target cgroup directory.
    MissingProcsFile { path: PathBuf },
    /// A cgroup file exceeded [`MAX_CGROUP_FILE_BYTES`].
    FileTooLarge { path: PathBuf, max_bytes: usize },
    /// A cgroup control or telemetry file had invalid syntax.
    InvalidFormat { path: PathBuf, detail: String },
    /// A supplied cgroup directory path did not match the expected nested layout.
    InvalidLayout(String),
    /// An invalid process ID (such as `0`) was passed to [`attach_pid_to_guest_cgroup`].
    InvalidPid(u32),
}

impl fmt::Display for CgroupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(f, "cgroup I/O error on `{}`: {source}", path.display())
            }
            Self::NotADirectory { path } => {
                write!(f, "cgroup path `{}` is not a directory", path.display())
            }
            Self::MissingProcsFile { path } => {
                write!(f, "missing cgroup.procs file at `{}`", path.display())
            }
            Self::FileTooLarge { path, max_bytes } => write!(
                f,
                "cgroup file `{}` exceeds maximum bounded size of {max_bytes} bytes",
                path.display()
            ),
            Self::InvalidFormat { path, detail } => {
                write!(f, "invalid cgroup file `{}`: {detail}", path.display())
            }
            Self::InvalidLayout(msg) => write!(f, "invalid nested cgroup layout: {msg}"),
            Self::InvalidPid(pid) => write!(f, "invalid process ID for cgroup attachment: {pid}"),
        }
    }
}

impl std::error::Error for CgroupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::NotADirectory { .. }
            | Self::MissingProcsFile { .. }
            | Self::FileTooLarge { .. }
            | Self::InvalidFormat { .. }
            | Self::InvalidLayout(_)
            | Self::InvalidPid(_) => None,
        }
    }
}

// ---------------------------------------------------------------------------
// 1. Deterministic Nested Cgroup Path Layout & Discovery
// ---------------------------------------------------------------------------

/// Deterministic per-placement cgroup directory name under `cgroup_root`.
///
/// Matches `rvisor-worker/src/cgroup.rs::job_cgroup_dir_name` byte-for-byte:
/// `job-<shard>-<sequence>-<attempt>-<epoch>`.
pub fn job_cgroup_dir_name(job_id: JobId, attempt: u32, epoch: PlacementEpoch) -> String {
    format!(
        "job-{}-{}-{}-{}",
        job_id.shard, job_id.sequence, attempt, epoch.0
    )
}

/// Resolved two-level nested per-job cgroup v2 directory layout:
///
/// - `job_dir`: `<cgroup_root>/job-<shard>-<sequence>-<attempt>-<epoch>`
/// - `warden_dir`: `<job_dir>/warden`
/// - `guest_dir`: `<job_dir>/guest`
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NestedJobCgroupLayout {
    pub job_dir: PathBuf,
    pub warden_dir: PathBuf,
    pub guest_dir: PathBuf,
}

impl NestedJobCgroupLayout {
    /// Construct the deterministic nested layout for `(job_id, attempt, epoch)`
    /// under `cgroup_root`.
    pub fn for_job(cgroup_root: &Path, job_id: JobId, attempt: u32, epoch: PlacementEpoch) -> Self {
        let job_dir = cgroup_root.join(job_cgroup_dir_name(job_id, attempt, epoch));
        let warden_dir = job_dir.join(WARDEN_SUBGROUP_NAME);
        let guest_dir = job_dir.join(GUEST_SUBGROUP_NAME);
        Self {
            job_dir,
            warden_dir,
            guest_dir,
        }
    }

    /// Construct a nested layout from an explicit `--guest-cgroup` directory path.
    ///
    /// Rejects paths containing parent traversal (`..`), paths whose leaf name is
    /// not `"guest"`, and paths without a named parent job directory.
    pub fn from_guest_dir(guest_dir: PathBuf) -> Result<Self, CgroupError> {
        if has_parent_dir_component(&guest_dir) {
            return Err(CgroupError::InvalidLayout(format!(
                "guest cgroup path `{}` must not contain `..`",
                guest_dir.display()
            )));
        }

        let leaf = guest_dir.file_name().and_then(|s| s.to_str());
        if leaf != Some(GUEST_SUBGROUP_NAME) {
            return Err(CgroupError::InvalidLayout(format!(
                "guest cgroup path `{}` must end with `{GUEST_SUBGROUP_NAME}`",
                guest_dir.display()
            )));
        }

        let Some(parent) = guest_dir.parent() else {
            return Err(CgroupError::InvalidLayout(format!(
                "guest cgroup path `{}` has no parent job directory",
                guest_dir.display()
            )));
        };
        if parent.file_name().is_none() {
            return Err(CgroupError::InvalidLayout(format!(
                "guest cgroup path `{}` has no named parent job directory",
                guest_dir.display()
            )));
        }

        let job_dir = parent.to_path_buf();
        let warden_dir = job_dir.join(WARDEN_SUBGROUP_NAME);
        Ok(Self {
            job_dir,
            warden_dir,
            guest_dir,
        })
    }

    /// Discover the nested layout when the warden is running inside
    /// `.../<job_dir>/warden`, resolving the sibling `.../<job_dir>/guest` path.
    ///
    /// Returns `None` if `cgroup_mount` is empty or contains `..`, if `self_rel_path` contains
    /// path traversal (`..`), `.` or empty segments, NUL/backslash characters,
    /// has fewer than two path segments (no parent `<job_dir>`), or does not end
    /// with the `warden` leaf directory name.
    pub fn discover_from_warden_cgroup(cgroup_mount: &Path, self_rel_path: &str) -> Option<Self> {
        if cgroup_mount.as_os_str().is_empty() || has_parent_dir_component(cgroup_mount) {
            return None;
        }
        let rel = self_rel_path.strip_prefix('/')?;
        if rel.is_empty() {
            return None;
        }

        let segments: Vec<&str> = rel.split('/').collect();
        if segments.len() < 2 {
            return None;
        }
        for seg in &segments {
            if seg.is_empty()
                || *seg == "."
                || *seg == ".."
                || seg.contains('\0')
                || seg.contains('\\')
            {
                return None;
            }
        }
        if segments.last().copied() != Some(WARDEN_SUBGROUP_NAME) {
            return None;
        }

        let mut job_dir = cgroup_mount.to_path_buf();
        for seg in &segments[..segments.len() - 1] {
            job_dir.push(seg);
        }
        let warden_dir = job_dir.join(WARDEN_SUBGROUP_NAME);
        let guest_dir = job_dir.join(GUEST_SUBGROUP_NAME);
        Some(Self {
            job_dir,
            warden_dir,
            guest_dir,
        })
    }

    /// Convenience wrapper that parses `/proc/self/cgroup` contents and resolves
    /// the sibling `guest` cgroup directory under `cgroup_mount`.
    pub fn discover_from_proc_self_cgroup(
        cgroup_mount: &Path,
        proc_self_cgroup_contents: &str,
    ) -> Option<Self> {
        let rel = parse_proc_self_cgroup_v2(proc_self_cgroup_contents)?;
        Self::discover_from_warden_cgroup(cgroup_mount, rel)
    }
}

fn has_parent_dir_component(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::ParentDir))
}

/// Parse the Linux `/proc/self/cgroup` unified cgroup v2 entry (`0::<relative_path>`).
///
/// Safely ignores cgroup v1 lines in hybrid hierarchies, and returns `None` when
/// no unified v2 line is present, when duplicate `0::` lines appear, or when the
/// cgroup path is empty, non-absolute, or contains a NUL byte.
pub fn parse_proc_self_cgroup_v2(contents: &str) -> Option<&str> {
    let mut found: Option<&str> = None;

    for raw_line in contents.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let Some(rest) = line.strip_prefix("0::") else {
            continue;
        };
        if !rest.starts_with('/') || rest.contains('\0') {
            return None;
        }
        if found.is_some() {
            // Duplicate unified v2 entries are malformed.
            return None;
        }
        found = Some(rest);
    }

    found
}

// ---------------------------------------------------------------------------
// 2. Bounded File Reader & Host Guest-Cgroup Limit / Telemetry Snapshot
// ---------------------------------------------------------------------------

/// Read a UTF-8 cgroup v2 file with a strict upper bound of [`MAX_CGROUP_FILE_BYTES`].
///
/// Uses streaming [`Read::take`] rather than trusting `metadata().len()`, which
/// is required for Linux `cgroupfs` virtual files that report zero size in `stat`.
pub fn read_bounded_cgroup_file(path: &Path) -> Result<String, CgroupError> {
    let file = File::open(path).map_err(|source| CgroupError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut buf = Vec::new();
    file.take((MAX_CGROUP_FILE_BYTES as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|source| CgroupError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if buf.len() > MAX_CGROUP_FILE_BYTES {
        return Err(CgroupError::FileTooLarge {
            path: path.to_path_buf(),
            max_bytes: MAX_CGROUP_FILE_BYTES,
        });
    }
    String::from_utf8(buf).map_err(|_| CgroupError::InvalidFormat {
        path: path.to_path_buf(),
        detail: "file contains invalid UTF-8".to_string(),
    })
}

fn read_optional_bounded_file(path: &Path) -> Result<Option<String>, CgroupError> {
    match read_bounded_cgroup_file(path) {
        Ok(contents) => Ok(Some(contents)),
        Err(CgroupError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn parse_unsigned_u64(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid unsigned integer `{trimmed}`"));
    }
    trimmed
        .parse::<u64>()
        .map_err(|err| format!("invalid unsigned integer `{trimmed}`: {err}"))
}

/// A Linux cgroup v2 numeric limit (`"max"` or a finite decimal `u64`).
///
/// Mirrors `rvisor-kernel-fs::cgroupfs::CgroupLimit`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum HostCgroupLimit {
    #[default]
    Max,
    Value(u64),
}

impl HostCgroupLimit {
    /// Parse `"max"` or a decimal `u64`, trimming surrounding whitespace.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("empty cgroup limit".to_string());
        }
        if trimmed == "max" {
            return Ok(Self::Max);
        }
        parse_unsigned_u64(trimmed).map(Self::Value)
    }

    /// Return the finite numeric limit, or `None` for `"max"`.
    #[inline]
    pub const fn as_u64(self) -> Option<u64> {
        match self {
            Self::Max => None,
            Self::Value(v) => Some(v),
        }
    }
}

impl fmt::Display for HostCgroupLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Max => f.write_str("max"),
            Self::Value(v) => write!(f, "{v}"),
        }
    }
}

/// Linux cgroup v2 `cpu.max` pair (`<quota_us|max> <period_us>`).
///
/// Mirrors `rvisor-kernel-fs::cgroupfs::CgroupCpuMax`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct HostCpuMax {
    pub quota_us: HostCgroupLimit,
    pub period_us: u64,
}

impl HostCpuMax {
    /// Parse a host `cpu.max` file (`"<quota|max> <period>"`), rejecting zero
    /// quota, zero period, missing period, or extra tokens.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let mut parts = raw.split_ascii_whitespace();
        let Some(quota_str) = parts.next() else {
            return Err("empty cpu.max".to_string());
        };
        let quota_us = HostCgroupLimit::parse(quota_str)?;
        if matches!(quota_us, HostCgroupLimit::Value(0)) {
            return Err("cpu.max quota must be non-zero".to_string());
        }
        let Some(period_str) = parts.next() else {
            return Err("cpu.max missing period".to_string());
        };
        let period_us = parse_unsigned_u64(period_str)?;
        if period_us == 0 {
            return Err("cpu.max period must be non-zero".to_string());
        }
        if parts.next().is_some() {
            return Err("cpu.max has unexpected trailing tokens".to_string());
        }
        Ok(Self {
            quota_us,
            period_us,
        })
    }
}

impl fmt::Display for HostCpuMax {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.quota_us, self.period_us)
    }
}

/// Snapshot of all six standard Linux cgroup v2 `memory.events` counters.
///
/// Mirrors `rvisor-kernel-fs::cgroupfs::MemoryEventsSnapshot`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct HostMemoryEvents {
    pub low: u64,
    pub high: u64,
    pub max: u64,
    pub oom: u64,
    pub oom_kill: u64,
    pub oom_group_kill: u64,
}

impl HostMemoryEvents {
    /// Parse a Linux `memory.events` file (`"<key> <count>"` per line).
    ///
    /// Unknown keys (such as newer kernel counters) are ignored cleanly as long
    /// as the line has the standard `<key> <value>` shape.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let mut out = Self::default();
        for raw_line in raw.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            let mut parts = line.split_ascii_whitespace();
            let Some(key) = parts.next() else {
                continue;
            };
            let Some(val_str) = parts.next() else {
                return Err(format!("memory.events line `{line}` missing value"));
            };
            if parts.next().is_some() {
                return Err(format!(
                    "memory.events line `{line}` has unexpected trailing tokens"
                ));
            }
            let val = parse_unsigned_u64(val_str)?;
            match key {
                "low" => out.low = val,
                "high" => out.high = val,
                "max" => out.max = val,
                "oom" => out.oom = val,
                "oom_kill" => out.oom_kill = val,
                "oom_group_kill" => out.oom_group_kill = val,
                _ => {}
            }
        }
        Ok(out)
    }

    /// Compute per-counter saturating deltas (`self - previous`).
    #[inline]
    pub const fn saturating_sub(self, previous: Self) -> Self {
        Self {
            low: self.low.saturating_sub(previous.low),
            high: self.high.saturating_sub(previous.high),
            max: self.max.saturating_sub(previous.max),
            oom: self.oom.saturating_sub(previous.oom),
            oom_kill: self.oom_kill.saturating_sub(previous.oom_kill),
            oom_group_kill: self.oom_group_kill.saturating_sub(previous.oom_group_kill),
        }
    }

    /// Returns `true` if any counter is non-zero.
    #[inline]
    pub const fn has_any(self) -> bool {
        self.low > 0
            || self.high > 0
            || self.max > 0
            || self.oom > 0
            || self.oom_kill > 0
            || self.oom_group_kill > 0
    }
}

/// One line (`some` or `full`) of Linux PSI (`memory.pressure`) telemetry.
///
/// Averages are stored in exact integer basis points (`12.34` -> `1234`, i.e.,
/// 0.01% units) to avoid floating-point drift, matching `rvisor-worker`'s `PsiLine`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct HostPsiWindow {
    pub avg10_bps: u32,
    pub avg60_bps: u32,
    pub avg300_bps: u32,
    pub total_us: u64,
}

impl HostPsiWindow {
    /// Convert `avg10_bps` to percentage `f64` (for bridging to `cgroupfs::MemoryPressureLine`).
    #[inline]
    pub fn avg10_percent(self) -> f64 {
        f64::from(self.avg10_bps) / 100.0
    }

    /// Convert `avg60_bps` to percentage `f64`.
    #[inline]
    pub fn avg60_percent(self) -> f64 {
        f64::from(self.avg60_bps) / 100.0
    }

    /// Convert `avg300_bps` to percentage `f64`.
    #[inline]
    pub fn avg300_percent(self) -> f64 {
        f64::from(self.avg300_bps) / 100.0
    }
}

/// Parsed Linux `memory.pressure` PSI state (`some` and optional `full`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct HostPsiMetrics {
    pub some: HostPsiWindow,
    pub full: Option<HostPsiWindow>,
}

impl HostPsiMetrics {
    /// Parse Linux `memory.pressure` contents into [`HostPsiMetrics`].
    pub fn parse(raw: &str) -> Result<Self, String> {
        let mut some: Option<HostPsiWindow> = None;
        let mut full: Option<HostPsiWindow> = None;

        for raw_line in raw.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            let mut parts = line.split_ascii_whitespace();
            let Some(kind) = parts.next() else {
                continue;
            };
            match kind {
                "some" => {
                    if some.is_some() {
                        return Err("duplicate `some` line in memory.pressure".to_string());
                    }
                    some = Some(parse_psi_window_fields(parts)?);
                }
                "full" => {
                    if full.is_some() {
                        return Err("duplicate `full` line in memory.pressure".to_string());
                    }
                    full = Some(parse_psi_window_fields(parts)?);
                }
                other => {
                    return Err(format!("unexpected PSI line prefix `{other}`"));
                }
            }
        }

        let some = some.ok_or_else(|| "missing `some` line in memory.pressure".to_string())?;
        Ok(Self { some, full })
    }
}

fn parse_percent_to_bps(raw: &str) -> Result<u32, String> {
    if raw.is_empty() {
        return Err("empty PSI percentage".to_string());
    }
    let (whole_str, frac_bps) = match raw.split_once('.') {
        Some((w, f)) => {
            if w.is_empty()
                || f.is_empty()
                || f.len() > 2
                || !w.bytes().all(|b| b.is_ascii_digit())
                || !f.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(format!("invalid PSI percentage `{raw}`"));
            }
            let f_val = f
                .parse::<u32>()
                .map_err(|_| format!("invalid PSI percentage `{raw}`"))?;
            let scaled = if f.len() == 1 { f_val * 10 } else { f_val };
            (w, scaled)
        }
        None => {
            if !raw.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("invalid PSI percentage `{raw}`"));
            }
            (raw, 0)
        }
    };
    let whole = whole_str
        .parse::<u32>()
        .map_err(|_| format!("invalid PSI percentage `{raw}`"))?;
    whole
        .checked_mul(100)
        .and_then(|v| v.checked_add(frac_bps))
        .ok_or_else(|| format!("PSI percentage overflow `{raw}`"))
}

fn parse_psi_window_fields<'a>(
    tokens: impl Iterator<Item = &'a str>,
) -> Result<HostPsiWindow, String> {
    let mut avg10_bps = None;
    let mut avg60_bps = None;
    let mut avg300_bps = None;
    let mut total_us = None;

    for tok in tokens {
        let Some((key, val)) = tok.split_once('=') else {
            return Err(format!("malformed PSI field `{tok}`"));
        };
        match key {
            "avg10" => {
                if avg10_bps.is_some() {
                    return Err("duplicate avg10 in PSI line".to_string());
                }
                avg10_bps = Some(parse_percent_to_bps(val)?);
            }
            "avg60" => {
                if avg60_bps.is_some() {
                    return Err("duplicate avg60 in PSI line".to_string());
                }
                avg60_bps = Some(parse_percent_to_bps(val)?);
            }
            "avg300" => {
                if avg300_bps.is_some() {
                    return Err("duplicate avg300 in PSI line".to_string());
                }
                avg300_bps = Some(parse_percent_to_bps(val)?);
            }
            "total" => {
                if total_us.is_some() {
                    return Err("duplicate total in PSI line".to_string());
                }
                total_us = Some(parse_unsigned_u64(val)?);
            }
            other => {
                return Err(format!("unknown PSI field `{other}`"));
            }
        }
    }

    Ok(HostPsiWindow {
        avg10_bps: avg10_bps.ok_or_else(|| "missing avg10 in PSI line".to_string())?,
        avg60_bps: avg60_bps.ok_or_else(|| "missing avg60 in PSI line".to_string())?,
        avg300_bps: avg300_bps.ok_or_else(|| "missing avg300 in PSI line".to_string())?,
        total_us: total_us.ok_or_else(|| "missing total in PSI line".to_string())?,
    })
}

/// Point-in-time snapshot of host cgroup v2 limits and telemetry read from `<job_dir>/guest`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HostCgroupSnapshot {
    pub memory_max: Option<HostCgroupLimit>,
    pub memory_high: Option<HostCgroupLimit>,
    pub memory_current: Option<u64>,
    pub memory_peak: Option<u64>,
    pub cpu_max: Option<HostCpuMax>,
    pub pids_max: Option<HostCgroupLimit>,
    pub pids_current: Option<u64>,
    pub memory_events: Option<HostMemoryEvents>,
    pub memory_pressure: Option<HostPsiMetrics>,
}

impl HostCgroupSnapshot {
    /// Read and parse all available cgroup v2 limit and telemetry files from `guest_dir`.
    ///
    /// Missing optional files (such as `memory.peak` on older kernels, `memory.pressure`
    /// when PSI is disabled, or controller files when a controller is not enabled) are
    /// recorded as `None`. Missing `guest_dir`, non-directory paths, oversized files,
    /// and corrupt file contents return [`CgroupError`].
    pub fn read_from(guest_dir: &Path) -> Result<Self, CgroupError> {
        ensure_cgroup_dir(guest_dir)?;

        let memory_max = read_and_parse_optional(guest_dir, "memory.max", HostCgroupLimit::parse)?;
        let memory_high =
            read_and_parse_optional(guest_dir, "memory.high", HostCgroupLimit::parse)?;
        let memory_current =
            read_and_parse_optional(guest_dir, "memory.current", parse_unsigned_u64)?;
        let memory_peak = read_and_parse_optional(guest_dir, "memory.peak", parse_unsigned_u64)?;
        let cpu_max = read_and_parse_optional(guest_dir, "cpu.max", HostCpuMax::parse)?;
        let pids_max = read_and_parse_optional(guest_dir, "pids.max", HostCgroupLimit::parse)?;
        let pids_current = read_and_parse_optional(guest_dir, "pids.current", parse_unsigned_u64)?;
        let memory_events =
            read_and_parse_optional(guest_dir, "memory.events", HostMemoryEvents::parse)?;
        let memory_pressure =
            read_and_parse_optional(guest_dir, "memory.pressure", HostPsiMetrics::parse)?;

        Ok(Self {
            memory_max,
            memory_high,
            memory_current,
            memory_peak,
            cpu_max,
            pids_max,
            pids_current,
            memory_events,
            memory_pressure,
        })
    }

    /// Compute saturating `memory.events` counter deltas from `previous` to `self`.
    ///
    /// Used by the warden's `/sys/fs/cgroup/memory.events` bridge so guest
    /// `POLLPRI`/`EPOLLPRI` notifications fire only when host counters advance.
    #[inline]
    pub const fn delta_memory_events(&self, previous: &Self) -> HostMemoryEvents {
        match (self.memory_events, previous.memory_events) {
            (Some(cur), Some(prev)) => cur.saturating_sub(prev),
            (Some(cur), None) => cur,
            (None, _) => HostMemoryEvents {
                low: 0,
                high: 0,
                max: 0,
                oom: 0,
                oom_kill: 0,
                oom_group_kill: 0,
            },
        }
    }
}

fn ensure_cgroup_dir(dir: &Path) -> Result<(), CgroupError> {
    let meta = fs::metadata(dir).map_err(|source| CgroupError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    if !meta.is_dir() {
        return Err(CgroupError::NotADirectory {
            path: dir.to_path_buf(),
        });
    }
    Ok(())
}

fn read_and_parse_optional<T, F>(
    dir: &Path,
    file_name: &str,
    parse: F,
) -> Result<Option<T>, CgroupError>
where
    F: FnOnce(&str) -> Result<T, String>,
{
    let path = dir.join(file_name);
    let Some(raw) = read_optional_bounded_file(&path)? else {
        return Ok(None);
    };
    parse(&raw)
        .map(Some)
        .map_err(|detail| CgroupError::InvalidFormat { path, detail })
}

// ---------------------------------------------------------------------------
// 3. Guest Stub Process Placement & Inspection
// ---------------------------------------------------------------------------

/// Attach host process `pid` (e.g., a guest stub or vCPU process) to `guest_dir/cgroup.procs`.
///
/// Rejects `pid == 0`, validates `guest_dir` is a directory, and opens `cgroup.procs`
/// without `O_CREAT` so it refuses to create an arbitrary regular file outside a
/// real or initialized cgroup directory.
pub fn attach_pid_to_guest_cgroup(guest_dir: &Path, pid: u32) -> Result<(), CgroupError> {
    if pid == 0 {
        return Err(CgroupError::InvalidPid(pid));
    }
    ensure_cgroup_dir(guest_dir)?;

    let procs_path = guest_dir.join("cgroup.procs");
    let mut file = OpenOptions::new()
        .append(true)
        .open(&procs_path)
        .map_err(|source| {
            if source.kind() == ErrorKind::NotFound {
                CgroupError::MissingProcsFile {
                    path: procs_path.clone(),
                }
            } else {
                CgroupError::Io {
                    path: procs_path.clone(),
                    source,
                }
            }
        })?;

    // Linux cgroupfs (`kernfs`) parses each `write(2)` independently; emitting
    // `{pid}\n` in a single `write_all` avoids a trailing `"\n"` write failing
    // with `EINVAL`.
    let payload = format!("{pid}\n");
    file.write_all(payload.as_bytes())
        .map_err(|source| CgroupError::Io {
            path: procs_path,
            source,
        })
}

/// Read and parse newline-delimited PIDs from `dir/cgroup.procs`.
pub fn read_cgroup_pids(dir: &Path) -> Result<Vec<u32>, CgroupError> {
    ensure_cgroup_dir(dir)?;

    let procs_path = dir.join("cgroup.procs");
    let contents = match read_bounded_cgroup_file(&procs_path) {
        Ok(raw) => raw,
        Err(CgroupError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {
            return Err(CgroupError::MissingProcsFile { path: procs_path });
        }
        Err(err) => return Err(err),
    };

    let mut pids = Vec::new();
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if !line.bytes().all(|b| b.is_ascii_digit()) {
            return Err(CgroupError::InvalidFormat {
                path: procs_path,
                detail: format!("invalid PID `{line}` in cgroup.procs"),
            });
        }
        let pid = line
            .parse::<u32>()
            .map_err(|err| CgroupError::InvalidFormat {
                path: procs_path.clone(),
                detail: format!("invalid PID `{line}` in cgroup.procs: {err}"),
            })?;
        if pid == 0 {
            return Err(CgroupError::InvalidFormat {
                path: procs_path,
                detail: "cgroup.procs contains PID 0".to_string(),
            });
        }
        pids.push(pid);
    }

    Ok(pids)
}
