use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, JobTier, ProjectId, RequestId, ShardId};

use super::model::{MAX_KNOWN_REQUEST_TTL_MS, MAX_KNOWN_REQUESTS, MICRO_TOKENS_PER_UNIT};

/// Fixed-point integer micro-token bucket (`1 token = 1_000_000` micro-tokens).
#[derive(Clone, Debug)]
pub(crate) struct TokenBucket {
    rate_per_sec: u32,
    burst: u32,
    tokens_micro: u64,
    last_refill: Instant,
}

impl TokenBucket {
    pub(crate) fn new(rate_per_sec: u32, burst: u32, now: Instant) -> Self {
        let effective_burst = if rate_per_sec == 0 { 0 } else { burst.max(1) };
        Self {
            rate_per_sec,
            burst: effective_burst,
            tokens_micro: u64::from(effective_burst).saturating_mul(MICRO_TOKENS_PER_UNIT),
            last_refill: now,
        }
    }

    pub(super) fn reconfigure(&mut self, rate_per_sec: u32, burst: u32, now: Instant) {
        let effective_burst = if rate_per_sec == 0 { 0 } else { burst.max(1) };
        if self.rate_per_sec != rate_per_sec || self.burst != effective_burst {
            self.rate_per_sec = rate_per_sec;
            self.burst = effective_burst;
            let max_micro = u64::from(effective_burst).saturating_mul(MICRO_TOKENS_PER_UNIT);
            self.tokens_micro = self.tokens_micro.min(max_micro);
            self.last_refill = now;
        }
    }

    pub(super) fn refill(&mut self, now: Instant) {
        if self.rate_per_sec == 0 || self.burst == 0 {
            return;
        }
        let elapsed_us = u64::try_from(now.saturating_duration_since(self.last_refill).as_micros())
            .unwrap_or(u64::MAX);
        if elapsed_us == 0 {
            return;
        }
        let max_micro = u64::from(self.burst).saturating_mul(MICRO_TOKENS_PER_UNIT);
        // 1 sec = 1_000_000 us and 1 token = 1_000_000 micro-tokens, so
        // refill_micro = elapsed_us * rate_per_sec is exact without floating point.
        let refill_micro = elapsed_us.saturating_mul(u64::from(self.rate_per_sec));
        self.tokens_micro = self
            .tokens_micro
            .saturating_add(refill_micro)
            .min(max_micro);
        if self.tokens_micro >= max_micro {
            self.last_refill = now;
        } else {
            // Advance by exact whole microseconds credited so sub-us remainders never drift.
            self.last_refill += Duration::from_micros(elapsed_us);
        }
    }

    pub(crate) fn check_available(&mut self, now: Instant) -> Result<(), (u64, u64)> {
        if self.rate_per_sec == 0 || self.burst == 0 {
            return Err((60, 60_000));
        }
        self.refill(now);
        if self.tokens_micro >= MICRO_TOKENS_PER_UNIT {
            Ok(())
        } else {
            let deficit_micro = MICRO_TOKENS_PER_UNIT - self.tokens_micro;
            let wait_us = deficit_micro.div_ceil(u64::from(self.rate_per_sec));
            let retry_after_ms = wait_us.div_ceil(1_000).max(1);
            let retry_after_secs = retry_after_ms.div_ceil(1_000).max(1);
            Err((retry_after_secs, retry_after_ms))
        }
    }

    pub(crate) fn consume(&mut self) {
        self.tokens_micro = self.tokens_micro.saturating_sub(MICRO_TOKENS_PER_UNIT);
    }

    pub(crate) fn try_acquire(&mut self, now: Instant) -> Result<(), (u64, u64)> {
        self.check_available(now)?;
        self.consume();
        Ok(())
    }

    /// Refill up to `now` and return `true` when this bucket is back at full burst capacity
    /// so pruning it loses zero rate-limit state.
    pub(crate) fn is_idle_full(&mut self, now: Instant) -> bool {
        if self.rate_per_sec == 0 || self.burst == 0 {
            return false;
        }
        self.refill(now);
        let max_micro = u64::from(self.burst).saturating_mul(MICRO_TOKENS_PER_UNIT);
        self.tokens_micro >= max_micro
    }
}

#[derive(Copy, Clone, Debug)]
pub(super) struct LiveJobCharge {
    pub(super) tenant_id: ProjectId,
    pub(super) shard_id: ShardId,
    pub(super) tier: JobTier,
    pub(super) memory_mib: u64,
    /// Monotonic commit generation when this live job charge was recorded (ABA guard for B8).
    pub(super) commit_gen: u64,
}

#[derive(Copy, Clone, Debug)]
pub(super) struct KnownRequestEntry {
    pub(super) job_id: JobId,
    pub(super) deadline_unix_ms: u64,
    inserted_seq: u64,
}

#[derive(Copy, Clone, Debug)]
pub(super) struct PendingReservation {
    pub(super) tenant_id: ProjectId,
    pub(super) shard_id: ShardId,
    pub(super) request_id: RequestId,
    pub(super) tier: JobTier,
    pub(super) memory_mib: u64,
}

#[derive(Default)]
pub(super) struct QuotaAccountingState {
    /// Monotonic generation bumped on every committed live job charge so concurrent stale
    /// shard snapshots in `reconcile_shard` never evict freshly committed jobs (B8).
    pub(super) commit_gen: u64,
    /// Monotonic sequence for bounded LRU-like eviction of `known_requests` (M5).
    known_req_seq: u64,
    /// Shards that have been reconciled at least once after API cold start (M5).
    pub(super) reconciled_shards: HashSet<ShardId>,
    /// Live (non-exited) jobs known to be charged against tenant quotas.
    pub(super) tracked_live: HashMap<JobId, LiveJobCharge>,
    /// In-flight speculative reservations preventing concurrent TOCTOU overshoot.
    pub(super) pending: HashMap<u64, PendingReservation>,
    /// In-flight `(shard_id, tenant_id, request_id)` refcounts so concurrent retries of an
    /// in-flight request are not falsely rejected with `403 quota_exceeded` (M5).
    pub(super) pending_requests: HashMap<(ShardId, ProjectId, RequestId), usize>,
    /// Seen `(shard_id, tenant_id, request_id)` entries so idempotent retries are
    /// never double-charged or rejected when the tenant is at its quota cap.
    pub(super) known_requests: HashMap<(ShardId, ProjectId, RequestId), KnownRequestEntry>,
}

impl QuotaAccountingState {
    pub(super) fn shard_usage(
        &self,
        shard_id: ShardId,
        tenant_id: ProjectId,
        tier: JobTier,
    ) -> (u32, u64) {
        let mut jobs = 0u32;
        let mut mem = 0u64;
        for c in self.tracked_live.values() {
            if c.shard_id == shard_id && c.tenant_id == tenant_id && c.tier == tier {
                jobs = jobs.saturating_add(1);
                mem = mem.saturating_add(c.memory_mib);
            }
        }
        for p in self.pending.values() {
            if p.shard_id == shard_id && p.tenant_id == tenant_id && p.tier == tier {
                jobs = jobs.saturating_add(1);
                mem = mem.saturating_add(p.memory_mib);
            }
        }
        (jobs, mem)
    }

    pub(super) fn is_known_or_inflight(
        &self,
        shard_id: ShardId,
        tenant_id: ProjectId,
        request_id: RequestId,
        now_unix_ms: u64,
    ) -> bool {
        let key = (shard_id, tenant_id, request_id);
        if self.pending_requests.contains_key(&key) {
            return true;
        }
        self.known_requests
            .get(&key)
            .is_some_and(|e| e.deadline_unix_ms >= now_unix_ms && !e.job_id.is_zero())
    }

    pub(super) fn insert_known_request(
        &mut self,
        shard_id: ShardId,
        tenant_id: ProjectId,
        request_id: RequestId,
        job_id: JobId,
        raw_deadline_unix_ms: u64,
        now_unix_ms: u64,
    ) {
        let bounded_deadline =
            raw_deadline_unix_ms.min(now_unix_ms.saturating_add(MAX_KNOWN_REQUEST_TTL_MS));
        self.known_req_seq = self.known_req_seq.saturating_add(1);
        let seq = self.known_req_seq;
        self.known_requests.insert(
            (shard_id, tenant_id, request_id),
            KnownRequestEntry {
                job_id,
                deadline_unix_ms: bounded_deadline,
                inserted_seq: seq,
            },
        );
        self.enforce_known_requests_cap(now_unix_ms);
    }

    pub(super) fn remove_pending_reservation(&mut self, reservation_id: u64) {
        if let Some(p) = self.pending.remove(&reservation_id) {
            let key = (p.shard_id, p.tenant_id, p.request_id);
            if let Some(count) = self.pending_requests.get_mut(&key) {
                if *count <= 1 {
                    self.pending_requests.remove(&key);
                } else {
                    *count -= 1;
                }
            }
        }
    }

    pub(super) fn enforce_known_requests_cap(&mut self, now_unix_ms: u64) {
        if self.known_requests.len() > 4096 {
            self.known_requests
                .retain(|_, v| v.deadline_unix_ms >= now_unix_ms);
        }
        if self.known_requests.len() > MAX_KNOWN_REQUESTS {
            // Evict oldest ~10% of entries deterministically by `inserted_seq`.
            let target_evict = (self.known_requests.len() - MAX_KNOWN_REQUESTS)
                .saturating_add(MAX_KNOWN_REQUESTS / 10);
            let mut seqs: Vec<u64> = self
                .known_requests
                .values()
                .map(|e| e.inserted_seq)
                .collect();
            let nth = target_evict.min(seqs.len().saturating_sub(1));
            let (_, cutoff, _) = seqs.select_nth_unstable(nth);
            let cutoff_seq = *cutoff;
            self.known_requests
                .retain(|_, v| v.inserted_seq > cutoff_seq);
        }
    }
}

/// RAII quota reservation guard returned by [`TenantRegistry::try_reserve_create`].
///
/// Calling [`QuotaReservation::commit`] promotes the speculative charge into a live job
/// entry (or drops it cleanly when `deduplicated == true`). Dropping without committing
/// automatically releases the speculative reservation on RPC failure.
pub struct QuotaReservation {
    pub(super) inner: Option<ActiveReservation>,
}

pub(super) struct ActiveReservation {
    pub(super) accounting: Arc<Mutex<QuotaAccountingState>>,
    pub(super) reservation_id: u64,
    pub(super) tenant_id: ProjectId,
    pub(super) shard_id: ShardId,
    pub(super) request_id: RequestId,
    pub(super) tier: JobTier,
    pub(super) memory_mib: u64,
    pub(super) deadline_unix_ms: u64,
    pub(super) now_unix_ms: u64,
}

impl QuotaReservation {
    /// Construct a no-op reservation (for unmonitored legacy requests or cached idempotent hits).
    pub(crate) fn noop() -> Self {
        Self { inner: None }
    }

    /// The create behind this reservation passed the rate limit and the quota.
    pub fn is_charged(&self) -> bool {
        self.inner.is_some()
    }

    /// Commit the reservation after the shard log accepted the request.
    ///
    /// If `deduplicated` is `true`, no new live charge is recorded so idempotent retries
    /// are never double-counted.
    pub fn commit(mut self, job_id: JobId, deduplicated: bool) {
        if let Some(active) = self.inner.take() {
            let mut guard = active.accounting.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove_pending_reservation(active.reservation_id);
            guard.insert_known_request(
                active.shard_id,
                active.tenant_id,
                active.request_id,
                job_id,
                active.deadline_unix_ms,
                active.now_unix_ms,
            );
            if !deduplicated {
                guard.commit_gen = guard.commit_gen.saturating_add(1);
                let commit_gen = guard.commit_gen;
                guard.tracked_live.insert(
                    job_id,
                    LiveJobCharge {
                        tenant_id: active.tenant_id,
                        shard_id: active.shard_id,
                        tier: active.tier,
                        memory_mib: active.memory_mib,
                        commit_gen,
                    },
                );
            }
        }
    }
}

impl Drop for QuotaReservation {
    fn drop(&mut self) {
        if let Some(active) = self.inner.take() {
            let mut guard = active.accounting.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove_pending_reservation(active.reservation_id);
        }
    }
}
