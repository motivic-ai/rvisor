//! Deterministic distributed lease and lock state machine.
//!
//! [`LeaseEngine`] performs pure state transitions driven exclusively by explicit `now_ms: u64`
//! timestamps and [`LeaseCommand`] values (no wall clock inside the engine), making it directly
//! embeddable in Raft / WAL replicated state machines.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use rvisor_protocol::{LeaderTerm, WireError};

use crate::codec;
use crate::hash::{FastBuildHasher, FastMap, FastSet};
use crate::types::{
    AcquireOutcome, FencingToken, LeaseCheckError, LeaseCheckOk, LeaseCommand, LeaseConfig,
    LeaseError, LeaseEvent, LeaseGrant, LeaseMode, MAX_KEY_LEN, RecallNotice, RecallState,
    ReleaseOutcome, RevokeReason, RevokedLease,
};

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
    fn new() -> Self {
        Self {
            by_holder: FastMap::default(),
            by_token: FastMap::default(),
        }
    }

    fn insert(&mut self, holder: String, lease: ActiveLease) {
        self.by_token.insert(lease.fencing_token, holder.clone());
        self.by_holder.insert(holder, lease);
    }

    fn remove_holder(&mut self, holder: &str) -> Option<ActiveLease> {
        let lease = self.by_holder.remove(holder)?;
        self.by_token.remove(&lease.fencing_token);
        Some(lease)
    }

    fn remove_token(&mut self, token: FencingToken) -> Option<(String, ActiveLease)> {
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
    fn get(&self, holder: &str) -> Option<&ActiveLease> {
        match self {
            Self::Empty => None,
            Self::Single(h, lease) => (h == holder).then_some(lease),
            Self::Multi(m) => m.by_holder.get(holder),
        }
    }

    #[inline]
    fn get_mut(&mut self, holder: &str) -> Option<&mut ActiveLease> {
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
    fn get_by_token_mut(&mut self, token: FencingToken) -> Option<(&str, &mut ActiveLease)> {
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
    fn active_mode(&self) -> Option<LeaseMode> {
        match self {
            Self::Empty => None,
            Self::Single(_, lease) => Some(lease.mode),
            Self::Multi(m) => m.by_holder.values().next().map(|l| l.mode),
        }
    }

    fn insert(&mut self, holder: String, lease: ActiveLease) {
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

    fn remove_holder(&mut self, holder: &str) -> Option<ActiveLease> {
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

    fn remove_token(&mut self, token: FencingToken) -> Option<(String, ActiveLease)> {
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
    fn set_last_grant(&mut self, token: FencingToken, holder: &str) {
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

#[inline]
fn pause_until_in(pauses: &FastMap<String, u64>, holder: &str) -> u64 {
    pauses.get(holder).copied().unwrap_or(0)
}

#[inline]
fn effective_deadline_raw(
    base_deadline_ms: u64,
    holder: &str,
    pauses: &FastMap<String, u64>,
    leader_grace_until_ms: u64,
) -> u64 {
    base_deadline_ms
        .max(pause_until_in(pauses, holder))
        .max(leader_grace_until_ms)
}

#[inline]
pub(crate) fn lease_eviction_raw(
    lease: &ActiveLease,
    holder: &str,
    pauses: &FastMap<String, u64>,
    leader_grace_until_ms: u64,
) -> (u64, RevokeReason) {
    let pause = pause_until_in(pauses, holder);
    let eff_ttl = lease.expires_at_ms.max(pause).max(leader_grace_until_ms);
    match &lease.recall {
        Some(recall) => {
            let eff_recall = recall
                .silence_deadline_ms
                .max(pause)
                .max(leader_grace_until_ms);
            if eff_recall <= eff_ttl {
                (eff_recall, RevokeReason::RecallTimeout)
            } else {
                (eff_ttl, RevokeReason::Expired)
            }
        }
        None => (eff_ttl, RevokeReason::Expired),
    }
}

#[inline]
fn lease_grant_raw(
    lease: &ActiveLease,
    holder: &str,
    pauses: &FastMap<String, u64>,
    leader_grace_until_ms: u64,
) -> LeaseGrant {
    LeaseGrant {
        fencing_token: lease.fencing_token,
        mode: lease.mode,
        acquired_at_ms: lease.acquired_at_ms,
        expires_at_ms: effective_deadline_raw(
            lease.expires_at_ms,
            holder,
            pauses,
            leader_grace_until_ms,
        ),
        reentrant_depth: lease.reentrant_depth,
    }
}

fn classify_not_active(
    res: &ResourceState,
    holder: &str,
    fencing_token: FencingToken,
) -> LeaseCheckError {
    if fencing_token == FencingToken::ZERO || fencing_token > res.last_token {
        return LeaseCheckError::NotHeld;
    }
    if fencing_token < res.last_token {
        return LeaseCheckError::Taken {
            current_token: res.last_token,
            current_holder: res.last_holder.clone(),
        };
    }
    // `fencing_token == res.last_token`, and caller does not actively hold it.
    if res.last_holder != holder {
        return LeaseCheckError::NotHeld;
    }
    match res.last_disposition {
        LastDisposition::Expired { expired_at_ms } => LeaseCheckError::Expired {
            expired_at_ms,
            last_token: res.last_token,
        },
        LastDisposition::Released | LastDisposition::Active => LeaseCheckError::NotHeld,
    }
}

fn validate_key(field: &'static str, key: &str, empty_err: LeaseError) -> Result<(), LeaseError> {
    if key.is_empty() {
        return Err(empty_err);
    }
    if key.len() > MAX_KEY_LEN {
        return Err(LeaseError::KeyTooLong {
            field,
            len: key.len(),
            max: MAX_KEY_LEN,
        });
    }
    Ok(())
}

impl LeaseEngine {
    /// Construct a new empty [`LeaseEngine`] with the given policy configuration.
    pub fn new(config: LeaseConfig) -> Self {
        Self {
            config,
            leader_term: LeaderTerm(0),
            leader_grace_until_ms: 0,
            pauses: FastMap::default(),
            resources: Vec::new(),
            resource_index: FastMap::default(),
            expiry_heap: BinaryHeap::new(),
            total_active_leases: 0,
        }
    }

    /// Return the engine's configuration.
    pub fn config(&self) -> &LeaseConfig {
        &self.config
    }

    /// Return the highest consensus leader term observed via [`LeaseEngine::on_leader_change`].
    pub fn leader_term(&self) -> LeaderTerm {
        self.leader_term
    }

    /// Return the current leader-change grace deadline (ms).
    pub fn leader_grace_until_ms(&self) -> u64 {
        self.leader_grace_until_ms
    }

    /// Return the number of currently tracked active leases (prior to any pending lazy expiry).
    pub fn active_lease_count(&self) -> usize {
        self.total_active_leases
    }

    /// Return the number of resources with tracked state or fencing history.
    pub fn tracked_resource_count(&self) -> usize {
        self.resources.len()
    }

    /// Apply a deterministic [`LeaseCommand`] and return its [`LeaseEvent`].
    pub fn apply(&mut self, cmd: LeaseCommand) -> LeaseEvent {
        match cmd {
            LeaseCommand::Acquire {
                resource,
                holder,
                mode,
                ttl_ms,
                now_ms,
            } => LeaseEvent::Acquire(self.acquire(&resource, &holder, mode, ttl_ms, now_ms)),
            LeaseCommand::Renew {
                resource,
                holder,
                fencing_token,
                ttl_ms,
                now_ms,
            } => LeaseEvent::Renew(self.renew(&resource, &holder, fencing_token, ttl_ms, now_ms)),
            LeaseCommand::Release {
                resource,
                holder,
                fencing_token,
                now_ms,
            } => LeaseEvent::Release(self.release(&resource, &holder, fencing_token, now_ms)),
            LeaseCommand::RequestRecall {
                resource,
                reason,
                now_ms,
            } => LeaseEvent::RecallRequested(self.request_recall(&resource, reason, now_ms)),
            LeaseCommand::RequestRecallExcept {
                resource,
                exclude_holder,
                reason,
                now_ms,
            } => LeaseEvent::RecallRequested(self.request_recall_except(
                &resource,
                &exclude_holder,
                reason,
                now_ms,
            )),
            LeaseCommand::ReportRecallProgress {
                resource,
                holder,
                fencing_token,
                bytes_remaining,
                now_ms,
            } => LeaseEvent::RecallProgress(self.report_recall_progress(
                &resource,
                &holder,
                fencing_token,
                bytes_remaining,
                now_ms,
            )),
            LeaseCommand::AnnouncePause {
                holder,
                pause_until_ms,
                now_ms,
            } => {
                self.announce_pause(&holder, pause_until_ms, now_ms);
                LeaseEvent::PauseAnnounced
            }
            LeaseCommand::LeaderChange { new_term, now_ms } => {
                let grace_until_ms = self.on_leader_change(new_term, now_ms);
                LeaseEvent::LeaderChanged {
                    new_term: self.leader_term,
                    grace_until_ms,
                }
            }
            LeaseCommand::Tick { now_ms } => LeaseEvent::Ticked(self.tick(now_ms)),
        }
    }

    #[inline]
    fn resolve_ttl_checked(&self, ttl_ms: u64) -> Result<u64, LeaseError> {
        let raw = if ttl_ms == 0 {
            self.config.default_ttl_ms
        } else {
            ttl_ms
        };
        let capped = if self.config.max_ttl_ms > 0 {
            raw.min(self.config.max_ttl_ms)
        } else {
            raw
        };
        if capped == 0 {
            return Err(LeaseError::InvalidTtl(0));
        }
        Ok(capped)
    }

    #[inline]
    fn resolve_ttl_renew(&self, ttl_ms: u64) -> u64 {
        let raw = if ttl_ms == 0 {
            self.config.default_ttl_ms
        } else {
            ttl_ms
        };
        let capped = if self.config.max_ttl_ms > 0 {
            raw.min(self.config.max_ttl_ms)
        } else {
            raw
        };
        capped.max(1)
    }

    #[inline]
    fn schedule_deadline(&mut self, res_idx: usize, fencing_token: FencingToken, deadline_ms: u64) {
        self.expiry_heap.push(Reverse(ExpiryEntry {
            deadline_ms,
            res_idx,
            fencing_token,
        }));
    }

    fn maybe_compact_heap(&mut self) {
        let threshold = self.total_active_leases.saturating_mul(4).max(4096);
        if self.expiry_heap.len() <= threshold {
            return;
        }
        if self.total_active_leases == 0 {
            self.expiry_heap.clear();
            return;
        }

        let pauses = &self.pauses;
        let grace = self.leader_grace_until_ms;
        let resources = &mut self.resources;
        let mut seen: FastSet<(usize, FencingToken)> =
            FastSet::with_capacity_and_hasher(self.total_active_leases, FastBuildHasher::new());
        let mut kept = Vec::with_capacity(self.total_active_leases);
        for Reverse(entry) in self.expiry_heap.drain() {
            let Some(res) = resources.get_mut(entry.res_idx) else {
                continue;
            };
            let Some((holder, lease)) = res.state.active.get_by_token_mut(entry.fencing_token)
            else {
                continue;
            };
            if !seen.insert((entry.res_idx, entry.fencing_token)) {
                continue;
            }
            let (evict_at, _) = lease_eviction_raw(lease, holder, pauses, grace);
            lease.scheduled_deadline_ms = evict_at;
            kept.push(Reverse(ExpiryEntry {
                deadline_ms: evict_at,
                res_idx: entry.res_idx,
                fencing_token: entry.fencing_token,
            }));
        }
        debug_assert_eq!(kept.len(), self.total_active_leases);
        self.expiry_heap = BinaryHeap::from(kept);
    }

    fn lazy_expire_resource(&mut self, res_idx: usize, now_ms: u64) {
        if now_ms < self.leader_grace_until_ms {
            return;
        }
        let pauses = &self.pauses;
        let grace = self.leader_grace_until_ms;
        let res = &mut self.resources[res_idx].state;
        let mut removed_count = 0usize;

        match &mut res.active {
            ActiveHolders::Empty => {}
            ActiveHolders::Single(holder, lease) => {
                let (evict_at, _) = lease_eviction_raw(lease, holder, pauses, grace);
                if now_ms >= evict_at {
                    let token = lease.fencing_token;
                    res.active = ActiveHolders::Empty;
                    removed_count = 1;
                    if token == res.last_token {
                        res.last_disposition = LastDisposition::Expired {
                            expired_at_ms: evict_at,
                        };
                    }
                }
            }
            ActiveHolders::Multi(multi) => {
                let any_expired = multi.by_holder.iter().any(|(holder, lease)| {
                    let (evict_at, _) = lease_eviction_raw(lease, holder, pauses, grace);
                    now_ms >= evict_at
                });
                if any_expired {
                    let mut expired = Vec::new();
                    for (holder, lease) in &multi.by_holder {
                        let (evict_at, _) = lease_eviction_raw(lease, holder, pauses, grace);
                        if now_ms >= evict_at {
                            expired.push((holder.clone(), lease.fencing_token, evict_at));
                        }
                    }
                    for (holder, token, evict_at) in expired {
                        multi.remove_holder(&holder);
                        removed_count += 1;
                        if token == res.last_token {
                            res.last_disposition = LastDisposition::Expired {
                                expired_at_ms: evict_at,
                            };
                        }
                    }
                    if multi.by_holder.is_empty() {
                        res.active = ActiveHolders::Empty;
                    }
                }
            }
        }

        if removed_count > 0 {
            self.total_active_leases = self.total_active_leases.saturating_sub(removed_count);
            self.maybe_compact_heap();
        }
    }

    fn build_contended(&self, res: &ResourceState) -> AcquireOutcome {
        let mut holders = Vec::with_capacity(res.active.len());
        let mut current_token = FencingToken::ZERO;
        let mut max_expires = 0u64;

        match &res.active {
            ActiveHolders::Empty => {}
            ActiveHolders::Single(h, lease) => {
                holders.push(h.clone());
                current_token = lease.fencing_token;
                max_expires =
                    lease_eviction_raw(lease, h, &self.pauses, self.leader_grace_until_ms).0;
            }
            ActiveHolders::Multi(m) => {
                for (h, lease) in &m.by_holder {
                    holders.push(h.clone());
                    if lease.fencing_token > current_token {
                        current_token = lease.fencing_token;
                    }
                    let ev =
                        lease_eviction_raw(lease, h, &self.pauses, self.leader_grace_until_ms).0;
                    if ev > max_expires {
                        max_expires = ev;
                    }
                }
                holders.sort();
            }
        }

        AcquireOutcome::Contended {
            current_token,
            expires_at_ms: max_expires,
            holders,
        }
    }

    /// Acquire (or reenter/refresh) a lease on `resource` for `holder`.
    ///
    /// - `ttl_ms == 0` maps to `config.default_ttl_ms` (and fails with [`LeaseError::InvalidTtl`]
    ///   if the resolved TTL is still `0`).
    /// - `ttl_ms > config.max_ttl_ms` is clamped to `config.max_ttl_ms` (when `max_ttl_ms > 0`).
    /// - Lazily expires stale leases on `resource` at `now_ms` before evaluating contention.
    pub fn acquire(
        &mut self,
        resource: &str,
        holder: &str,
        mode: LeaseMode,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<AcquireOutcome, LeaseError> {
        validate_key("resource", resource, LeaseError::EmptyResource)?;
        validate_key("holder", holder, LeaseError::EmptyHolder)?;
        let ttl = self.resolve_ttl_checked(ttl_ms)?;
        if mode == LeaseMode::Reentrant && self.config.max_reentrant_depth == 0 {
            return Err(LeaseError::MaxReentrantDepthExceeded { max: 0 });
        }

        let res_idx = if let Some(&idx) = self.resource_index.get(resource) {
            self.lazy_expire_resource(idx, now_ms);
            idx
        } else {
            let idx = self.resources.len();
            let owned = resource.to_owned();
            self.resources.push(ResourceEntry {
                name: owned.clone(),
                state: ResourceState::new(),
            });
            self.resource_index.insert(owned, idx);
            idx
        };

        let expires_at_ms = now_ms.saturating_add(ttl);
        let pauses = &self.pauses;
        let grace = self.leader_grace_until_ms;

        // Check existing active holders on this resource.
        let active_mode = self.resources[res_idx].state.active.active_mode();
        match active_mode {
            None => {
                // Free resource: grant new monotonic fencing token.
                let res = &mut self.resources[res_idx].state;
                let token = res
                    .last_token
                    .checked_next()
                    .ok_or(LeaseError::TokenExhausted)?;
                let eff_deadline = effective_deadline_raw(expires_at_ms, holder, pauses, grace);
                let lease = ActiveLease {
                    fencing_token: token,
                    mode,
                    acquired_at_ms: now_ms,
                    expires_at_ms,
                    reentrant_depth: 1,
                    recall: None,
                    scheduled_deadline_ms: eff_deadline,
                };
                let grant = lease_grant_raw(&lease, holder, pauses, grace);
                res.active.insert(holder.to_owned(), lease);
                res.set_last_grant(token, holder);
                self.total_active_leases += 1;
                self.schedule_deadline(res_idx, token, eff_deadline);
                Ok(AcquireOutcome::Granted(grant))
            }
            Some(LeaseMode::Exclusive) => {
                // Non-reentrant exclusive lock: contended even for the same holder.
                Ok(self.build_contended(&self.resources[res_idx].state))
            }
            Some(LeaseMode::Reentrant) => {
                if mode != LeaseMode::Reentrant {
                    return Ok(self.build_contended(&self.resources[res_idx].state));
                }
                let max_depth = self.config.max_reentrant_depth;
                let res = &mut self.resources[res_idx].state;
                let Some(lease) = res.active.get_mut(holder) else {
                    return Ok(self.build_contended(&self.resources[res_idx].state));
                };
                if lease.reentrant_depth >= max_depth || lease.reentrant_depth == u32::MAX {
                    return Err(LeaseError::MaxReentrantDepthExceeded { max: max_depth });
                }
                lease.reentrant_depth += 1;
                lease.expires_at_ms = lease.expires_at_ms.max(expires_at_ms);
                let grant = lease_grant_raw(lease, holder, pauses, grace);
                Ok(AcquireOutcome::Granted(grant))
            }
            Some(LeaseMode::Shared) => {
                if mode != LeaseMode::Shared {
                    return Ok(self.build_contended(&self.resources[res_idx].state));
                }
                let max_depth = self.config.max_reentrant_depth;
                if let Some(lease) = self.resources[res_idx].state.active.get_mut(holder) {
                    if lease.reentrant_depth >= max_depth || lease.reentrant_depth == u32::MAX {
                        return Err(LeaseError::MaxReentrantDepthExceeded { max: max_depth });
                    }
                    lease.reentrant_depth += 1;
                    lease.expires_at_ms = lease.expires_at_ms.max(expires_at_ms);
                    let grant = lease_grant_raw(lease, holder, pauses, grace);
                    return Ok(AcquireOutcome::Granted(grant));
                }
                // Distinct concurrent Shared holder: allocate a new monotonic fencing token.
                let res = &mut self.resources[res_idx].state;
                let token = res
                    .last_token
                    .checked_next()
                    .ok_or(LeaseError::TokenExhausted)?;
                let eff_deadline = effective_deadline_raw(expires_at_ms, holder, pauses, grace);
                let lease = ActiveLease {
                    fencing_token: token,
                    mode: LeaseMode::Shared,
                    acquired_at_ms: now_ms,
                    expires_at_ms,
                    reentrant_depth: 1,
                    recall: None,
                    scheduled_deadline_ms: eff_deadline,
                };
                let grant = lease_grant_raw(&lease, holder, pauses, grace);
                res.active.insert(holder.to_owned(), lease);
                res.set_last_grant(token, holder);
                self.total_active_leases += 1;
                self.schedule_deadline(res_idx, token, eff_deadline);
                Ok(AcquireOutcome::Granted(grant))
            }
        }
    }

    /// Renew an active lease held by `(holder, fencing_token)`.
    ///
    /// - `ttl_ms == 0` maps to `config.default_ttl_ms` (clamped to `[1, config.max_ttl_ms]`).
    /// - Does not clear or extend an active recall silence deadline.
    pub fn renew(
        &mut self,
        resource: &str,
        holder: &str,
        fencing_token: FencingToken,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<LeaseGrant, LeaseCheckError> {
        let Some(&res_idx) = self.resource_index.get(resource) else {
            return Err(LeaseCheckError::NotHeld);
        };
        self.lazy_expire_resource(res_idx, now_ms);

        let ttl = self.resolve_ttl_renew(ttl_ms);
        let new_base_expires = now_ms.saturating_add(ttl);
        let pauses = &self.pauses;
        let grace = self.leader_grace_until_ms;

        let res = &mut self.resources[res_idx].state;
        let Some(lease) = res.active.get_mut(holder) else {
            if res.active.get_by_token(fencing_token).is_some() {
                return Err(LeaseCheckError::NotHeld);
            }
            return Err(classify_not_active(res, holder, fencing_token));
        };
        if lease.fencing_token != fencing_token {
            if res.active.get_by_token(fencing_token).is_some() {
                return Err(LeaseCheckError::NotHeld);
            }
            return Err(classify_not_active(res, holder, fencing_token));
        }

        lease.expires_at_ms = new_base_expires;
        let (evict_at, _) = lease_eviction_raw(lease, holder, pauses, grace);
        let need_schedule = if evict_at < lease.scheduled_deadline_ms {
            lease.scheduled_deadline_ms = evict_at;
            true
        } else {
            false
        };
        let grant = lease_grant_raw(lease, holder, pauses, grace);
        if need_schedule {
            self.schedule_deadline(res_idx, fencing_token, evict_at);
            self.maybe_compact_heap();
        }
        Ok(grant)
    }

    /// Release (or decrement nesting depth of) an active lease held by `(holder, fencing_token)`.
    pub fn release(
        &mut self,
        resource: &str,
        holder: &str,
        fencing_token: FencingToken,
        now_ms: u64,
    ) -> Result<ReleaseOutcome, LeaseCheckError> {
        let Some(&res_idx) = self.resource_index.get(resource) else {
            return Err(LeaseCheckError::NotHeld);
        };
        self.lazy_expire_resource(res_idx, now_ms);

        let res = &mut self.resources[res_idx].state;
        let Some(lease) = res.active.get_mut(holder) else {
            if res.active.get_by_token(fencing_token).is_some() {
                return Err(LeaseCheckError::NotHeld);
            }
            return Err(classify_not_active(res, holder, fencing_token));
        };
        if lease.fencing_token != fencing_token {
            if res.active.get_by_token(fencing_token).is_some() {
                return Err(LeaseCheckError::NotHeld);
            }
            return Err(classify_not_active(res, holder, fencing_token));
        }

        lease.reentrant_depth -= 1;
        if lease.reentrant_depth > 0 {
            return Ok(ReleaseOutcome {
                remaining_depth: lease.reentrant_depth,
                fully_released: false,
            });
        }

        res.active.remove_holder(holder);
        if fencing_token == res.last_token {
            res.last_disposition = LastDisposition::Released;
        }
        self.total_active_leases = self.total_active_leases.saturating_sub(1);
        self.maybe_compact_heap();
        Ok(ReleaseOutcome {
            remaining_depth: 0,
            fully_released: true,
        })
    }

    /// Check whether `(holder, fencing_token)` currently holds a valid, non-expired lease on
    /// `resource` at `now_ms`.
    ///
    /// Pure read-only query (`&self`): detects lazy expiry identically to post-[`Self::tick`]
    /// state without mutating internal state, cleanly distinguishing [`LeaseCheckError::Expired`],
    /// [`LeaseCheckError::Taken`], and [`LeaseCheckError::NotHeld`].
    pub fn check(
        &self,
        resource: &str,
        holder: &str,
        fencing_token: FencingToken,
        now_ms: u64,
    ) -> Result<LeaseCheckOk, LeaseCheckError> {
        let Some(&res_idx) = self.resource_index.get(resource) else {
            return Err(LeaseCheckError::NotHeld);
        };
        let res = &self.resources[res_idx].state;
        if let Some(lease) = res.active.get(holder)
            && lease.fencing_token == fencing_token
        {
            let (evict_at, _) =
                lease_eviction_raw(lease, holder, &self.pauses, self.leader_grace_until_ms);
            if now_ms < evict_at {
                let grant =
                    lease_grant_raw(lease, holder, &self.pauses, self.leader_grace_until_ms);
                return Ok(LeaseCheckOk {
                    grant,
                    recall_pending: lease.recall.is_some(),
                });
            }
            // Lazily expired (or timed out on recall).
            if fencing_token < res.last_token {
                return Err(LeaseCheckError::Taken {
                    current_token: res.last_token,
                    current_holder: res.last_holder.clone(),
                });
            }
            return Err(LeaseCheckError::Expired {
                expired_at_ms: evict_at,
                last_token: fencing_token,
            });
        }
        // If `fencing_token` is actively (non-expired) held by a different holder, return NotHeld
        // rather than falling through to Taken (important for concurrent `Shared` tokens).
        if let Some((active_holder, lease)) = res.active.get_by_token(fencing_token) {
            let (evict_at, _) = lease_eviction_raw(
                lease,
                active_holder,
                &self.pauses,
                self.leader_grace_until_ms,
            );
            if now_ms < evict_at {
                return Err(LeaseCheckError::NotHeld);
            }
        }
        Err(classify_not_active(res, holder, fencing_token))
    }

    /// Initiate recall on all currently active, non-recalled leases on `resource`.
    ///
    /// Repeated calls do NOT reset or extend an already-pending recall's silence deadline and
    /// only emit [`RecallNotice`] items for leases newly transitioning into the recalled state.
    pub fn request_recall(&mut self, resource: &str, reason: u8, now_ms: u64) -> Vec<RecallNotice> {
        self.request_recall_filtered(resource, None, reason, now_ms)
    }

    /// Initiate recall on all currently active, non-recalled leases on `resource` except
    /// `exclude_holder` (useful when an existing holder contends for an exclusive upgrade).
    pub fn request_recall_except(
        &mut self,
        resource: &str,
        exclude_holder: &str,
        reason: u8,
        now_ms: u64,
    ) -> Vec<RecallNotice> {
        self.request_recall_filtered(resource, Some(exclude_holder), reason, now_ms)
    }

    fn request_recall_filtered(
        &mut self,
        resource: &str,
        exclude_holder: Option<&str>,
        reason: u8,
        now_ms: u64,
    ) -> Vec<RecallNotice> {
        let Some(&res_idx) = self.resource_index.get(resource) else {
            return Vec::new();
        };
        self.lazy_expire_resource(res_idx, now_ms);

        let base_deadline = now_ms.saturating_add(self.config.recall_silence_ms);
        let pauses = &self.pauses;
        let grace = self.leader_grace_until_ms;

        let mut notices = Vec::new();
        let mut to_schedule = Vec::new();

        {
            let entry = &mut self.resources[res_idx];
            let res_name = &entry.name;
            let apply_one =
                |holder: &str,
                 lease: &mut ActiveLease,
                 notices: &mut Vec<RecallNotice>,
                 to_schedule: &mut Vec<(FencingToken, u64)>| {
                    if exclude_holder.is_some_and(|ex| ex == holder) {
                        return;
                    }
                    if lease.recall.is_some() {
                        return;
                    }
                    lease.recall = Some(RecallState {
                        issued_at_ms: now_ms,
                        silence_deadline_ms: base_deadline,
                        last_bytes_remaining: None,
                        reason,
                    });
                    let eff_recall = effective_deadline_raw(base_deadline, holder, pauses, grace);
                    let (evict_at, _) = lease_eviction_raw(lease, holder, pauses, grace);
                    if evict_at < lease.scheduled_deadline_ms {
                        lease.scheduled_deadline_ms = evict_at;
                        to_schedule.push((lease.fencing_token, evict_at));
                    }
                    notices.push(RecallNotice {
                        resource: res_name.clone(),
                        holder: holder.to_owned(),
                        fencing_token: lease.fencing_token,
                        mode: lease.mode,
                        reason,
                        issued_at_ms: now_ms,
                        silence_deadline_ms: eff_recall,
                    });
                };

            match &mut entry.state.active {
                ActiveHolders::Empty => {}
                ActiveHolders::Single(h, lease) => {
                    apply_one(h, lease, &mut notices, &mut to_schedule);
                }
                ActiveHolders::Multi(m) => {
                    for (h, lease) in &mut m.by_holder {
                        apply_one(h, lease, &mut notices, &mut to_schedule);
                    }
                    notices.sort_by(|a, b| {
                        a.fencing_token
                            .cmp(&b.fencing_token)
                            .then_with(|| a.holder.cmp(&b.holder))
                    });
                }
            }
        }

        if !to_schedule.is_empty() {
            for (token, deadline_ms) in to_schedule {
                self.schedule_deadline(res_idx, token, deadline_ms);
            }
            self.maybe_compact_heap();
        }

        notices
    }

    /// Report recall flush progress for `(resource, holder, fencing_token)`.
    ///
    /// Extends the recall's silence deadline to `max(silence_deadline_ms, now_ms + recall_silence_ms)`
    /// and returns `true` only when:
    /// 1. `holder` actively holds a non-expired lease on `resource` with exact `fencing_token`
    ///    and a pending recall, and
    /// 2. `bytes_remaining` demonstrates strict forward progress (first report, or strictly
    ///    smaller than the previous report).
    pub fn report_recall_progress(
        &mut self,
        resource: &str,
        holder: &str,
        fencing_token: FencingToken,
        bytes_remaining: u64,
        now_ms: u64,
    ) -> bool {
        let Some(&res_idx) = self.resource_index.get(resource) else {
            return false;
        };
        self.lazy_expire_resource(res_idx, now_ms);

        let Some(lease) = self.resources[res_idx].state.active.get_mut(holder) else {
            return false;
        };
        if lease.fencing_token != fencing_token {
            return false;
        }
        let Some(recall) = &mut lease.recall else {
            return false;
        };
        let made_progress = recall
            .last_bytes_remaining
            .is_none_or(|prev| bytes_remaining < prev);
        if !made_progress {
            return false;
        }
        let new_deadline = now_ms.saturating_add(self.config.recall_silence_ms);
        recall.silence_deadline_ms = recall.silence_deadline_ms.max(new_deadline);
        recall.last_bytes_remaining = Some(bytes_remaining);
        true
    }

    /// Announce a planned pause (e.g., live sandbox migration) for `holder` at `now_ms` until
    /// `pause_until_ms`, extending all of `holder`'s currently non-expired lease and recall
    /// deadlines to at least `pause_until_ms`.
    ///
    /// Any leases of `holder` already expired at `now_ms` are eagerly reaped before the new pause
    /// takes effect so that `announce_pause` can never resurrect an already-expired lease and
    /// pre-/post-[`Self::tick`] checks remain identical.
    pub fn announce_pause(&mut self, holder: &str, pause_until_ms: u64, now_ms: u64) {
        if holder.is_empty() || holder.len() > MAX_KEY_LEN {
            return;
        }

        // Eagerly reap any leases of `holder` whose pre-pause effective deadline is `<= now_ms`.
        // Every active lease maintains `scheduled_deadline_ms <= evict_at`, so any already-expired
        // lease of `holder` sits at or below `now_ms` in `expiry_heap`. Other holders' expired
        // leases are returned to `expiry_heap` untouched so `tick()` still reports them.
        if now_ms >= self.leader_grace_until_ms {
            let mut rescheduled = Vec::new();
            let mut reaped = 0usize;

            while let Some(&Reverse(top)) = self.expiry_heap.peek() {
                if top.deadline_ms > now_ms {
                    break;
                }
                self.expiry_heap.pop();

                let Some(res_entry) = self.resources.get_mut(top.res_idx) else {
                    continue;
                };
                let Some((active_holder, lease)) =
                    res_entry.state.active.get_by_token_mut(top.fencing_token)
                else {
                    continue;
                };
                if top.deadline_ms != lease.scheduled_deadline_ms {
                    continue;
                }

                let (evict_at, _) = lease_eviction_raw(
                    lease,
                    active_holder,
                    &self.pauses,
                    self.leader_grace_until_ms,
                );
                if evict_at <= now_ms {
                    if active_holder == holder {
                        let Some((_, removed_lease)) =
                            res_entry.state.active.remove_token(top.fencing_token)
                        else {
                            continue;
                        };
                        if removed_lease.fencing_token == res_entry.state.last_token {
                            res_entry.state.last_disposition = LastDisposition::Expired {
                                expired_at_ms: evict_at,
                            };
                        }
                        reaped += 1;
                    } else {
                        rescheduled.push(top);
                    }
                } else {
                    lease.scheduled_deadline_ms = evict_at;
                    rescheduled.push(ExpiryEntry {
                        deadline_ms: evict_at,
                        res_idx: top.res_idx,
                        fencing_token: top.fencing_token,
                    });
                }
            }

            for entry in rescheduled {
                self.expiry_heap.push(Reverse(entry));
            }

            if reaped > 0 {
                self.total_active_leases = self.total_active_leases.saturating_sub(reaped);
                self.maybe_compact_heap();
            }
        }

        if let Some(existing) = self.pauses.get_mut(holder) {
            *existing = (*existing).max(pause_until_ms);
            if *existing <= now_ms {
                self.pauses.remove(holder);
            }
        } else if pause_until_ms > now_ms {
            self.pauses.insert(holder.to_owned(), pause_until_ms);
        }
    }

    /// Record a consensus leader change to `new_term` at `now_ms`, extending all active lease and
    /// recall deadlines by at least `now_ms + config.leader_grace_ms`, and returning the active
    /// leader-grace deadline (ms).
    ///
    /// Idempotent for duplicate or stale terms: if `new_term <= self.leader_term()`, returns the
    /// existing `leader_grace_until_ms` unchanged without extending grace again.
    pub fn on_leader_change(&mut self, new_term: LeaderTerm, now_ms: u64) -> u64 {
        if new_term <= self.leader_term {
            return self.leader_grace_until_ms;
        }
        self.leader_term = new_term;
        let grace_until = now_ms.saturating_add(self.config.leader_grace_ms);
        self.leader_grace_until_ms = self.leader_grace_until_ms.max(grace_until);
        self.leader_grace_until_ms
    }

    /// Deterministically reap all leases whose effective TTL or recall silence deadline is
    /// `<= now_ms`, returning them sorted by `(resource, fencing_token)`.
    pub fn tick(&mut self, now_ms: u64) -> Vec<RevokedLease> {
        if now_ms < self.leader_grace_until_ms {
            return Vec::new();
        }

        let mut revoked = Vec::new();
        let mut rescheduled = Vec::new();

        while let Some(&Reverse(top)) = self.expiry_heap.peek() {
            if top.deadline_ms > now_ms {
                break;
            }
            self.expiry_heap.pop();

            let Some(res_entry) = self.resources.get_mut(top.res_idx) else {
                continue;
            };
            let Some((holder, lease)) = res_entry.state.active.get_by_token_mut(top.fencing_token)
            else {
                continue;
            };
            if top.deadline_ms != lease.scheduled_deadline_ms {
                continue;
            }

            let (evict_at, reason) =
                lease_eviction_raw(lease, holder, &self.pauses, self.leader_grace_until_ms);
            if evict_at <= now_ms {
                let res_name = res_entry.name.clone();
                let Some((removed_holder, removed_lease)) =
                    res_entry.state.active.remove_token(top.fencing_token)
                else {
                    continue;
                };
                if removed_lease.fencing_token == res_entry.state.last_token {
                    res_entry.state.last_disposition = LastDisposition::Expired {
                        expired_at_ms: evict_at,
                    };
                }
                self.total_active_leases = self.total_active_leases.saturating_sub(1);
                revoked.push(RevokedLease {
                    resource: res_name,
                    holder: removed_holder,
                    fencing_token: removed_lease.fencing_token,
                    mode: removed_lease.mode,
                    reason,
                });
            } else {
                lease.scheduled_deadline_ms = evict_at;
                rescheduled.push(ExpiryEntry {
                    deadline_ms: evict_at,
                    res_idx: top.res_idx,
                    fencing_token: top.fencing_token,
                });
            }
        }

        for entry in rescheduled {
            self.expiry_heap.push(Reverse(entry));
        }

        // Prune expired pause entries whose deadline has already passed (`<= now_ms`), since any
        // remaining active lease has an effective deadline strictly greater than `now_ms`.
        self.pauses.retain(|_, until| *until > now_ms);

        if !revoked.is_empty() {
            revoked.sort_by(|a, b| {
                a.resource
                    .cmp(&b.resource)
                    .then_with(|| a.fencing_token.cmp(&b.fencing_token))
                    .then_with(|| a.holder.cmp(&b.holder))
            });
            self.maybe_compact_heap();
        }

        revoked
    }

    /// Read-only inspection of all active pending recalls on `resource` at `now_ms`.
    pub fn pending_recalls(&self, resource: &str, now_ms: u64) -> Vec<RecallNotice> {
        let Some(&res_idx) = self.resource_index.get(resource) else {
            return Vec::new();
        };
        let entry = &self.resources[res_idx];
        let mut notices = Vec::new();
        let collect = |holder: &str, lease: &ActiveLease, notices: &mut Vec<RecallNotice>| {
            let (evict_at, _) =
                lease_eviction_raw(lease, holder, &self.pauses, self.leader_grace_until_ms);
            if now_ms >= evict_at {
                return;
            }
            if let Some(recall) = &lease.recall {
                notices.push(RecallNotice {
                    resource: entry.name.clone(),
                    holder: holder.to_owned(),
                    fencing_token: lease.fencing_token,
                    mode: lease.mode,
                    reason: recall.reason,
                    issued_at_ms: recall.issued_at_ms,
                    silence_deadline_ms: effective_deadline_raw(
                        recall.silence_deadline_ms,
                        holder,
                        &self.pauses,
                        self.leader_grace_until_ms,
                    ),
                });
            }
        };

        match &entry.state.active {
            ActiveHolders::Empty => {}
            ActiveHolders::Single(h, lease) => collect(h, lease, &mut notices),
            ActiveHolders::Multi(m) => {
                for (h, lease) in &m.by_holder {
                    collect(h, lease, &mut notices);
                }
                notices.sort_by(|a, b| {
                    a.fencing_token
                        .cmp(&b.fencing_token)
                        .then_with(|| a.holder.cmp(&b.holder))
                });
            }
        }
        notices
    }

    /// Read-only inspection of the [`RecallState`] attached to `(resource, holder)` if active at
    /// `now_ms`.
    pub fn recall_state(&self, resource: &str, holder: &str, now_ms: u64) -> Option<RecallState> {
        let &res_idx = self.resource_index.get(resource)?;
        let lease = self.resources[res_idx].state.active.get(holder)?;
        let (evict_at, _) =
            lease_eviction_raw(lease, holder, &self.pauses, self.leader_grace_until_ms);
        if now_ms >= evict_at {
            return None;
        }
        lease.recall
    }

    /// Encode a canonical, deterministic binary snapshot of the entire state machine, preserving
    /// fencing history (`last_token`, `last_holder`, expiry disposition), active leases, recalls,
    /// pauses, and leader-change grace state.
    pub fn encode_snapshot(&self) -> Result<Vec<u8>, WireError> {
        codec::encode_snapshot(self)
    }

    /// Restore a [`LeaseEngine`] from a binary snapshot produced by [`Self::encode_snapshot`].
    pub fn decode_snapshot(bytes: &[u8]) -> Result<Self, WireError> {
        codec::decode_snapshot(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiry_heap_stays_bounded_under_shorten_extend_compact_repeat() {
        let cfg = LeaseConfig {
            default_ttl_ms: 100_000,
            max_ttl_ms: 100_000,
            recall_silence_ms: 5_000,
            leader_grace_ms: 10_000,
            max_reentrant_depth: 8,
        };
        let mut eng = LeaseEngine::new(cfg);

        let AcquireOutcome::Granted(g) = eng
            .acquire("hot", "A", LeaseMode::Exclusive, 100_000, 0)
            .unwrap()
        else {
            panic!("expected grant");
        };

        // Part 1: Exact shorten -> extend -> compact -> repeat sequence.
        // Without deduplication in `maybe_compact_heap()`, compacting while `expires_at_ms`
        // equals a previously scheduled deadline (`100_000`) emitted duplicate entries on every
        // compaction (doubling exponentially: 1 -> 2 -> 4 -> 8 -> ...).
        for round in 0..15usize {
            // Shorten from 100_000 to 50_000 (pushes `(50_000, hot, tok)` while `(100_000, hot, tok)` stays in heap).
            eng.renew("hot", "A", g.fencing_token, 50_000, 0).unwrap();
            // Extend back to 100_000 (`scheduled_deadline_ms` remains 50_000).
            eng.renew("hot", "A", g.fencing_token, 100_000, 0).unwrap();

            // Trigger compaction via transient acquire/release churn while `hot` is extended to 100_000.
            let mut compacted = false;
            for _ in 0..4_200usize {
                let AcquireOutcome::Granted(tmp) = eng
                    .acquire("tmp", "B", LeaseMode::Exclusive, 10_000, 0)
                    .unwrap()
                else {
                    panic!("expected tmp grant");
                };
                let before = eng.expiry_heap.len();
                eng.release("tmp", "B", tmp.fencing_token, 0).unwrap();
                if eng.expiry_heap.len() < before {
                    compacted = true;
                    break;
                }
            }
            assert!(compacted, "round {round}: expected compaction to trigger");
            assert_eq!(
                eng.expiry_heap.len(),
                1,
                "round {round}: compaction must emit exactly 1 entry per active lease (no duplicates)"
            );
            assert_eq!(eng.expiry_heap.len(), eng.total_active_leases);
        }

        // Part 2: Pure `renew()` shorten -> extend loop (no release/tick) must also stay bounded
        // because `renew()` invokes `maybe_compact_heap()` after scheduling shorter deadlines.
        let mut renew_compactions = 0usize;
        for step in 1..=25_000u64 {
            let prev_len = eng.expiry_heap.len();
            eng.renew("hot", "A", g.fencing_token, 100_000 - step, 0)
                .unwrap();
            assert!(
                eng.expiry_heap.len() <= 4096,
                "step {step}: expiry_heap exceeded bound: {}",
                eng.expiry_heap.len()
            );
            if eng.expiry_heap.len() < prev_len {
                renew_compactions += 1;
                assert_eq!(eng.expiry_heap.len(), eng.total_active_leases);
            }
            eng.renew("hot", "A", g.fencing_token, 100_000, 0).unwrap();
        }
        assert!(
            renew_compactions >= 5,
            "expected >= 5 renew-driven compactions, saw {renew_compactions}"
        );

        // Final check: lease still expires at exact 100_000 ms!
        assert!(eng.tick(99_999).is_empty());
        let revoked = eng.tick(100_000);
        assert_eq!(revoked.len(), 1);
        assert_eq!(revoked[0].fencing_token, g.fencing_token);
        assert_eq!(eng.active_lease_count(), 0);
    }

    #[test]
    fn expiry_heap_compacts_during_request_recall_burst() {
        let cfg = LeaseConfig {
            default_ttl_ms: 100_000,
            max_ttl_ms: 100_000,
            recall_silence_ms: 1_000,
            leader_grace_ms: 10_000,
            max_reentrant_depth: 8,
        };
        let mut eng = LeaseEngine::new(cfg);

        // Create 5000 active leases (threshold = max(4096, 4 * 5000) = 20_000).
        // First churn stale heap entries to sit just under threshold, then recall many leases.
        let mut active_res = Vec::new();
        for i in 0..50usize {
            let name = format!("r-{i}");
            eng.acquire(&name, "A", LeaseMode::Exclusive, 100_000, 0)
                .unwrap();
            active_res.push(name);
        }
        // Push stale entries via shorten-only renewals (not yet triggering compaction).
        let tok0 = FencingToken(1);
        for step in 1..=4_040u64 {
            eng.renew("r-0", "A", tok0, 100_000 - step, 0).unwrap();
        }
        assert!(eng.expiry_heap.len() > 4_080);

        // Recalling all 50 active resources pushes 50 shorter recall deadlines, crossing 4096 and
        // triggering compaction directly from `request_recall_filtered()`.
        for name in &active_res {
            let notices = eng.request_recall(name, 1, 100);
            assert_eq!(notices.len(), 1);
            assert!(eng.expiry_heap.len() <= 4096);
        }
        // After compaction, heap must be small (around 50, certainly << 4096).
        assert!(
            eng.expiry_heap.len() <= active_res.len() * 2,
            "expected compacted heap near active count, got {}",
            eng.expiry_heap.len()
        );
        assert!(eng.tick(1_099).is_empty());
        assert_eq!(eng.tick(1_100).len(), active_res.len());
    }
}
