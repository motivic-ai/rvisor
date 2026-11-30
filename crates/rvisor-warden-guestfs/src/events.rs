//! Monotonic event counters (`/run/rvisor/events`) with kernfs-style per-open
//! generation tracking (`POLLPRI | POLLERR` edge delivery).

use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::{AttrContext, AttrNotifier, AttrOps, AttrReadMode, PollEvents};

use crate::context::require_readonly_open;

/// Known counter keys exposed in `/run/rvisor/events`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum EventKey {
    /// Clones recorded in this sandbox's ancestry (not bumped on move or live upgrade).
    Cloned,
    /// Durable-manifest resumes recorded for this sandbox (not bumped on move or live upgrade).
    Resumed,
    /// Maintenance / preemption notices published or updated for this sandbox.
    Maintenance,
}

impl EventKey {
    /// Deterministic emission order for `/run/rvisor/events`.
    pub const ALL: [Self; 3] = [Self::Cloned, Self::Resumed, Self::Maintenance];

    /// Canonical lowercase wire key name.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cloned => "cloned",
            Self::Resumed => "resumed",
            Self::Maintenance => "maintenance",
        }
    }

    /// Parse a wire key name into an [`EventKey`].
    pub fn parse(token: &str) -> Option<Self> {
        match token {
            "cloned" => Some(Self::Cloned),
            "resumed" => Some(Self::Resumed),
            "maintenance" => Some(Self::Maintenance),
            _ => None,
        }
    }
}

/// Atomic snapshot of all `/run/rvisor/events` counters and the global change generation.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct EventCounters {
    pub cloned: u64,
    pub resumed: u64,
    pub maintenance: u64,
    pub generation: u64,
}

struct EventsInner {
    counters: EventCounters,
    /// Per-open-file-description `seen_generation`, initialized on open and updated
    /// strictly on offset-0 reads (never on continuation or EOF reads).
    open_seen: HashMap<u64, u64>,
}

/// Shared state backing `/run/rvisor/events`.
pub(crate) struct EventsState {
    inner: Mutex<EventsInner>,
    notifier: AttrNotifier,
}

impl EventsState {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(EventsInner {
                counters: EventCounters::default(),
                open_seen: HashMap::new(),
            }),
            notifier: AttrNotifier::new(PollEvents::EMPTY),
        })
    }

    /// Increment the counter for `key`, advance the global generation, and notify all
    /// subscribed poll/epoll/blocking waiters strictly outside internal locks.
    pub(crate) fn bump(&self, key: EventKey) -> u64 {
        let new_val = {
            let mut inner = self.inner.lock().unwrap();
            let updated = match key {
                EventKey::Cloned => {
                    inner.counters.cloned = inner.counters.cloned.saturating_add(1);
                    inner.counters.cloned
                }
                EventKey::Resumed => {
                    inner.counters.resumed = inner.counters.resumed.saturating_add(1);
                    inner.counters.resumed
                }
                EventKey::Maintenance => {
                    inner.counters.maintenance = inner.counters.maintenance.saturating_add(1);
                    inner.counters.maintenance
                }
            };
            inner.counters.generation = inner.counters.generation.saturating_add(1);
            updated
        };
        self.notifier.notify(PollEvents::PRI | PollEvents::ERR);
        new_val
    }

    /// Snapshot current counter values and global generation.
    pub(crate) fn snapshot(&self) -> EventCounters {
        self.inner.lock().unwrap().counters
    }

    /// Direct reference to the underlying [`AttrNotifier`].
    #[inline]
    pub(crate) fn notifier(&self) -> &AttrNotifier {
        &self.notifier
    }

    /// Number of currently tracked open file descriptions on `events`.
    pub(crate) fn active_open_count(&self) -> usize {
        self.inner.lock().unwrap().open_seen.len()
    }

    /// Export per-open `seen_generation` entries in deterministic ascending `open_id` order.
    pub(crate) fn export_open_seen(&self) -> Vec<(u64, u64)> {
        let inner = self.inner.lock().unwrap();
        let mut out: Vec<(u64, u64)> = inner
            .open_seen
            .iter()
            .map(|(&open_id, &seen)| (open_id, seen))
            .collect();
        out.sort_by_key(|&(open_id, _)| open_id);
        out
    }

    /// Restore event counters and per-open `seen_generation` entries mapped to new `open_id`s.
    pub(crate) fn restore_state(
        &self,
        counters: EventCounters,
        open_seen: &[(u64, u64)],
        open_id_map: &HashMap<u64, u64>,
    ) {
        let mut inner = self.inner.lock().unwrap();
        inner.counters = counters;
        for &(old_open_id, seen_gen) in open_seen {
            if let Some(&new_open_id) = open_id_map.get(&old_open_id) {
                inner.open_seen.insert(new_open_id, seen_gen);
            }
        }
    }
}

/// `AttrOps` implementation for `/run/rvisor/events` (`0o444`, `FreshOnOffsetZero`).
pub(crate) struct EventsAttr {
    state: Arc<EventsState>,
}

impl EventsAttr {
    pub(crate) fn new(state: Arc<EventsState>) -> Arc<Self> {
        Arc::new(Self { state })
    }
}

impl AttrOps for EventsAttr {
    fn mode(&self) -> u32 {
        0o444
    }

    fn read_mode(&self) -> AttrReadMode {
        AttrReadMode::FreshOnOffsetZero
    }

    fn on_open(&self, ctx: &AttrContext) -> Result<(), Errno> {
        require_readonly_open(ctx)?;
        let mut inner = self.state.inner.lock().unwrap();
        let generation = inner.counters.generation;
        inner.open_seen.insert(ctx.open_id, generation);
        Ok(())
    }

    fn on_close(&self, ctx: &AttrContext) {
        self.state
            .inner
            .lock()
            .unwrap()
            .open_seen
            .remove(&ctx.open_id);
    }

    fn show(&self, ctx: &AttrContext, out: &mut Vec<u8>) -> Result<(), Errno> {
        let counters = {
            let mut inner = self.state.inner.lock().unwrap();
            let snap = inner.counters;
            // Kernfs semantics: only a read starting at offset 0 refreshes `seen_generation`.
            // Continuation and EOF reads leave `seen_generation` untouched so newly arrived
            // events remain immediately visible to `poll`.
            if ctx.offset == 0 {
                inner.open_seen.insert(ctx.open_id, snap.generation);
            }
            snap
        };
        let _ = writeln!(out, "cloned {}", counters.cloned);
        let _ = writeln!(out, "resumed {}", counters.resumed);
        let _ = writeln!(out, "maintenance {}", counters.maintenance);
        Ok(())
    }

    fn store(&self, _ctx: &AttrContext, _data: &[u8]) -> Result<usize, Errno> {
        Err(Errno::EACCES)
    }

    fn poll_readiness(&self, ctx: &AttrContext) -> PollEvents {
        let inner = self.state.inner.lock().unwrap();
        let cur = inner.counters.generation;
        let seen = inner.open_seen.get(&ctx.open_id).copied().unwrap_or(cur);
        if cur != seen {
            PollEvents::PRI | PollEvents::ERR
        } else {
            PollEvents::EMPTY
        }
    }

    fn notifier(&self) -> Option<&AttrNotifier> {
        Some(self.state.notifier())
    }
}
