use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

use rvisor_protocol::ProjectId;

use crate::tenancy::TokenBucket;

use super::{
    DEFAULT_INGRESS_SIGN_BURST, DEFAULT_INGRESS_SIGN_RATE_PER_SEC, MAX_SIGN_RATE_LIMITER_BUCKETS,
};

/// Per-tenant token-bucket rate limit configuration for `POST /v1/internal/ingress/sign`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct IngressSignRateLimit {
    /// Sustained signing rate in requests/sec per tenant (`0` rejects all signing calls).
    pub rate_per_sec: u32,
    /// Maximum burst tokens per tenant when `rate_per_sec > 0` (clamped `>= 1`).
    pub burst: u32,
}

impl IngressSignRateLimit {
    /// Construct a per-tenant signing rate limit.
    pub const fn new(rate_per_sec: u32, burst: u32) -> Self {
        Self {
            rate_per_sec,
            burst,
        }
    }

    /// Effectively unbounded signing rate limit (convenient for throughput benchmarks).
    pub const fn unlimited() -> Self {
        Self {
            rate_per_sec: u32::MAX,
            burst: u32::MAX,
        }
    }
}

impl Default for IngressSignRateLimit {
    fn default() -> Self {
        Self {
            rate_per_sec: DEFAULT_INGRESS_SIGN_RATE_PER_SEC,
            burst: DEFAULT_INGRESS_SIGN_BURST,
        }
    }
}

struct SignBucketEntry {
    bucket: TokenBucket,
    last_seen: Instant,
}

/// Bounded, thread-safe per-tenant token-bucket limiter for `POST /v1/internal/ingress/sign`.
///
/// Enforces a hard upper bound on tracked buckets (`max_buckets`), pruning fully refilled
/// idle buckets first and falling back to evicting the oldest-accessed entry when saturated.
pub(crate) struct SignRateLimiter {
    config: IngressSignRateLimit,
    max_buckets: usize,
    buckets: Mutex<HashMap<ProjectId, SignBucketEntry>>,
}

impl SignRateLimiter {
    pub(crate) fn new(config: IngressSignRateLimit) -> Self {
        Self::new_with_max_buckets(config, MAX_SIGN_RATE_LIMITER_BUCKETS)
    }

    pub(crate) fn new_with_max_buckets(config: IngressSignRateLimit, max_buckets: usize) -> Self {
        Self {
            config,
            max_buckets: max_buckets.max(1),
            buckets: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn try_acquire(&self, tenant_id: ProjectId, now: Instant) -> Result<(), (u64, u64)> {
        let mut guard = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get_mut(&tenant_id) {
            entry.last_seen = now;
            return entry.bucket.try_acquire(now);
        }

        if guard.len() >= self.max_buckets {
            // 1. First prune buckets that have fully refilled back to burst capacity.
            guard.retain(|_, entry| !entry.bucket.is_idle_full(now));

            // 2. If still at capacity, evict the oldest-accessed entry deterministically.
            while guard.len() >= self.max_buckets {
                let oldest = guard
                    .iter()
                    .min_by_key(|(tid, entry)| (entry.last_seen, **tid))
                    .map(|(&tid, _)| tid);
                match oldest {
                    Some(tid) => {
                        guard.remove(&tid);
                    }
                    None => break,
                }
            }
        }

        let entry = guard.entry(tenant_id).or_insert_with(|| SignBucketEntry {
            bucket: TokenBucket::new(self.config.rate_per_sec, self.config.burst, now),
            last_seen: now,
        });
        entry.last_seen = now;
        entry.bucket.try_acquire(now)
    }

    #[cfg(test)]
    pub(crate) fn bucket_count(&self) -> usize {
        self.buckets.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}
