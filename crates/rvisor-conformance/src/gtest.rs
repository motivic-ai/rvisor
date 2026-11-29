#![forbid(unsafe_code)]

//! GoogleTest output parser supporting `--gtest_output=json:<file>` as primary
//! source with an automatic GoogleTest stdout fallback for crashes, signals,
//! timeouts, or non-JSON runs.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::json::{self, JsonValue};

/// Per-subtest execution status.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum SubtestStatus {
    Passed,
    Failed,
    Skipped,
    Crashed,
    TimedOut,
}

impl SubtestStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::Crashed => "crashed",
            Self::TimedOut => "timed_out",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "passed" => Ok(Self::Passed),
            "failed" => Ok(Self::Failed),
            "skipped" => Ok(Self::Skipped),
            "crashed" => Ok(Self::Crashed),
            "timed_out" => Ok(Self::TimedOut),
            other => Err(format!("unknown subtest status `{other}`")),
        }
    }
}

/// Result of one individual GoogleTest subtest (`Suite.TestCase`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SubtestResult {
    pub full_name: String,
    pub status: SubtestStatus,
    pub duration_ms: u64,
    pub message: Option<String>,
}

impl SubtestResult {
    pub fn to_json(&self) -> JsonValue {
        let mut obj = BTreeMap::new();
        obj.insert("name".into(), JsonValue::Str(self.full_name.clone()));
        obj.insert("status".into(), JsonValue::Str(self.status.as_str().into()));
        obj.insert(
            "duration_ms".into(),
            JsonValue::Int(self.duration_ms as i64),
        );
        if let Some(msg) = &self.message {
            obj.insert("message".into(), JsonValue::Str(msg.clone()));
        }
        JsonValue::Object(obj)
    }

    pub fn from_json(v: &JsonValue) -> Result<Self, String> {
        let full_name = v
            .get("name")
            .and_then(JsonValue::as_str)
            .ok_or("missing subtest `name`")?
            .to_string();
        let status_str = v
            .get("status")
            .and_then(JsonValue::as_str)
            .ok_or("missing subtest `status`")?;
        let status = SubtestStatus::parse(status_str)?;
        let duration_ms = v
            .get("duration_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        let message = v
            .get("message")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        Ok(Self {
            full_name,
            status,
            duration_ms,
            message,
        })
    }
}

/// Parsed subtest summary from either GoogleTest JSON or stdout.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ParsedGtestOutput {
    pub source: &'static str,
    pub subtests: Vec<SubtestResult>,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub crashed: usize,
    pub timed_out: usize,
}

impl ParsedGtestOutput {
    pub fn from_subtests(source: &'static str, subtests: Vec<SubtestResult>) -> Self {
        let mut out = Self {
            source,
            subtests,
            ..Self::default()
        };
        for st in &out.subtests {
            match st.status {
                SubtestStatus::Passed => out.passed += 1,
                SubtestStatus::Failed => out.failed += 1,
                SubtestStatus::Skipped => out.skipped += 1,
                SubtestStatus::Crashed => out.crashed += 1,
                SubtestStatus::TimedOut => out.timed_out += 1,
            }
        }
        out
    }

    pub fn total(&self) -> usize {
        self.subtests.len()
    }
}

/// Parse GoogleTest output preferring `json_path` if present and valid, falling
/// back to parsing `stdout`.
pub fn parse_gtest_results(
    json_path: Option<&Path>,
    stdout: &str,
    timed_out: bool,
    signal: Option<i32>,
) -> ParsedGtestOutput {
    if let Some(path) = json_path
        && let Ok(text) = fs::read_to_string(path)
        && !text.trim().is_empty()
        && let Ok(parsed) = parse_gtest_json(&text)
    {
        return parsed;
    }
    parse_gtest_stdout(stdout, timed_out, signal)
}

/// Parse GoogleTest `--gtest_output=json:<file>` content.
pub fn parse_gtest_json(text: &str) -> Result<ParsedGtestOutput, String> {
    let root = json::parse(text).map_err(|e| e.to_string())?;
    let suites = root
        .get("testsuites")
        .and_then(JsonValue::as_array)
        .ok_or("missing `testsuites` array in GoogleTest JSON")?;

    let mut subtests = Vec::new();
    for suite in suites {
        let suite_name = suite
            .get("name")
            .and_then(JsonValue::as_str)
            .unwrap_or("UnknownSuite");
        let Some(cases) = suite.get("testsuite").and_then(JsonValue::as_array) else {
            continue;
        };
        for case in cases {
            let case_name = case
                .get("name")
                .and_then(JsonValue::as_str)
                .unwrap_or("UnknownTest");
            let full_name = format!("{suite_name}.{case_name}");
            let status_field = case.get("status").and_then(JsonValue::as_str).unwrap_or("");
            let result_field = case.get("result").and_then(JsonValue::as_str).unwrap_or("");
            let failures = case.get("failures").and_then(JsonValue::as_array);
            let duration_ms = case
                .get("time")
                .and_then(JsonValue::as_str)
                .map(parse_gtest_seconds_str)
                .unwrap_or(0);

            let (status, message) = if let Some(fail_arr) = failures
                && !fail_arr.is_empty()
            {
                let msg = fail_arr
                    .iter()
                    .filter_map(|f| f.get("failure").and_then(JsonValue::as_str))
                    .collect::<Vec<_>>()
                    .join("\n");
                (SubtestStatus::Failed, Some(truncate_msg(&msg, 512)))
            } else if result_field == "SKIPPED" || status_field == "NOTRUN" {
                let msg = case
                    .get("skipped")
                    .and_then(JsonValue::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(|s| s.get("message"))
                    .and_then(JsonValue::as_str)
                    .map(|m| truncate_msg(m, 256));
                (SubtestStatus::Skipped, msg)
            } else if result_field == "SUPPRESSED" {
                (SubtestStatus::Skipped, None)
            } else {
                (SubtestStatus::Passed, None)
            };

            subtests.push(SubtestResult {
                full_name,
                status,
                duration_ms,
                message,
            });
        }
    }

    Ok(ParsedGtestOutput::from_subtests("gtest_json", subtests))
}

/// Parse GoogleTest standard output lines (`[ RUN ]`, `[ OK ]`, `[ FAILED ]`, `[ SKIPPED ]`).
pub fn parse_gtest_stdout(stdout: &str, timed_out: bool, signal: Option<i32>) -> ParsedGtestOutput {
    let mut subtests = Vec::new();
    let mut current_running: Option<String> = None;
    let mut failure_buf: Vec<String> = Vec::new();

    for raw_line in stdout.lines() {
        let line = raw_line.trim_end();
        if let Some(rest) = line.strip_prefix("[ RUN      ] ") {
            if let Some(prev) = current_running.take() {
                // Previous test never printed a completion line (crash/exit mid-test).
                subtests.push(SubtestResult {
                    full_name: prev,
                    status: SubtestStatus::Crashed,
                    duration_ms: 0,
                    message: Some("did not finish before next test started".into()),
                });
            }
            current_running = Some(rest.trim().to_string());
            failure_buf.clear();
        } else if let Some(rest) = line.strip_prefix("[       OK ] ") {
            let (name, ms) = split_name_and_ms(rest);
            current_running = None;
            failure_buf.clear();
            subtests.push(SubtestResult {
                full_name: name,
                status: SubtestStatus::Passed,
                duration_ms: ms,
                message: None,
            });
        } else if let Some(rest) = line.strip_prefix("[  SKIPPED ] ") {
            // Skip GoogleTest summary lines like "[  SKIPPED ] 6 tests, listed below:"
            // and trailing listed names that already appeared when the test finished.
            let trimmed = rest.trim();
            if trimmed.contains(" test,")
                || trimmed.contains(" tests,")
                || trimmed.ends_with("listed below:")
            {
                continue;
            }
            let (name, ms) = split_name_and_ms(trimmed);
            if current_running.as_deref() == Some(name.as_str()) || rest.contains(" ms)") {
                current_running = None;
                let msg = if failure_buf.is_empty() {
                    None
                } else {
                    Some(truncate_msg(&failure_buf.join("\n"), 256))
                };
                failure_buf.clear();
                subtests.push(SubtestResult {
                    full_name: name,
                    status: SubtestStatus::Skipped,
                    duration_ms: ms,
                    message: msg,
                });
            }
        } else if let Some(rest) = line.strip_prefix("[  FAILED  ] ") {
            // Skip GoogleTest summary lines like "[  FAILED  ] 1 test, listed below:"
            // and trailing listed names that already appeared when the test finished.
            let trimmed = rest.trim();
            if trimmed.contains(" test,")
                || trimmed.contains(" tests,")
                || trimmed.ends_with("listed below:")
            {
                continue;
            }
            let (name, ms) = split_name_and_ms(trimmed);
            // Only record `[  FAILED  ]` lines that finish a running test (or contain `(X ms)`).
            if current_running.as_deref() == Some(name.as_str()) || rest.contains(" ms)") {
                current_running = None;
                let msg = if failure_buf.is_empty() {
                    None
                } else {
                    Some(truncate_msg(&failure_buf.join("\n"), 512))
                };
                failure_buf.clear();
                subtests.push(SubtestResult {
                    full_name: name,
                    status: SubtestStatus::Failed,
                    duration_ms: ms,
                    message: msg,
                });
            }
        } else if current_running.is_some()
            && !line.starts_with("[----------]")
            && !line.starts_with("[==========]")
            && failure_buf.len() < 12
        {
            failure_buf.push(line.to_string());
        }
    }

    // If a subtest was in-flight when the process crashed or timed out, attribute it!
    if let Some(in_flight) = current_running {
        let (status, msg) = if timed_out {
            (
                SubtestStatus::TimedOut,
                Some("timed out while running".into()),
            )
        } else if let Some(sig) = signal {
            (
                SubtestStatus::Crashed,
                Some(format!("terminated by signal {sig}")),
            )
        } else {
            (
                SubtestStatus::Crashed,
                Some("process exited before subtest completed".into()),
            )
        };
        subtests.push(SubtestResult {
            full_name: in_flight,
            status,
            duration_ms: 0,
            message: msg,
        });
    }

    ParsedGtestOutput::from_subtests("gtest_stdout", subtests)
}

fn split_name_and_ms(rest: &str) -> (String, u64) {
    let trimmed = rest.trim();
    if let Some(paren_idx) = trimmed.rfind('(')
        && let Some(inner) = trimmed[paren_idx + 1..].strip_suffix(" ms)")
        && let Ok(ms) = inner.trim().parse::<u64>()
    {
        let before = trimmed[..paren_idx].trim();
        let name = before
            .split_whitespace()
            .next()
            .unwrap_or(before)
            .trim_end_matches(',')
            .to_string();
        return (name, ms);
    }
    // Sometimes GoogleTest prints `, where TypeParam = ...` after the name.
    let name = trimmed
        .split_whitespace()
        .next()
        .unwrap_or(trimmed)
        .trim_end_matches(',')
        .to_string();
    (name, 0)
}

fn parse_gtest_seconds_str(s: &str) -> u64 {
    let cleaned = s.trim().trim_end_matches('s');
    cleaned
        .parse::<f64>()
        .map(|secs| (secs * 1000.0).round() as u64)
        .unwrap_or(0)
}

fn truncate_msg(s: &str, max_bytes: usize) -> String {
    let trimmed = s.trim();
    if trimmed.len() <= max_bytes {
        trimmed.to_string()
    } else {
        let end = trimmed.floor_char_boundary(max_bytes);
        format!("{}...", &trimmed[..end])
    }
}
