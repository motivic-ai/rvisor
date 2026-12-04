//! Bounded capacity (deterministic oldest-version FIFO eviction) and deterministic per-entry TTL
//! tracking for [`super::DictObject`].
//!
//! Both secondary indexes (`fifo_order` and `expiry_order`) are `None` when their corresponding
//! setting is `0`, keeping hot-path overhead to a single branch on unbounded, non-expiring dicts.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use super::DictEntry;
use crate::util::FastBuildHasher;

pub(super) struct DictRetention {
    max_entries: u64,
    default_ttl_ms: u64,
    /// Ordered by `(entry.version, key)` for deterministic oldest-first eviction.
    /// Present only when `max_entries > 0`.
    fifo_order: Option<BTreeSet<(u64, Arc<[u8]>)>>,
    /// Ordered by `(entry.expires_at_ms, key)` for O(log N) expiry sweeps and proactive reaping.
    /// Present only when `default_ttl_ms > 0`.
    expiry_order: Option<BTreeSet<(u64, Arc<[u8]>)>>,
}

impl DictRetention {
    pub(super) fn new(max_entries: u64, default_ttl_ms: u64) -> Self {
        Self {
            max_entries,
            default_ttl_ms,
            fifo_order: (max_entries > 0).then(BTreeSet::new),
            expiry_order: (default_ttl_ms > 0).then(BTreeSet::new),
        }
    }

    #[inline]
    pub(super) fn max_entries(&self) -> u64 {
        self.max_entries
    }

    #[inline]
    pub(super) fn default_ttl_ms(&self) -> u64 {
        self.default_ttl_ms
    }

    /// Compute the deterministic absolute expiry timestamp (`0` = never expires) for a new/updated
    /// live entry written at `now_ms`.
    #[inline]
    pub(super) fn compute_expires_at_ms(&self, now_ms: u64) -> u64 {
        if self.default_ttl_ms == 0 {
            0
        } else {
            now_ms.saturating_add(self.default_ttl_ms).max(1)
        }
    }

    #[inline]
    pub(super) fn has_expiring_entries(&self) -> bool {
        self.expiry_order.as_ref().is_some_and(|s| !s.is_empty())
    }

    /// Update retention indexes after inserting or overwriting a live entry.
    #[inline]
    pub(super) fn on_put(
        &mut self,
        key: &[u8],
        prev_live: Option<(u64, u64)>,
        new_version: u64,
        new_expires_at_ms: u64,
    ) {
        if self.fifo_order.is_none() && self.expiry_order.is_none() {
            return;
        }
        let key_arc: Arc<[u8]> = Arc::from(key);
        if let Some(ref mut fifo) = self.fifo_order {
            if let Some((old_ver, _)) = prev_live {
                fifo.remove(&(old_ver, Arc::clone(&key_arc)));
            }
            fifo.insert((new_version, Arc::clone(&key_arc)));
        }
        if let Some(ref mut exp) = self.expiry_order {
            if let Some((_, old_exp)) = prev_live
                && old_exp != 0
            {
                exp.remove(&(old_exp, Arc::clone(&key_arc)));
            }
            if new_expires_at_ms != 0 {
                exp.insert((new_expires_at_ms, key_arc));
            }
        }
    }

    /// Update retention indexes after removing or tombstoning a previously live entry.
    #[inline]
    pub(super) fn on_remove(&mut self, old_version: u64, old_expires_at_ms: u64, key: &[u8]) {
        if self.fifo_order.is_none() && self.expiry_order.is_none() {
            return;
        }
        let key_arc: Arc<[u8]> = Arc::from(key);
        if let Some(ref mut fifo) = self.fifo_order {
            fifo.remove(&(old_version, Arc::clone(&key_arc)));
        }
        if let Some(ref mut exp) = self.expiry_order
            && old_expires_at_ms != 0
        {
            exp.remove(&(old_expires_at_ms, key_arc));
        }
    }

    #[inline]
    pub(super) fn remove_fifo(&mut self, old_version: u64, key: &[u8]) {
        if let Some(ref mut fifo) = self.fifo_order {
            fifo.remove(&(old_version, Arc::from(key)));
        }
    }

    #[inline]
    pub(super) fn remove_expiry(&mut self, old_expires_at_ms: u64, key: &[u8]) {
        if let Some(ref mut exp) = self.expiry_order
            && old_expires_at_ms != 0
        {
            exp.remove(&(old_expires_at_ms, Arc::from(key)));
        }
    }

    /// Pop the oldest live entry `(version, key)` for deterministic capacity eviction.
    #[inline]
    pub(super) fn pop_oldest_fifo(&mut self) -> Option<(u64, Arc<[u8]>)> {
        self.fifo_order.as_mut()?.pop_first()
    }

    /// Pop the next expired entry `(expires_at_ms, key)` with `expires_at_ms <= now_ms`.
    #[inline]
    pub(super) fn pop_next_expired(&mut self, now_ms: u64) -> Option<(u64, Arc<[u8]>)> {
        let exp = self.expiry_order.as_mut()?;
        let &(first_exp, _) = exp.first()?;
        if first_exp > now_ms {
            return None;
        }
        exp.pop_first()
    }

    /// Count how many tracked entries have `expires_at_ms <= now_ms` without mutating.
    #[inline]
    pub(super) fn count_expired_at(&self, now_ms: u64) -> u64 {
        let Some(ref exp) = self.expiry_order else {
            return 0;
        };
        let mut count = 0u64;
        for &(ts, _) in exp {
            if ts > now_ms {
                break;
            }
            count += 1;
        }
        count
    }

    /// Collect up to `max_keys` expired keys (`expires_at_ms <= now_ms`) in expiry order without
    /// mutating state (used by `tick_reaper` to check for expired entries before proposing
    /// `WAL_CMD_DICT_SWEEP_EXPIRED`).
    pub(super) fn expired_keys_batch(&self, now_ms: u64, max_keys: usize) -> Vec<Vec<u8>> {
        let Some(ref exp) = self.expiry_order else {
            return Vec::new();
        };
        if max_keys == 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        for (ts, key) in exp {
            if *ts > now_ms || out.len() >= max_keys {
                break;
            }
            out.push(key.to_vec());
        }
        out
    }

    pub(super) fn clear(&mut self) {
        if let Some(ref mut fifo) = self.fifo_order {
            fifo.clear();
        }
        if let Some(ref mut exp) = self.expiry_order {
            exp.clear();
        }
    }

    /// Rebuild `fifo_order` and `expiry_order` deterministically after a snapshot restore.
    pub(super) fn rebuild_from_map(&mut self, map: &HashMap<Vec<u8>, DictEntry, FastBuildHasher>) {
        self.clear();
        if self.fifo_order.is_none() && self.expiry_order.is_none() {
            return;
        }
        for (key, entry) in map {
            if entry.value.is_none() {
                continue;
            }
            let key_arc: Arc<[u8]> = Arc::from(key.as_slice());
            if let Some(ref mut fifo) = self.fifo_order {
                fifo.insert((entry.version, Arc::clone(&key_arc)));
            }
            if let Some(ref mut exp) = self.expiry_order
                && entry.expires_at_ms != 0
            {
                exp.insert((entry.expires_at_ms, key_arc));
            }
        }
    }
}

#[cfg(test)]
#[path = "retention_test.rs"]
mod tests;
