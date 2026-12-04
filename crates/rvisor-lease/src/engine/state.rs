use std::cmp::Reverse;
use std::collections::BinaryHeap;

use rvisor_protocol::LeaderTerm;

use crate::hash::FastMap;
use crate::types::{FencingToken, LeaseConfig, LeaseMode, RecallState};

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum LastDisposition {
    Active,
    Released,
    Expired { expired_at_ms: u64 },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ActiveLease {
    pub(crate) fencing_token: FencingToken,
    pub(crate) mode: LeaseMode,
    pub(crate) acquired_at_ms: u64,
    pub(crate) expires_at_ms: u64,
    pub(crate) reentrant_depth: u32,
    pub(crate) recall: Option<RecallState>,
    pub(crate) scheduled_deadline_ms: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct MultiHolders {
    pub(crate) by_holder: FastMap<String, ActiveLease>,
    pub(crate) by_token: FastMap<FencingToken, String>,
}

impl MultiHolders {
    pub(super) fn new() -> Self {
        Self {
            by_holder: FastMap::default(),
            by_token: FastMap::default(),
        }
    }

    pub(super) fn insert(&mut self, holder: String, lease: ActiveLease) {
        self.by_token.insert(lease.fencing_token, holder.clone());
        self.by_holder.insert(holder, lease);
    }

    pub(super) fn remove_holder(&mut self, holder: &str) -> Option<ActiveLease> {
        let lease = self.by_holder.remove(holder)?;
        self.by_token.remove(&lease.fencing_token);
        Some(lease)
    }

    pub(super) fn remove_token(&mut self, token: FencingToken) -> Option<(String, ActiveLease)> {
        let holder = self.by_token.remove(&token)?;
        let lease = self.by_holder.remove(&holder)?;
        Some((holder, lease))
    }
}

#[derive(Clone, Debug)]
pub(crate) enum ActiveHolders {
    Empty,
    Single(String, ActiveLease),
    Multi(MultiHolders),
}

impl ActiveHolders {
    #[inline]
    pub(super) fn get(&self, holder: &str) -> Option<&ActiveLease> {
        match self {
            Self::Empty => None,
            Self::Single(h, lease) => (h == holder).then_some(lease),
            Self::Multi(m) => m.by_holder.get(holder),
        }
    }

    #[inline]
    pub(super) fn get_mut(&mut self, holder: &str) -> Option<&mut ActiveLease> {
        match self {
            Self::Empty => None,
            Self::Single(h, lease) => (h == holder).then_some(lease),
            Self::Multi(m) => m.by_holder.get_mut(holder),
        }
    }

    #[inline]
    pub(crate) fn get_by_token(&self, token: FencingToken) -> Option<(&str, &ActiveLease)> {
        match self {
            Self::Empty => None,
            Self::Single(h, lease) => (lease.fencing_token == token).then_some((h.as_str(), lease)),
            Self::Multi(m) => {
                let h = m.by_token.get(&token)?;
                let lease = m.by_holder.get(h)?;
                Some((h.as_str(), lease))
            }
        }
    }

    #[inline]
    pub(super) fn get_by_token_mut(
        &mut self,
        token: FencingToken,
    ) -> Option<(&str, &mut ActiveLease)> {
        match self {
            Self::Empty => None,
            Self::Single(h, lease) => (lease.fencing_token == token).then_some((h.as_str(), lease)),
            Self::Multi(m) => {
                let h = m.by_token.get(&token)?;
                let lease = m.by_holder.get_mut(h)?;
                Some((h.as_str(), lease))
            }
        }
    }

    #[inline]
    pub(super) fn active_mode(&self) -> Option<LeaseMode> {
        match self {
            Self::Empty => None,
            Self::Single(_, lease) => Some(lease.mode),
            Self::Multi(m) => m.by_holder.values().next().map(|l| l.mode),
        }
    }

    pub(super) fn insert(&mut self, holder: String, lease: ActiveLease) {
        match self {
            Self::Empty => {
                *self = Self::Single(holder, lease);
            }
            Self::Single(_, _) => {
                let prev = std::mem::replace(self, Self::Empty);
                let Self::Single(old_holder, old_lease) = prev else {
                    unreachable!();
                };
                if old_holder == holder {
                    *self = Self::Single(holder, lease);
                } else {
                    let mut multi = MultiHolders::new();
                    multi.insert(old_holder, old_lease);
                    multi.insert(holder, lease);
                    *self = Self::Multi(multi);
                }
            }
            Self::Multi(m) => {
                m.insert(holder, lease);
            }
        }
    }

    pub(super) fn remove_holder(&mut self, holder: &str) -> Option<ActiveLease> {
        match self {
            Self::Empty => None,
            Self::Single(h, _) => {
                if h == holder {
                    let prev = std::mem::replace(self, Self::Empty);
                    let Self::Single(_, lease) = prev else {
                        unreachable!();
                    };
                    Some(lease)
                } else {
                    None
                }
            }
            Self::Multi(m) => {
                let lease = m.remove_holder(holder)?;
                if m.by_holder.is_empty() {
                    *self = Self::Empty;
                }
                Some(lease)
            }
        }
    }

    pub(super) fn remove_token(&mut self, token: FencingToken) -> Option<(String, ActiveLease)> {
        match self {
            Self::Empty => None,
            Self::Single(_, lease) => {
                if lease.fencing_token == token {
                    let prev = std::mem::replace(self, Self::Empty);
                    let Self::Single(holder, lease) = prev else {
                        unreachable!();
                    };
                    Some((holder, lease))
                } else {
                    None
                }
            }
            Self::Multi(m) => {
                let removed = m.remove_token(token)?;
                if m.by_holder.is_empty() {
                    *self = Self::Empty;
                }
                Some(removed)
            }
        }
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Single(_, _) => 1,
            Self::Multi(m) => m.by_holder.len(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ResourceState {
    pub(crate) last_token: FencingToken,
    pub(crate) last_holder: String,
    pub(crate) last_disposition: LastDisposition,
    pub(crate) active: ActiveHolders,
}

impl ResourceState {
    pub(crate) fn new() -> Self {
        Self {
            last_token: FencingToken::ZERO,
            last_holder: String::new(),
            last_disposition: LastDisposition::Released,
            active: ActiveHolders::Empty,
        }
    }

    #[inline]
    pub(super) fn set_last_grant(&mut self, token: FencingToken, holder: &str) {
        self.last_token = token;
        if self.last_holder != holder {
            self.last_holder.clear();
            self.last_holder.push_str(holder);
        }
        self.last_disposition = LastDisposition::Active;
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ResourceEntry {
    pub(crate) name: String,
    pub(crate) state: ResourceState,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) struct ExpiryEntry {
    pub(crate) deadline_ms: u64,
    pub(crate) res_idx: usize,
    pub(crate) fencing_token: FencingToken,
}

/// Deterministic lease, lock (`Lock` / `RLock` / `RWLock`), fencing token, recall, pause, and
/// leader-grace state machine.
///
/// # Timestamp Saturation Boundary
/// All deadline calculations (`now_ms + ttl_ms`, `now_ms + recall_silence_ms`,
/// `now_ms + leader_grace_ms`) saturate at `u64::MAX`, and expiry checks use half-open intervals
/// (`active` iff `now_ms < effective_deadline_ms`, `expired` iff `now_ms >= effective_deadline_ms`).
/// Consequently, `u64::MAX` is the saturation ceiling at which every deadline—including saturated
/// `u64::MAX` deadlines—is considered elapsed; callers should supply operational timestamps
/// strictly below `u64::MAX`.
#[derive(Clone, Debug)]
pub struct LeaseEngine {
    pub(crate) config: LeaseConfig,
    pub(crate) leader_term: LeaderTerm,
    pub(crate) leader_grace_until_ms: u64,
    pub(crate) pauses: FastMap<String, u64>,
    pub(crate) resources: Vec<ResourceEntry>,
    pub(crate) resource_index: FastMap<String, usize>,
    pub(crate) expiry_heap: BinaryHeap<Reverse<ExpiryEntry>>,
    pub(crate) total_active_leases: usize,
}

impl Default for LeaseEngine {
    fn default() -> Self {
        Self::new(LeaseConfig::default())
    }
}

impl PartialEq for LeaseEngine {
    fn eq(&self, other: &Self) -> bool {
        if self.config != other.config
            || self.leader_term != other.leader_term
            || self.leader_grace_until_ms != other.leader_grace_until_ms
            || self.total_active_leases != other.total_active_leases
            || self.pauses != other.pauses
            || self.resources.len() != other.resources.len()
        {
            return false;
        }
        for entry in &self.resources {
            let Some(&other_idx) = other.resource_index.get(&entry.name) else {
                return false;
            };
            let a = &entry.state;
            let b = &other.resources[other_idx].state;
            if a.last_token != b.last_token
                || a.last_holder != b.last_holder
                || a.last_disposition != b.last_disposition
                || a.active.len() != b.active.len()
            {
                return false;
            }
            let leases_equal = |la: &ActiveLease, lb: &ActiveLease| {
                la.fencing_token == lb.fencing_token
                    && la.mode == lb.mode
                    && la.acquired_at_ms == lb.acquired_at_ms
                    && la.expires_at_ms == lb.expires_at_ms
                    && la.reentrant_depth == lb.reentrant_depth
                    && la.recall == lb.recall
            };
            match (&a.active, &b.active) {
                (ActiveHolders::Empty, ActiveHolders::Empty) => {}
                (ActiveHolders::Single(ha, la), ActiveHolders::Single(hb, lb)) => {
                    if ha != hb || !leases_equal(la, lb) {
                        return false;
                    }
                }
                (ActiveHolders::Multi(ma), ActiveHolders::Multi(mb)) => {
                    for (ha, la) in &ma.by_holder {
                        let Some(lb) = mb.by_holder.get(ha) else {
                            return false;
                        };
                        if !leases_equal(la, lb) {
                            return false;
                        }
                    }
                }
                (ActiveHolders::Single(ha, la), ActiveHolders::Multi(mb))
                | (ActiveHolders::Multi(mb), ActiveHolders::Single(ha, la)) => {
                    let Some(lb) = mb.by_holder.get(ha) else {
                        return false;
                    };
                    if !leases_equal(la, lb) {
                        return false;
                    }
                }
                _ => return false,
            }
        }
        true
    }
}

impl Eq for LeaseEngine {}
