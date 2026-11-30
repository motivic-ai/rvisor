//! Per-thread-group catchable event signal registration (`/run/rvisor/signal`).
//!
//! A process inside an rvisor sandbox can register a catchable Linux signal to
//! be delivered to its thread group whenever a `/run/rvisor/events` counter
//! advances (`cloned`, `resumed`, or `maintenance`).
//!
//! Wire format matches `rvisor-warden-guestfs/src/signal.rs`:
//! - **Read**: `<event> <signo>\n` lines in canonical key order (`cloned`,
//!   `resumed`, `maintenance`), empty when no signals are registered.
//! - **Write**: one or more `<event> <signal_spec>\n` lines applied atomically.
//!   `<signal_spec>` may be `0`, `none`, `clear` (to unregister), a decimal
//!   signal number `1..=64`, a standard signal name with or without the `SIG`
//!   prefix (case-insensitive), or `RTMIN` / `RTMIN+<offset>` (`32..=64`).
//!   Uncatchable signals (`SIGKILL` = 9, `SIGSTOP` = 19) are rejected.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::str::FromStr;

use crate::error::GuestError;
use crate::json::JsonValue;

/// Lowest valid Linux signal number.
pub const FIRST_STD_SIGNAL: i32 = 1;
/// Lowest Linux real-time signal number (`SIGRTMIN` in Linux kernel ABI).
pub const FIRST_RT_SIGNAL: i32 = 32;
/// Highest valid Linux signal number (`SIGRTMAX` in Linux kernel ABI).
pub const LAST_RT_SIGNAL: i32 = 64;

const SIGKILL: i32 = 9;
const SIGSTOP: i32 = 19;

/// Event key eligible for signal delivery through `/run/rvisor/signal`.
///
/// Variant ordering matches the canonical emission order in
/// `rvisor-warden-guestfs::EventKey::ALL`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum SignalEvent {
    /// Clones recorded in this sandbox's ancestry.
    Cloned,
    /// Durable-manifest resumes recorded for this sandbox.
    Resumed,
    /// Maintenance / preemption notices published or updated for this sandbox.
    Maintenance,
}

impl SignalEvent {
    /// Deterministic emission order matching `/run/rvisor/signal` and `/run/rvisor/events`.
    pub const ALL: [Self; 3] = [Self::Cloned, Self::Resumed, Self::Maintenance];

    /// Canonical lowercase wire key name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cloned => "cloned",
            Self::Resumed => "resumed",
            Self::Maintenance => "maintenance",
        }
    }

    /// Parse an exact lowercase wire key name into a [`SignalEvent`].
    pub fn parse(token: &str) -> Option<Self> {
        match token {
            "cloned" => Some(Self::Cloned),
            "resumed" => Some(Self::Resumed),
            "maintenance" => Some(Self::Maintenance),
            _ => None,
        }
    }
}

impl fmt::Display for SignalEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SignalEvent {
    type Err = GuestError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| {
            GuestError::invalid_input(format!(
                "unknown signal event `{s}` (expected `cloned`, `resumed`, or `maintenance`)"
            ))
        })
    }
}

/// A single active `(event, signo)` signal registration read from `/run/rvisor/signal`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct SignalRegistration {
    /// Event key that triggers signal delivery.
    pub event: SignalEvent,
    /// Catchable Linux signal number (`1..=64`, excluding `SIGKILL` and `SIGSTOP`).
    pub signo: i32,
}

impl SignalRegistration {
    /// Encode this registration as a JSON object.
    pub fn to_json(&self) -> JsonValue {
        JsonValue::Object(vec![
            ("event".into(), JsonValue::str(self.event.as_str())),
            (
                "signo".into(),
                JsonValue::Number(u64::try_from(self.signo).unwrap_or(0)),
            ),
        ])
    }
}

/// Snapshot of active per-thread-group signal registrations read from `<guest_dir>/signal`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SignalTable {
    registrations: BTreeMap<SignalEvent, i32>,
}

impl SignalTable {
    /// Construct a [`SignalTable`] from an existing map of registrations.
    pub fn from_registrations(registrations: BTreeMap<SignalEvent, i32>) -> Self {
        Self { registrations }
    }

    /// Parse `<event> <signo>` lines emitted by `/run/rvisor/signal`.
    pub fn parse(content: &str, path: &Path) -> Result<Self, GuestError> {
        let mut registrations = BTreeMap::new();
        for (idx, raw_line) in content.lines().enumerate() {
            let line_no = idx + 1;
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            let mut parts = line.split_ascii_whitespace();
            let Some(raw_event) = parts.next() else {
                continue;
            };
            let Some(raw_signo) = parts.next() else {
                return Err(GuestError::parse(
                    path,
                    Some(line_no),
                    format!("expected `<event> <signo>`, found only `{raw_event}`"),
                ));
            };
            if let Some(extra) = parts.next() {
                return Err(GuestError::parse(
                    path,
                    Some(line_no),
                    format!("unexpected trailing token `{extra}` after `{raw_event} {raw_signo}`"),
                ));
            }
            let event = SignalEvent::parse(raw_event).ok_or_else(|| {
                GuestError::parse(
                    path,
                    Some(line_no),
                    format!("unknown signal event `{raw_event}`"),
                )
            })?;
            let signo = raw_signo.parse::<i32>().map_err(|_| {
                GuestError::parse(
                    path,
                    Some(line_no),
                    format!("invalid signal number `{raw_signo}` for event `{raw_event}`"),
                )
            })?;
            if !is_valid_catchable_signal(signo) {
                return Err(GuestError::parse(
                    path,
                    Some(line_no),
                    format!(
                        "invalid or uncatchable signal number `{signo}` for event `{raw_event}`"
                    ),
                ));
            }
            if registrations.insert(event, signo).is_some() {
                return Err(GuestError::parse(
                    path,
                    Some(line_no),
                    format!("duplicate signal event `{raw_event}`"),
                ));
            }
        }
        Ok(Self { registrations })
    }

    /// Look up the registered signal number for `event`, if any.
    pub fn get(&self, event: SignalEvent) -> Option<i32> {
        self.registrations.get(&event).copied()
    }

    /// Return all registrations as a map in canonical [`SignalEvent`] order.
    pub fn registrations(&self) -> &BTreeMap<SignalEvent, i32> {
        &self.registrations
    }

    /// Return all registrations as an ordered list of [`SignalRegistration`] entries.
    pub fn entries(&self) -> Vec<SignalRegistration> {
        self.registrations
            .iter()
            .map(|(&event, &signo)| SignalRegistration { event, signo })
            .collect()
    }

    /// Return the number of active registrations.
    pub fn len(&self) -> usize {
        self.registrations.len()
    }

    /// Return `true` if no signal registrations are active.
    pub fn is_empty(&self) -> bool {
        self.registrations.is_empty()
    }

    /// Encode this table as a JSON object mapping event key names to signal numbers.
    pub fn to_json(&self) -> JsonValue {
        let entries = self
            .registrations
            .iter()
            .map(|(&event, &signo)| {
                (
                    event.as_str().to_owned(),
                    JsonValue::Number(u64::try_from(signo).unwrap_or(0)),
                )
            })
            .collect();
        JsonValue::Object(entries)
    }
}

/// Validate a signal specification token against the exact grammar accepted by
/// `rvisor-warden-guestfs::parse_signal_spec`.
///
/// Returns `Ok(0)` for unregister tokens (`0`, `none`, `clear`), or `Ok(signo)`
/// in `1..=64` (excluding `SIGKILL` = 9 and `SIGSTOP` = 19) for valid catchable
/// signals. Rejects empty strings, whitespace, control characters, uncatchable
/// signals, and out-of-range or unknown specifications.
pub fn validate_signal_spec(token: &str) -> Result<i32, GuestError> {
    if token.is_empty() {
        return Err(GuestError::invalid_input(
            "signal specification must not be empty",
        ));
    }
    if token
        .chars()
        .any(|c| c.is_ascii_whitespace() || c == '\0' || c.is_control())
    {
        return Err(GuestError::invalid_input(format!(
            "signal specification `{token}` must not contain whitespace or control characters"
        )));
    }

    if token.eq_ignore_ascii_case("none") || token.eq_ignore_ascii_case("clear") {
        return Ok(0);
    }

    if let Ok(num) = token.parse::<i32>() {
        if num == 0 {
            return Ok(0);
        }
        if is_uncatchable(num) {
            return Err(GuestError::invalid_input(format!(
                "signal `{token}` ({num}) is uncatchable (SIGKILL and SIGSTOP cannot be registered)"
            )));
        }
        if !is_valid_signal(num) {
            return Err(GuestError::invalid_input(format!(
                "signal number `{num}` is out of range (expected 0 or 1..=64)"
            )));
        }
        return Ok(num);
    }

    let upper = token.to_ascii_uppercase();
    let name = upper.strip_prefix("SIG").unwrap_or(&upper);

    if let Some(rest) = name.strip_prefix("RTMIN") {
        let offset = if rest.is_empty() {
            0i32
        } else if let Some(off_str) = rest.strip_prefix('+') {
            if off_str.is_empty() || !off_str.bytes().all(|b| b.is_ascii_digit()) {
                return Err(GuestError::invalid_input(format!(
                    "invalid real-time signal offset in `{token}`"
                )));
            }
            off_str.parse::<i32>().map_err(|_| {
                GuestError::invalid_input(format!(
                    "real-time signal offset out of range in `{token}`"
                ))
            })?
        } else {
            return Err(GuestError::invalid_input(format!(
                "invalid real-time signal specification `{token}`"
            )));
        };
        let signo = FIRST_RT_SIGNAL.checked_add(offset).ok_or_else(|| {
            GuestError::invalid_input(format!(
                "real-time signal `{token}` exceeds maximum signal {LAST_RT_SIGNAL}"
            ))
        })?;
        if signo > LAST_RT_SIGNAL {
            return Err(GuestError::invalid_input(format!(
                "real-time signal `{token}` ({signo}) exceeds maximum signal {LAST_RT_SIGNAL}"
            )));
        }
        return Ok(signo);
    }

    let signo = match name {
        "HUP" => 1,
        "INT" => 2,
        "QUIT" => 3,
        "ILL" => 4,
        "TRAP" => 5,
        "ABRT" | "IOT" => 6,
        "BUS" => 7,
        "FPE" => 8,
        "KILL" => SIGKILL,
        "USR1" => 10,
        "SEGV" => 11,
        "USR2" => 12,
        "PIPE" => 13,
        "ALRM" => 14,
        "TERM" => 15,
        "CHLD" | "CLD" => 17,
        "CONT" => 18,
        "STOP" => SIGSTOP,
        "TSTP" => 20,
        "TTIN" => 21,
        "TTOU" => 22,
        "URG" => 23,
        "XCPU" => 24,
        "XFSZ" => 25,
        "VTALRM" => 26,
        "PROF" => 27,
        "WINCH" => 28,
        "IO" | "POLL" => 29,
        "PWR" => 30,
        "SYS" => 31,
        _ => {
            return Err(GuestError::invalid_input(format!(
                "unknown signal specification `{token}`"
            )));
        }
    };

    if is_uncatchable(signo) {
        return Err(GuestError::invalid_input(format!(
            "signal `{token}` is uncatchable (SIGKILL and SIGSTOP cannot be registered)"
        )));
    }
    Ok(signo)
}

/// Validate and format a single `<event> <signal>\n` command line for `/run/rvisor/signal`.
pub fn format_signal_command(event: SignalEvent, signal: &str) -> Result<String, GuestError> {
    validate_signal_spec(signal)?;
    Ok(format!("{} {signal}\n", event.as_str()))
}

/// Validate and format a non-empty batch of `(event, signal)` updates for a single
/// atomic write to `/run/rvisor/signal`.
pub fn format_signal_batch(updates: &[(SignalEvent, &str)]) -> Result<String, GuestError> {
    if updates.is_empty() {
        return Err(GuestError::invalid_input(
            "signal update batch must contain at least one entry",
        ));
    }
    let mut wire = String::new();
    for &(event, signal) in updates {
        validate_signal_spec(signal)?;
        wire.push_str(event.as_str());
        wire.push(' ');
        wire.push_str(signal);
        wire.push('\n');
    }
    Ok(wire)
}

#[inline]
fn is_valid_signal(signo: i32) -> bool {
    (FIRST_STD_SIGNAL..=LAST_RT_SIGNAL).contains(&signo)
}

#[inline]
fn is_uncatchable(signo: i32) -> bool {
    signo == SIGKILL || signo == SIGSTOP
}

#[inline]
fn is_valid_catchable_signal(signo: i32) -> bool {
    is_valid_signal(signo) && !is_uncatchable(signo)
}

/// Read `<guest_dir>/signal` starting from offset `0`.
pub(crate) fn read_signals_file(guest_dir: &Path, path: &Path) -> Result<SignalTable, GuestError> {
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
    SignalTable::parse(&content, path)
}

/// Write a validated signal command batch to `<guest_dir>/signal` in a single write.
pub(crate) fn write_signals_file(
    guest_dir: &Path,
    path: &Path,
    updates: &[(SignalEvent, &str)],
) -> Result<(), GuestError> {
    let wire = format_signal_batch(updates)?;
    let mut file = OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
        .map_err(|e| GuestError::from_guest_io(guest_dir, path.to_path_buf(), e))?;
    file.write_all(wire.as_bytes())
        .and_then(|()| file.flush())
        .map_err(|e| GuestError::from_guest_io(guest_dir, path.to_path_buf(), e))
}
