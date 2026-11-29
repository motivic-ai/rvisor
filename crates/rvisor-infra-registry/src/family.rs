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
//!   dropped, and after `grace_period_ms` has elapsed since creation/last death (with zero active
//!   jobs referencing the family), [`FamilyCollector::collect_direct`] deletes the entire family
//!   arena via [`FamilyArenaStore::delete_family_prefix`] with zero mark traversal and zero global
//!   root scan.
//! - **Intra-family scoped sweep:** Only long-lived families with partial survivors need a mark
//!   and sweep, scoped strictly to that family's live manifests (either direct grace-period
//!   delete or staging-tier delete), failing closed if any reachable index blob is missing from
//!   both the family arena and the global shared store.
//! - **Tenant-isolated `BlobProfile` hints:** Profiles and optional contiguous hot-set hints are
//!   stored beside immutable images/snapshots under renewable leases, keyed by
//!   `(target_blob, workload_key, tenant_id)`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobStore, FamilyArenaStore, FamilyId, IndexEnvelope,
    LocalDirStore,
};
use rvisor_protocol::TenantId;

use crate::clock::Clock;
use crate::error::RegistryError;
use crate::roots::LiveRootSource;
use crate::staging::{CondemnOutcome, StagingTier};

/// Lease entry for an ephemeral/cached snapshot (1 record per snapshot, 0 per blob).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotLease {
    pub snapshot_id: BlobId,
    pub family_id: Option<FamilyId>,
    /// True while `pin_count > 0` (retained snapshot / template); false if lease-expirable.
    pub pinned: bool,
    /// Number of active pin holders (`0` for unpinned leased snapshots).
    pub pin_count: u32,
    /// Expiry timestamp in Unix ms (ignored when `pinned == true`).
    pub lease_expires_ms: u64,
    /// Estimated packed delta bytes introduced by this snapshot (for dead-share sweep triggers).
    pub added_delta_bytes: u64,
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
    /// Timestamp when this family was created (protects newly created empty families for
    /// `grace_period_ms` while their first snapshot is uploading).
    pub created_unix_ms: u64,
    /// Earliest death timestamp among uncollected dead snapshots in this family.
    pub earliest_death_ms: Option<u64>,
    /// Most recent death timestamp in this family (protects dead families for `grace_period_ms`
    /// before O(1) prefix deletion).
    pub last_death_ms: Option<u64>,
}

impl FamilyRecord {
    /// Timestamp of the last lifecycle activity (most recent death, or creation time if never
    /// populated) used to enforce `grace_period_ms` before dead-family prefix purge.
    pub fn last_activity_ms(&self) -> u64 {
        self.last_death_ms.unwrap_or(self.created_unix_ms)
    }

    /// Return `true` if this family has zero live members and `grace_period_ms` has elapsed since
    /// its last lifecycle activity (`last_activity_ms + grace_period_ms < now`).
    pub fn is_purgeable_at(&self, now: u64, grace_period_ms: u64) -> bool {
        self.live_snapshots.is_empty()
            && self.last_activity_ms().saturating_add(grace_period_ms) < now
    }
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
        let now = self.clock.now_unix_ms();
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
                created_unix_ms: now,
                earliest_death_ms: None,
                last_death_ms: None,
            },
        );
        st.registry_writes += 1;
        fid
    }

    /// Register or extend a leased snapshot (1 registry write per snapshot, 0 per blob).
    ///
    /// - Returns an error if `family_id` references a non-existent or already-purged family, or
    ///   if `snapshot_id` is already registered in a different family.
    /// - Never downgrades an existing pinned snapshot to unpinned, never shortens an existing
    ///   lease deadline, and never double-counts `added_delta_bytes`.
    pub fn register_leased_snapshot(
        &self,
        snapshot_id: BlobId,
        family_id: Option<FamilyId>,
        ttl_ms: u64,
        added_delta_bytes: u64,
    ) -> Result<(), RegistryError> {
        let now = self.clock.now_unix_ms();
        let new_expiry = now.saturating_add(ttl_ms);
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        if let Some(fid) = family_id
            && !st.families.contains_key(&fid)
        {
            return Err(RegistryError::InvalidInput(format!(
                "cannot register snapshot {snapshot_id:?} into unknown/purged family {fid}"
            )));
        }

        if let Some(existing) = st.snapshots.get_mut(&snapshot_id) {
            if existing.family_id != family_id {
                return Err(RegistryError::InvalidInput(format!(
                    "snapshot {snapshot_id:?} already belongs to family {:?}, cannot re-register in {:?}",
                    existing.family_id, family_id
                )));
            }
            if !existing.pinned {
                existing.lease_expires_ms = existing.lease_expires_ms.max(new_expiry);
            }
            st.registry_writes += 1;
            return Ok(());
        }

        st.snapshots.insert(
            snapshot_id,
            SnapshotLease {
                snapshot_id,
                family_id,
                pinned: false,
                pin_count: 0,
                lease_expires_ms: new_expiry,
                added_delta_bytes,
            },
        );
        if let Some(fid) = family_id
            && let Some(fam) = st.families.get_mut(&fid)
        {
            fam.live_snapshots.insert(snapshot_id);
            fam.total_written_bytes = fam.total_written_bytes.saturating_add(added_delta_bytes);
        }
        st.registry_writes += 1;
        Ok(())
    }

    /// Register or add a pin holder to a permanently pinned snapshot (e.g. final full image or
    /// retained checkpoint).
    ///
    /// Multiple pin holders are reference-counted via `pin_count`; calling `drop_snapshot`
    /// decrements `pin_count` and removes the snapshot only when the final holder drops.
    pub fn register_pinned_snapshot(
        &self,
        snapshot_id: BlobId,
        family_id: Option<FamilyId>,
        added_delta_bytes: u64,
    ) -> Result<(), RegistryError> {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        if let Some(fid) = family_id
            && !st.families.contains_key(&fid)
        {
            return Err(RegistryError::InvalidInput(format!(
                "cannot pin snapshot {snapshot_id:?} into unknown/purged family {fid}"
            )));
        }

        if let Some(existing) = st.snapshots.get_mut(&snapshot_id) {
            if existing.family_id != family_id {
                return Err(RegistryError::InvalidInput(format!(
                    "snapshot {snapshot_id:?} already belongs to family {:?}, cannot pin in {:?}",
                    existing.family_id, family_id
                )));
            }
            existing.pin_count = existing.pin_count.saturating_add(1);
            existing.pinned = true;
            existing.lease_expires_ms = u64::MAX;
            st.registry_writes += 1;
            return Ok(());
        }

        st.snapshots.insert(
            snapshot_id,
            SnapshotLease {
                snapshot_id,
                family_id,
                pinned: true,
                pin_count: 1,
                lease_expires_ms: u64::MAX,
                added_delta_bytes,
            },
        );
        if let Some(fid) = family_id
            && let Some(fam) = st.families.get_mut(&fid)
        {
            fam.live_snapshots.insert(snapshot_id);
            fam.total_written_bytes = fam.total_written_bytes.saturating_add(added_delta_bytes);
        }
        st.registry_writes += 1;
        Ok(())
    }

    /// Renew a currently live snapshot's TTL monotonically (e.g. on build step cache hit).
    ///
    /// Returns `false` if the snapshot is missing or already expired (`lease_expires_ms <= now`),
    /// and never shortens an existing lease deadline.
    pub fn renew_snapshot_lease(&self, snapshot_id: &BlobId, ttl_ms: u64) -> bool {
        let now = self.clock.now_unix_ms();
        let new_expiry = now.saturating_add(ttl_ms);
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = st.snapshots.get_mut(snapshot_id) else {
            return false;
        };
        if !entry.pinned && entry.lease_expires_ms <= now {
            return false;
        }
        if !entry.pinned {
            entry.lease_expires_ms = entry.lease_expires_ms.max(new_expiry);
        }
        st.registry_writes += 1;
        true
    }

    /// Release one pin holder or drop an unpinned snapshot (e.g. an abandoned fork branch).
    ///
    /// For multi-pinned snapshots (`pin_count > 1`), decrements `pin_count` and leaves the
    /// snapshot live until the final holder drops.
    pub fn drop_snapshot(&self, snapshot_id: &BlobId) -> bool {
        let now = self.clock.now_unix_ms();
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        let Some(existing) = st.snapshots.get_mut(snapshot_id) else {
            return false;
        };
        if existing.pin_count > 1 {
            existing.pin_count -= 1;
            st.registry_writes += 1;
            return true;
        }
        let entry = st.snapshots.remove(snapshot_id).expect("checked present");
        if let Some(fid) = entry.family_id
            && let Some(fam) = st.families.get_mut(&fid)
        {
            fam.live_snapshots.remove(snapshot_id);
            fam.dead_snapshot_bytes = fam
                .dead_snapshot_bytes
                .saturating_add(entry.added_delta_bytes);
            fam.earliest_death_ms = Some(fam.earliest_death_ms.map_or(now, |prev| prev.min(now)));
            fam.last_death_ms = Some(fam.last_death_ms.map_or(now, |prev| prev.max(now)));
        }
        st.registry_writes += 1;
        true
    }

    /// Expire all unpinned snapshot leases whose `lease_expires_ms <= now`, prune expired
    /// `BlobProfile` hints, and update family liveness counters. Returns the number of newly
    /// expired snapshots.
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
                fam.last_death_ms = Some(
                    fam.last_death_ms
                        .map_or(death_ts, |prev| prev.max(death_ts)),
                );
            }
        }
        // Prune expired profile hints to bound registry memory growth.
        st.profiles.retain(|_, hint| hint.lease_expires_ms > now);
        expired.len()
    }

    /// Return all currently live root snapshots (pinned or unexpired leased) plus single family
    /// base-image pins (only for families with >= 1 currently live member) and active leased
    /// `BlobProfile` / `HotSetHintIndex` blobs.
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
            let has_live_member = fam.live_snapshots.iter().any(|sid| {
                st.snapshots
                    .get(sid)
                    .is_some_and(|l| l.pinned || l.lease_expires_ms > now)
            });
            if has_live_member && let Some(base) = fam.base_image {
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

    /// Return all currently unexpired `BlobProfile` and `HotSetHintIndex` blob IDs.
    pub fn active_profile_blobs(&self) -> Vec<BlobId> {
        let now = self.clock.now_unix_ms();
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for hint in st.profiles.values() {
            if hint.lease_expires_ms > now {
                out.push(hint.profile_blob_id);
                if let Some(hot) = hint.hot_set_hint_blob_id {
                    out.push(hot);
                }
            }
        }
        out
    }

    /// Return all families with zero live members whose creation / last-death timestamp is strictly
    /// older than `grace_period_ms` (eligible for O(1) prefix deletion).
    pub fn dead_families(&self, grace_period_ms: u64) -> Vec<FamilyId> {
        self.expire_leases();
        let now = self.clock.now_unix_ms();
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        st.families
            .values()
            .filter(|f| f.is_purgeable_at(now, grace_period_ms))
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

    /// Atomically remove a dead family record ONLY if it still has zero live members AND
    /// `grace_period_ms` has elapsed since its last lifecycle activity.
    ///
    /// Callers MUST invoke [`FamilyArenaStore::delete_family_prefix`] ONLY when this returns
    /// `Some(record)`.
    pub fn remove_dead_family(
        &self,
        family_id: FamilyId,
        grace_period_ms: u64,
    ) -> Option<FamilyRecord> {
        let now = self.clock.now_unix_ms();
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        let eligible = st
            .families
            .get(&family_id)
            .is_some_and(|f| f.is_purgeable_at(now, grace_period_ms));
        if !eligible {
            return None;
        }
        st.families.remove(&family_id)
    }

    /// Update dead-byte accounting for `family_id` after an intra-family sweep pass.
    ///
    /// - If `sweep_complete` is `true` (no unmarked blobs were deferred by grace windows or left
    ///   pending in staging), subtracts `dead_bytes_at_start` and clears `earliest_death_ms` if no
    ///   new deaths occurred after `mark_start`.
    /// - If `sweep_complete` is `false`, subtracts only `reclaimed_bytes` and leaves
    ///   `earliest_death_ms` intact so subsequent GC cycles keep sweeping until clean.
    pub fn note_family_swept(
        &self,
        family_id: FamilyId,
        reclaimed_bytes: u64,
        sweep_complete: bool,
        mark_start: u64,
    ) -> Option<u64> {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        let fam = st.families.get_mut(&family_id)?;
        if sweep_complete {
            let had_concurrent_death = fam.last_death_ms.is_some_and(|t| t >= mark_start);
            if !had_concurrent_death {
                fam.dead_snapshot_bytes = 0;
                fam.earliest_death_ms.take()
            } else {
                fam.dead_snapshot_bytes = fam.dead_snapshot_bytes.saturating_sub(reclaimed_bytes);
                fam.earliest_death_ms
            }
        } else {
            fam.dead_snapshot_bytes = fam.dead_snapshot_bytes.saturating_sub(reclaimed_bytes);
            fam.earliest_death_ms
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
/// 1. O(1) prefix deletion for dead families past `grace_period_ms` (zero mark, zero metadata
///    read!), and
/// 2. Scoped intra-family mark-and-sweep for long-lived families with partial survivors,
///    supporting either direct deletion (grace-period) or staging-tier condemnation + purge!
///
/// Optionally accepts a [`LiveRootSource`] so running jobs pin their backing snapshots and family
/// arenas even if a snapshot's registry TTL lease expires while the job is still running.
pub struct FamilyCollector {
    registry: Arc<FamilyRegistry>,
    arena: Arc<FamilyArenaStore>,
    clock: Arc<dyn Clock>,
    live_roots: Option<Arc<dyn LiveRootSource>>,
    grace_period_ms: u64,
    dead_share_threshold: f64,
}

impl FamilyCollector {
    /// Create a [`FamilyCollector`], validating `dead_share_threshold` is finite in `(0.0..=1.0]`.
    pub fn new(
        registry: Arc<FamilyRegistry>,
        arena: Arc<FamilyArenaStore>,
        clock: Arc<dyn Clock>,
        grace_period_ms: u64,
        dead_share_threshold: f64,
    ) -> Result<Self, RegistryError> {
        if !dead_share_threshold.is_finite()
            || dead_share_threshold <= 0.0
            || dead_share_threshold > 1.0
        {
            return Err(RegistryError::InvalidGcConfig(format!(
                "dead_share_threshold must be finite in (0.0, 1.0], got {dead_share_threshold}"
            )));
        }
        Ok(Self {
            registry,
            arena,
            clock,
            live_roots: None,
            grace_period_ms,
            dead_share_threshold,
        })
    }

    /// Attach an active-job [`LiveRootSource`] so running jobs protect their family arenas and
    /// snapshots even after registry snapshot leases expire.
    pub fn with_live_roots(mut self, live_roots: Arc<dyn LiveRootSource>) -> Self {
        self.live_roots = Some(live_roots);
        self
    }

    fn gather_active_job_roots(&self) -> Result<Vec<BlobId>, RegistryError> {
        match &self.live_roots {
            Some(src) => src.live_job_roots(),
            None => Ok(Vec::new()),
        }
    }

    /// Reclaim all dead families past `grace_period_ms` by prefix (zero mark, zero root
    /// enumeration) and sweep any long-lived family whose dead-snapshot byte share exceeds
    /// `dead_share_threshold` using direct grace-period deletion.
    pub fn collect_direct(&self) -> Result<FamilyGcReport, RegistryError> {
        let now = self.clock.now_unix_ms();
        let active_job_roots = self.gather_active_job_roots()?;
        let active_profile_blobs = self.registry.active_profile_blobs();
        let shared = self.arena.shared_store();
        let mut report = FamilyGcReport::default();

        // Phase A: Dead families past `grace_period_ms` -> O(1) prefix purge, zero metadata read!
        for fid in self.registry.dead_families(self.grace_period_ms) {
            // Check whether any active running job or live profile hint still references a blob in
            // this family arena before deleting its prefix.
            let fam_dir = self.arena.family_dir(fid);
            if fam_dir.exists()
                && (!active_job_roots.is_empty() || !active_profile_blobs.is_empty())
            {
                let fam_store = self.arena.family_store(fid)?;
                let pinned_by_job = active_job_roots
                    .iter()
                    .any(|id| fam_store.head(id).ok().flatten().is_some());
                let pinned_by_hint = active_profile_blobs
                    .iter()
                    .any(|id| fam_store.head(id).ok().flatten().is_some());
                if pinned_by_job || pinned_by_hint {
                    continue;
                }
            }

            // Atomically remove the family record under the registry write lock ONLY if still dead
            // and past grace; never delete the prefix if a concurrent registration revived it!
            let Some(removed) = self.registry.remove_dead_family(fid, self.grace_period_ms) else {
                continue;
            };
            let purged = self.arena.delete_family_prefix(fid)?;
            report.dead_families_purged += 1;
            report.blobs_deleted += purged.blobs_removed;
            report.bytes_deleted = report.bytes_deleted.saturating_add(purged.bytes_removed);
            if let Some(death_ms) = removed.earliest_death_ms {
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
            let fam_store = self.arena.family_store(fid)?;
            let mut live_roots = self.registry.family_live_roots(fid);
            for &id in &active_job_roots {
                if fam_store.head(&id)?.is_some() {
                    live_roots.push(id);
                }
            }
            for &id in &active_profile_blobs {
                if fam_store.head(&id)?.is_some() {
                    live_roots.push(id);
                }
            }
            if live_roots.is_empty() {
                continue;
            }
            let (marked, idx_reads, meta_bytes) =
                mark_family_closure(fam_store.as_ref(), shared.as_ref(), &live_roots)?;
            report.index_blobs_read += idx_reads;
            report.metadata_bytes_read = report.metadata_bytes_read.saturating_add(meta_bytes);
            report.live_families_swept += 1;

            let mut deferred_unmarked = false;
            let mut reclaimed_bytes = 0u64;
            for (id, meta) in fam_store.list(None)? {
                if marked.contains(&id) {
                    continue;
                }
                if meta
                    .last_written_unix_ms
                    .saturating_add(self.grace_period_ms)
                    >= mark_start
                {
                    deferred_unmarked = true;
                    continue;
                }
                match fam_store.delete(&id, meta.version_id.as_deref()) {
                    Ok(true) => {
                        report.blobs_deleted += 1;
                        report.bytes_deleted = report.bytes_deleted.saturating_add(meta.size);
                        reclaimed_bytes = reclaimed_bytes.saturating_add(meta.size);
                    }
                    Ok(false) => {}
                    Err(BlobError::VersionMismatch { .. }) => {
                        // Concurrently rewritten/refreshed -> preserve and leave for next cycle.
                        deferred_unmarked = true;
                    }
                    Err(err) => return Err(RegistryError::Blob(err)),
                }
            }
            if let Some(death_ms) = self.registry.note_family_swept(
                fid,
                reclaimed_bytes,
                !deferred_unmarked,
                mark_start,
            ) && !deferred_unmarked
            {
                report.max_reclaim_lag_ms = report
                    .max_reclaim_lag_ms
                    .max(mark_start.saturating_sub(death_ms));
            }
        }

        Ok(report)
    }

    /// Run a scoped intra-family sweep using a [`StagingTier`] as the delete step (condemning
    /// unreferenced family blobs to staging and purging expired staging blobs).
    ///
    /// # Safety / Isolation Contract
    /// `tier.main_store()` MUST wrap strictly `self.arena.family_store(family_id)` (never the
    /// global `shared_store` or a `FamilyOverlayStore`). If `family_id` currently has zero live
    /// roots, this returns immediately with an empty report (letting Phase A prefix deletion
    /// handle dead families once `grace_period_ms` expires).
    pub fn sweep_family_with_staging<T: StagingTier>(
        &self,
        family_id: FamilyId,
        tier: &T,
        staging_grace_ms: u64,
    ) -> Result<FamilyGcReport, RegistryError> {
        let mark_start = self.clock.now_unix_ms();
        let active_job_roots = self.gather_active_job_roots()?;
        let active_profile_blobs = self.registry.active_profile_blobs();
        let shared = self.arena.shared_store();

        let mut live_roots = self.registry.family_live_roots(family_id);
        for &id in &active_job_roots {
            if tier.main_store().head(&id)?.is_some() || tier.staging_store().head(&id)?.is_some() {
                live_roots.push(id);
            }
        }
        for &id in &active_profile_blobs {
            if tier.main_store().head(&id)?.is_some() || tier.staging_store().head(&id)?.is_some() {
                live_roots.push(id);
            }
        }
        let mut report = FamilyGcReport::default();
        if live_roots.is_empty() {
            return Ok(report);
        }

        let (marked, idx_reads, meta_bytes) =
            mark_family_closure_with_staging(tier, shared.as_ref(), &live_roots)?;
        report.index_blobs_read = idx_reads;
        report.metadata_bytes_read = meta_bytes;
        report.live_families_swept = 1;

        let mut deferred_unmarked = false;
        let mut reclaimed_bytes = 0u64;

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
                deferred_unmarked = true;
                continue;
            }
            if let CondemnOutcome::Condemned { bytes } =
                tier.condemn(&id, meta.version_id.as_deref())?
            {
                condemned_this_cycle.insert(id);
                deferred_unmarked = true; // Still dwelling in staging until Phase 2 purges it.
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
                deferred_unmarked = true;
                continue;
            }
            if tier.main_store().head(&id)?.is_some() {
                tier.notify_staging_removed();
                match tier
                    .staging_store()
                    .delete(&id, stg_meta.version_id.as_deref())
                {
                    Ok(_) | Err(BlobError::VersionMismatch { .. }) => {}
                    Err(err) => return Err(RegistryError::Blob(err)),
                }
                continue;
            }
            if stg_meta
                .last_written_unix_ms
                .saturating_add(staging_grace_ms)
                >= mark_start
            {
                deferred_unmarked = true;
                continue;
            }
            // Final main.head double-check before permanent deletion.
            if tier.main_store().head(&id)?.is_some() {
                tier.notify_staging_removed();
                match tier
                    .staging_store()
                    .delete(&id, stg_meta.version_id.as_deref())
                {
                    Ok(_) | Err(BlobError::VersionMismatch { .. }) => {}
                    Err(err) => return Err(RegistryError::Blob(err)),
                }
                continue;
            }
            match tier
                .staging_store()
                .delete(&id, stg_meta.version_id.as_deref())
            {
                Ok(true) => {
                    report.blobs_deleted += 1;
                    report.bytes_deleted = report.bytes_deleted.saturating_add(stg_meta.size);
                    reclaimed_bytes = reclaimed_bytes.saturating_add(stg_meta.size);
                }
                Ok(false) => {}
                Err(BlobError::VersionMismatch { .. }) => {
                    deferred_unmarked = true;
                }
                Err(err) => return Err(RegistryError::Blob(err)),
            }
        }

        if let Some(death_ms) = self.registry.note_family_swept(
            family_id,
            reclaimed_bytes,
            !deferred_unmarked,
            mark_start,
        ) && !deferred_unmarked
        {
            report.max_reclaim_lag_ms = mark_start.saturating_sub(death_ms);
        }

        Ok(report)
    }
}

/// Envelope-only BFS scoped strictly to blobs present inside `family_store`.
///
/// **Fail-closed:** if an index blob is `NotFound` in `family_store`, verifies via
/// `shared_store.head(&id)` that it legitimately resides in the global shared store; if missing
/// from BOTH stores, returns an error to abort the sweep rather than deleting reachable family
/// data blobs.
fn mark_family_closure<S: BlobStore + ?Sized>(
    family_store: &S,
    shared_store: &LocalDirStore,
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
                // Only skip if confirmed present in global shared store; otherwise fail closed!
                if shared_store.head(&id)?.is_none() {
                    return Err(RegistryError::Blob(BlobError::NotFound(id)));
                }
            }
            Err(err) => return Err(RegistryError::Blob(err)),
        }
    }

    Ok((marked, index_reads, meta_bytes))
}

fn mark_family_closure_with_staging<T: StagingTier>(
    tier: &T,
    shared_store: &LocalDirStore,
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
            Err(BlobError::NotFound(_)) => {
                if shared_store.head(&id)?.is_none() {
                    return Err(RegistryError::Blob(BlobError::NotFound(id)));
                }
            }
            Err(err) => return Err(RegistryError::Blob(err)),
        }
    }

    Ok((marked, index_reads, meta_bytes))
}
