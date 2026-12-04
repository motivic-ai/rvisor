use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::json::{self, JsonValue};

use super::host::HostMetadata;
use super::pass_matrix::{MatrixDiff, PassMatrix};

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

    pub(super) fn all_columns(&self) -> Vec<(String, &RunnerColumn)> {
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
