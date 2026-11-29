//! Standard cgroup v2 resource limit parsing (`/sys/fs/cgroup`).

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::str::FromStr;

use crate::error::GuestError;
use crate::events::parse_kv_u64_map;
use crate::json::JsonValue;

/// A cgroup v2 resource limit value: either unbounded (`"max"`) or finite.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum Limit {
    /// Unbounded (`"max"`).
    Max,
    /// Finite limit in the controller's native unit (bytes, microseconds, or PIDs).
    Value(u64),
}

impl Limit {
    /// Returns `true` if the limit is unbounded (`"max"`).
    pub const fn is_max(self) -> bool {
        matches!(self, Self::Max)
    }

    /// Returns `Some(n)` if finite, or `None` if [`Limit::Max`].
    pub const fn value(self) -> Option<u64> {
        match self {
            Self::Max => None,
            Self::Value(v) => Some(v),
        }
    }

    /// Encode as JSON (`"max"` or integer).
    pub fn to_json(self) -> JsonValue {
        match self {
            Self::Max => JsonValue::str("max"),
            Self::Value(v) => JsonValue::Number(v),
        }
    }
}

impl fmt::Display for Limit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Max => f.write_str("max"),
            Self::Value(v) => write!(f, "{v}"),
        }
    }
}

impl FromStr for Limit {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        if trimmed == "max" {
            return Ok(Self::Max);
        }
        trimmed
            .parse::<u64>()
            .map(Self::Value)
            .map_err(|_| format!("invalid cgroup limit `{trimmed}` (expected `max` or u64)"))
    }
}

/// Parsed cgroup v2 `cpu.max` bandwidth specification (`<quota_us> <period_us>`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct CpuMax {
    /// CPU time quota per period in microseconds, or [`Limit::Max`] if unthrottled.
    pub quota_us: Limit,
    /// Accounting period in microseconds (typically `100_000`).
    pub period_us: u64,
}

impl CpuMax {
    /// Parse a `cpu.max` line (`<max|u64> <period_us>`).
    pub fn parse(content: &str, path: &Path) -> Result<Self, GuestError> {
        let trimmed = content.trim();
        let mut parts = trimmed.split_ascii_whitespace();
        let Some(raw_quota) = parts.next() else {
            return Err(GuestError::parse(path, Some(1), "empty cpu.max file"));
        };
        let Some(raw_period) = parts.next() else {
            return Err(GuestError::parse(
                path,
                Some(1),
                format!("expected `<quota> <period>`, found only `{raw_quota}`"),
            ));
        };
        if let Some(extra) = parts.next() {
            return Err(GuestError::parse(
                path,
                Some(1),
                format!("unexpected trailing token `{extra}` in cpu.max"),
            ));
        }

        let quota_us = raw_quota
            .parse::<Limit>()
            .map_err(|msg| GuestError::parse(path, Some(1), msg))?;
        let period_us = raw_period.parse::<u64>().map_err(|_| {
            GuestError::parse(
                path,
                Some(1),
                format!("invalid cpu.max period `{raw_period}`"),
            )
        })?;
        if period_us == 0 {
            return Err(GuestError::parse(
                path,
                Some(1),
                "cpu.max period must be greater than zero",
            ));
        }

        Ok(Self {
            quota_us,
            period_us,
        })
    }

    /// Effective CPU core quota (`quota_us / period_us`), or `None` when unthrottled
    /// or when `period_us == 0`.
    pub fn cpu_cores(&self) -> Option<f64> {
        if self.period_us == 0 {
            return None;
        }
        self.quota_us
            .value()
            .map(|q| (q as f64) / (self.period_us as f64))
    }

    /// Encode this `cpu.max` specification as a JSON object.
    pub fn to_json(&self) -> JsonValue {
        JsonValue::Object(vec![
            ("quota_us".into(), self.quota_us.to_json()),
            ("period_us".into(), JsonValue::Number(self.period_us)),
        ])
    }
}

/// Snapshot of standard cgroup v2 resource limit and usage files under `<cgroup_dir>`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CgroupLimits {
    /// Parsed `memory.max` (`max` or byte limit), if present.
    pub memory_max: Option<Limit>,
    /// Parsed `memory.current` (bytes), if present.
    pub memory_current: Option<u64>,
    /// Parsed `memory.events` counter map (`low`, `high`, `max`, `oom`, `oom_kill`, ...).
    pub memory_events: BTreeMap<String, u64>,
    /// Parsed `cpu.max` quota and period, if present.
    pub cpu_max: Option<CpuMax>,
    /// Parsed `pids.max` (`max` or process limit), if present.
    pub pids_max: Option<Limit>,
    /// Parsed `pids.current` (current PID count), if present.
    pub pids_current: Option<u64>,
}

impl CgroupLimits {
    /// Read cgroup v2 resource files from `cgroup_dir`.
    ///
    /// Returns [`GuestError::NotFound`] if `cgroup_dir` itself does not exist
    /// or is not a directory. Individual controller files that are absent inside
    /// an existing cgroup directory are represented as `None` (or empty map for
    /// `memory.events`), while malformed or unreadable files return an error.
    pub fn read_from_dir(cgroup_dir: &Path) -> Result<Self, GuestError> {
        let meta = fs::metadata(cgroup_dir)
            .map_err(|e| GuestError::from_cgroup_io(cgroup_dir.to_path_buf(), e))?;
        if !meta.is_dir() {
            return Err(GuestError::NotFound {
                path: cgroup_dir.to_path_buf(),
            });
        }

        let memory_max = match read_optional_cgroup_file(&cgroup_dir.join("memory.max"))? {
            Some((path, text)) => Some(parse_limit_file(&text, &path)?),
            None => None,
        };

        let memory_current = match read_optional_cgroup_file(&cgroup_dir.join("memory.current"))? {
            Some((path, text)) => Some(parse_u64_file(&text, &path)?),
            None => None,
        };

        let memory_events = match read_optional_cgroup_file(&cgroup_dir.join("memory.events"))? {
            Some((path, text)) => parse_kv_u64_map(&text, &path)?,
            None => BTreeMap::new(),
        };

        let cpu_max = match read_optional_cgroup_file(&cgroup_dir.join("cpu.max"))? {
            Some((path, text)) => Some(CpuMax::parse(&text, &path)?),
            None => None,
        };

        let pids_max = match read_optional_cgroup_file(&cgroup_dir.join("pids.max"))? {
            Some((path, text)) => Some(parse_limit_file(&text, &path)?),
            None => None,
        };

        let pids_current = match read_optional_cgroup_file(&cgroup_dir.join("pids.current"))? {
            Some((path, text)) => Some(parse_u64_file(&text, &path)?),
            None => None,
        };

        Ok(Self {
            memory_max,
            memory_current,
            memory_events,
            cpu_max,
            pids_max,
            pids_current,
        })
    }

    /// Encode this cgroup limit snapshot as a JSON object.
    pub fn to_json(&self) -> JsonValue {
        let memory_events = self
            .memory_events
            .iter()
            .map(|(k, &v)| (k.clone(), JsonValue::Number(v)))
            .collect();

        JsonValue::Object(vec![
            (
                "memory_max".into(),
                self.memory_max.map_or(JsonValue::Null, Limit::to_json),
            ),
            (
                "memory_current".into(),
                JsonValue::opt_u64(self.memory_current),
            ),
            ("memory_events".into(), JsonValue::Object(memory_events)),
            (
                "cpu_max".into(),
                self.cpu_max
                    .as_ref()
                    .map_or(JsonValue::Null, CpuMax::to_json),
            ),
            (
                "pids_max".into(),
                self.pids_max.map_or(JsonValue::Null, Limit::to_json),
            ),
            ("pids_current".into(), JsonValue::opt_u64(self.pids_current)),
        ])
    }
}

fn read_optional_cgroup_file(
    path: &Path,
) -> Result<Option<(std::path::PathBuf, String)>, GuestError> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(GuestError::from_cgroup_io(path.to_path_buf(), e)),
    };

    if let Err(err) = file.seek(SeekFrom::Start(0))
        && err.kind() != io::ErrorKind::NotSeekable
    {
        return Err(GuestError::from_cgroup_io(path.to_path_buf(), err));
    }

    let mut content = String::new();
    file.read_to_string(&mut content)
        .map_err(|e| GuestError::from_cgroup_io(path.to_path_buf(), e))?;
    Ok(Some((path.to_path_buf(), content)))
}

fn parse_limit_file(content: &str, path: &Path) -> Result<Limit, GuestError> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return Err(GuestError::parse(path, Some(1), "empty limit file"));
    }
    trimmed
        .parse::<Limit>()
        .map_err(|msg| GuestError::parse(path, Some(1), msg))
}

fn parse_u64_file(content: &str, path: &Path) -> Result<u64, GuestError> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return Err(GuestError::parse(path, Some(1), "empty numeric file"));
    }
    trimmed.parse::<u64>().map_err(|_| {
        GuestError::parse(
            path,
            Some(1),
            format!("invalid unsigned integer `{trimmed}`"),
        )
    })
}
