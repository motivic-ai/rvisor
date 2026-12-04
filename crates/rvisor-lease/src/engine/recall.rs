use std::cmp::Reverse;

use rvisor_protocol::LeaderTerm;

use crate::types::{FencingToken, MAX_KEY_LEN, RecallNotice, RecallState, RevokedLease};

use super::{
    ActiveHolders, ActiveLease, ExpiryEntry, LastDisposition, LeaseEngine, effective_deadline_raw,
    lease_eviction_raw,
};

impl LeaseEngine {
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
}
