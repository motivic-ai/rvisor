//! Snapshot leases, family-scoped arena tracking, tenant-isolated `BlobProfile` registry, and
//! family-prefix / intra-family garbage collection (`Issue #100`).
//!
//! # Key Properties
//! - **One registry record per leased snapshot, zero per blob:** Ephemeral snapshots (build step
//!   caches, spot passes, fork-tree branches) are tracked in [`FamilyRegistry`] under a renewable
//!   TTL lease. When the lease expires, the snapshot ceases to be a root without per-blob refcounts.
//! - **One base-image pin per family:** A family pins its shared base image with a single
//!   reference while any family member is live, rather than one reference per blob.
//! - **O(1) dead-family prefix deletion:** When every member of a family has expired or been
//!   dropped, [`FamilyCollector::collect_dead_families`] deletes the entire family arena via
//!   [`FamilyArenaStore::delete_family_prefix`] with zero mark traversal and zero global root scan.
//! - **Intra-family scoped sweep:** Only long-lived families with partial survivors need a mark
//!   and sweep, scoped strictly to that family's live manifests (either direct grace-period
//!   delete or staging-tier delete).
//! - **Tenant-isolated `BlobProfile` hints:** Profiles and optional contiguous hot-set hints are
//!   stored beside immutable images/snapshots under renewable leases, keyed by
//!   `(target_blob, workload_key, tenant_id)`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobStore, FamilyArenaStore, FamilyId, IndexEnvelope,
};
use rvisor_protocol::TenantId;

use crate::clock::Clock;
use crate::error::RegistryError;
use crate::staging::{CondemnOutcome, StagingTier};

/// Lease entry for an ephemeral/cached snapshot (1 record per snapshot, 0 per blob).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotLease {
    pub snapshot_id: BlobId,
    pub family_id: Option<FamilyId>,
    /// True if permanently pinned (retained snapshot / template); false if lease-expirable.
    pub pinned: bool,
    /// Expiry timestamp in Unix ms (ignored when `pinned == true`).
    pub lease_expires_ms: u64,
    /// Estimated packed delta bytes introduced by this snapshot (for dead-share sweep triggers).
    pub added_delta_bytes: u64,
    /// Timestamp when this snapshot was dropped or expired (`None` while live).
    pub died_at_unix_ms: Option<u64>,
}

/// Family arena metadata tracked by [`FamilyRegistry`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FamilyRecord {
    pub family_id: FamilyId,
    /// Single base-image reference pinned while this family has >= 1 live member.
    pub base_image: Option<BlobId>,
    /// Live (pinned or unexpired leased) snapshots currently belonging to this family.
    pub live_snapshots: HashSet<BlobId>,
    /// Total packed delta bytes ever written into this family.
    pub total_written_bytes: u64,
    /// Estimated bytes introduced by snapshots that have expired/been dropped since last sweep.
    pub dead_snapshot_bytes: u64,
    /// Earliest death timestamp among uncollected dead snapshots in this family.
    pub earliest_death_ms: Option<u64>,
}

/// Tenant-isolated key for leased `BlobProfile` and optional hot-set hint blobs.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct ProfileHintKey {
    pub target_blob: BlobId,
    pub workload_key: String,
    pub tenant_id: TenantId,
}

/// Leased hint record attached beside an immutable image or snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LeasedProfileHint {
    pub profile_blob_id: BlobId,
    pub hot_set_hint_blob_id: Option<BlobId>,
    pub generation: u32,
    pub lease_expires_ms: u64,
}

#[derive(Default)]
struct FamilyRegistryState {
    snapshots: HashMap<BlobId, SnapshotLease>,
    families: BTreeMap<FamilyId, FamilyRecord>,
    profiles: BTreeMap<ProfileHintKey, LeasedProfileHint>,
    registry_writes: u64,
}

/// In-memory (and lock-safe) registry of leased snapshots, family arenas, and tenant-isolated
/// `BlobProfile` hints.
pub struct FamilyRegistry {
    state: RwLock<FamilyRegistryState>,
    clock: Arc<dyn Clock>,
    next_family_id: AtomicU64,
}

impl std::fmt::Debug for FamilyRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("FamilyRegistry")
            .field("snapshots", &st.snapshots.len())
            .field("families", &st.families.len())
            .field("profiles", &st.profiles.len())
            .field("registry_writes", &st.registry_writes)
            .finish()
    }
}

impl FamilyRegistry {
    /// Create a new [`FamilyRegistry`] using `clock`.
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            state: RwLock::new(FamilyRegistryState::default()),
            clock,
            next_family_id: AtomicU64::new(1),
        }
    }

    /// Allocate a new [`FamilyId`] pinning `base_image` with a single family-level reference.
    pub fn create_family(&self, base_image: Option<BlobId>) -> FamilyId {
        let fid = FamilyId(self.next_family_id.fetch_add(1, Ordering::Relaxed));
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        st.families.insert(
            fid,
            FamilyRecord {
                family_id: fid,
                base_image,
                live_snapshots: HashSet::new(),
                total_written_bytes: 0,
                dead_snapshot_bytes: 0,
                earliest_death_ms: None,
            },
        );
        st.registry_writes += 1;
        fid
    }

    /// Register a leased snapshot (1 registry write per snapshot, 0 per blob).
    pub fn register_leased_snapshot(
        &self,
        snapshot_id: BlobId,
        family_id: Option<FamilyId>,
        ttl_ms: u64,
        added_delta_bytes: u64,
    ) {
        let now = self.clock.now_unix_ms();
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        st.snapshots.insert(
            snapshot_id,
            SnapshotLease {
                snapshot_id,
                family_id,
                pinned: false,
                lease_expires_ms: now.saturating_add(ttl_ms),
                added_delta_bytes,
                died_at_unix_ms: None,
            },
        );
        if let Some(fid) = family_id
            && let Some(fam) = st.families.get_mut(&fid)
        {
            fam.live_snapshots.insert(snapshot_id);
            fam.total_written_bytes = fam.total_written_bytes.saturating_add(added_delta_bytes);
        }
        st.registry_writes += 1;
    }

    /// Register a permanently pinned snapshot (e.g. final full image or retained checkpoint).
    pub fn register_pinned_snapshot(
        &self,
        snapshot_id: BlobId,
        family_id: Option<FamilyId>,
        added_delta_bytes: u64,
    ) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        st.snapshots.insert(
            snapshot_id,
            SnapshotLease {
                snapshot_id,
                family_id,
                pinned: true,
                lease_expires_ms: u64::MAX,
                added_delta_bytes,
                died_at_unix_ms: None,
            },
        );
        if let Some(fid) = family_id
            && let Some(fam) = st.families.get_mut(&fid)
        {
            fam.live_snapshots.insert(snapshot_id);
            fam.total_written_bytes = fam.total_written_bytes.saturating_add(added_delta_bytes);
        }
        st.registry_writes += 1;
    }

    /// Renew a leased snapshot's TTL (e.g. on build step cache hit). Returns `true` if found.
    pub fn renew_snapshot_lease(&self, snapshot_id: &BlobId, ttl_ms: u64) -> bool {
        let now = self.clock.now_unix_ms();
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = st.snapshots.get_mut(snapshot_id) {
            entry.lease_expires_ms = now.saturating_add(ttl_ms);
            st.registry_writes += 1;
            true
        } else {
            false
        }
    }

    /// Explicitly drop a snapshot (e.g. an abandoned fork branch).
    pub fn drop_snapshot(&self, snapshot_id: &BlobId) -> bool {
        let now = self.clock.now_unix_ms();
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = st.snapshots.remove(snapshot_id) else {
            return false;
        };
        if let Some(fid) = entry.family_id
            && let Some(fam) = st.families.get_mut(&fid)
        {
            fam.live_snapshots.remove(snapshot_id);
            fam.dead_snapshot_bytes = fam
                .dead_snapshot_bytes
                .saturating_add(entry.added_delta_bytes);
            fam.earliest_death_ms = Some(fam.earliest_death_ms.map_or(now, |prev| prev.min(now)));
        }
        st.registry_writes += 1;
        true
    }

    /// Expire all unpinned snapshot leases whose `lease_expires_ms <= now` and update family
    /// liveness counters. Returns the number of newly expired snapshots.
    pub fn expire_leases(&self) -> usize {
        let now = self.clock.now_unix_ms();
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        let mut expired = Vec::new();
        for (&id, lease) in &st.snapshots {
            if !lease.pinned && lease.lease_expires_ms <= now {
                expired.push(id);
            }
        }
        for id in &expired {
            if let Some(entry) = st.snapshots.remove(id)
                && let Some(fid) = entry.family_id
                && let Some(fam) = st.families.get_mut(&fid)
            {
                fam.live_snapshots.remove(id);
                fam.dead_snapshot_bytes = fam
                    .dead_snapshot_bytes
                    .saturating_add(entry.added_delta_bytes);
                let death_ts = entry.lease_expires_ms.min(now);
                fam.earliest_death_ms = Some(
                    fam.earliest_death_ms
                        .map_or(death_ts, |prev| prev.min(death_ts)),
                );
            }
        }
        expired.len()
    }

    /// Return all currently live root snapshots (pinned or unexpired leased) plus single family
    /// base-image pins and active leased `BlobProfile` hint blobs.
    pub fn collect_live_roots(&self) -> Vec<BlobId> {
        let now = self.clock.now_unix_ms();
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        let mut roots = Vec::new();
        for (&id, lease) in &st.snapshots {
            if lease.pinned || lease.lease_expires_ms > now {
                roots.push(id);
            }
        }
        for fam in st.families.values() {
            if !fam.live_snapshots.is_empty()
                && let Some(base) = fam.base_image
            {
                roots.push(base);
            }
        }
        for hint in st.profiles.values() {
            if hint.lease_expires_ms > now {
                roots.push(hint.profile_blob_id);
                if let Some(hot) = hint.hot_set_hint_blob_id {
                    roots.push(hot);
                }
            }
        }
        roots
    }

    /// Return all families with zero live members (eligible for O(1) prefix deletion).
    pub fn dead_families(&self) -> Vec<FamilyId> {
        self.expire_leases();
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        st.families
            .values()
            .filter(|f| f.live_snapshots.is_empty())
            .map(|f| f.family_id)
            .collect()
    }

    /// Return live families whose `dead_snapshot_bytes` exceeds `dead_share_threshold` of
    /// `total_written_bytes` (eligible for intra-family scoped sweep).
    pub fn families_needing_sweep(&self, dead_share_threshold: f64) -> Vec<FamilyId> {
        self.expire_leases();
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        st.families
            .values()
            .filter(|f| {
                !f.live_snapshots.is_empty()
                    && f.total_written_bytes > 0
                    && (f.dead_snapshot_bytes as f64 / f.total_written_bytes as f64)
                        >= dead_share_threshold
            })
            .map(|f| f.family_id)
            .collect()
    }

    /// Snapshot the live member roots of a single family.
    pub fn family_live_roots(&self, family_id: FamilyId) -> Vec<BlobId> {
        self.expire_leases();
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        st.families
            .get(&family_id)
            .map(|f| f.live_snapshots.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Remove a purged dead family record and return its earliest uncollected death timestamp.
    pub fn remove_dead_family(&self, family_id: FamilyId) -> Option<u64> {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        let is_dead = st
            .families
            .get(&family_id)
            .is_some_and(|f| f.live_snapshots.is_empty());
        if !is_dead {
            return None;
        }
        st.families
            .remove(&family_id)
            .and_then(|f| f.earliest_death_ms)
    }

    /// Reset dead-byte accounting for `family_id` after an intra-family sweep completes.
    pub fn note_family_swept(&self, family_id: FamilyId) -> Option<u64> {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        if let Some(fam) = st.families.get_mut(&family_id) {
            fam.dead_snapshot_bytes = 0;
            fam.earliest_death_ms.take()
        } else {
            None
        }
    }

    /// Attach or update a tenant-isolated leased `BlobProfile` (+ optional contiguous hot-set
    /// hint blob) beside `key.target_blob`.
    pub fn put_profile_hint(
        &self,
        key: ProfileHintKey,
        profile_blob_id: BlobId,
        hot_set_hint_blob_id: Option<BlobId>,
        generation: u32,
        ttl_ms: u64,
    ) {
        let now = self.clock.now_unix_ms();
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        st.profiles.insert(
            key,
            LeasedProfileHint {
                profile_blob_id,
                hot_set_hint_blob_id,
                generation,
                lease_expires_ms: now.saturating_add(ttl_ms),
            },
        );
        st.registry_writes += 1;
    }

    /// Look up a live tenant-isolated `BlobProfile` hint (returns `None` if missing, expired,
    /// or belonging to a different tenant).
    pub fn get_profile_hint(&self, key: &ProfileHintKey) -> Option<LeasedProfileHint> {
        let now = self.clock.now_unix_ms();
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        st.profiles
            .get(key)
            .filter(|h| h.lease_expires_ms > now)
            .cloned()
    }

    /// Return the cumulative number of registry metadata writes recorded.
    pub fn total_registry_writes(&self) -> u64 {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .registry_writes
    }

    /// Return the current number of active tracked families.
    pub fn family_count(&self) -> usize {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .families
            .len()
    }
}

/// Summary report returned by [`FamilyCollector`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FamilyGcReport {
    pub dead_families_purged: usize,
    pub live_families_swept: usize,
    pub blobs_deleted: usize,
    pub bytes_deleted: u64,
    pub blobs_condemned_to_staging: usize,
    pub bytes_condemned_to_staging: u64,
    pub metadata_bytes_read: u64,
    pub index_blobs_read: usize,
    /// Maximum observed lag `(collect_time - earliest_death_ms)` in ms for reclaimed families.
    pub max_reclaim_lag_ms: u64,
}

/// Family-scoped garbage collector combining:
/// 1. O(1) prefix deletion for dead families (zero mark, zero metadata read!), and
/// 2. Scoped intra-family mark-and-sweep for long-lived families with partial survivors,
///    supporting either direct deletion (grace-period) or staging-tier condemnation + purge!
pub struct FamilyCollector {
    registry: Arc<FamilyRegistry>,
    arena: Arc<FamilyArenaStore>,
    clock: Arc<dyn Clock>,
    grace_period_ms: u64,
    dead_share_threshold: f64,
}

impl FamilyCollector {
    pub fn new(
        registry: Arc<FamilyRegistry>,
        arena: Arc<FamilyArenaStore>,
        clock: Arc<dyn Clock>,
        grace_period_ms: u64,
        dead_share_threshold: f64,
    ) -> Self {
        Self {
            registry,
            arena,
            clock,
            grace_period_ms,
            dead_share_threshold,
        }
    }

    /// Reclaim all dead families by prefix (zero mark, zero root enumeration) and sweep any
    /// long-lived family whose dead-snapshot byte share exceeds `dead_share_threshold` using
    /// direct grace-period deletion.
    pub fn collect_direct(&self) -> Result<FamilyGcReport, RegistryError> {
        let now = self.clock.now_unix_ms();
        let mut report = FamilyGcReport::default();

        // Phase A: Dead families -> O(1) prefix purge, zero metadata read!
        for fid in self.registry.dead_families() {
            let earliest_death = self.registry.remove_dead_family(fid);
            let purged = self.arena.delete_family_prefix(fid)?;
            report.dead_families_purged += 1;
            report.blobs_deleted += purged.blobs_removed;
            report.bytes_deleted = report.bytes_deleted.saturating_add(purged.bytes_removed);
            if let Some(death_ms) = earliest_death {
                report.max_reclaim_lag_ms =
                    report.max_reclaim_lag_ms.max(now.saturating_sub(death_ms));
            }
        }

        // Phase B: Long-lived families with partial survivors -> intra-family scoped mark + sweep.
        for fid in self
            .registry
            .families_needing_sweep(self.dead_share_threshold)
        {
            let mark_start = self.clock.now_unix_ms();
            let live_roots = self.registry.family_live_roots(fid);
            if live_roots.is_empty() {
                continue;
            }
            let fam_store = self.arena.family_store(fid)?;
            let (marked, idx_reads, meta_bytes) =
                mark_family_closure(fam_store.as_ref(), &live_roots)?;
            report.index_blobs_read += idx_reads;
            report.metadata_bytes_read = report.metadata_bytes_read.saturating_add(meta_bytes);
            report.live_families_swept += 1;

            for (id, meta) in fam_store.list(None)? {
                if marked.contains(&id) {
                    continue;
                }
                if meta
                    .last_written_unix_ms
                    .saturating_add(self.grace_period_ms)
                    >= mark_start
                {
                    continue;
                }
                if fam_store.delete(&id, meta.version_id.as_deref())? {
                    report.blobs_deleted += 1;
                    report.bytes_deleted = report.bytes_deleted.saturating_add(meta.size);
                }
            }
            if let Some(death_ms) = self.registry.note_family_swept(fid) {
                report.max_reclaim_lag_ms = report
                    .max_reclaim_lag_ms
                    .max(mark_start.saturating_sub(death_ms));
            }
        }

        Ok(report)
    }

    /// Run a scoped intra-family sweep using a [`StagingTier`] as the delete step (condemning
    /// unreferenced family blobs to staging and purging expired staging blobs).
    pub fn sweep_family_with_staging<T: StagingTier>(
        &self,
        family_id: FamilyId,
        tier: &T,
        staging_grace_ms: u64,
    ) -> Result<FamilyGcReport, RegistryError> {
        let mark_start = self.clock.now_unix_ms();
        let live_roots = self.registry.family_live_roots(family_id);
        let mut report = FamilyGcReport::default();

        let (marked, idx_reads, meta_bytes) = mark_family_closure_with_staging(tier, &live_roots)?;
        report.index_blobs_read = idx_reads;
        report.metadata_bytes_read = meta_bytes;
        report.live_families_swept = 1;

        // Phase 1: condemn unmarked main blobs -> staging.
        let mut condemned_this_cycle = HashSet::new();
        for (id, meta) in tier.main_store().list(None)? {
            if marked.contains(&id) {
                continue;
            }
            if meta
                .last_written_unix_ms
                .saturating_add(self.grace_period_ms)
                >= mark_start
            {
                continue;
            }
            if let CondemnOutcome::Condemned { bytes } =
                tier.condemn(&id, meta.version_id.as_deref())?
            {
                condemned_this_cycle.insert(id);
                report.blobs_condemned_to_staging += 1;
                report.bytes_condemned_to_staging =
                    report.bytes_condemned_to_staging.saturating_add(bytes);
            }
        }

        // Phase 2: purge expired unmarked staging blobs (resurrecting any marked blob).
        for (id, stg_meta) in tier.staging_store().list(None)? {
            if marked.contains(&id) {
                let _ = tier.resurrect(&id)?;
                continue;
            }
            if condemned_this_cycle.contains(&id) {
                continue;
            }
            if tier.main_store().head(&id)?.is_some() {
                tier.notify_staging_removed();
                let _ = tier
                    .staging_store()
                    .delete(&id, stg_meta.version_id.as_deref())?;
                continue;
            }
            if stg_meta
                .last_written_unix_ms
                .saturating_add(staging_grace_ms)
                >= mark_start
            {
                continue;
            }
            // Final main.head double-check before permanent deletion.
            if tier.main_store().head(&id)?.is_some() {
                tier.notify_staging_removed();
                let _ = tier
                    .staging_store()
                    .delete(&id, stg_meta.version_id.as_deref())?;
                continue;
            }
            if tier
                .staging_store()
                .delete(&id, stg_meta.version_id.as_deref())?
            {
                report.blobs_deleted += 1;
                report.bytes_deleted = report.bytes_deleted.saturating_add(stg_meta.size);
            }
        }

        if let Some(death_ms) = self.registry.note_family_swept(family_id) {
            report.max_reclaim_lag_ms = mark_start.saturating_sub(death_ms);
        }

        Ok(report)
    }
}

/// Envelope-only BFS scoped strictly to blobs present inside `family_store` (shared base-image
/// blobs live in the global store and are skipped when `NotFound` in the family store).
fn mark_family_closure<S: BlobStore + ?Sized>(
    family_store: &S,
    roots: &[BlobId],
) -> Result<(HashSet<BlobId>, usize, u64), RegistryError> {
    let mut marked = HashSet::new();
    let mut queue = VecDeque::new();
    let mut index_reads = 0usize;
    let mut meta_bytes = 0u64;

    for &r in roots {
        if marked.insert(r) {
            queue.push_back(r);
        }
    }

    while let Some(id) = queue.pop_front() {
        if id.tag.class() != BlobClass::Index {
            continue;
        }
        match family_store.get(&id) {
            Ok(raw) => {
                index_reads += 1;
                meta_bytes = meta_bytes.saturating_add(raw.len() as u64);
                let (_kind, refs) = IndexEnvelope::parse_refs(&raw)?;
                for child in refs {
                    if marked.insert(child) {
                        queue.push_back(child);
                    }
                }
            }
            Err(BlobError::NotFound(_)) => {
                // Lives in the global shared store (e.g. base image / untouched shared subtree).
            }
            Err(err) => return Err(RegistryError::Blob(err)),
        }
    }

    Ok((marked, index_reads, meta_bytes))
}

fn mark_family_closure_with_staging<T: StagingTier>(
    tier: &T,
    roots: &[BlobId],
) -> Result<(HashSet<BlobId>, usize, u64), RegistryError> {
    let mut marked = HashSet::new();
    let mut queue = VecDeque::new();
    let mut index_reads = 0usize;
    let mut meta_bytes = 0u64;

    for &r in roots {
        if marked.insert(r) {
            queue.push_back(r);
        }
    }

    while let Some(id) = queue.pop_front() {
        if id.tag.class() != BlobClass::Index {
            continue;
        }
        let fetched = match tier.main_store().get(&id) {
            Ok(bytes) => Ok(bytes),
            Err(BlobError::NotFound(_)) => tier.staging_store().get(&id),
            Err(err) => Err(err),
        };
        match fetched {
            Ok(raw) => {
                index_reads += 1;
                meta_bytes = meta_bytes.saturating_add(raw.len() as u64);
                let (_kind, refs) = IndexEnvelope::parse_refs(&raw)?;
                for child in refs {
                    if marked.insert(child) {
                        queue.push_back(child);
                    }
                }
            }
            Err(BlobError::NotFound(_)) => {}
            Err(err) => return Err(RegistryError::Blob(err)),
        }
    }

    Ok((marked, index_reads, meta_bytes))
}
