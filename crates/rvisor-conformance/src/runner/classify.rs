use std::collections::BTreeMap;
use std::time::Instant;

use crate::catalog::{Category, Tier};
use crate::gtest::{ParsedGtestOutput, SubtestResult, SubtestStatus};
use crate::json::JsonValue;

use super::ExecOutcome;
use super::discover::DiscoveredBinary;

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

pub(super) fn classify_binary_status(
    exec: &ExecOutcome,
    parsed: &ParsedGtestOutput,
) -> BinaryStatus {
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

pub(super) fn build_diagnostics(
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

pub(super) fn error_result(bin: &DiscoveredBinary, start: Instant, msg: String) -> BinaryRunResult {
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
