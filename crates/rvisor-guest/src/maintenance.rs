//! Maintenance and preemption notices (`/run/rvisor/maintenance`).

use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use crate::error::GuestError;
use crate::json::JsonValue;

/// Kind of active maintenance event announced by the warden.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum MaintenanceKind {
    /// Live migration of the sandbox to another worker.
    Migrate,
    /// Planned pause / stop with snapshot.
    Pause,
    /// Impending sandbox termination.
    Terminate,
    /// Public address renumbering / relay drain deadline.
    Renumber,
    /// Forward-compatible unrecognized event kind.
    Unknown(String),
}

impl MaintenanceKind {
    /// Canonical lowercase wire representation.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Migrate => "migrate",
            Self::Pause => "pause",
            Self::Terminate => "terminate",
            Self::Renumber => "renumber",
            Self::Unknown(s) => s.as_str(),
        }
    }

    /// Parse a non-empty token into a [`MaintenanceKind`], preserving unknown kinds.
    pub fn from_token(token: &str) -> Result<Self, String> {
        if token.is_empty()
            || token
                .chars()
                .any(|c| c.is_ascii_whitespace() || c.is_control())
        {
            return Err(format!("invalid maintenance kind `{token}`"));
        }
        Ok(match token {
            "migrate" => Self::Migrate,
            "pause" => Self::Pause,
            "terminate" => Self::Terminate,
            "renumber" => Self::Renumber,
            other => Self::Unknown(other.to_owned()),
        })
    }
}

impl fmt::Display for MaintenanceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MaintenanceKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_token(s)
    }
}

/// Active maintenance or preemption notice parsed from `<guest_dir>/maintenance`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MaintenanceEvent {
    /// Unique event identifier (used when acknowledging via [`crate::HoldGuard::ack`]).
    pub id: String,
    /// Event kind (`migrate`, `pause`, `terminate`, `renumber`, or future extension).
    pub kind: MaintenanceKind,
    /// Milliseconds remaining until the event deadline.
    pub remaining_ms: u64,
}

impl MaintenanceEvent {
    /// Remaining time until the deadline as a [`Duration`].
    pub fn remaining(&self) -> Duration {
        Duration::from_millis(self.remaining_ms)
    }

    /// Encode this event as a JSON object.
    pub fn to_json(&self) -> JsonValue {
        JsonValue::Object(vec![
            ("id".into(), JsonValue::str(self.id.clone())),
            ("kind".into(), JsonValue::str(self.kind.as_str())),
            ("remaining_ms".into(), JsonValue::Number(self.remaining_ms)),
        ])
    }
}

/// Parse zero or more `<id> <kind> <remaining_ms>` lines.
pub fn parse_maintenance(content: &str, path: &Path) -> Result<Vec<MaintenanceEvent>, GuestError> {
    let mut events = Vec::new();
    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_ascii_whitespace();
        let Some(id) = parts.next() else {
            continue;
        };
        let Some(raw_kind) = parts.next() else {
            return Err(GuestError::parse(
                path,
                Some(line_no),
                "expected `<id> <kind> <remaining_ms>`, missing `<kind>` and `<remaining_ms>`",
            ));
        };
        let Some(raw_remaining) = parts.next() else {
            return Err(GuestError::parse(
                path,
                Some(line_no),
                "expected `<id> <kind> <remaining_ms>`, missing `<remaining_ms>`",
            ));
        };
        if let Some(extra) = parts.next() {
            return Err(GuestError::parse(
                path,
                Some(line_no),
                format!("unexpected trailing token `{extra}`"),
            ));
        }

        let kind = MaintenanceKind::from_token(raw_kind)
            .map_err(|msg| GuestError::parse(path, Some(line_no), msg))?;
        let remaining_ms = raw_remaining.parse::<u64>().map_err(|_| {
            GuestError::parse(
                path,
                Some(line_no),
                format!("invalid remaining_ms `{raw_remaining}`"),
            )
        })?;

        events.push(MaintenanceEvent {
            id: id.to_owned(),
            kind,
            remaining_ms,
        });
    }
    Ok(events)
}

/// Read `<guest_dir>/maintenance` starting from offset `0`.
pub(crate) fn read_maintenance_file(
    guest_dir: &Path,
    path: &Path,
) -> Result<Vec<MaintenanceEvent>, GuestError> {
    let mut file = File::open(path)
        .map_err(|e| GuestError::from_guest_io(guest_dir, path.to_path_buf(), e))?;
    if let Err(err) = file.seek(SeekFrom::Start(0))
        && err.kind() != std::io::ErrorKind::NotSeekable
    {
        return Err(GuestError::from_guest_io(
            guest_dir,
            path.to_path_buf(),
            err,
        ));
    }
    let mut content = String::new();
    file.read_to_string(&mut content)
        .map_err(|e| GuestError::from_guest_io(guest_dir, path.to_path_buf(), e))?;
    parse_maintenance(&content, path)
}
