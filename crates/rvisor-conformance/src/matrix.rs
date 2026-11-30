#![forbid(unsafe_code)]

//! Pass matrix serialization (JSON & Markdown) and baseline regression diffing.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::catalog::Tier;
use crate::gtest::SubtestStatus;
use crate::json::{self, JsonValue};
use crate::runner::{BinaryRunResult, BinaryStatus};

/// Host environment metadata captured alongside a conformance pass matrix.
///
/// Intentionally omits any hostname to preserve public-repository hygiene.
#[derive(Clone, Debug)]
pub struct HostMetadata {
    pub os: String,
    pub arch: String,
    pub kernel: String,
    pub cpu_threads: usize,
    pub runner: String,
    pub runner_version: Option<String>,
    pub runner_platform: Option<String>,
    pub unix_timestamp_secs: u64,
}

impl HostMetadata {
    pub fn detect(runner: &str) -> Self {
        Self::detect_with_details(runner, None, None)
    }

    pub fn detect_with_details(
        runner: &str,
        runner_version: Option<String>,
        runner_platform: Option<String>,
    ) -> Self {
        let kernel = fs::read_to_string("/proc/sys/kernel/osrelease")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "unknown".to_string());
        let cpu_threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        let unix_timestamp_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Self {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            kernel,
            cpu_threads,
            runner: runner.to_string(),
            runner_version,
            runner_platform,
            unix_timestamp_secs,
        }
    }

    pub fn to_json(&self) -> JsonValue {
        let mut m = BTreeMap::new();
        m.insert("os".into(), JsonValue::Str(self.os.clone()));
        m.insert("arch".into(), JsonValue::Str(self.arch.clone()));
        m.insert("kernel".into(), JsonValue::Str(self.kernel.clone()));
        m.insert(
            "cpu_threads".into(),
            JsonValue::Int(self.cpu_threads as i64),
        );
        m.insert("runner".into(), JsonValue::Str(self.runner.clone()));
        if let Some(ver) = &self.runner_version {
            m.insert("runner_version".into(), JsonValue::Str(ver.clone()));
        }
        if let Some(plat) = &self.runner_platform {
            m.insert("runner_platform".into(), JsonValue::Str(plat.clone()));
        }
        m.insert(
            "unix_timestamp_secs".into(),
            JsonValue::Int(self.unix_timestamp_secs as i64),
        );
        JsonValue::Object(m)
    }

    pub fn from_json(v: &JsonValue) -> Self {
        Self {
            os: v
                .get("os")
                .and_then(JsonValue::as_str)
                .unwrap_or("unknown")
                .to_string(),
            arch: v
                .get("arch")
                .and_then(JsonValue::as_str)
                .unwrap_or("unknown")
                .to_string(),
            kernel: v
                .get("kernel")
                .and_then(JsonValue::as_str)
                .unwrap_or("unknown")
                .to_string(),
            cpu_threads: v
                .get("cpu_threads")
                .and_then(JsonValue::as_u64)
                .unwrap_or(1) as usize,
            runner: v
                .get("runner")
                .and_then(JsonValue::as_str)
                .unwrap_or("unknown")
                .to_string(),
            runner_version: v
                .get("runner_version")
                .and_then(JsonValue::as_str)
                .map(ToOwned::to_owned),
            runner_platform: v
                .get("runner_platform")
                .and_then(JsonValue::as_str)
                .map(ToOwned::to_owned),
            unix_timestamp_secs: v
                .get("unix_timestamp_secs")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
        }
    }
}

/// Aggregated summary counters for a [`PassMatrix`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MatrixSummary {
    pub binaries_total: usize,
    pub binaries_passed: usize,
    pub binaries_failed: usize,
    pub binaries_skipped: usize,
    pub binaries_crashed: usize,
    pub binaries_timed_out: usize,
    pub binaries_error: usize,
    pub subtests_total: usize,
    pub subtests_passed: usize,
    pub subtests_failed: usize,
    pub subtests_skipped: usize,
    pub subtests_crashed: usize,
    pub subtests_not_run: usize,
}

impl MatrixSummary {
    pub fn from_results(results: &[BinaryRunResult]) -> Self {
        let mut s = Self {
            binaries_total: results.len(),
            ..Self::default()
        };
        for r in results {
            match r.status {
                BinaryStatus::Passed => s.binaries_passed += 1,
                BinaryStatus::Failed => s.binaries_failed += 1,
                BinaryStatus::Skipped => s.binaries_skipped += 1,
                BinaryStatus::Crashed => s.binaries_crashed += 1,
                BinaryStatus::TimedOut => s.binaries_timed_out += 1,
                BinaryStatus::Error => s.binaries_error += 1,
            }
            s.subtests_total += r.total_subtests();
            s.subtests_passed += r.passed;
            s.subtests_failed += r.failed;
            s.subtests_skipped += r.skipped;
            s.subtests_crashed += r.crashed;
            s.subtests_not_run += r.not_run;
        }
        s
    }

    pub fn to_json(&self) -> JsonValue {
        let mut m = BTreeMap::new();
        m.insert(
            "binaries_total".into(),
            JsonValue::Int(self.binaries_total as i64),
        );
        m.insert(
            "binaries_passed".into(),
            JsonValue::Int(self.binaries_passed as i64),
        );
        m.insert(
            "binaries_failed".into(),
            JsonValue::Int(self.binaries_failed as i64),
        );
        m.insert(
            "binaries_skipped".into(),
            JsonValue::Int(self.binaries_skipped as i64),
        );
        m.insert(
            "binaries_crashed".into(),
            JsonValue::Int(self.binaries_crashed as i64),
        );
        m.insert(
            "binaries_timed_out".into(),
            JsonValue::Int(self.binaries_timed_out as i64),
        );
        m.insert(
            "binaries_error".into(),
            JsonValue::Int(self.binaries_error as i64),
        );
        m.insert(
            "subtests_total".into(),
            JsonValue::Int(self.subtests_total as i64),
        );
        m.insert(
            "subtests_passed".into(),
            JsonValue::Int(self.subtests_passed as i64),
        );
        m.insert(
            "subtests_failed".into(),
            JsonValue::Int(self.subtests_failed as i64),
        );
        m.insert(
            "subtests_skipped".into(),
            JsonValue::Int(self.subtests_skipped as i64),
        );
        m.insert(
            "subtests_crashed".into(),
            JsonValue::Int(self.subtests_crashed as i64),
        );
        m.insert(
            "subtests_not_run".into(),
            JsonValue::Int(self.subtests_not_run as i64),
        );
        JsonValue::Object(m)
    }
}

/// Complete conformance run pass matrix.
#[derive(Clone, Debug)]
pub struct PassMatrix {
    pub schema_version: u32,
    pub binary_version: String,
    pub host: HostMetadata,
    pub wall_elapsed_ms: u64,
    pub summary: MatrixSummary,
    pub results: Vec<BinaryRunResult>,
}

impl PassMatrix {
    pub fn new(host: HostMetadata, wall_elapsed_ms: u64, results: Vec<BinaryRunResult>) -> Self {
        let summary = MatrixSummary::from_results(&results);
        Self {
            schema_version: 1,
            binary_version: crate::BINARY_VERSION_TAG.to_owned(),
            host,
            wall_elapsed_ms,
            summary,
            results,
        }
    }

    pub fn to_json(&self) -> JsonValue {
        let mut root = BTreeMap::new();
        root.insert(
            "schema_version".into(),
            JsonValue::Int(self.schema_version as i64),
        );
        root.insert(
            "binary_version".into(),
            JsonValue::Str(self.binary_version.clone()),
        );
        root.insert("host".into(), self.host.to_json());
        root.insert(
            "wall_elapsed_ms".into(),
            JsonValue::Int(self.wall_elapsed_ms as i64),
        );
        root.insert("summary".into(), self.summary.to_json());
        root.insert(
            "results".into(),
            JsonValue::Array(self.results.iter().map(BinaryRunResult::to_json).collect()),
        );
        JsonValue::Object(root)
    }

    pub fn from_json(root: &JsonValue) -> Result<Self, String> {
        let schema_version = root
            .get("schema_version")
            .and_then(JsonValue::as_u64)
            .unwrap_or(1) as u32;
        let binary_version = root
            .get("binary_version")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_string();
        let host = root
            .get("host")
            .map(HostMetadata::from_json)
            .unwrap_or_else(|| HostMetadata::detect("unknown"));
        let wall_elapsed_ms = root
            .get("wall_elapsed_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        let results_arr = root
            .get("results")
            .and_then(JsonValue::as_array)
            .ok_or("missing `results` array in pass matrix JSON")?;
        let results = results_arr
            .iter()
            .map(BinaryRunResult::from_json)
            .collect::<Result<Vec<_>, _>>()?;
        let summary = MatrixSummary::from_results(&results);
        Ok(Self {
            schema_version,
            binary_version,
            host,
            wall_elapsed_ms,
            summary,
            results,
        })
    }

    pub fn from_json_str(text: &str) -> Result<Self, String> {
        let root = json::parse(text).map_err(|e| e.to_string())?;
        Self::from_json(&root)
    }

    pub fn load_json(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path)
            .map_err(|e| format!("failed to read matrix {}: {e}", path.display()))?;
        Self::from_json_str(&text)
    }

    pub fn save_json(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create dir {}: {e}", parent.display()))?;
        }
        fs::write(path, self.to_json().to_json_pretty())
            .map_err(|e| format!("write {}: {e}", path.display()))
    }

    pub fn save_markdown(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create dir {}: {e}", parent.display()))?;
        }
        fs::write(path, self.to_markdown()).map_err(|e| format!("write {}: {e}", path.display()))
    }

    /// Render a human-readable GitHub-Flavored Markdown pass matrix.
    pub fn to_markdown(&self) -> String {
        let mut md = String::new();
        md.push_str("# Conformance Pass Matrix\n\n");
        md.push_str(&format!("- **Runner:** `{}`", self.host.runner));
        if let Some(plat) = &self.host.runner_platform {
            md.push_str(&format!(" (`platform={plat}`)"));
        }
        if let Some(ver) = &self.host.runner_version {
            md.push_str(&format!(" — `{ver}`"));
        }
        md.push('\n');
        md.push_str(&format!(
            "- **Binary version:** `{}`\n\
             - **Host:** `{}` `{}` (kernel `{}`), {} CPU threads\n\
             - **Wall time:** {:.2}s\n\n",
            self.binary_version,
            self.host.os,
            self.host.arch,
            self.host.kernel,
            self.host.cpu_threads,
            self.wall_elapsed_ms as f64 / 1000.0,
        ));

        let s = &self.summary;
        md.push_str("## Summary\n\n");
        md.push_str(
            "| Metric | Total | Passed | Failed | Skipped | Crashed | Timed Out | Error | Not Run |\n",
        );
        md.push_str("|---|---:|---:|---:|---:|---:|---:|---:|---:|\n");
        md.push_str(&format!(
            "| Binaries | {} | {} | {} | {} | {} | {} | {} | - |\n",
            s.binaries_total,
            s.binaries_passed,
            s.binaries_failed,
            s.binaries_skipped,
            s.binaries_crashed,
            s.binaries_timed_out,
            s.binaries_error
        ));
        md.push_str(&format!(
            "| Subtests | {} | {} | {} | {} | {} | - | - | {} |\n\n",
            s.subtests_total,
            s.subtests_passed,
            s.subtests_failed,
            s.subtests_skipped,
            s.subtests_crashed,
            s.subtests_not_run
        ));

        // Tier breakdown table if tier metadata is present.
        if self.results.iter().any(|r| r.tier.is_some()) {
            md.push_str("## Breakdown by Tier\n\n");
            md.push_str("| Tier | Binaries | Passed | Failed | Skipped | Crashed | Timed Out | Subtests Passed / Total |\n");
            md.push_str("|---|---:|---:|---:|---:|---:|---:|---:|\n");
            for tier in Tier::ALL {
                let slice: Vec<&BinaryRunResult> = self
                    .results
                    .iter()
                    .filter(|r| r.tier == Some(tier))
                    .collect();
                if slice.is_empty() {
                    continue;
                }
                let bp = slice
                    .iter()
                    .filter(|r| r.status == BinaryStatus::Passed)
                    .count();
                let bf = slice
                    .iter()
                    .filter(|r| r.status == BinaryStatus::Failed)
                    .count();
                let bs = slice
                    .iter()
                    .filter(|r| r.status == BinaryStatus::Skipped)
                    .count();
                let bc = slice
                    .iter()
                    .filter(|r| r.status == BinaryStatus::Crashed)
                    .count();
                let bt = slice
                    .iter()
                    .filter(|r| r.status == BinaryStatus::TimedOut)
                    .count();
                let sp: usize = slice.iter().map(|r| r.passed).sum();
                let st: usize = slice.iter().map(|r| r.total_subtests()).sum();
                md.push_str(&format!(
                    "| `{}` | {} | {} | {} | {} | {} | {} | {} / {} |\n",
                    tier.as_str(),
                    slice.len(),
                    bp,
                    bf,
                    bs,
                    bc,
                    bt,
                    sp,
                    st
                ));
            }
            md.push('\n');
        }

        md.push_str("## Per-Binary Results\n\n");
        md.push_str(
            "| Binary | Tier | Status | Pass | Fail | Skip | Crash | Not Run | Duration (ms) | Notes |\n",
        );
        md.push_str("|---|---|---|---:|---:|---:|---:|---:|---:|---|\n");
        for r in &self.results {
            let tier_s = r.tier.map_or("-", Tier::as_str);
            let note = r
                .diagnostics
                .as_deref()
                .unwrap_or("")
                .replace('|', "\\|")
                .replace('\n', " ");
            md.push_str(&format!(
                "| `{}` | `{}` | `{}` | {} | {} | {} | {} | {} | {} | {} |\n",
                r.name,
                tier_s,
                r.status.as_str(),
                r.passed,
                r.failed,
                r.skipped,
                r.crashed,
                r.not_run,
                r.duration_ms,
                note
            ));
        }

        md
    }
}

/// Regression and improvement diff between a baseline [`PassMatrix`] and a new one.
#[derive(Clone, Debug, Default)]
pub struct MatrixDiff {
    pub binary_regressions: Vec<(String, BinaryStatus, BinaryStatus)>,
    pub binary_fixes: Vec<(String, BinaryStatus, BinaryStatus)>,
    pub subtest_regressions: Vec<(String, String, SubtestStatus, SubtestStatus)>,
    pub subtest_fixes: Vec<(String, String, SubtestStatus, SubtestStatus)>,
    pub added_binaries: Vec<String>,
    pub removed_binaries: Vec<String>,
    pub delta_binaries_passed: isize,
    pub delta_subtests_passed: isize,
}

impl MatrixDiff {
    pub fn compare(baseline: &PassMatrix, current: &PassMatrix) -> Self {
        let base_map: BTreeMap<&str, &BinaryRunResult> = baseline
            .results
            .iter()
            .map(|r| (r.name.as_str(), r))
            .collect();
        let curr_map: BTreeMap<&str, &BinaryRunResult> = current
            .results
            .iter()
            .map(|r| (r.name.as_str(), r))
            .collect();

        let mut diff = Self {
            delta_binaries_passed: current.summary.binaries_passed as isize
                - baseline.summary.binaries_passed as isize,
            delta_subtests_passed: current.summary.subtests_passed as isize
                - baseline.summary.subtests_passed as isize,
            ..Self::default()
        };

        for (name, curr) in &curr_map {
            let Some(base) = base_map.get(name) else {
                diff.added_binaries.push((*name).to_string());
                continue;
            };
            if base.status != curr.status {
                if is_binary_regression(base.status, curr.status) {
                    diff.binary_regressions
                        .push(((*name).to_string(), base.status, curr.status));
                } else if is_binary_fix(base.status, curr.status) {
                    diff.binary_fixes
                        .push(((*name).to_string(), base.status, curr.status));
                }
            }

            let base_sub: BTreeMap<&str, SubtestStatus> = base
                .subtests
                .iter()
                .map(|s| (s.full_name.as_str(), s.status))
                .collect();
            for st in &curr.subtests {
                if let Some(&old) = base_sub.get(st.full_name.as_str())
                    && old != st.status
                {
                    if old == SubtestStatus::Passed
                        && matches!(
                            st.status,
                            SubtestStatus::Failed
                                | SubtestStatus::Crashed
                                | SubtestStatus::TimedOut
                                | SubtestStatus::NotRun
                        )
                    {
                        diff.subtest_regressions.push((
                            (*name).to_string(),
                            st.full_name.clone(),
                            old,
                            st.status,
                        ));
                    } else if matches!(
                        old,
                        SubtestStatus::Failed
                            | SubtestStatus::Crashed
                            | SubtestStatus::TimedOut
                            | SubtestStatus::NotRun
                    ) && st.status == SubtestStatus::Passed
                    {
                        diff.subtest_fixes.push((
                            (*name).to_string(),
                            st.full_name.clone(),
                            old,
                            st.status,
                        ));
                    }
                }
            }
        }

        for name in base_map.keys() {
            if !curr_map.contains_key(name) {
                diff.removed_binaries.push((*name).to_string());
            }
        }

        diff
    }

    pub fn has_regressions(&self) -> bool {
        !self.binary_regressions.is_empty() || !self.subtest_regressions.is_empty()
    }

    pub fn format_text(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "Comparison vs baseline: binaries_passed delta={:+}, subtests_passed delta={:+}\n",
            self.delta_binaries_passed, self.delta_subtests_passed
        ));
        out.push_str(&format!(
            "  Binary regressions:  {}\n  Binary fixes:        {}\n  Subtest regressions: {}\n  Subtest fixes:       {}\n  Added binaries:      {}\n  Removed binaries:    {}\n",
            self.binary_regressions.len(),
            self.binary_fixes.len(),
            self.subtest_regressions.len(),
            self.subtest_fixes.len(),
            self.added_binaries.len(),
            self.removed_binaries.len()
        ));
        if !self.binary_regressions.is_empty() {
            out.push_str("\nBinary regressions:\n");
            for (name, old, new) in &self.binary_regressions {
                out.push_str(&format!(
                    "  - {name}: {} -> {}\n",
                    old.as_str(),
                    new.as_str()
                ));
            }
        }
        if !self.subtest_regressions.is_empty() {
            out.push_str("\nSubtest regressions:\n");
            for (bin, sub, old, new) in self.subtest_regressions.iter().take(50) {
                out.push_str(&format!(
                    "  - {bin}::{sub}: {} -> {}\n",
                    old.as_str(),
                    new.as_str()
                ));
            }
            if self.subtest_regressions.len() > 50 {
                out.push_str(&format!(
                    "  ... and {} more subtest regressions\n",
                    self.subtest_regressions.len() - 50
                ));
            }
        }
        if !self.binary_fixes.is_empty() {
            out.push_str("\nBinary fixes:\n");
            for (name, old, new) in &self.binary_fixes {
                out.push_str(&format!(
                    "  + {name}: {} -> {}\n",
                    old.as_str(),
                    new.as_str()
                ));
            }
        }
        if !self.subtest_fixes.is_empty() {
            out.push_str("\nSubtest fixes:\n");
            for (bin, sub, old, new) in self.subtest_fixes.iter().take(50) {
                out.push_str(&format!(
                    "  + {bin}::{sub}: {} -> {}\n",
                    old.as_str(),
                    new.as_str()
                ));
            }
            if self.subtest_fixes.len() > 50 {
                out.push_str(&format!(
                    "  ... and {} more subtest fixes\n",
                    self.subtest_fixes.len() - 50
                ));
            }
        }
        out
    }
}

fn is_binary_regression(old: BinaryStatus, new: BinaryStatus) -> bool {
    matches!(old, BinaryStatus::Passed | BinaryStatus::Skipped)
        && matches!(
            new,
            BinaryStatus::Failed
                | BinaryStatus::Crashed
                | BinaryStatus::TimedOut
                | BinaryStatus::Error
        )
}

fn is_binary_fix(old: BinaryStatus, new: BinaryStatus) -> bool {
    matches!(
        old,
        BinaryStatus::Failed | BinaryStatus::Crashed | BinaryStatus::TimedOut | BinaryStatus::Error
    ) && new == BinaryStatus::Passed
}

/// One column in a three-way (`native` | `runsc` | `rvisor`) conformance scoreboard.
///
/// Per `AGENTS.md` (Benchmarks / gVisor comparison rule), any runner that cannot be
/// measured on the host or was not executed stays empty with an explicit reason and
/// is never filled from another host.
#[derive(Clone, Debug)]
pub enum RunnerColumn {
    Measured(Box<PassMatrix>),
    Unavailable { reason: String },
}

impl RunnerColumn {
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self::Unavailable {
            reason: reason.into(),
        }
    }

    pub fn matrix(&self) -> Option<&PassMatrix> {
        match self {
            Self::Measured(m) => Some(m),
            Self::Unavailable { .. } => None,
        }
    }

    pub fn unavailable_reason(&self) -> Option<&str> {
        match self {
            Self::Measured(_) => None,
            Self::Unavailable { reason } => Some(reason.as_str()),
        }
    }

    fn to_json(&self) -> JsonValue {
        let mut obj = BTreeMap::new();
        match self {
            Self::Measured(m) => {
                obj.insert("available".into(), JsonValue::Bool(true));
                obj.insert("matrix".into(), m.to_json());
            }
            Self::Unavailable { reason } => {
                obj.insert("available".into(), JsonValue::Bool(false));
                obj.insert("reason".into(), JsonValue::Str(reason.clone()));
            }
        }
        JsonValue::Object(obj)
    }

    pub fn from_json(v: &JsonValue) -> Result<Self, String> {
        let available = v
            .get("available")
            .and_then(JsonValue::as_bool)
            .ok_or("missing `available` boolean in runner column JSON")?;
        if available {
            let matrix_val = v
                .get("matrix")
                .ok_or("missing `matrix` object in available runner column JSON")?;
            Ok(Self::Measured(Box::new(PassMatrix::from_json(matrix_val)?)))
        } else {
            let reason = v
                .get("reason")
                .and_then(JsonValue::as_str)
                .unwrap_or("unavailable")
                .to_string();
            Ok(Self::Unavailable { reason })
        }
    }
}

/// One named rvisor platform column in a multi-platform comparison matrix.
#[derive(Clone, Debug)]
pub struct RvisorPlatformColumn {
    pub platform: String,
    pub column: RunnerColumn,
}

impl RvisorPlatformColumn {
    pub fn label(&self) -> String {
        format!("rvisor ({})", self.platform)
    }

    fn to_json(&self) -> JsonValue {
        let mut obj = match self.column.to_json() {
            JsonValue::Object(m) => m,
            _ => BTreeMap::new(),
        };
        obj.insert("platform".into(), JsonValue::Str(self.platform.clone()));
        obj.insert("label".into(), JsonValue::Str(self.label()));
        JsonValue::Object(obj)
    }

    fn from_json(v: &JsonValue) -> Result<Self, String> {
        let platform = v
            .get("platform")
            .and_then(JsonValue::as_str)
            .ok_or("missing `platform` string in `rvisor_platforms` entry")?
            .to_string();
        let column = RunnerColumn::from_json(v)?;
        Ok(Self { platform, column })
    }
}

/// Multi-column (`native` | `runsc` | `rvisor` or per-platform `rvisor (<plat>)`)
/// conformance comparison scoreboard.
#[derive(Clone, Debug)]
pub struct ComparisonMatrix {
    pub binary_version: String,
    pub native: RunnerColumn,
    pub runsc: RunnerColumn,
    pub rvisor: RunnerColumn,
    /// Per-platform rvisor columns when multiple `--rvisor-platforms` were requested.
    /// Empty for legacy / single-platform 3-column matrices.
    pub rvisor_platforms: Vec<RvisorPlatformColumn>,
}

impl ComparisonMatrix {
    pub fn new(native: RunnerColumn, runsc: RunnerColumn, rvisor: RunnerColumn) -> Self {
        Self {
            binary_version: crate::BINARY_VERSION_TAG.to_owned(),
            native,
            runsc,
            rvisor,
            rvisor_platforms: Vec::new(),
        }
    }

    /// Construct a multi-platform comparison matrix. When `rvisor_platforms` has at most
    /// one entry, collapses into the legacy 3-column format for 100% backward compatibility.
    pub fn new_multi_platform(
        native: RunnerColumn,
        runsc: RunnerColumn,
        rvisor_platforms: Vec<RvisorPlatformColumn>,
    ) -> Self {
        if rvisor_platforms.len() <= 1 {
            let rvisor = rvisor_platforms
                .into_iter()
                .next()
                .map(|p| p.column)
                .unwrap_or_else(|| RunnerColumn::unavailable("not requested"));
            return Self::new(native, runsc, rvisor);
        }
        let rvisor = rvisor_platforms[0].column.clone();
        Self {
            binary_version: crate::BINARY_VERSION_TAG.to_owned(),
            native,
            runsc,
            rvisor,
            rvisor_platforms,
        }
    }

    pub fn is_multi_platform(&self) -> bool {
        !self.rvisor_platforms.is_empty()
    }

    fn all_columns(&self) -> Vec<(String, &RunnerColumn)> {
        if self.rvisor_platforms.is_empty() {
            vec![
                ("native".into(), &self.native),
                ("runsc".into(), &self.runsc),
                ("rvisor".into(), &self.rvisor),
            ]
        } else {
            let mut cols = Vec::with_capacity(2 + self.rvisor_platforms.len());
            cols.push(("native".into(), &self.native));
            cols.push(("runsc".into(), &self.runsc));
            for rp in &self.rvisor_platforms {
                cols.push((rp.label(), &rp.column));
            }
            cols
        }
    }

    /// Detect if measured columns came from different host OS/arch/kernel environments.
    pub fn host_mismatch_warnings(&self) -> Vec<String> {
        let cols = self.all_columns();
        let mut reference: Option<(String, &HostMetadata)> = None;
        let mut warnings = Vec::new();
        for (name, col) in cols {
            if let Some(m) = col.matrix() {
                if let Some((ref ref_name, ref_host)) = reference {
                    if m.host.os != ref_host.os
                        || m.host.arch != ref_host.arch
                        || m.host.kernel != ref_host.kernel
                    {
                        warnings.push(format!(
                            "host mismatch: `{name}` ({}/{} kernel `{}`) differs from `{ref_name}` ({}/{} kernel `{}`)",
                            m.host.os,
                            m.host.arch,
                            m.host.kernel,
                            ref_host.os,
                            ref_host.arch,
                            ref_host.kernel
                        ));
                    }
                } else {
                    reference = Some((name, &m.host));
                }
            }
        }
        warnings
    }

    pub fn to_json(&self) -> JsonValue {
        let mut runners = BTreeMap::new();
        runners.insert("native".into(), self.native.to_json());
        runners.insert("runsc".into(), self.runsc.to_json());
        runners.insert("rvisor".into(), self.rvisor.to_json());

        let warnings = self.host_mismatch_warnings();
        let mut root = BTreeMap::new();
        root.insert("schema_version".into(), JsonValue::Int(1));
        root.insert(
            "binary_version".into(),
            JsonValue::Str(self.binary_version.clone()),
        );
        root.insert("runners".into(), JsonValue::Object(runners));
        if !self.rvisor_platforms.is_empty() {
            root.insert(
                "rvisor_platforms".into(),
                JsonValue::Array(
                    self.rvisor_platforms
                        .iter()
                        .map(RvisorPlatformColumn::to_json)
                        .collect(),
                ),
            );
        }
        if !warnings.is_empty() {
            root.insert(
                "host_mismatch_warnings".into(),
                JsonValue::Array(warnings.into_iter().map(JsonValue::Str).collect()),
            );
        }
        JsonValue::Object(root)
    }

    pub fn from_json(root: &JsonValue) -> Result<Self, String> {
        let binary_version = root
            .get("binary_version")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_string();
        let runners = root
            .get("runners")
            .ok_or("missing `runners` object in comparison matrix JSON")?;
        let native = runners
            .get("native")
            .map(RunnerColumn::from_json)
            .transpose()?
            .unwrap_or_else(|| RunnerColumn::unavailable("not present"));
        let runsc = runners
            .get("runsc")
            .map(RunnerColumn::from_json)
            .transpose()?
            .unwrap_or_else(|| RunnerColumn::unavailable("not present"));
        let rvisor = runners
            .get("rvisor")
            .map(RunnerColumn::from_json)
            .transpose()?
            .unwrap_or_else(|| RunnerColumn::unavailable("not present"));
        let rvisor_platforms = match root.get("rvisor_platforms") {
            Some(val) => {
                let arr = val
                    .as_array()
                    .ok_or("`rvisor_platforms` in comparison matrix JSON must be an array")?;
                arr.iter()
                    .map(RvisorPlatformColumn::from_json)
                    .collect::<Result<Vec<_>, _>>()?
            }
            None => Vec::new(),
        };
        Ok(Self {
            binary_version,
            native,
            runsc,
            rvisor,
            rvisor_platforms,
        })
    }

    pub fn from_json_str(text: &str) -> Result<Self, String> {
        let root = json::parse(text).map_err(|e| e.to_string())?;
        Self::from_json(&root)
    }

    pub fn load_json(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path)
            .map_err(|e| format!("failed to read comparison matrix {}: {e}", path.display()))?;
        Self::from_json_str(&text)
    }

    pub fn save_json(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create dir {}: {e}", parent.display()))?;
        }
        fs::write(path, self.to_json().to_json_pretty())
            .map_err(|e| format!("write {}: {e}", path.display()))
    }

    pub fn save_markdown(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create dir {}: {e}", parent.display()))?;
        }
        fs::write(path, self.to_markdown()).map_err(|e| format!("write {}: {e}", path.display()))
    }

    /// Render a concise plain-text scoreboard summary for terminal output.
    pub fn format_text_summary(&self) -> String {
        let cols = self.all_columns();
        let header_labels: Vec<&str> = cols.iter().map(|(l, _)| l.as_str()).collect();
        let mut out = String::new();
        if self.is_multi_platform() {
            out.push_str(&format!(
                "Conformance Multi-Platform Pass Rate ({}) [binary_version={}]:\n",
                header_labels.join(" | "),
                self.binary_version
            ));
        } else {
            out.push_str(&format!(
                "Conformance 3-Column Pass Rate (native | runsc | rvisor) [binary_version={}]:\n",
                self.binary_version
            ));
        }
        let width = header_labels
            .iter()
            .map(|l| l.len())
            .max()
            .unwrap_or(7)
            .max(7);
        for (name, col) in &cols {
            match col {
                RunnerColumn::Measured(m) => {
                    let s = &m.summary;
                    let bin_pct = pct(s.binaries_passed, s.binaries_total);
                    let sub_pct = pct(s.subtests_passed, s.subtests_total);
                    let extra = format_runner_details(&m.host);
                    out.push_str(&format!(
                        "  {name:<width$} binaries={}/{} ({bin_pct}) | subtests={}/{} ({sub_pct}), not_run={} | wall={:.2}s{}\n",
                        s.binaries_passed,
                        s.binaries_total,
                        s.subtests_passed,
                        s.subtests_total,
                        s.subtests_not_run,
                        m.wall_elapsed_ms as f64 / 1000.0,
                        if extra.is_empty() {
                            String::new()
                        } else {
                            format!(" [{extra}]")
                        }
                    ));
                }
                RunnerColumn::Unavailable { reason } => {
                    out.push_str(&format!("  {name:<width$} (empty: {reason})\n"));
                }
            }
        }
        if let Some(native) = self.native.matrix() {
            let base = passed_cases(native);
            for (name, col) in cols.iter().skip(1) {
                if let Some(m) = col.matrix() {
                    let also = passed_cases(m).intersection(&base).count();
                    out.push_str(&format!(
                        "  {name:<width$} passes {also}/{} ({}) of the subtests that pass natively\n",
                        base.len(),
                        pct(also, base.len())
                    ));
                }
            }
        }
        for w in self.host_mismatch_warnings() {
            out.push_str(&format!("  WARNING: {w}\n"));
        }
        out
    }

    /// Render a GitHub-Flavored Markdown comparison pass-rate table.
    pub fn to_markdown(&self) -> String {
        let cols = self.all_columns();
        let mut md = String::new();
        let title_cols: Vec<String> = cols.iter().map(|(l, _)| format!("`{l}`")).collect();
        md.push_str(&format!(
            "# Conformance Pass Matrix ({})\n\n",
            title_cols.join(" | ")
        ));
        md.push_str(&format!(
            "- **Binary version:** `{}`\n",
            self.binary_version
        ));

        if let Some(host) = cols
            .iter()
            .find_map(|(_, col)| col.matrix())
            .map(|m| &m.host)
        {
            md.push_str(&format!(
                "- **Host:** `{}` `{}` (kernel `{}`), {} CPU threads\n",
                host.os, host.arch, host.kernel, host.cpu_threads
            ));
        }

        let describe_col = |label: &str, col: &RunnerColumn| -> String {
            match col {
                RunnerColumn::Measured(m) => {
                    let details = format_runner_details(&m.host);
                    if details.is_empty() {
                        format!("- **`{label}`:** measured")
                    } else {
                        format!("- **`{label}`:** measured ({details})")
                    }
                }
                RunnerColumn::Unavailable { reason } => {
                    format!("- **`{label}`:** _empty_ — {}", escape_md(reason))
                }
            }
        };
        for (label, col) in &cols {
            md.push_str(&describe_col(label, col));
            md.push('\n');
        }
        md.push('\n');

        for w in self.host_mismatch_warnings() {
            md.push_str(&format!("> **Warning:** {}\n\n", escape_md(&w)));
        }

        let push_row = |md: &mut String, first: &str, cells: Vec<String>| {
            md.push_str("| ");
            md.push_str(first);
            for c in cells {
                md.push_str(" | ");
                md.push_str(&c);
            }
            md.push_str(" |\n");
        };
        let push_sep = |md: &mut String, count: usize| {
            md.push('|');
            for _ in 0..count {
                md.push_str("---|");
            }
            md.push('\n');
        };

        md.push_str("## Summary\n\n");
        push_row(
            &mut md,
            "Metric",
            cols.iter().map(|(l, _)| l.clone()).collect(),
        );
        push_sep(&mut md, 1 + cols.len());

        let cell = |col: &RunnerColumn, f: &dyn Fn(&PassMatrix) -> String| -> String {
            match col {
                RunnerColumn::Measured(m) => f(m),
                RunnerColumn::Unavailable { .. } => String::new(),
            }
        };
        let status_cell = |col: &RunnerColumn| -> String {
            match col {
                RunnerColumn::Measured(m) => {
                    let details = format_runner_details(&m.host);
                    if details.is_empty() {
                        "measured".to_string()
                    } else {
                        escape_md(&details)
                    }
                }
                RunnerColumn::Unavailable { reason } => format!("_({})_", escape_md(reason)),
            }
        };

        push_row(
            &mut md,
            "Runner / Status",
            cols.iter().map(|(_, c)| status_cell(c)).collect(),
        );
        push_row(
            &mut md,
            "Binaries passed",
            cols.iter()
                .map(|(_, c)| {
                    cell(c, &|m| {
                        format!(
                            "{} / {} ({})",
                            m.summary.binaries_passed,
                            m.summary.binaries_total,
                            pct(m.summary.binaries_passed, m.summary.binaries_total)
                        )
                    })
                })
                .collect(),
        );
        push_row(
            &mut md,
            "Binaries failed / crashed / timed out",
            cols.iter()
                .map(|(_, c)| {
                    cell(c, &|m| {
                        format!(
                            "{} / {} / {}",
                            m.summary.binaries_failed,
                            m.summary.binaries_crashed,
                            m.summary.binaries_timed_out
                        )
                    })
                })
                .collect(),
        );
        push_row(
            &mut md,
            "Binaries skipped / error",
            cols.iter()
                .map(|(_, c)| {
                    cell(c, &|m| {
                        format!(
                            "{} / {}",
                            m.summary.binaries_skipped, m.summary.binaries_error
                        )
                    })
                })
                .collect(),
        );
        push_row(
            &mut md,
            "Subtests passed",
            cols.iter()
                .map(|(_, c)| {
                    cell(c, &|m| {
                        format!(
                            "{} / {} ({})",
                            m.summary.subtests_passed,
                            m.summary.subtests_total,
                            pct(m.summary.subtests_passed, m.summary.subtests_total)
                        )
                    })
                })
                .collect(),
        );
        push_row(
            &mut md,
            "Subtests failed / skipped / crashed",
            cols.iter()
                .map(|(_, c)| {
                    cell(c, &|m| {
                        format!(
                            "{} / {} / {}",
                            m.summary.subtests_failed,
                            m.summary.subtests_skipped,
                            m.summary.subtests_crashed
                        )
                    })
                })
                .collect(),
        );
        push_row(
            &mut md,
            "Subtests not run",
            cols.iter()
                .map(|(_, c)| cell(c, &|m| m.summary.subtests_not_run.to_string()))
                .collect(),
        );
        if let Some(native) = self.native.matrix() {
            let base = passed_cases(native);
            let also = |m: &PassMatrix| {
                let n = passed_cases(m).intersection(&base).count();
                format!("{n} / {} ({})", base.len(), pct(n, base.len()))
            };
            let mut row = Vec::with_capacity(cols.len());
            row.push(also(native));
            for (_, c) in cols.iter().skip(1) {
                row.push(cell(c, &also));
            }
            push_row(&mut md, "Of the subtests passing natively", row);
        }
        push_row(
            &mut md,
            "Wall time",
            cols.iter()
                .map(|(_, c)| cell(c, &|m| format!("{:.2}s", m.wall_elapsed_ms as f64 / 1000.0)))
                .collect(),
        );
        md.push('\n');

        // Collect union of all binary names and tier metadata across measured columns.
        let mut all_names = BTreeSet::new();
        let mut tier_by_name: BTreeMap<String, Tier> = BTreeMap::new();
        let mut maps: Vec<BTreeMap<&str, &BinaryRunResult>> =
            (0..cols.len()).map(|_| BTreeMap::new()).collect();
        for (idx, (_, col)) in cols.iter().enumerate() {
            if let Some(m) = col.matrix() {
                for r in &m.results {
                    all_names.insert(r.name.clone());
                    if let Some(t) = r.tier {
                        tier_by_name.entry(r.name.clone()).or_insert(t);
                    }
                    maps[idx].insert(r.name.as_str(), r);
                }
            }
        }

        if !tier_by_name.is_empty() {
            md.push_str("## Breakdown by Tier\n\n");
            push_row(
                &mut md,
                "Tier",
                cols.iter().map(|(l, _)| l.clone()).collect(),
            );
            push_sep(&mut md, 1 + cols.len());
            let tier_cell = |col: &RunnerColumn, tier: Tier| -> String {
                let Some(m) = col.matrix() else {
                    return String::new();
                };
                let slice: Vec<&BinaryRunResult> =
                    m.results.iter().filter(|r| r.tier == Some(tier)).collect();
                if slice.is_empty() {
                    return String::new();
                }
                let bp = slice
                    .iter()
                    .filter(|r| r.status == BinaryStatus::Passed)
                    .count();
                let sp: usize = slice.iter().map(|r| r.passed).sum();
                let st: usize = slice.iter().map(|r| r.total_subtests()).sum();
                format!("{bp}/{} bins ({sp}/{st} sub)", slice.len())
            };
            for tier in Tier::ALL {
                if !tier_by_name.values().any(|&t| t == tier) {
                    continue;
                }
                push_row(
                    &mut md,
                    &format!("`{}`", tier.as_str()),
                    cols.iter().map(|(_, c)| tier_cell(c, tier)).collect(),
                );
            }
            md.push('\n');
        }

        if !all_names.is_empty() {
            md.push_str("## Per-Binary Comparison\n\n");
            let mut hdr = Vec::with_capacity(1 + cols.len());
            hdr.push("Tier".to_string());
            hdr.extend(cols.iter().map(|(l, _)| l.clone()));
            push_row(&mut md, "Binary", hdr);
            push_sep(&mut md, 2 + cols.len());
            for name in &all_names {
                let tier_s = tier_by_name.get(name).copied().map_or("-", Tier::as_str);
                let mut row = Vec::with_capacity(1 + cols.len());
                row.push(format!("`{tier_s}`"));
                for map in &maps {
                    row.push(match map.get(name.as_str()) {
                        Some(r) => format_binary_cell(r),
                        None => String::new(),
                    });
                }
                push_row(&mut md, &format!("`{name}`"), row);
            }
        }

        md
    }
}

/// Either a single-runner [`PassMatrix`] or a multi-column [`ComparisonMatrix`],
/// loaded transparently from JSON for `diff` and `--compare`.
#[derive(Clone, Debug)]
pub enum LoadedMatrix {
    Single(Box<PassMatrix>),
    Comparison(Box<ComparisonMatrix>),
}

impl LoadedMatrix {
    pub fn from_json_str(text: &str) -> Result<Self, String> {
        let root = json::parse(text).map_err(|e| e.to_string())?;
        if root.get("runners").is_some() {
            Ok(Self::Comparison(Box::new(ComparisonMatrix::from_json(
                &root,
            )?)))
        } else {
            Ok(Self::Single(Box::new(PassMatrix::from_json(&root)?)))
        }
    }

    pub fn load_json(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path)
            .map_err(|e| format!("failed to read matrix {}: {e}", path.display()))?;
        Self::from_json_str(&text)
    }
}

/// Regression diff across one or more matched columns (single-runner, legacy
/// 3-column comparison, or multi-platform comparison).
#[derive(Clone, Debug, Default)]
pub struct ComparisonDiff {
    pub entries: Vec<(String, MatrixDiff)>,
    pub show_headers: bool,
}

impl ComparisonDiff {
    pub fn compare(baseline: &LoadedMatrix, current: &LoadedMatrix) -> Result<Self, String> {
        match (baseline, current) {
            (LoadedMatrix::Single(b), LoadedMatrix::Single(c)) => Ok(Self {
                entries: vec![(c.host.runner.clone(), MatrixDiff::compare(b, c))],
                show_headers: false,
            }),
            (LoadedMatrix::Comparison(b), LoadedMatrix::Comparison(c)) => {
                Self::compare_comparisons(b, c)
            }
            (LoadedMatrix::Single(b), LoadedMatrix::Comparison(c)) => {
                Self::compare_single_vs_comparison(b, c)
            }
            (LoadedMatrix::Comparison(b), LoadedMatrix::Single(c)) => {
                Self::compare_comparison_vs_single(b, c)
            }
        }
    }

    fn compare_comparisons(b: &ComparisonMatrix, c: &ComparisonMatrix) -> Result<Self, String> {
        let mut entries = Vec::new();
        if b.is_multi_platform() || c.is_multi_platform() {
            let b_rvisor = named_rvisor_platforms(b);
            let c_rvisor = named_rvisor_platforms(c);
            for (plat, c_mat) in &c_rvisor {
                if let Some((_, b_mat)) = b_rvisor.iter().find(|(bp, _)| bp == plat) {
                    entries.push((
                        format!("rvisor ({plat})"),
                        MatrixDiff::compare(b_mat, c_mat),
                    ));
                }
            }
            if entries.is_empty() {
                for (name, b_col, c_col) in [
                    ("rvisor", &b.rvisor, &c.rvisor),
                    ("native", &b.native, &c.native),
                    ("runsc", &b.runsc, &c.runsc),
                ] {
                    if let (Some(bm), Some(cm)) = (b_col.matrix(), c_col.matrix()) {
                        entries.push((name.to_string(), MatrixDiff::compare(bm, cm)));
                        break;
                    }
                }
            }
        } else {
            for (name, b_col, c_col) in [
                ("rvisor", &b.rvisor, &c.rvisor),
                ("native", &b.native, &c.native),
                ("runsc", &b.runsc, &c.runsc),
            ] {
                if let (Some(bm), Some(cm)) = (b_col.matrix(), c_col.matrix()) {
                    entries.push((name.to_string(), MatrixDiff::compare(bm, cm)));
                    break;
                }
            }
        }
        if entries.is_empty() {
            return Err(
                "no matching measured runner columns to compare between baseline and current"
                    .into(),
            );
        }
        Ok(Self {
            show_headers: entries.len() > 1 || b.is_multi_platform() || c.is_multi_platform(),
            entries,
        })
    }

    fn compare_single_vs_comparison(b: &PassMatrix, c: &ComparisonMatrix) -> Result<Self, String> {
        let mut entries = Vec::new();
        if c.is_multi_platform() {
            if b.host.runner == "native"
                && let Some(cm) = c.native.matrix()
            {
                entries.push(("native".into(), MatrixDiff::compare(b, cm)));
            } else if b.host.runner == "runsc"
                && let Some(cm) = c.runsc.matrix()
            {
                entries.push(("runsc".into(), MatrixDiff::compare(b, cm)));
            } else {
                let b_plat = extract_rvisor_platform_key(&b.host);
                let matched: Vec<_> = c
                    .rvisor_platforms
                    .iter()
                    .filter(|rp| b_plat.as_deref() == Some(rp.platform.as_str()))
                    .filter_map(|rp| rp.column.matrix().map(|m| (rp.label(), m)))
                    .collect();
                if !matched.is_empty() {
                    for (label, cm) in matched {
                        entries.push((label, MatrixDiff::compare(b, cm)));
                    }
                } else {
                    for rp in &c.rvisor_platforms {
                        if let Some(cm) = rp.column.matrix() {
                            entries.push((rp.label(), MatrixDiff::compare(b, cm)));
                        }
                    }
                }
            }
        } else if let Some((name, cm)) = c
            .rvisor
            .matrix()
            .map(|m| ("rvisor", m))
            .or_else(|| c.native.matrix().map(|m| ("native", m)))
            .or_else(|| c.runsc.matrix().map(|m| ("runsc", m)))
        {
            entries.push((name.into(), MatrixDiff::compare(b, cm)));
        }
        if entries.is_empty() {
            return Err("no measured runner column available to diff against baseline".into());
        }
        Ok(Self {
            show_headers: entries.len() > 1 || c.is_multi_platform(),
            entries,
        })
    }

    fn compare_comparison_vs_single(b: &ComparisonMatrix, c: &PassMatrix) -> Result<Self, String> {
        let mut entries = Vec::new();
        if b.is_multi_platform() {
            if c.host.runner == "native"
                && let Some(bm) = b.native.matrix()
            {
                entries.push(("native".into(), MatrixDiff::compare(bm, c)));
            } else if c.host.runner == "runsc"
                && let Some(bm) = b.runsc.matrix()
            {
                entries.push(("runsc".into(), MatrixDiff::compare(bm, c)));
            } else {
                let c_plat = extract_rvisor_platform_key(&c.host);
                if let Some(rp) = b
                    .rvisor_platforms
                    .iter()
                    .find(|rp| c_plat.as_deref() == Some(rp.platform.as_str()))
                    && let Some(bm) = rp.column.matrix()
                {
                    entries.push((rp.label(), MatrixDiff::compare(bm, c)));
                } else if let Some(bm) = b.rvisor.matrix() {
                    entries.push(("rvisor".into(), MatrixDiff::compare(bm, c)));
                }
            }
        } else if let Some((name, bm)) = b
            .rvisor
            .matrix()
            .map(|m| ("rvisor", m))
            .or_else(|| b.native.matrix().map(|m| ("native", m)))
            .or_else(|| b.runsc.matrix().map(|m| ("runsc", m)))
        {
            entries.push((name.into(), MatrixDiff::compare(bm, c)));
        }
        if entries.is_empty() {
            return Err("no matching baseline runner column available to diff".into());
        }
        Ok(Self {
            show_headers: entries.len() > 1 || b.is_multi_platform(),
            entries,
        })
    }

    pub fn has_regressions(&self) -> bool {
        self.entries.iter().any(|(_, d)| d.has_regressions())
    }

    pub fn format_text(&self) -> String {
        if !self.show_headers && self.entries.len() == 1 {
            return self.entries[0].1.format_text();
        }
        let mut out = String::new();
        for (idx, (label, diff)) in self.entries.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            out.push_str(&format!("[{label}]\n"));
            out.push_str(&diff.format_text());
        }
        out
    }
}

fn named_rvisor_platforms(m: &ComparisonMatrix) -> Vec<(String, &PassMatrix)> {
    if !m.rvisor_platforms.is_empty() {
        m.rvisor_platforms
            .iter()
            .filter_map(|rp| rp.column.matrix().map(|mat| (rp.platform.clone(), mat)))
            .collect()
    } else if let Some(mat) = m.rvisor.matrix() {
        let key = extract_rvisor_platform_key(&mat.host).unwrap_or_else(|| "rvisor".into());
        vec![(key, mat)]
    } else {
        Vec::new()
    }
}

fn extract_rvisor_platform_key(host: &HostMetadata) -> Option<String> {
    let raw = host.runner_platform.as_deref()?;
    let head = raw.split(',').next()?.trim().to_ascii_lowercase();
    if head.is_empty() { None } else { Some(head) }
}

fn passed_cases(m: &PassMatrix) -> BTreeSet<(&str, &str)> {
    m.results
        .iter()
        .flat_map(|r| {
            r.subtests
                .iter()
                .filter(|s| s.status == SubtestStatus::Passed)
                .map(|s| (r.name.as_str(), s.full_name.as_str()))
        })
        .collect()
}

fn format_runner_details(host: &HostMetadata) -> String {
    let mut parts = Vec::new();
    if let Some(plat) = &host.runner_platform {
        parts.push(format!("platform={plat}"));
    }
    if let Some(ver) = &host.runner_version {
        parts.push(ver.clone());
    }
    parts.join(", ")
}

fn format_binary_cell(r: &BinaryRunResult) -> String {
    let total = r.total_subtests();
    if total == 0 {
        format!("`{}`", r.status.as_str())
    } else if r.failed > 0 || r.crashed > 0 {
        format!(
            "`{}` ({}/{}, {} fail)",
            r.status.as_str(),
            r.passed,
            total,
            r.failed + r.crashed
        )
    } else if r.skipped > 0 {
        format!(
            "`{}` ({}/{}, {} skip)",
            r.status.as_str(),
            r.passed,
            total,
            r.skipped
        )
    } else {
        format!("`{}` ({}/{})", r.status.as_str(), r.passed, total)
    }
}

fn pct(num: usize, den: usize) -> String {
    if den == 0 {
        "n/a".to_string()
    } else {
        format!("{:.1}%", (num as f64 / den as f64) * 100.0)
    }
}

fn escape_md(s: &str) -> String {
    s.replace('|', "\\|").replace('\n', " ")
}
