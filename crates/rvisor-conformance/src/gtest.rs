#![forbid(unsafe_code)]

//! Per-case results from a GoogleTest binary's stdout and its `--gtest_list_tests`
//! case list. Every runner is counted by the same rule ([`parse_gtest_stdout`]).

use std::collections::BTreeMap;

use crate::json::JsonValue;

/// Per-subtest execution status.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum SubtestStatus {
    Passed,
    Failed,
    Skipped,
    Crashed,
    TimedOut,
    NotRun,
}

impl SubtestStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::Crashed => "crashed",
            Self::TimedOut => "timed_out",
            Self::NotRun => "not_run",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "passed" => Ok(Self::Passed),
            "failed" => Ok(Self::Failed),
            "skipped" => Ok(Self::Skipped),
            "crashed" => Ok(Self::Crashed),
            "timed_out" => Ok(Self::TimedOut),
            "not_run" => Ok(Self::NotRun),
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

/// Parsed per-case summary of one binary run.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ParsedGtestOutput {
    pub source: &'static str,
    pub subtests: Vec<SubtestResult>,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub crashed: usize,
    pub timed_out: usize,
    pub not_run: usize,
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
                SubtestStatus::NotRun => out.not_run += 1,
            }
        }
        out
    }

    pub fn total(&self) -> usize {
        self.subtests.len()
    }
}

/// Line prefix of the per-case markers the builder's listener shim prints:
/// `[rvisor-case] <pid> run <name>` and `[rvisor-case] <pid> ok|failed|skipped <name> <ms>`.
pub const CASE_MARKER: &str = "[rvisor-case] ";

/// Case names from `--gtest_list_tests` output, without disabled cases.
pub fn parse_gtest_list(text: &str) -> Vec<String> {
    let disabled = |part: &str| part.starts_with("DISABLED_") || part.contains("/DISABLED_");
    let mut suite = "";
    let mut cases = Vec::new();
    for line in text.lines() {
        let name = line.split("  #").next().unwrap_or(line).trim_end();
        if let Some(test) = name.strip_prefix("  ") {
            if !suite.is_empty() && !test.contains(' ') && !disabled(suite) && !disabled(test) {
                cases.push(format!("{suite}{test}"));
            }
        } else if name.ends_with('.') && !name.contains(' ') {
            suite = name;
        } else {
            suite = "";
        }
    }
    cases
}

enum Event {
    Run(String),
    End(String, SubtestStatus, u64),
    Text,
}

fn marker_event(line: &str, top_pid: &mut Option<u32>) -> Option<Event> {
    let rest = &line[line.find(CASE_MARKER)? + CASE_MARKER.len()..];
    let mut words = rest.split(' ');
    let pid = words.next()?.parse::<u32>().ok()?;
    let verb = words.next()?;
    let name = words.next()?.to_string();
    let ms = words.next().and_then(|w| w.parse().ok()).unwrap_or(0);
    if *top_pid.get_or_insert(pid) != pid {
        return None;
    }
    Some(match verb {
        "run" => Event::Run(name),
        "ok" => Event::End(name, SubtestStatus::Passed, ms),
        "failed" => Event::End(name, SubtestStatus::Failed, ms),
        "skipped" => Event::End(name, SubtestStatus::Skipped, ms),
        _ => return None,
    })
}

fn gtest_event(line: &str, running: Option<&str>) -> Option<Event> {
    if let Some(rest) = line.strip_prefix("[ RUN      ] ") {
        return Some(Event::Run(rest.trim().to_string()));
    }
    if let Some(rest) = line.strip_prefix("[       OK ] ") {
        let (name, ms) = split_name_and_ms(rest);
        return Some(Event::End(name, SubtestStatus::Passed, ms));
    }
    let (rest, status) = if let Some(rest) = line.strip_prefix("[  SKIPPED ] ") {
        (rest, SubtestStatus::Skipped)
    } else if let Some(rest) = line.strip_prefix("[  FAILED  ] ") {
        (rest, SubtestStatus::Failed)
    } else {
        return (!is_gtest_tag(line)).then_some(Event::Text);
    };
    // GoogleTest 1.18 repeats skipped and failed names in a footer (`N tests, listed
    // below:`); only a line that ends the running case or carries `(N ms)` is a result.
    let trimmed = rest.trim();
    if trimmed.contains(" test,")
        || trimmed.contains(" tests,")
        || trimmed.ends_with("listed below:")
    {
        return None;
    }
    let (name, ms) = split_name_and_ms(trimmed);
    (running == Some(name.as_str()) || rest.contains(" ms)"))
        .then_some(Event::End(name, status, ms))
}

fn is_gtest_tag(line: &str) -> bool {
    line.starts_with('[') && line.as_bytes().get(11) == Some(&b']')
}

/// Count each case once, by name, from the top-level test process's results.
///
/// `cases` is the binary's case list (`--gtest_list_tests`): a listed case with no
/// result is `NotRun`, so a crash does not shrink the total. With the builder's
/// `[rvisor-case]` markers, lines from any other pid (a forked child that ran on
/// into the GoogleTest loop) are dropped. Without markers the plain GoogleTest
/// lines are used and the last result for a name wins.
pub fn parse_gtest_stdout(
    cases: &[String],
    stdout: &str,
    timed_out: bool,
    signal: Option<i32>,
) -> ParsedGtestOutput {
    let marked = stdout.contains(CASE_MARKER);
    let mut top_pid = None;
    let mut index: BTreeMap<String, usize> = BTreeMap::new();
    let mut seen: Vec<Option<SubtestResult>> = Vec::new();
    let mut record = |r: SubtestResult| match index.get(&r.full_name) {
        Some(&i) => seen[i] = Some(r),
        None => {
            index.insert(r.full_name.clone(), seen.len());
            seen.push(Some(r));
        }
    };
    let mut running: Option<String> = None;
    let mut text_buf: Vec<String> = Vec::new();

    for raw_line in stdout.lines() {
        let line = raw_line.trim_end();
        let event = if marked {
            if line.contains(CASE_MARKER) {
                marker_event(line, &mut top_pid)
            } else {
                (!is_gtest_tag(line)).then_some(Event::Text)
            }
        } else {
            gtest_event(line, running.as_deref())
        };
        match event {
            Some(Event::Run(name)) => {
                if let Some(prev) = running.replace(name) {
                    record(SubtestResult {
                        full_name: prev,
                        status: SubtestStatus::Crashed,
                        duration_ms: 0,
                        message: Some("did not finish before next test started".into()),
                    });
                }
                text_buf.clear();
            }
            Some(Event::End(name, status, duration_ms)) => {
                running = None;
                let message = (status != SubtestStatus::Passed && !text_buf.is_empty())
                    .then(|| truncate_msg(&text_buf.join("\n"), 512));
                text_buf.clear();
                record(SubtestResult {
                    full_name: name,
                    status,
                    duration_ms,
                    message,
                });
            }
            Some(Event::Text) if running.is_some() && text_buf.len() < 12 => {
                text_buf.push(line.to_string());
            }
            _ => {}
        }
    }

    if let Some(in_flight) = running {
        let (status, message) = if timed_out {
            (SubtestStatus::TimedOut, "timed out while running".into())
        } else if let Some(sig) = signal {
            (
                SubtestStatus::Crashed,
                format!("terminated by signal {sig}"),
            )
        } else {
            (
                SubtestStatus::Crashed,
                "process exited before subtest completed".into(),
            )
        };
        record(SubtestResult {
            full_name: in_flight,
            status,
            duration_ms: 0,
            message: Some(message),
        });
    }

    let mut subtests: Vec<SubtestResult> = cases
        .iter()
        .map(|name| {
            index
                .get(name)
                .and_then(|&i| seen[i].take())
                .unwrap_or_else(|| SubtestResult {
                    full_name: name.clone(),
                    status: SubtestStatus::NotRun,
                    duration_ms: 0,
                    message: None,
                })
        })
        .collect();
    subtests.extend(seen.into_iter().flatten());

    let source = if marked {
        "case_markers"
    } else {
        "gtest_stdout"
    };
    ParsedGtestOutput::from_subtests(source, subtests)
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

fn truncate_msg(s: &str, max_bytes: usize) -> String {
    let trimmed = s.trim();
    if trimmed.len() <= max_bytes {
        trimmed.to_string()
    } else {
        let end = trimmed.floor_char_boundary(max_bytes);
        format!("{}...", &trimmed[..end])
    }
}
