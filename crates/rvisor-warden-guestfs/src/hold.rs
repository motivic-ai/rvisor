//! Open-file-scoped maintenance holds (`/run/rvisor/hold`, `0o600`).
//!
//! A process opens `/run/rvisor/hold`, writes `<event_kind> <max_ms>\n` to register
//! a hold bound to that open file description (`open_id`), writes `ack <event_id>\n`
//! once ready for the announced maintenance event, and releases the hold automatically
//! when the file description closes (explicit `close()` or process exit).

use std::collections::{BTreeSet, HashMap};
use std::io::Write;
use std::sync::{Arc, Mutex};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::host;
use rvisor_kernel_fs::{AttrContext, AttrNotifier, AttrOps, AttrReadMode, PollEvents};

use crate::context::{require_root, validate_single_token};
use crate::maintenance::{ActiveMaintenance, MaintenanceKind};

/// Active hold registration bound to a single open file description (`open_id`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActiveHold {
    /// Open file description identifier owning this hold.
    pub open_id: u64,
    /// Maintenance kind this hold applies to.
    pub kind: MaintenanceKind,
    /// Maximum wait duration requested by the holder, in milliseconds.
    pub max_ms: u64,
    /// Monotonic timestamp (`Host::monotonic_nanos()`) when registered.
    pub registered_at_ns: u64,
    /// Maintenance event IDs acknowledged on this open file description.
    pub acked_events: BTreeSet<String>,
}

enum HoldCommand {
    Register { kind: MaintenanceKind, max_ms: u64 },
    Ack { event_id: String },
}

/// Shared state backing `/run/rvisor/hold`.
pub(crate) struct HoldState {
    holds: Mutex<HashMap<u64, ActiveHold>>,
    notifier: AttrNotifier,
}

impl HoldState {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            holds: Mutex::new(HashMap::new()),
            notifier: AttrNotifier::new(PollEvents::EMPTY),
        })
    }

    fn apply_commands(&self, open_id: u64, commands: Vec<HoldCommand>) -> Result<(), Errno> {
        let now_ns = host().monotonic_nanos();
        let mut notify = false;
        {
            let mut guard = self.holds.lock().unwrap();

            // Pre-validate so multi-line writes apply atomically: an `ack` is valid only
            // if a hold already exists on this FD or an earlier line in this write registers one.
            let mut has_hold = guard.contains_key(&open_id);
            for cmd in &commands {
                match cmd {
                    HoldCommand::Register { .. } => has_hold = true,
                    HoldCommand::Ack { .. } => {
                        if !has_hold {
                            return Err(Errno::EINVAL);
                        }
                    }
                }
            }

            for cmd in commands {
                match cmd {
                    HoldCommand::Register { kind, max_ms } => {
                        let acked_events = guard
                            .get(&open_id)
                            .filter(|h| h.kind == kind)
                            .map(|h| h.acked_events.clone())
                            .unwrap_or_default();
                        let prev = guard.insert(
                            open_id,
                            ActiveHold {
                                open_id,
                                kind,
                                max_ms,
                                registered_at_ns: now_ns,
                                acked_events,
                            },
                        );
                        match prev {
                            None => notify = true,
                            Some(old) if old.kind != kind || old.max_ms != max_ms => notify = true,
                            Some(_) => {}
                        }
                    }
                    HoldCommand::Ack { event_id } => {
                        if let Some(entry) = guard.get_mut(&open_id) {
                            entry.acked_events.insert(event_id);
                            notify = true;
                        }
                    }
                }
            }
        }
        if notify {
            self.notifier.notify(PollEvents::IN);
        }
        Ok(())
    }

    pub(crate) fn release(&self, open_id: u64) -> bool {
        let removed = self.holds.lock().unwrap().remove(&open_id).is_some();
        if removed {
            self.notifier.notify(PollEvents::IN);
        }
        removed
    }

    pub(crate) fn get(&self, open_id: u64) -> Option<ActiveHold> {
        self.holds.lock().unwrap().get(&open_id).cloned()
    }

    pub(crate) fn active_holds_for(&self, kind: MaintenanceKind) -> Vec<ActiveHold> {
        let mut out: Vec<ActiveHold> = self
            .holds
            .lock()
            .unwrap()
            .values()
            .filter(|h| h.kind == kind)
            .cloned()
            .collect();
        out.sort_by_key(|h| h.open_id);
        out
    }

    pub(crate) fn active_count(&self) -> usize {
        self.holds.lock().unwrap().len()
    }

    /// Export all active holds in ascending `open_id` order.
    pub(crate) fn export_all(&self) -> Vec<crate::snapshot::SavedHold> {
        let guard = self.holds.lock().unwrap();
        let mut out: Vec<crate::snapshot::SavedHold> = guard
            .values()
            .map(|h| crate::snapshot::SavedHold {
                open_id: h.open_id,
                kind: h.kind,
                max_ms: h.max_ms,
                acked_events: h.acked_events.clone(),
            })
            .collect();
        out.sort_by_key(|h| h.open_id);
        out
    }

    /// Restore active holds bound to their newly opened `open_id`s.
    pub(crate) fn restore_holds(
        &self,
        holds: &[crate::snapshot::SavedHold],
        open_id_map: &HashMap<u64, u64>,
    ) {
        let now_ns = host().monotonic_nanos();
        let mut notify = false;
        {
            let mut guard = self.holds.lock().unwrap();
            for h in holds {
                if let Some(&new_open_id) = open_id_map.get(&h.open_id) {
                    guard.insert(
                        new_open_id,
                        ActiveHold {
                            open_id: new_open_id,
                            kind: h.kind,
                            max_ms: h.max_ms,
                            registered_at_ns: now_ns,
                            acked_events: h.acked_events.clone(),
                        },
                    );
                    notify = true;
                }
            }
        }
        if notify {
            self.notifier.notify(PollEvents::IN);
        }
    }

    pub(crate) fn all_acked_for_kind(&self, kind: MaintenanceKind, event_id: &str) -> bool {
        self.holds
            .lock()
            .unwrap()
            .values()
            .filter(|h| h.kind == kind)
            .all(|h| h.acked_events.contains(event_id))
    }

    pub(crate) fn all_acked_any(&self, event_id: &str) -> bool {
        self.holds
            .lock()
            .unwrap()
            .values()
            .all(|h| h.acked_events.contains(event_id))
    }

    pub(crate) fn max_hold_ms(&self, kind: MaintenanceKind) -> Option<u64> {
        self.holds
            .lock()
            .unwrap()
            .values()
            .filter(|h| h.kind == kind)
            .map(|h| h.max_ms)
            .max()
    }

    /// Compute the furthest monotonic deadline the warden should wait for holds of `kind`.
    ///
    /// When an active maintenance event is present for `kind`, only holds that have not yet
    /// acknowledged that event contribute, anchored at `event.published_at_ns` and capped
    /// at `event.deadline_ns`. When no maintenance event of `kind` is currently active,
    /// active holds are anchored at their `registered_at_ns`.
    pub(crate) fn max_hold_deadline_ns(
        &self,
        kind: MaintenanceKind,
        active_event: Option<&ActiveMaintenance>,
    ) -> Option<u64> {
        let guard = self.holds.lock().unwrap();
        let mut max_deadline: Option<u64> = None;
        for hold in guard.values().filter(|h| h.kind == kind) {
            let max_ns = hold.max_ms.saturating_mul(1_000_000);
            let deadline = match active_event {
                Some(ev) => {
                    if hold.acked_events.contains(&ev.id) {
                        continue;
                    }
                    ev.published_at_ns
                        .saturating_add(max_ns)
                        .min(ev.deadline_ns)
                }
                None => hold.registered_at_ns.saturating_add(max_ns),
            };
            max_deadline = Some(max_deadline.map_or(deadline, |cur| cur.max(deadline)));
        }
        max_deadline
    }

    #[inline]
    pub(crate) fn notifier(&self) -> &AttrNotifier {
        &self.notifier
    }
}

fn parse_hold_commands(data: &[u8]) -> Result<Vec<HoldCommand>, Errno> {
    let text = core::str::from_utf8(data).map_err(|_| Errno::EINVAL)?;
    let mut commands = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_ascii_whitespace();
        let first = parts.next().ok_or(Errno::EINVAL)?;
        let second = parts.next().ok_or(Errno::EINVAL)?;
        if parts.next().is_some() {
            return Err(Errno::EINVAL);
        }

        if first == "ack" {
            validate_single_token(second)?;
            commands.push(HoldCommand::Ack {
                event_id: second.to_owned(),
            });
        } else {
            let kind = MaintenanceKind::parse(first).ok_or(Errno::EINVAL)?;
            let max_ms = second.parse::<u64>().map_err(|_| Errno::EINVAL)?;
            commands.push(HoldCommand::Register { kind, max_ms });
        }
    }
    if commands.is_empty() {
        return Err(Errno::EINVAL);
    }
    Ok(commands)
}

/// `AttrOps` implementation for `/run/rvisor/hold` (`0o600`, root-only, open-FD scoped).
pub(crate) struct HoldAttr {
    state: Arc<HoldState>,
}

impl HoldAttr {
    pub(crate) fn new(state: Arc<HoldState>) -> Arc<Self> {
        Arc::new(Self { state })
    }
}

impl AttrOps for HoldAttr {
    fn mode(&self) -> u32 {
        0o600
    }

    fn read_mode(&self) -> AttrReadMode {
        AttrReadMode::FreshOnOffsetZero
    }

    fn on_open(&self, ctx: &AttrContext) -> Result<(), Errno> {
        require_root(ctx)
    }

    fn on_close(&self, ctx: &AttrContext) {
        self.state.release(ctx.open_id);
    }

    fn show(&self, ctx: &AttrContext, out: &mut Vec<u8>) -> Result<(), Errno> {
        require_root(ctx)?;
        if let Some(hold) = self.state.get(ctx.open_id) {
            let _ = writeln!(out, "{} {}", hold.kind.as_str(), hold.max_ms);
            for id in &hold.acked_events {
                let _ = writeln!(out, "ack {id}");
            }
        }
        Ok(())
    }

    fn store(&self, ctx: &AttrContext, data: &[u8]) -> Result<usize, Errno> {
        require_root(ctx)?;
        let commands = parse_hold_commands(data)?;
        self.state.apply_commands(ctx.open_id, commands)?;
        Ok(data.len())
    }

    fn notifier(&self) -> Option<&AttrNotifier> {
        Some(self.state.notifier())
    }
}
