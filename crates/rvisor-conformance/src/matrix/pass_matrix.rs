use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::gtest::SubtestStatus;
use crate::json::{self, JsonValue};
use crate::runner::{BinaryRunResult, BinaryStatus};

use super::host::HostMetadata;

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
