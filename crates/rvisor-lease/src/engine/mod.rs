//! Deterministic distributed lease and lock state machine.
//!
//! [`LeaseEngine`] performs pure state transitions driven exclusively by explicit `now_ms: u64`
//! timestamps and [`LeaseCommand`] values (no wall clock inside the engine), making it directly
//! embeddable in Raft / WAL replicated state machines.

mod recall;
mod state;
#[cfg(test)]
mod tests;

pub use state::LeaseEngine;
pub(crate) use state::{
    ActiveHolders, ActiveLease, ExpiryEntry, LastDisposition, MultiHolders, ResourceEntry,
    ResourceState,
};

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use rvisor_protocol::{LeaderTerm, WireError};

use crate::codec;
use crate::hash::{FastBuildHasher, FastMap, FastSet};
use crate::types::{
    AcquireOutcome, FencingToken, LeaseCheckError, LeaseCheckOk, LeaseCommand, LeaseConfig,
    LeaseError, LeaseEvent, LeaseGrant, LeaseMode, MAX_KEY_LEN, ReleaseOutcome, RevokeReason,
};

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
