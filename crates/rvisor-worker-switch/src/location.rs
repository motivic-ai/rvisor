//! Location lookup trait, monotonic `PlacementEpoch` location cache,
//! immediate departed-worker eviction, and TTL backstop.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::RwLock;

use rvisor_protocol::{JobId, PlacementEpoch, WorkerId};

/// Authoritative location record returned by the placement lookup interface.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LocationEntry {
    pub job_id: JobId,
    pub worker_id: WorkerId,
    pub worker_addr: SocketAddr,
    pub region_id: u16,
    pub epoch: PlacementEpoch,
    pub network_id: u64,
}

/// Read interface for resolving a `JobId` to its current worker, epoch, and network.
///
/// Backed by the owning request-log shard's placement table in production (`C1`),
/// or by [`InMemoryLocationDirectory`] in standalone / unit / acceptance tests.
pub trait LocationLookup: Send + Sync {
    /// Look up the placement record for `job_id`.
    fn lookup(&self, job_id: JobId) -> Option<LocationEntry>;
}

/// Thread-safe in-memory mock of the placement lookup directory.
#[derive(Default)]
pub struct InMemoryLocationDirectory {
    entries: RwLock<HashMap<JobId, LocationEntry>>,
}

impl InMemoryLocationDirectory {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert or update a sandbox's placement entry (enforcing monotonic epochs).
    pub fn upsert(&self, entry: LocationEntry) -> bool {
        let mut map = self.entries.write().unwrap();
        if let Some(existing) = map.get(&entry.job_id)
            && existing.epoch > entry.epoch
        {
            return false;
        }
        map.insert(entry.job_id, entry);
        true
    }

    /// Remove a sandbox's placement entry on exit.
    pub fn remove(&self, job_id: JobId) -> Option<LocationEntry> {
        self.entries.write().unwrap().remove(&job_id)
    }

    /// Remove all entries belonging to a departed worker.
    pub fn remove_worker(&self, worker_id: WorkerId) -> usize {
        let mut map = self.entries.write().unwrap();
        let before = map.len();
        map.retain(|_, v| v.worker_id != worker_id);
        before - map.len()
    }
}

impl LocationLookup for InMemoryLocationDirectory {
    fn lookup(&self, job_id: JobId) -> Option<LocationEntry> {
        self.entries.read().unwrap().get(&job_id).copied()
    }
}

#[derive(Copy, Clone, Debug)]
struct CachedLocation {
    entry: LocationEntry,
    expires_at_ms: u64,
}

/// Per-switch location cache with monotonic `PlacementEpoch` enforcement,
/// immediate eviction on worker departure (`on_worker_departed`), and a
/// configurable TTL backstop.
pub struct LocationCache {
    entries: HashMap<JobId, CachedLocation>,
    ttl_ms: u64,
}

impl LocationCache {
    /// Create a cache with the given TTL backstop in milliseconds.
    pub fn new(ttl_ms: u64) -> Self {
        Self {
            entries: HashMap::new(),
            ttl_ms,
        }
    }

    /// Look up a fresh (non-expired) cached location entry.
    pub fn get(&self, job_id: JobId, now_ms: u64) -> Option<LocationEntry> {
        let cached = self.entries.get(&job_id)?;
        if now_ms >= cached.expires_at_ms {
            return None;
        }
        Some(cached.entry)
    }

    /// Insert or update an entry if its `PlacementEpoch` is `>=` the cached epoch.
    ///
    /// Returns `true` if the cache was updated, or `false` if dropped as stale.
    pub fn upsert(&mut self, entry: LocationEntry, now_ms: u64) -> bool {
        self.upsert_with_remaining_ttl(entry, self.ttl_ms, now_ms)
    }

    /// Insert or update an entry with an explicit remaining TTL in milliseconds (clamped to
    /// `self.ttl_ms`), preserving monotonic `PlacementEpoch` ordering.
    pub fn upsert_with_remaining_ttl(
        &mut self,
        entry: LocationEntry,
        remaining_ttl_ms: u64,
        now_ms: u64,
    ) -> bool {
        if remaining_ttl_ms == 0 {
            return false;
        }
        if let Some(existing) = self.entries.get(&entry.job_id)
            && entry.epoch < existing.entry.epoch
        {
            return false;
        }
        let ttl = remaining_ttl_ms.min(self.ttl_ms);
        self.entries.insert(
            entry.job_id,
            CachedLocation {
                entry,
                expires_at_ms: now_ms.saturating_add(ttl),
            },
        );
        true
    }

    /// Export all non-expired entries together with their remaining TTL in milliseconds
    /// relative to `now_ms`.
    pub fn export_fresh(&self, now_ms: u64) -> Vec<(LocationEntry, u64)> {
        let mut out: Vec<(LocationEntry, u64)> = self
            .entries
            .values()
            .filter_map(|c| {
                let rem = c.expires_at_ms.saturating_sub(now_ms);
                (rem > 0).then_some((c.entry, rem))
            })
            .collect();
        out.sort_by_key(|(e, _)| (e.job_id.shard, e.job_id.sequence));
        out
    }

    /// Apply a `Moved` control update from a peer switch or edge.
    ///
    /// Only advances the cached entry if `new_epoch > existing.epoch` (preventing
    /// routing loops from stale replies). Preserves the cached `network_id` if
    /// already known; if absent from the cache, drops/defers so a fresh lookup
    /// fetches the authoritative `network_id`.
    pub fn apply_moved(
        &mut self,
        job_id: JobId,
        new_worker_id: WorkerId,
        new_worker_addr: SocketAddr,
        new_region_id: u16,
        new_epoch: PlacementEpoch,
        now_ms: u64,
    ) -> bool {
        let Some(existing) = self.entries.get_mut(&job_id) else {
            return false;
        };
        if new_epoch <= existing.entry.epoch {
            return false;
        }
        existing.entry.worker_id = new_worker_id;
        existing.entry.worker_addr = new_worker_addr;
        existing.entry.region_id = new_region_id;
        existing.entry.epoch = new_epoch;
        existing.expires_at_ms = now_ms.saturating_add(self.ttl_ms);
        true
    }

    /// Immediately evict all cached entries pointing to `worker_id` when
    /// membership reports the worker departed.
    pub fn on_worker_departed(&mut self, worker_id: WorkerId) -> usize {
        let before = self.entries.len();
        self.entries.retain(|_, v| v.entry.worker_id != worker_id);
        before - self.entries.len()
    }

    /// Evict a single sandbox entry.
    pub fn remove(&mut self, job_id: JobId) -> Option<LocationEntry> {
        self.entries.remove(&job_id).map(|c| c.entry)
    }

    /// Number of entries currently stored in the cache.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if the cache holds no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monotonic_epoch_ttl_and_worker_departure_eviction() {
        let mut cache = LocationCache::new(10_000);
        let id = JobId::new(1, 5);
        let addr1: SocketAddr = "127.0.0.1:4000".parse().unwrap();
        let addr2: SocketAddr = "127.0.0.1:4001".parse().unwrap();

        let e2 = LocationEntry {
            job_id: id,
            worker_id: 10,
            worker_addr: addr1,
            region_id: 1,
            epoch: PlacementEpoch(2),
            network_id: 77,
        };
        assert!(cache.upsert(e2, 100));

        // Stale epoch 1 must be rejected!
        let mut stale = e2;
        stale.epoch = PlacementEpoch(1);
        stale.worker_id = 99;
        assert!(!cache.upsert(stale, 105));
        assert_eq!(cache.get(id, 110).unwrap().worker_id, 10);

        // Moved to epoch 3 updates immediately
        assert!(cache.apply_moved(id, 20, addr2, 1, PlacementEpoch(3), 200));
        assert_eq!(cache.get(id, 250).unwrap().worker_id, 20);
        assert_eq!(cache.get(id, 250).unwrap().epoch, PlacementEpoch(3));

        // Stale moved (epoch 2) rejected
        assert!(!cache.apply_moved(id, 10, addr1, 1, PlacementEpoch(2), 300));
        assert_eq!(cache.get(id, 300).unwrap().worker_id, 20);

        // TTL backstop expires after 10_000 ms
        assert!(cache.get(id, 10_200).is_none());

        // Worker departure evicts immediately even before TTL
        assert_eq!(cache.on_worker_departed(20), 1);
        assert!(cache.is_empty());
    }
}
