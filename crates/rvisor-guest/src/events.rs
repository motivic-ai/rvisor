//! Monotonic event counters (`/run/rvisor/events`) and change watcher.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use crate::error::GuestError;
use crate::json::JsonValue;

/// Minimum polling interval floor when callers pass a zero interval.
const MIN_POLL_INTERVAL: Duration = Duration::from_millis(1);

/// Snapshot of monotonic event counters read from `<guest_dir>/events`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Events {
    counters: BTreeMap<String, u64>,
}

impl Events {
    /// Construct an [`Events`] snapshot from an existing counter map.
    pub fn from_counters(counters: BTreeMap<String, u64>) -> Self {
        Self { counters }
    }

    /// Parse flat `<key> <value>` counter lines.
    pub fn parse(content: &str, path: &Path) -> Result<Self, GuestError> {
        let counters = parse_kv_u64_map(content, path)?;
        Ok(Self { counters })
    }

    /// Number of clone events recorded in this sandbox's ancestry.
    pub fn cloned(&self) -> u64 {
        self.get("cloned").unwrap_or(0)
    }

    /// Number of durable-manifest resumes recorded for this sandbox.
    pub fn resumed(&self) -> u64 {
        self.get("resumed").unwrap_or(0)
    }

    /// Number of maintenance notifications recorded for this sandbox.
    pub fn maintenance(&self) -> u64 {
        self.get("maintenance").unwrap_or(0)
    }

    /// Look up any counter by key (including future or custom keys).
    pub fn get(&self, key: &str) -> Option<u64> {
        self.counters.get(key).copied()
    }

    /// Return all counters in deterministic key order.
    pub fn counters(&self) -> &BTreeMap<String, u64> {
        &self.counters
    }

    /// Return the number of counters present in this snapshot.
    pub fn len(&self) -> usize {
        self.counters.len()
    }

    /// Return `true` if no counters are present.
    pub fn is_empty(&self) -> bool {
        self.counters.is_empty()
    }

    /// Compute the delta from `previous` to `self`.
    ///
    /// A counter is included when its value differs from the previous value
    /// (treating an absent key as `0`).
    pub fn diff(&self, previous: &Self) -> EventDelta {
        let mut changes = Vec::new();
        for (key, &current) in &self.counters {
            let prev = previous.get(key).unwrap_or(0);
            if current != prev {
                changes.push(EventChange {
                    key: key.clone(),
                    previous: prev,
                    current,
                });
            }
        }
        EventDelta {
            changes,
            snapshot: self.clone(),
        }
    }

    /// Encode this counter snapshot as a JSON object.
    pub fn to_json(&self) -> JsonValue {
        let entries = self
            .counters
            .iter()
            .map(|(k, &v)| (k.clone(), JsonValue::Number(v)))
            .collect();
        JsonValue::Object(entries)
    }
}

/// A single counter transition observed between two [`Events`] snapshots.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EventChange {
    /// Counter name (for example `"cloned"`, `"resumed"`, `"maintenance"`).
    pub key: String,
    /// Previously observed value (`0` if the key was newly introduced).
    pub previous: u64,
    /// Newly observed value.
    pub current: u64,
}

impl EventChange {
    /// Monotonic advance (`current.saturating_sub(previous)`).
    pub fn delta(&self) -> u64 {
        self.current.saturating_sub(self.previous)
    }

    /// Encode this counter transition as a JSON object.
    pub fn to_json(&self) -> JsonValue {
        JsonValue::Object(vec![
            ("key".into(), JsonValue::str(self.key.clone())),
            ("previous".into(), JsonValue::Number(self.previous)),
            ("current".into(), JsonValue::Number(self.current)),
            ("delta".into(), JsonValue::Number(self.delta())),
        ])
    }
}

/// Set of counter changes observed since the last snapshot, together with the new snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EventDelta {
    /// Changed counters sorted by key name.
    pub changes: Vec<EventChange>,
    /// Full counter snapshot at the time the change was observed.
    pub snapshot: Events,
}

impl EventDelta {
    /// Returns `true` if no counter changed.
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    /// Look up the change entry for a specific counter key.
    pub fn get(&self, key: &str) -> Option<&EventChange> {
        self.changes.iter().find(|c| c.key == key)
    }

    /// Advance observed for the `"cloned"` counter (`0` if unchanged).
    pub fn cloned_delta(&self) -> u64 {
        self.get("cloned").map_or(0, EventChange::delta)
    }

    /// Advance observed for the `"resumed"` counter (`0` if unchanged).
    pub fn resumed_delta(&self) -> u64 {
        self.get("resumed").map_or(0, EventChange::delta)
    }

    /// Advance observed for the `"maintenance"` counter (`0` if unchanged).
    pub fn maintenance_delta(&self) -> u64 {
        self.get("maintenance").map_or(0, EventChange::delta)
    }

    /// Encode this delta as a JSON object containing `changes` and `events`.
    pub fn to_json(&self) -> JsonValue {
        let changes = self.changes.iter().map(EventChange::to_json).collect();
        JsonValue::Object(vec![
            ("changes".into(), JsonValue::Array(changes)),
            ("events".into(), self.snapshot.to_json()),
        ])
    }
}

/// Watches `<guest_dir>/events` for counter advances.
///
/// Each poll re-reads from offset `0` on the open file handle so attribute-file
/// regeneration semantics match kernfs / cgroup v2. If the underlying path is
/// atomically replaced (for example by a test harness using rename), the
/// watcher transparently reopens the new inode from offset `0`.
#[derive(Debug)]
pub struct EventWatcher {
    guest_dir: PathBuf,
    path: PathBuf,
    file: File,
    last: Events,
}

impl EventWatcher {
    /// Open `<guest_dir>/events`, capture the initial baseline snapshot, and
    /// return a watcher positioned at that baseline.
    pub(crate) fn open(guest_dir: PathBuf, path: PathBuf) -> Result<Self, GuestError> {
        let mut file = File::open(&path)
            .map_err(|e| GuestError::from_guest_io(&guest_dir, path.clone(), e))?;
        let initial = read_events_from_open_file(&mut file, &guest_dir, &path)?;
        Ok(Self {
            guest_dir,
            path,
            file,
            last: initial,
        })
    }

    /// Return the path being watched.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return the most recently observed [`Events`] snapshot.
    pub fn last_seen(&self) -> &Events {
        &self.last
    }

    /// Perform a single non-blocking check for counter changes.
    ///
    /// Returns `Ok(Some(delta))` and advances `last_seen` when at least one
    /// counter changed, or `Ok(None)` when no counter changed.
    pub fn poll_changes(&mut self) -> Result<Option<EventDelta>, GuestError> {
        let current = self.read_current()?;
        let delta = current.diff(&self.last);
        if delta.is_empty() {
            Ok(None)
        } else {
            self.last = current;
            Ok(Some(delta))
        }
    }

    /// Wait up to `timeout` for any counter in `events` to change, polling at
    /// `poll_interval`.
    ///
    /// Performs an immediate check before sleeping and a final check when the
    /// deadline expires so changes arriving just before the deadline are not missed.
    pub fn wait_for_change(
        &mut self,
        timeout: Duration,
        poll_interval: Duration,
    ) -> Result<EventDelta, GuestError> {
        self.wait_for_change_optional(Some(timeout), poll_interval)
    }

    /// Wait for a counter change with an optional timeout (`None` waits indefinitely).
    pub fn wait_for_change_optional(
        &mut self,
        timeout: Option<Duration>,
        poll_interval: Duration,
    ) -> Result<EventDelta, GuestError> {
        let start = Instant::now();
        let deadline = timeout.and_then(|t| start.checked_add(t));
        let interval = if poll_interval.is_zero() {
            MIN_POLL_INTERVAL
        } else {
            poll_interval
        };

        loop {
            if let Some(delta) = self.poll_changes()? {
                return Ok(delta);
            }

            let sleep_dur = match deadline {
                Some(dl) => {
                    let now = Instant::now();
                    if now >= dl {
                        return Err(GuestError::Timeout {
                            waited: now.saturating_duration_since(start),
                        });
                    }
                    interval.min(dl.saturating_duration_since(now))
                }
                None => interval,
            };

            thread::sleep(sleep_dur);
        }
    }

    fn read_current(&mut self) -> Result<Events, GuestError> {
        let reopened = self.reopen_if_replaced()?;
        if !reopened {
            match self.file.seek(SeekFrom::Start(0)) {
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotSeekable => {
                    self.file = File::open(&self.path).map_err(|e| {
                        GuestError::from_guest_io(&self.guest_dir, self.path.clone(), e)
                    })?;
                }
                Err(err) => {
                    return Err(GuestError::from_guest_io(
                        &self.guest_dir,
                        self.path.clone(),
                        err,
                    ));
                }
            }
        }
        let mut content = String::new();
        self.file
            .read_to_string(&mut content)
            .map_err(|e| GuestError::from_guest_io(&self.guest_dir, self.path.clone(), e))?;
        Events::parse(&content, &self.path)
    }

    #[cfg(unix)]
    fn reopen_if_replaced(&mut self) -> Result<bool, GuestError> {
        use std::os::unix::fs::MetadataExt;

        let path_meta = fs::metadata(&self.path)
            .map_err(|e| GuestError::from_guest_io(&self.guest_dir, self.path.clone(), e))?;
        let open_meta = self
            .file
            .metadata()
            .map_err(|e| GuestError::from_guest_io(&self.guest_dir, self.path.clone(), e))?;

        if path_meta.dev() != open_meta.dev() || path_meta.ino() != open_meta.ino() {
            self.file = File::open(&self.path)
                .map_err(|e| GuestError::from_guest_io(&self.guest_dir, self.path.clone(), e))?;
            return Ok(true);
        }
        Ok(false)
    }

    #[cfg(not(unix))]
    fn reopen_if_replaced(&mut self) -> Result<bool, GuestError> {
        self.file = File::open(&self.path)
            .map_err(|e| GuestError::from_guest_io(&self.guest_dir, self.path.clone(), e))?;
        Ok(true)
    }
}

/// Read `<guest_dir>/events` once starting from offset `0`.
pub(crate) fn read_events_file(guest_dir: &Path, path: &Path) -> Result<Events, GuestError> {
    let mut file = File::open(path)
        .map_err(|e| GuestError::from_guest_io(guest_dir, path.to_path_buf(), e))?;
    read_events_from_open_file(&mut file, guest_dir, path)
}

fn read_events_from_open_file(
    file: &mut File,
    guest_dir: &Path,
    path: &Path,
) -> Result<Events, GuestError> {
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
    Events::parse(&content, path)
}

/// Shared parser for cgroup v2 / guestfs flat `<key> <u64>` counter files.
pub(crate) fn parse_kv_u64_map(
    content: &str,
    path: &Path,
) -> Result<BTreeMap<String, u64>, GuestError> {
    let mut map = BTreeMap::new();
    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_ascii_whitespace();
        let Some(key) = parts.next() else {
            continue;
        };
        let Some(raw_val) = parts.next() else {
            return Err(GuestError::parse(
                path,
                Some(line_no),
                format!("expected `<key> <value>`, found only `{key}`"),
            ));
        };
        if let Some(extra) = parts.next() {
            return Err(GuestError::parse(
                path,
                Some(line_no),
                format!("unexpected trailing token `{extra}` after `{key} {raw_val}`"),
            ));
        }
        let value = raw_val.parse::<u64>().map_err(|_| {
            GuestError::parse(
                path,
                Some(line_no),
                format!("invalid unsigned integer `{raw_val}` for key `{key}`"),
            )
        })?;
        if map.insert(key.to_owned(), value).is_some() {
            return Err(GuestError::parse(
                path,
                Some(line_no),
                format!("duplicate key `{key}`"),
            ));
        }
    }
    Ok(map)
}
