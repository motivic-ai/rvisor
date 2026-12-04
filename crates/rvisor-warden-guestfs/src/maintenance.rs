//! Active maintenance and preemption notices (`/run/rvisor/maintenance`).
//!
//! Remaining durations are computed dynamically from
//! `rvisor_kernel_core::host().monotonic_nanos()` (Rule H1), and expired notices
//! are pruned automatically.

use core::fmt;
use std::collections::BTreeMap;
use std::io::Write;
use std::sync::{Arc, Mutex};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::host;
use rvisor_kernel_fs::{AttrContext, AttrOps, AttrReadMode};

use crate::context::{require_readonly_open, validate_single_token};

/// Maintenance / preemption event kind announced via `/run/rvisor/maintenance`
/// and held via `/run/rvisor/hold`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum MaintenanceKind {
    /// Live migration of the sandbox to another worker.
    Migrate,
    /// Planned pause / stop with snapshot.
    Pause,
    /// Impending sandbox termination.
    Terminate,
    /// Public address renumbering / relay drain deadline.
    Renumber,
}

impl MaintenanceKind {
    /// Canonical lowercase wire representation.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Migrate => "migrate",
            Self::Pause => "pause",
            Self::Terminate => "terminate",
            Self::Renumber => "renumber",
        }
    }

    /// Parse a wire token into a [`MaintenanceKind`].
    pub fn parse(token: &str) -> Option<Self> {
        match token {
            "migrate" => Some(Self::Migrate),
            "pause" => Some(Self::Pause),
            "terminate" => Some(Self::Terminate),
            "renumber" => Some(Self::Renumber),
            _ => None,
        }
    }
}

impl fmt::Display for MaintenanceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An active maintenance notice stored in `/run/rvisor/maintenance`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActiveMaintenance {
    /// Unique event identifier (referenced by `ack <id>` on `/run/rvisor/hold`).
    pub id: String,
    /// Maintenance event kind.
    pub kind: MaintenanceKind,
    /// Absolute deadline on `Host::monotonic_nanos()`.
    pub deadline_ns: u64,
    /// Monotonic timestamp when this notice was published/updated.
    pub published_at_ns: u64,
    /// Optional single-token reason (e.g., `"quota_exhausted"`, `"preempted"`).
    ///
    /// When `None`, `/run/rvisor/maintenance` emits the 3-field line
    /// `<id> <kind> <remaining_ms>`. When `Some(reason)`, it emits the 4-field line
    /// `<id> <kind> <remaining_ms> <reason>`.
    pub reason: Option<String>,
}

impl ActiveMaintenance {
    /// Compute remaining milliseconds until `deadline_ns` at `now_ns`, or `None` if expired.
    #[inline]
    pub const fn remaining_ms(&self, now_ns: u64) -> Option<u64> {
        if self.deadline_ns <= now_ns {
            None
        } else {
            Some((self.deadline_ns - now_ns) / 1_000_000)
        }
    }
}

/// Shared state backing `/run/rvisor/maintenance`.
pub(crate) struct MaintenanceState {
    entries: Mutex<BTreeMap<String, ActiveMaintenance>>,
}

impl MaintenanceState {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            entries: Mutex::new(BTreeMap::new()),
        })
    }

    /// Publish or update a maintenance event with an absolute monotonic `deadline_ns`
    /// and an optional single-token `reason`.
    pub(crate) fn publish_with_reason(
        &self,
        id: impl Into<String>,
        kind: MaintenanceKind,
        deadline_ns: u64,
        reason: Option<String>,
    ) -> Result<(), Errno> {
        let id = id.into();
        validate_single_token(&id)?;
        if let Some(ref r) = reason {
            validate_single_token(r)?;
        }
        let now_ns = host().monotonic_nanos();
        let mut guard = self.entries.lock().unwrap();
        guard.retain(|_, e| e.deadline_ns > now_ns);
        if deadline_ns > now_ns {
            guard.insert(
                id.clone(),
                ActiveMaintenance {
                    id,
                    kind,
                    deadline_ns,
                    published_at_ns: now_ns,
                    reason,
                },
            );
        } else {
            guard.remove(&id);
        }
        Ok(())
    }

    /// Remove a maintenance notice by ID. Returns `true` if an entry was removed.
    pub(crate) fn clear(&self, id: &str) -> bool {
        self.entries.lock().unwrap().remove(id).is_some()
    }

    /// Prune expired entries against `Host::monotonic_nanos()` and return all active notices
    /// in deterministic ID order together with the `now_ns` timestamp used.
    pub(crate) fn active_snapshot_with_now(&self) -> (u64, Vec<ActiveMaintenance>) {
        let now_ns = host().monotonic_nanos();
        let mut guard = self.entries.lock().unwrap();
        guard.retain(|_, e| e.deadline_ns > now_ns);
        let list = guard.values().cloned().collect();
        (now_ns, list)
    }

    /// Look up the kind of a currently active (non-expired) maintenance event by ID.
    pub(crate) fn kind_for(&self, id: &str) -> Option<MaintenanceKind> {
        let now_ns = host().monotonic_nanos();
        let mut guard = self.entries.lock().unwrap();
        guard.retain(|_, e| e.deadline_ns > now_ns);
        guard.get(id).map(|e| e.kind)
    }

    /// Return the most urgent (earliest deadline) active maintenance event for `kind`, if any.
    pub(crate) fn urgent_for_kind(&self, kind: MaintenanceKind) -> Option<ActiveMaintenance> {
        let now_ns = host().monotonic_nanos();
        let mut guard = self.entries.lock().unwrap();
        guard.retain(|_, e| e.deadline_ns > now_ns);
        guard
            .values()
            .filter(|e| e.kind == kind)
            .min_by_key(|e| e.deadline_ns)
            .cloned()
    }
}

/// `AttrOps` implementation for `/run/rvisor/maintenance` (`0o444`, `FreshOnOffsetZero`).
pub(crate) struct MaintenanceAttr {
    state: Arc<MaintenanceState>,
}

impl MaintenanceAttr {
    pub(crate) fn new(state: Arc<MaintenanceState>) -> Arc<Self> {
        Arc::new(Self { state })
    }
}

impl AttrOps for MaintenanceAttr {
    fn mode(&self) -> u32 {
        0o444
    }

    fn read_mode(&self) -> AttrReadMode {
        AttrReadMode::FreshOnOffsetZero
    }

    fn on_open(&self, ctx: &AttrContext) -> Result<(), Errno> {
        require_readonly_open(ctx)
    }

    fn show(&self, _ctx: &AttrContext, out: &mut Vec<u8>) -> Result<(), Errno> {
        let (now_ns, active) = self.state.active_snapshot_with_now();
        for ev in active {
            if let Some(rem_ms) = ev.remaining_ms(now_ns) {
                match ev.reason.as_deref() {
                    Some(reason) => {
                        let _ =
                            writeln!(out, "{} {} {} {}", ev.id, ev.kind.as_str(), rem_ms, reason);
                    }
                    None => {
                        let _ = writeln!(out, "{} {} {}", ev.id, ev.kind.as_str(), rem_ms);
                    }
                }
            }
        }
        Ok(())
    }

    fn store(&self, _ctx: &AttrContext, _data: &[u8]) -> Result<usize, Errno> {
        Err(Errno::EACCES)
    }
}

#[cfg(test)]
#[path = "maintenance_test.rs"]
mod tests;
