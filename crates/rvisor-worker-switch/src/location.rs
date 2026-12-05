//! Location lookup trait, monotonic `PlacementEpoch` location cache,
//! immediate departed-worker eviction, and TTL backstop.

use std::collections::HashMap;
use std::fmt;
use std::net::SocketAddr;
use std::sync::RwLock;

use rvisor_protocol::{JobId, PlacementEpoch, ProjectId, WorkerId};

/// Maximum number of private meshes a sandbox may belong to simultaneously.
pub const MAX_MESH_MEMBERSHIPS: usize = 4;

/// Maximum byte length of a single RFC 1035 DNS label.
pub(crate) const MAX_DNS_LABEL_LEN: usize = 63;

/// High bit distinguishing mesh IDs from home network IDs.
pub const MESH_ID_BIT: u64 = 1 << 63;

/// Validate and normalize a mesh membership DNS label.
///
/// A valid label is 1 to 63 ASCII bytes of `a-z` (case-insensitive on input, stored lowercase),
/// `0-9`, and `-`, not starting or ending with `-`.
pub(crate) fn validate_mesh_name(raw: &str) -> Result<String, &'static str> {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_DNS_LABEL_LEN {
        return Err("mesh name must be 1 to 63 bytes");
    }
    if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
        return Err("mesh name must not start or end with '-'");
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
    {
        return Err("mesh name contains invalid DNS label character");
    }
    Ok(raw.to_ascii_lowercase())
}

/// Errors returned by [`MeshSet::new`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum MeshSetError {
    TooMany { count: usize, max: usize },
    Duplicate(u64),
    MissingMeshBit(u64),
}

impl fmt::Display for MeshSetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooMany { count, max } => {
                write!(f, "too many mesh memberships: {count} (max {max})")
            }
            Self::Duplicate(id) => write!(f, "duplicate mesh id: {id:#x}"),
            Self::MissingMeshBit(id) => {
                write!(f, "mesh id {id:#x} does not have MESH_ID_BIT set")
            }
        }
    }
}

impl std::error::Error for MeshSetError {}

/// Bounded, insertion-ordered set of mesh IDs (all having [`MESH_ID_BIT`] set).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct MeshSet {
    ids: [u64; MAX_MESH_MEMBERSHIPS],
    len: u8,
}

impl MeshSet {
    /// Empty membership set.
    pub const EMPTY: Self = Self {
        ids: [0; MAX_MESH_MEMBERSHIPS],
        len: 0,
    };

    /// Build a validated [`MeshSet`] from a slice of mesh IDs, preserving insertion order.
    pub fn new(ids: &[u64]) -> Result<Self, MeshSetError> {
        if ids.len() > MAX_MESH_MEMBERSHIPS {
            return Err(MeshSetError::TooMany {
                count: ids.len(),
                max: MAX_MESH_MEMBERSHIPS,
            });
        }
        let mut buf = [0u64; MAX_MESH_MEMBERSHIPS];
        let mut len = 0usize;
        for &id in ids {
            if (id & MESH_ID_BIT) == 0 {
                return Err(MeshSetError::MissingMeshBit(id));
            }
            if buf[..len].contains(&id) {
                return Err(MeshSetError::Duplicate(id));
            }
            buf[len] = id;
            len += 1;
        }
        Ok(Self {
            ids: buf,
            len: len as u8,
        })
    }

    #[inline]
    pub fn as_slice(&self) -> &[u64] {
        &self.ids[..self.len as usize]
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.len as usize
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn contains(&self, id: u64) -> bool {
        self.as_slice().contains(&id)
    }

    #[inline]
    pub fn iter(&self) -> core::iter::Copied<core::slice::Iter<'_, u64>> {
        self.as_slice().iter().copied()
    }

    /// Return the first mesh ID in `self`'s order that `other` also contains.
    #[inline]
    pub fn first_shared(&self, other: &Self) -> Option<u64> {
        self.as_slice()
            .iter()
            .copied()
            .find(|&id| other.contains(id))
    }
}

/// Validated, lowercase DNS-label names positionally aligned with a [`MeshSet`].
///
/// Stored separately from `MeshSet` on `LocalSandbox` so the forwarding hot path never
/// touches or clones names; read only by the DNS proxy branch and live-upgrade handover.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MeshNames {
    names: [Option<String>; MAX_MESH_MEMBERSHIPS],
}

impl MeshNames {
    /// Empty (all unnamed) mesh-name table.
    pub const EMPTY: Self = Self {
        names: [None, None, None, None],
    };

    /// Validate and normalize optional mesh names for `ids`.
    ///
    /// Rejects `raw_names.len() > ids.len()`, invalid DNS labels, and duplicate names
    /// (after ASCII lowercasing). Shorter `raw_names` leaves trailing memberships unnamed.
    pub fn validate_for(ids: MeshSet, raw_names: &[Option<String>]) -> Result<Self, &'static str> {
        if raw_names.len() > ids.len() {
            return Err("mesh membership names exceed mesh id count");
        }
        let mut out: [Option<String>; MAX_MESH_MEMBERSHIPS] = Default::default();
        for (idx, entry) in raw_names.iter().enumerate() {
            if let Some(raw) = entry {
                let norm = validate_mesh_name(raw)?;
                if out[..idx]
                    .iter()
                    .any(|prev| prev.as_deref() == Some(norm.as_str()))
                {
                    return Err("duplicate mesh membership name");
                }
                out[idx] = Some(norm);
            }
        }
        Ok(Self { names: out })
    }

    /// Return the validated lowercase name for slot `index`, if present.
    #[inline]
    pub fn get(&self, index: usize) -> Option<&str> {
        self.names.get(index).and_then(|s| s.as_deref())
    }

    /// Return the prefix of optional names corresponding to a `MeshSet` of length `len`.
    #[inline]
    pub fn as_slice(&self, len: usize) -> &[Option<String>] {
        &self.names[..len.min(MAX_MESH_MEMBERSHIPS)]
    }

    /// Resolve a lowercase mesh label against the asker's `ids` and names.
    #[inline]
    pub fn find_mesh_id(&self, ids: MeshSet, mesh_label: &str) -> Option<u64> {
        ids.as_slice()
            .iter()
            .copied()
            .zip(self.names.iter())
            .find_map(|(id, name)| (name.as_deref() == Some(mesh_label)).then_some(id))
    }
}

/// Atomic membership update passed to [`crate::Switch::set_mesh_memberships`] and
/// [`crate::Switch::prepare_move_in`]: a [`MeshSet`] of mesh IDs together with optional
/// DNS-label names aligned by index.
///
/// Bare [`MeshSet`] values convert via [`From<MeshSet>`] with all memberships unnamed so
/// existing callers keep compiling unchanged. Name label syntax, uniqueness, and length
/// bounds are validated atomically before any state is mutated.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MeshMemberships {
    pub ids: MeshSet,
    pub names: Vec<Option<String>>,
}

impl MeshMemberships {
    /// Construct a membership update where every entry carries a mesh name.
    pub fn named(entries: &[(u64, &str)]) -> Result<Self, MeshSetError> {
        let raw_ids: Vec<u64> = entries.iter().map(|&(id, _)| id).collect();
        let ids = MeshSet::new(&raw_ids)?;
        let names = entries
            .iter()
            .map(|&(_, name)| Some(name.to_owned()))
            .collect();
        Ok(Self { ids, names })
    }

    /// Construct a membership update from an existing [`MeshSet`] and an iterator of optional names.
    pub fn with_names<I, S>(ids: MeshSet, names: I) -> Self
    where
        I: IntoIterator<Item = Option<S>>,
        S: Into<String>,
    {
        Self {
            ids,
            names: names.into_iter().map(|n| n.map(Into::into)).collect(),
        }
    }
}

impl From<MeshSet> for MeshMemberships {
    fn from(ids: MeshSet) -> Self {
        Self {
            ids,
            names: Vec::new(),
        }
    }
}

/// Authoritative location record returned by the placement lookup interface.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LocationEntry {
    pub job_id: JobId,
    pub worker_id: WorkerId,
    pub worker_addr: SocketAddr,
    pub region_id: u16,
    pub epoch: PlacementEpoch,
    pub tenant_id: ProjectId,
    pub environment_id: u32,
    pub network_id: u64,
    pub mesh_ids: MeshSet,
}

/// Result of a non-blocking [`LocationLookup::lookup_or_pending`] query.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum LocationAnswer {
    /// A usable placement entry is available immediately.
    Found(LocationEntry),
    /// No placement entry is available and no background fetch is queued or in flight
    /// (for example a negative or error-backoff mark, a full pending queue, or a static
    /// directory).
    Absent,
    /// No placement entry is available yet, and a background fetch for this job is queued
    /// or in flight.
    Pending,
}

/// Read interface for resolving a `JobId` to its current worker, epoch, and network.
///
/// Backed by the owning request-log shard's placement table in production (`C1`),
/// or by [`InMemoryLocationDirectory`] in standalone / unit / acceptance tests.
pub trait LocationLookup: Send + Sync {
    /// Look up the placement record for `job_id`.
    fn lookup(&self, job_id: JobId) -> Option<LocationEntry>;

    /// Non-blocking three-way lookup distinguishing an absent entry from one whose background
    /// fetch is queued or in flight.
    fn lookup_or_pending(&self, job_id: JobId) -> LocationAnswer {
        match self.lookup(job_id) {
            Some(entry) => LocationAnswer::Found(entry),
            None => LocationAnswer::Absent,
        }
    }

    /// As [`Self::lookup_or_pending`], on behalf of `requester` (the local sandbox whose frame
    /// or DNS query needs the answer). A directory may bound what one requester can have
    /// outstanding.
    fn lookup_or_pending_for(&self, job_id: JobId, requester: JobId) -> LocationAnswer {
        let _ = requester;
        self.lookup_or_pending(job_id)
    }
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
    seq: u64,
}

/// Per-switch location cache with monotonic `PlacementEpoch` enforcement,
/// immediate eviction on worker departure (`on_worker_departed`), a
/// configurable TTL backstop, and a hard cap on live entries.
///
/// An expired entry is the same as no entry, for every method. Expired entries are dropped by
/// a sweep, which runs when the number of entries stored reaches a mark or exceeds
/// `max_entries`; the mark is then set to twice what the sweep kept, [`LocationCache::SWEEP_FLOOR`]
/// at least (clamped to `max_entries + 1`). If live non-expired entries still exceed
/// `max_entries` after sweeping expired entries, the oldest entries (by expiry then insertion
/// order) are evicted so memory stays strictly bounded.
pub struct LocationCache {
    entries: HashMap<JobId, CachedLocation>,
    ttl_ms: u64,
    sweep_at: usize,
    max_entries: usize,
    next_seq: u64,
}

impl LocationCache {
    /// Stored entries below which no sweep for expired ones runs.
    pub const SWEEP_FLOOR: usize = 1024;

    /// Default hard upper bound on live entries retained in the cache.
    pub const DEFAULT_MAX_ENTRIES: usize = 65_536;

    /// Create a cache with the given TTL backstop in milliseconds and
    /// [`Self::DEFAULT_MAX_ENTRIES`] capacity.
    pub fn new(ttl_ms: u64) -> Self {
        Self {
            entries: HashMap::new(),
            ttl_ms,
            sweep_at: Self::SWEEP_FLOOR,
            max_entries: Self::DEFAULT_MAX_ENTRIES,
            next_seq: 0,
        }
    }

    /// Configure the hard upper bound on live entries (clamped to at least 1).
    pub fn with_max_entries(mut self, max_entries: usize) -> Self {
        self.max_entries = max_entries.max(1);
        self.sweep_at = self.sweep_at.min(self.max_entries.saturating_add(1));
        self
    }

    /// Return the configured hard upper bound on live entries.
    pub const fn max_entries(&self) -> usize {
        self.max_entries
    }

    /// Look up a fresh (non-expired) cached location entry.
    pub fn get(&self, job_id: JobId, now_ms: u64) -> Option<LocationEntry> {
        self.get_ref(job_id, now_ms).copied()
    }

    /// Look up a reference to a fresh (non-expired) cached location entry.
    pub fn get_ref(&self, job_id: JobId, now_ms: u64) -> Option<&LocationEntry> {
        let cached = self.entries.get(&job_id)?;
        if now_ms >= cached.expires_at_ms {
            return None;
        }
        Some(&cached.entry)
    }

    /// Insert or update an entry if its `PlacementEpoch` is `>=` the epoch of an unexpired
    /// cached entry.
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
            && now_ms < existing.expires_at_ms
            && entry.epoch < existing.entry.epoch
        {
            return false;
        }
        let ttl = remaining_ttl_ms.min(self.ttl_ms);
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        self.entries.insert(
            entry.job_id,
            CachedLocation {
                entry,
                expires_at_ms: now_ms.saturating_add(ttl),
                seq,
            },
        );
        if self.entries.len() >= self.sweep_at || self.entries.len() > self.max_entries {
            self.entries.retain(|_, c| now_ms < c.expires_at_ms);
            if self.entries.len() > self.max_entries {
                let excess = self.entries.len() - self.max_entries;
                let batch = if self.max_entries >= 32 {
                    excess.max(self.max_entries / 16)
                } else {
                    excess
                };
                let to_evict = batch.min(self.entries.len().saturating_sub(1));
                if to_evict > 0 {
                    let mut candidates: Vec<(JobId, u64, u64)> = self
                        .entries
                        .iter()
                        .filter(|&(id, _)| *id != entry.job_id)
                        .map(|(&id, c)| (id, c.expires_at_ms, c.seq))
                        .collect();
                    let evict_count = to_evict.min(candidates.len());
                    if evict_count > 0 {
                        if evict_count < candidates.len() {
                            candidates
                                .select_nth_unstable_by_key(evict_count - 1, |&(_, exp, seq)| {
                                    (exp, seq)
                                });
                        }
                        for &(id, _, _) in &candidates[..evict_count] {
                            self.entries.remove(&id);
                        }
                    }
                }
            }
            self.sweep_at = (self.entries.len() * 2)
                .max(Self::SWEEP_FLOOR)
                .min(self.max_entries.saturating_add(1));
        }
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
    /// routing loops from stale replies). Preserves the cached `tenant_id`,
    /// `environment_id`, `network_id`, and `mesh_ids` if already known; if absent
    /// from the cache or expired, drops/defers so a fresh lookup fetches the authoritative
    /// record.
    /// Renews the entry, so a sender keeps the new location for a full TTL even while the
    /// directory still has the old one. The cached memberships are renewed with it and can be
    /// older than one TTL after a move; the destination re-checks the mesh id on every frame.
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
        if now_ms >= existing.expires_at_ms || new_epoch <= existing.entry.epoch {
            return false;
        }
        existing.entry.worker_id = new_worker_id;
        existing.entry.worker_addr = new_worker_addr;
        existing.entry.region_id = new_region_id;
        existing.entry.epoch = new_epoch;
        existing.expires_at_ms = now_ms.saturating_add(self.ttl_ms);
        existing.seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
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

    /// Number of entries currently stored in the cache, expired ones not yet dropped included.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if the cache holds no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
#[path = "location_test.rs"]
mod tests;
