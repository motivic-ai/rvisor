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
//! - **Per-tenant `BlobProfile` hints:** Profiles and optional contiguous hot-set hints are
//!   stored beside immutable images/snapshots under renewable leases, keyed by
//!   `(target_blob, workload_key, tenant_id)`. The tenant is part of the lookup key and nothing
//!   more: the registry does not authenticate callers, so whoever can reach it can read or
//!   replace any tenant's hint.
//! - **Registered roots are checked and bounded:** with [`FamilyRegistry::with_root_stores`] a
//!   registration naming a blob that is not uploaded, or that references an index blob that is
//!   not, is refused; a lapsed snapshot lease is never revived; a lease lasts at most
//!   [`MAX_LEASE_TTL_MS`]; and a hint and a base image can be removed, so that a root global mark
//!   cannot resolve (which aborts the mark, deleting nothing) does not stay for ever. The
//!   registry does not reserve what it registers: as for every root in this crate, the uploader
//!   must have written or refreshed the blobs under a new root within the freshness window `F`
//!   before registering, and that includes a snapshot brought back after its lease lapsed.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobStore, FamilyArenaStore, FamilyId, IndexEnvelope,
    LocalDirStore, hash_data,
};
use rvisor_protocol::TenantId;

use crate::clock::Clock;
use crate::error::RegistryError;
use crate::gc::{ClosureScope, trace_roots, trace_roots_with_skip};
use crate::region::SweepGate;
use crate::roots::{LiveRootSource, VolumeRootSource};
use crate::staging::{CondemnOutcome, StagingTier};
use crate::state::{UnifiedStateStore, validate_blob_id, write_atomic_synced};

/// Magic header identifying a serialized [`FamilyRegistry`] state file (`"RVFM"`).
pub const FAMILY_STATE_MAGIC: [u8; 4] = *b"RVFM";

/// Current binary format version for persisted [`FamilyRegistry`] state.
///
/// Format v2 omits the redundant `pinned` boolean byte on [`SnapshotLease`] and derives
/// pinned status strictly from `pin_count > 0`.
pub const FAMILY_STATE_VERSION: u16 = 2;

/// Filename stored inside `state_dir` beside `registry.state`.
pub const FAMILY_STATE_FILE_NAME: &str = "families.bin";

/// Longest lease a snapshot or profile hint may be given or renewed for (30 days), so that no
/// leased registration stays a GC root for ever.
pub const MAX_LEASE_TTL_MS: u64 = 30 * 24 * 60 * 60 * 1000;

/// Longest accepted `ProfileHintKey::workload_key`, in bytes.
pub const MAX_WORKLOAD_KEY_BYTES: usize = 4096;

/// Maximum number of verified-live index blob IDs retained in [`FamilyRegistry`]'s in-memory
/// closure short-circuit cache.
const MAX_VERIFIED_INDEX_CACHE: usize = 262_144;

/// A live GC root that vouches for the transitive index closure of a cached index blob.
///
/// While the voucher remains continuously live in [`FamilyRegistryState`], neither global
/// [`crate::GarbageCollector`] nor [`FamilyCollector`] can sweep any blob reachable from it
/// within its recorded [`ClosureScope`], so new registrations that reference a cached index blob
/// with a compatible scope can stop BFS at that node and re-check voucher liveness under the
/// write lock before committing.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum RootVoucher {
    /// A snapshot lease identified by its `BlobId`, monotonic in-memory `lease_gen` (assigned on
    /// fresh insert and preserved across renewals/pins of the same continuous live lease), and
    /// owning `family_id` (required to prove [`FamilyCollector`] protection for arena-scoped
    /// closures).
    Snapshot {
        id: BlobId,
        lease_gen: u64,
        family_id: Option<FamilyId>,
    },
    /// A family's pinned `base_image` (protects `shared_store` closures only; does not protect
    /// family arenas in [`FamilyCollector`]).
    BaseImage {
        family_id: FamilyId,
        base_id: BlobId,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CachedIndex {
    voucher: RootVoucher,
    scope: ClosureScope,
}

impl CachedIndex {
    fn allows_skip(self, is_snapshot: bool, registering_family: Option<FamilyId>) -> bool {
        match self.scope {
            ClosureScope::SharedOnly => true,
            ClosureScope::SingleFamilyArena(fid) => {
                is_snapshot
                    && registering_family == Some(fid)
                    && matches!(
                        self.voucher,
                        RootVoucher::Snapshot {
                            family_id: Some(vfid),
                            ..
                        } if vfid == fid
                    )
            }
            ClosureScope::ForeignOrMixed => false,
        }
    }
}

struct ClosureCheckOutcome {
    closure_checked: bool,
    vouchers_used: HashSet<RootVoucher>,
    newly_verified: Vec<(BlobId, ClosureScope)>,
    root_scope: ClosureScope,
}

const FAMILY_STATE_HEADER_LEN: usize = 8; // magic(4) + version(2) + flags(2)
const FAMILY_STATE_CHECKSUM_LEN: usize = 32; // SHA-256 leaf digest over header + body

pub(crate) fn validate_workload_key(key: &str) -> Result<(), String> {
    if key.is_empty() {
        return Err("profile workload_key must not be empty".into());
    }
    if key.len() > MAX_WORKLOAD_KEY_BYTES {
        return Err(format!(
            "profile workload_key exceeds {MAX_WORKLOAD_KEY_BYTES} bytes"
        ));
    }
    Ok(())
}

fn validate_ttl_ms(what: &str, ttl_ms: u64) -> Result<(), RegistryError> {
    if ttl_ms == 0 || ttl_ms > MAX_LEASE_TTL_MS {
        return Err(RegistryError::InvalidInput(format!(
            "{what} ttl_ms must be in 1..={MAX_LEASE_TTL_MS}"
        )));
    }
    Ok(())
}

/// Lease entry for an ephemeral/cached snapshot (1 record per snapshot, 0 per blob).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotLease {
    pub snapshot_id: BlobId,
    pub family_id: Option<FamilyId>,
    /// Convenience mirror of `pin_count > 0` (not stored separately on disk); prefer
    /// [`Self::is_pinned`].
    pub pinned: bool,
    /// Number of active pin holders (`0` for unpinned leased snapshots).
    pub pin_count: u32,
    /// Expiry timestamp in Unix ms (ignored when [`Self::is_pinned`] is `true`).
    pub lease_expires_ms: u64,
    /// Estimated packed delta bytes introduced by this snapshot (for dead-share sweep triggers).
    pub added_delta_bytes: u64,
}

impl SnapshotLease {
    /// Whether this snapshot is permanently pinned (`pin_count > 0`).
    pub fn is_pinned(&self) -> bool {
        self.pin_count > 0
    }

    /// Expiry timestamp in Unix milliseconds (ignored when [`Self::is_pinned`] is `true`).
    pub fn lease_expires_unix_ms(&self) -> u64 {
        self.lease_expires_ms
    }

    /// Whether this snapshot is a GC root at `now`.
    pub fn is_live_at(&self, now: u64) -> bool {
        self.is_pinned() || self.lease_expires_ms > now
    }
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
    /// Earliest death timestamp (Unix ms) among uncollected dead snapshots in this family.
    pub earliest_death_unix_ms: Option<u64>,
    /// Most recent death timestamp (Unix ms) in this family (protects dead families for
    /// `grace_period_ms` before O(1) prefix deletion).
    pub last_death_unix_ms: Option<u64>,
}

impl FamilyRecord {
    /// Timestamp of the last lifecycle activity (most recent death, or creation time if never
    /// populated) used to enforce `grace_period_ms` before dead-family prefix purge.
    pub fn last_activity_ms(&self) -> u64 {
        self.last_death_unix_ms.unwrap_or(self.created_unix_ms)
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
    pub lease_expires_unix_ms: u64,
}

#[derive(Clone)]
pub(crate) struct FamilyRegistryState {
    next_family_id: u64,
    snapshots: HashMap<BlobId, SnapshotLease>,
    /// In-memory monotonic generation per active snapshot lease (not persisted). Incremented on
    /// every fresh insert and preserved across renewals/pins so a [`RootVoucher::Snapshot`] proves
    /// continuous liveness without an unobserved lapse-and-reinsert gap.
    lease_gens: HashMap<BlobId, u64>,
    next_lease_gen: u64,
    families: BTreeMap<FamilyId, FamilyRecord>,
    profiles: BTreeMap<ProfileHintKey, LeasedProfileHint>,
    registry_writes: u64,
}

impl Default for FamilyRegistryState {
    fn default() -> Self {
        Self {
            next_family_id: 1,
            snapshots: HashMap::new(),
            lease_gens: HashMap::new(),
            next_lease_gen: 1,
            families: BTreeMap::new(),
            profiles: BTreeMap::new(),
            registry_writes: 0,
        }
    }
}

impl FamilyRegistryState {
    fn load_from_dir(state_dir: &Path) -> Result<Self, RegistryError> {
        let path = state_dir.join(FAMILY_STATE_FILE_NAME);
        match fs::read(&path) {
            Ok(bytes) => Self::decode(&bytes),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(RegistryError::Io(err)),
        }
    }

    fn save_to_dir(&self, state_dir: &Path) -> Result<(), RegistryError> {
        fs::create_dir_all(state_dir)?;
        let encoded = self.encode()?;
        let final_path = state_dir.join(FAMILY_STATE_FILE_NAME);
        write_atomic_synced(state_dir, &final_path, &encoded)
    }

    fn encode(&self) -> Result<Vec<u8>, RegistryError> {
        let mut out = Vec::new();
        out.extend_from_slice(&FAMILY_STATE_MAGIC);
        out.extend_from_slice(&FAMILY_STATE_VERSION.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // reserved flags
        out.extend_from_slice(&self.next_family_id.to_le_bytes());
        out.extend_from_slice(&self.registry_writes.to_le_bytes());

        // Families (BTreeMap order: ascending FamilyId).
        write_len(&mut out, self.families.len(), "families")?;
        for fam in self.families.values() {
            out.extend_from_slice(&fam.family_id.0.to_le_bytes());
            match fam.base_image {
                None => out.push(0),
                Some(id) => {
                    out.push(1);
                    out.extend_from_slice(&id.to_bytes());
                }
            }
            let mut live_sorted: Vec<BlobId> = fam.live_snapshots.iter().copied().collect();
            live_sorted.sort_unstable();
            write_len(&mut out, live_sorted.len(), "family.live_snapshots")?;
            for id in live_sorted {
                out.extend_from_slice(&id.to_bytes());
            }
            out.extend_from_slice(&fam.total_written_bytes.to_le_bytes());
            out.extend_from_slice(&fam.dead_snapshot_bytes.to_le_bytes());
            out.extend_from_slice(&fam.created_unix_ms.to_le_bytes());
            write_opt_u64(&mut out, fam.earliest_death_unix_ms);
            write_opt_u64(&mut out, fam.last_death_unix_ms);
        }

        // Snapshot leases (sorted deterministically by BlobId).
        let mut snap_entries: Vec<&SnapshotLease> = self.snapshots.values().collect();
        snap_entries.sort_unstable_by_key(|s| s.snapshot_id);
        write_len(&mut out, snap_entries.len(), "snapshots")?;
        for lease in snap_entries {
            out.extend_from_slice(&lease.snapshot_id.to_bytes());
            write_opt_u64(&mut out, lease.family_id.map(|f| f.0));
            out.extend_from_slice(&lease.pin_count.to_le_bytes());
            out.extend_from_slice(&lease.lease_expires_ms.to_le_bytes());
            out.extend_from_slice(&lease.added_delta_bytes.to_le_bytes());
        }

        // Tenant-isolated ProfileHintKey -> LeasedProfileHint entries (BTreeMap order).
        write_len(&mut out, self.profiles.len(), "profiles")?;
        for (key, hint) in &self.profiles {
            out.extend_from_slice(&key.target_blob.to_bytes());
            write_str(&mut out, &key.workload_key, "profile.workload_key")?;
            out.extend_from_slice(&key.tenant_id.to_le_bytes());
            out.extend_from_slice(&hint.profile_blob_id.to_bytes());
            match hint.hot_set_hint_blob_id {
                None => out.push(0),
                Some(id) => {
                    out.push(1);
                    out.extend_from_slice(&id.to_bytes());
                }
            }
            out.extend_from_slice(&hint.generation.to_le_bytes());
            out.extend_from_slice(&hint.lease_expires_unix_ms.to_le_bytes());
        }

        let checksum = hash_data(&out).digest;
        out.extend_from_slice(&checksum);
        Ok(out)
    }

    fn decode(bytes: &[u8]) -> Result<Self, RegistryError> {
        let min_len = FAMILY_STATE_HEADER_LEN + 8 + 8 + 12 + FAMILY_STATE_CHECKSUM_LEN;
        if bytes.len() < min_len {
            return Err(RegistryError::StateFormat(format!(
                "family state file truncated: {} bytes (minimum {min_len})",
                bytes.len()
            )));
        }

        let body_len = bytes.len() - FAMILY_STATE_CHECKSUM_LEN;
        let body = &bytes[..body_len];
        let stored_checksum = &bytes[body_len..];
        let computed_checksum = hash_data(body).digest;
        if stored_checksum != computed_checksum {
            return Err(RegistryError::StateFormat(
                "family state file checksum mismatch".into(),
            ));
        }

        if body[0..4] != FAMILY_STATE_MAGIC {
            return Err(RegistryError::StateFormat(format!(
                "unexpected family state magic {:?}",
                &body[0..4]
            )));
        }
        let version = u16::from_le_bytes([body[4], body[5]]);
        if version != FAMILY_STATE_VERSION {
            return Err(RegistryError::StateFormat(format!(
                "unsupported family state version {version}"
            )));
        }
        let flags = u16::from_le_bytes([body[6], body[7]]);
        if flags != 0 {
            return Err(RegistryError::StateFormat(format!(
                "non-zero reserved family state flags {flags:#x}"
            )));
        }

        let mut cur = FamilyDecoder::new(&body[FAMILY_STATE_HEADER_LEN..]);
        let next_family_id = cur.read_u64()?;
        if next_family_id == 0 {
            return Err(RegistryError::StateFormat(
                "family state next_family_id cannot be 0".into(),
            ));
        }
        let registry_writes = cur.read_u64()?;

        // Families
        let family_count = cur.read_count(8 + 1 + 4 + 8 + 8 + 8 + 1 + 1)?;
        let mut families = BTreeMap::new();
        let mut max_family_id = 0u64;
        for _ in 0..family_count {
            let fid_raw = cur.read_u64()?;
            if fid_raw == 0 {
                return Err(RegistryError::StateFormat(
                    "family state contains zero family_id".into(),
                ));
            }
            max_family_id = max_family_id.max(fid_raw);
            let family_id = FamilyId(fid_raw);
            let base_image = match cur.read_u8()? {
                0 => None,
                1 => Some(cur.read_blob_id()?),
                other => {
                    return Err(RegistryError::StateFormat(format!(
                        "invalid family base_image tag {other}"
                    )));
                }
            };
            let live_count = cur.read_count(BlobId::WIRE_LEN)?;
            let mut live_snapshots = HashSet::with_capacity(live_count);
            for _ in 0..live_count {
                let sid = cur.read_blob_id()?;
                if !live_snapshots.insert(sid) {
                    return Err(RegistryError::StateFormat(format!(
                        "duplicate live snapshot {sid:?} in family {family_id}"
                    )));
                }
            }
            let total_written_bytes = cur.read_u64()?;
            let dead_snapshot_bytes = cur.read_u64()?;
            let created_unix_ms = cur.read_u64()?;
            let earliest_death_unix_ms = cur.read_opt_u64("earliest_death_unix_ms")?;
            let last_death_unix_ms = cur.read_opt_u64("last_death_unix_ms")?;
            match (earliest_death_unix_ms, last_death_unix_ms) {
                (Some(e), Some(l)) if e > l => {
                    return Err(RegistryError::StateFormat(format!(
                        "family {family_id} earliest_death_unix_ms {e} exceeds last_death_unix_ms {l}"
                    )));
                }
                (Some(_), None) => {
                    return Err(RegistryError::StateFormat(format!(
                        "family {family_id} has earliest_death_unix_ms without last_death_unix_ms"
                    )));
                }
                _ => {}
            }
            let prev = families.insert(
                family_id,
                FamilyRecord {
                    family_id,
                    base_image,
                    live_snapshots,
                    total_written_bytes,
                    dead_snapshot_bytes,
                    created_unix_ms,
                    earliest_death_unix_ms,
                    last_death_unix_ms,
                },
            );
            if prev.is_some() {
                return Err(RegistryError::StateFormat(format!(
                    "duplicate family record for {family_id}"
                )));
            }
        }
        if max_family_id >= next_family_id {
            return Err(RegistryError::StateFormat(format!(
                "family state next_family_id ({next_family_id}) must exceed max family_id ({max_family_id})"
            )));
        }

        // Snapshot leases
        let snapshot_count = cur.read_count(BlobId::WIRE_LEN + 1 + 4 + 8 + 8)?;
        let mut snapshots = HashMap::with_capacity(snapshot_count);
        for _ in 0..snapshot_count {
            let snapshot_id = cur.read_blob_id()?;
            let family_id = cur.read_opt_u64("snapshot.family_id")?.map(FamilyId);
            if let Some(fid) = family_id
                && !families.contains_key(&fid)
            {
                return Err(RegistryError::StateFormat(format!(
                    "snapshot {snapshot_id:?} references missing family {fid}"
                )));
            }
            let pin_count = cur.read_u32()?;
            let pinned = pin_count > 0;
            let lease_expires_ms = cur.read_u64()?;
            let added_delta_bytes = cur.read_u64()?;
            let prev = snapshots.insert(
                snapshot_id,
                SnapshotLease {
                    snapshot_id,
                    family_id,
                    pinned,
                    pin_count,
                    lease_expires_ms,
                    added_delta_bytes,
                },
            );
            if prev.is_some() {
                return Err(RegistryError::StateFormat(format!(
                    "duplicate snapshot lease for {snapshot_id:?}"
                )));
            }
        }

        // Cross-check consistency between `families[*].live_snapshots` and `snapshots`.
        for (&fid, fam) in &families {
            for sid in &fam.live_snapshots {
                match snapshots.get(sid) {
                    Some(lease) if lease.family_id == Some(fid) => {}
                    _ => {
                        return Err(RegistryError::StateFormat(format!(
                            "family {fid} lists live snapshot {sid:?} missing or belonging to another family"
                        )));
                    }
                }
            }
        }
        for (&sid, lease) in &snapshots {
            if let Some(fid) = lease.family_id
                && !families
                    .get(&fid)
                    .is_some_and(|fam| fam.live_snapshots.contains(&sid))
            {
                return Err(RegistryError::StateFormat(format!(
                    "snapshot {sid:?} references family {fid} but is missing from family.live_snapshots"
                )));
            }
        }

        // Profiles
        let profile_count =
            cur.read_count(BlobId::WIRE_LEN + 4 + 8 + BlobId::WIRE_LEN + 1 + 4 + 8)?;
        let mut profiles = BTreeMap::new();
        for _ in 0..profile_count {
            let target_blob = cur.read_blob_id()?;
            let workload_key = cur.read_str()?;
            validate_workload_key(&workload_key).map_err(RegistryError::StateFormat)?;
            let tenant_id = cur.read_u64()?;
            let profile_blob_id = cur.read_blob_id()?;
            let hot_set_hint_blob_id = match cur.read_u8()? {
                0 => None,
                1 => Some(cur.read_blob_id()?),
                other => {
                    return Err(RegistryError::StateFormat(format!(
                        "invalid hot_set_hint_blob_id tag {other}"
                    )));
                }
            };
            let generation = cur.read_u32()?;
            let lease_expires_unix_ms = cur.read_u64()?;
            let key = ProfileHintKey {
                target_blob,
                workload_key,
                tenant_id,
            };
            let prev = profiles.insert(
                key,
                LeasedProfileHint {
                    profile_blob_id,
                    hot_set_hint_blob_id,
                    generation,
                    lease_expires_unix_ms,
                },
            );
            if prev.is_some() {
                return Err(RegistryError::StateFormat(
                    "duplicate profile hint key in family state".into(),
                ));
            }
        }

        if !cur.is_empty() {
            return Err(RegistryError::StateFormat(format!(
                "family state has {} trailing bytes before checksum",
                cur.remaining()
            )));
        }

        let mut lease_gens = HashMap::with_capacity(snapshots.len());
        let mut next_lease_gen = 1u64;
        for &sid in snapshots.keys() {
            lease_gens.insert(sid, next_lease_gen);
            next_lease_gen += 1;
        }

        Ok(Self {
            next_family_id,
            snapshots,
            lease_gens,
            next_lease_gen,
            families,
            profiles,
            registry_writes,
        })
    }

    fn alloc_lease_gen(&mut self) -> u64 {
        let lease_gen = self.next_lease_gen;
        self.next_lease_gen = self.next_lease_gen.wrapping_add(1).max(1);
        lease_gen
    }

    fn is_voucher_live(&self, voucher: RootVoucher, now: u64) -> bool {
        match voucher {
            RootVoucher::Snapshot {
                id,
                lease_gen,
                family_id,
            } => {
                self.lease_gens.get(&id).copied() == Some(lease_gen)
                    && self
                        .snapshots
                        .get(&id)
                        .is_some_and(|l| l.family_id == family_id && l.is_live_at(now))
            }
            RootVoucher::BaseImage { family_id, base_id } => self
                .families
                .get(&family_id)
                .is_some_and(|f| f.base_image == Some(base_id)),
        }
    }

    fn expire_snapshot(&mut self, id: &BlobId, now: u64) {
        self.lease_gens.remove(id);
        if let Some(entry) = self.snapshots.remove(id)
            && let Some(fid) = entry.family_id
            && let Some(fam) = self.families.get_mut(&fid)
        {
            fam.live_snapshots.remove(id);
            fam.dead_snapshot_bytes = fam
                .dead_snapshot_bytes
                .saturating_add(entry.added_delta_bytes);
            let death_ts = entry.lease_expires_ms.min(now);
            fam.earliest_death_unix_ms = Some(
                fam.earliest_death_unix_ms
                    .map_or(death_ts, |prev| prev.min(death_ts)),
            );
            fam.last_death_unix_ms = Some(
                fam.last_death_unix_ms
                    .map_or(death_ts, |prev| prev.max(death_ts)),
            );
        }
    }

    /// `Some(pruned)` if a registration of `id` must be refused: its lease has lapsed (and the
    /// entry is pruned, as `try_expire_leases` would), or it went away after the caller skipped
    /// the closure check because it was live.
    fn refuse_lapsed(&mut self, id: BlobId, now: u64, closure_checked: bool) -> Option<bool> {
        match self.snapshots.get(&id) {
            Some(lease) if !lease.is_live_at(now) => {
                self.expire_snapshot(&id, now);
                Some(true)
            }
            None if !closure_checked => Some(false),
            _ => None,
        }
    }
}

fn unknown_family(snapshot_id: BlobId, fid: FamilyId) -> RegistryError {
    RegistryError::InvalidInput(format!(
        "cannot register snapshot {snapshot_id:?} into unknown/purged family {fid}"
    ))
}

enum FamilyPersistence {
    Standalone(PathBuf),
    Unified(Arc<UnifiedStateStore>),
}

impl FamilyPersistence {
    fn state_dir(&self) -> &Path {
        match self {
            Self::Standalone(dir) => dir.as_path(),
            Self::Unified(store) => store.state_dir(),
        }
    }

    fn save(&self, state: &FamilyRegistryState) -> Result<(), RegistryError> {
        match self {
            Self::Standalone(dir) => state.save_to_dir(dir),
            Self::Unified(store) => {
                let encoded = state.encode()?;
                store.save_family_bytes(encoded)
            }
        }
    }
}

/// Thread-safe (and optionally crash-safe disk-persisted) registry of leased snapshots,
/// family arenas, and tenant-isolated `BlobProfile` hints.
pub struct FamilyRegistry {
    persistence: Option<FamilyPersistence>,
    state: RwLock<FamilyRegistryState>,
    clock: Arc<dyn Clock>,
    root_stores: Option<(Arc<dyn BlobStore>, Arc<FamilyArenaStore>)>,
    closure_cache_enabled: bool,
    verified_index_cache: RwLock<HashMap<BlobId, CachedIndex>>,
}

impl std::fmt::Debug for FamilyRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("FamilyRegistry")
            .field("state_dir", &self.state_dir())
            .field("next_family_id", &st.next_family_id)
            .field("snapshots", &st.snapshots.len())
            .field("families", &st.families.len())
            .field("profiles", &st.profiles.len())
            .field("registry_writes", &st.registry_writes)
            .finish()
    }
}

impl FamilyRegistry {
    /// Create a new purely in-memory [`FamilyRegistry`] using `clock`.
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            persistence: None,
            state: RwLock::new(FamilyRegistryState::default()),
            clock,
            root_stores: None,
            closure_cache_enabled: true,
            verified_index_cache: RwLock::new(HashMap::new()),
        }
    }

    /// Open or initialize a durable [`FamilyRegistry`] persisted atomically to
    /// `<state_dir>/families.bin` using `clock`.
    pub fn open_or_create(
        state_dir: impl AsRef<Path>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, RegistryError> {
        let dir = state_dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;
        let loaded = FamilyRegistryState::load_from_dir(&dir)?;
        Ok(Self {
            persistence: Some(FamilyPersistence::Standalone(dir)),
            state: RwLock::new(loaded),
            clock,
            root_stores: None,
            closure_cache_enabled: true,
            verified_index_cache: RwLock::new(HashMap::new()),
        })
    }

    pub(crate) fn decode_state_bytes(bytes: &[u8]) -> Result<FamilyRegistryState, RegistryError> {
        if bytes.is_empty() {
            Ok(FamilyRegistryState::default())
        } else {
            FamilyRegistryState::decode(bytes)
        }
    }

    pub(crate) fn from_unified(
        loaded: FamilyRegistryState,
        store: Arc<UnifiedStateStore>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            persistence: Some(FamilyPersistence::Unified(store)),
            state: RwLock::new(loaded),
            clock,
            root_stores: None,
            closure_cache_enabled: true,
            verified_index_cache: RwLock::new(HashMap::new()),
        }
    }

    /// Make every registration fail with [`RegistryError::BlobNotUploaded`] unless the blob it
    /// names is in `store` or a family arena, which is where global mark resolves roots. Pass the
    /// store and arena the [`crate::GarbageCollector`] uses: a registered root that mark cannot
    /// find aborts every mark until it is removed.
    pub fn with_root_stores(
        mut self,
        store: Arc<dyn BlobStore>,
        arena: Arc<FamilyArenaStore>,
    ) -> Self {
        self.root_stores = Some((store, arena));
        self
    }

    /// Enable or disable incremental verified-live-closure short-circuiting during registration
    /// closure checks (enabled by default). When disabled, every new registration traces its
    /// entire reachable index closure from scratch.
    pub fn with_closure_cache(mut self, enabled: bool) -> Self {
        self.closure_cache_enabled = enabled;
        self
    }

    fn record_verified_indices(
        &self,
        indices: Vec<(BlobId, ClosureScope)>,
        root_scope: ClosureScope,
        voucher: RootVoucher,
        now: u64,
    ) {
        if !self.closure_cache_enabled || indices.is_empty() {
            return;
        }
        // Only cache entries when `voucher` protects the root's entire transitive closure:
        // - `SharedOnly` roots are protected by any live voucher (`Snapshot` or `BaseImage`).
        // - `SingleFamilyArena(fid)` roots are protected ONLY by a `Snapshot` voucher in the
        //   same family `Some(fid)` (`FamilyCollector` protects `fid`'s arena solely via `fid`'s
        //   live snapshots, never via another family's snapshot or a `BaseImage`).
        let voucher_protects_scope = |scope: ClosureScope| -> bool {
            match scope {
                ClosureScope::SharedOnly => true,
                ClosureScope::SingleFamilyArena(fid) => matches!(
                    voucher,
                    RootVoucher::Snapshot {
                        family_id: Some(vfid),
                        ..
                    } if vfid == fid
                ),
                ClosureScope::ForeignOrMixed => false,
            }
        };
        if !voucher_protects_scope(root_scope) {
            return;
        }
        let mut cache = self
            .verified_index_cache
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if cache.len().saturating_add(indices.len()) > MAX_VERIFIED_INDEX_CACHE {
            let st = self.state.read().unwrap_or_else(|e| e.into_inner());
            cache.retain(|_, entry| st.is_voucher_live(entry.voucher, now));
        }
        for (id, scope) in indices {
            if !voucher_protects_scope(scope) {
                continue;
            }
            if cache.len() >= MAX_VERIFIED_INDEX_CACHE && !cache.contains_key(&id) {
                break;
            }
            cache.insert(id, CachedIndex { voucher, scope });
        }
    }

    /// Returns whether the whole closure was checked, plus any live vouchers relied on to
    /// short-circuit and newly verified index blobs to cache upon commit.
    ///
    /// A snapshot that is currently live under a lease has been a global and family GC root
    /// continuously since its initial closure-checked registration, so neither global GC nor
    /// family GC could have swept its closure while it remained live; re-registering or pinning
    /// it therefore checks only the root here and re-checks liveness under the write lock via
    /// [`FamilyRegistryState::refuse_lapsed`]. A lapsed snapshot is left for the write lock to
    /// refuse with [`RegistryError::LeaseLapsed`].
    fn require_snapshot_uploaded(
        &self,
        snapshot_id: BlobId,
        family_id: Option<FamilyId>,
        now: u64,
        use_cache: bool,
    ) -> Result<ClosureCheckOutcome, RegistryError> {
        if let Some(fid) = family_id
            && self.get_family(fid).is_none()
        {
            return Err(unknown_family(snapshot_id, fid));
        }
        match self.get_snapshot_lease(&snapshot_id) {
            None => {
                self.require_uploaded_incremental([snapshot_id], family_id, now, use_cache, true)
            }
            Some(lease) if lease.is_live_at(now) => {
                self.require_present([snapshot_id], family_id)?;
                Ok(ClosureCheckOutcome {
                    closure_checked: false,
                    vouchers_used: HashSet::new(),
                    newly_verified: Vec::new(),
                    root_scope: ClosureScope::SharedOnly,
                })
            }
            Some(_) => Ok(ClosureCheckOutcome {
                closure_checked: false,
                vouchers_used: HashSet::new(),
                newly_verified: Vec::new(),
                root_scope: ClosureScope::SharedOnly,
            }),
        }
    }

    /// Every index blob global mark would read from `ids` must be there, not only the roots: a
    /// root whose closure was swept aborts every mark just as a missing root does.
    ///
    /// When `use_cache` is `true`, traversal stops at any child `BlobClass::Index` blob vouched
    /// for by a currently live root with a compatible [`ClosureScope`]; callers MUST verify every
    /// returned `vouchers_used` entry is still live under the write lock before committing
    /// (retrying with `use_cache = false` if a voucher lapsed concurrently).
    fn require_uploaded_incremental(
        &self,
        ids: impl IntoIterator<Item = BlobId> + Clone,
        family_id: Option<FamilyId>,
        now: u64,
        use_cache: bool,
        is_snapshot: bool,
    ) -> Result<ClosureCheckOutcome, RegistryError> {
        self.require_present(ids.clone(), family_id)?;
        let Some((store, arena)) = &self.root_stores else {
            return Ok(ClosureCheckOutcome {
                closure_checked: true,
                vouchers_used: HashSet::new(),
                newly_verified: Vec::new(),
                root_scope: ClosureScope::SharedOnly,
            });
        };
        let root_ids: Vec<BlobId> = ids.into_iter().collect();
        let mut vouchers_used = HashSet::new();
        let traced = trace_roots_with_skip(
            store.as_ref(),
            Some((self, arena)),
            false,
            root_ids.clone(),
            family_id,
            self.closure_cache_enabled,
            |id| {
                if use_cache {
                    let cached = {
                        let cache = self
                            .verified_index_cache
                            .read()
                            .unwrap_or_else(|e| e.into_inner());
                        cache.get(&id).copied()
                    };
                    if let Some(entry) = cached
                        && entry.allows_skip(is_snapshot, family_id)
                    {
                        if vouchers_used.contains(&entry.voucher) {
                            return Some(entry.scope);
                        }
                        let live = {
                            let st = self.state.read().unwrap_or_else(|e| e.into_inner());
                            st.is_voucher_live(entry.voucher, now)
                        };
                        if live {
                            vouchers_used.insert(entry.voucher);
                            return Some(entry.scope);
                        }
                    }
                }
                None
            },
        )?;
        match traced.dangling_refs.first() {
            Some(dangling) => Err(RegistryError::BlobNotUploaded(dangling.missing)),
            None => {
                let root_scope = root_ids.iter().fold(ClosureScope::SharedOnly, |acc, id| {
                    traced
                        .index_scopes
                        .get(id)
                        .copied()
                        .map_or(acc, |s| acc.merge(s))
                });
                let newly_verified = if self.closure_cache_enabled {
                    traced
                        .index_scopes
                        .into_iter()
                        .filter(|(id, scope)| {
                            *scope != ClosureScope::ForeignOrMixed
                                && !traced.skipped_indices.contains(id)
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                Ok(ClosureCheckOutcome {
                    closure_checked: true,
                    vouchers_used,
                    newly_verified,
                    root_scope,
                })
            }
        }
    }

    /// Full uncached closure check (used by loss-detection paths such as `try_clear_base_image`
    /// and flat profile hints).
    fn require_uploaded_uncached(
        &self,
        ids: impl IntoIterator<Item = BlobId> + Clone,
        family_id: Option<FamilyId>,
    ) -> Result<(), RegistryError> {
        self.require_present(ids.clone(), family_id)?;
        let Some((store, arena)) = &self.root_stores else {
            return Ok(());
        };
        let traced = trace_roots(
            store.as_ref(),
            Some((self, arena)),
            false,
            ids.into_iter().collect(),
            family_id,
        )?;
        match traced.dangling_refs.first() {
            Some(dangling) => Err(RegistryError::BlobNotUploaded(dangling.missing)),
            None => Ok(()),
        }
    }

    fn require_present(
        &self,
        ids: impl IntoIterator<Item = BlobId>,
        family_id: Option<FamilyId>,
    ) -> Result<(), RegistryError> {
        let Some((store, arena)) = &self.root_stores else {
            return Ok(());
        };
        let families = family_id.map_or_else(|| self.family_ids(), |fid| vec![fid]);
        'ids: for id in ids {
            if store.head(&id)?.is_some() {
                continue;
            }
            for &fid in &families {
                if arena.family_dir(fid).try_exists()?
                    && arena.family_store(fid)?.head(&id)?.is_some()
                {
                    continue 'ids;
                }
            }
            return Err(RegistryError::BlobNotUploaded(id));
        }
        Ok(())
    }

    /// Return the configured persistence directory, if any.
    pub fn state_dir(&self) -> Option<&Path> {
        self.persistence.as_ref().map(FamilyPersistence::state_dir)
    }

    /// Return the clock used by this registry.
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    /// Atomically flush the current state to disk (no-op for in-memory instances created via
    /// [`Self::new`]).
    pub fn save(&self) -> Result<(), RegistryError> {
        let Some(persistence) = &self.persistence else {
            return Ok(());
        };
        let st = self.state.write().unwrap_or_else(|e| e.into_inner());
        persistence.save(&st)
    }

    fn mutate_and_persist<F, T>(&self, mutate: F) -> Result<T, RegistryError>
    where
        F: FnOnce(&mut FamilyRegistryState) -> Result<(T, bool), RegistryError>,
    {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        if let Some(persistence) = &self.persistence {
            let mut next = st.clone();
            let (result, dirty) = mutate(&mut next)?;
            if dirty {
                persistence.save(&next)?;
                *st = next;
            }
            Ok(result)
        } else {
            let (result, _dirty) = mutate(&mut st)?;
            Ok(result)
        }
    }

    /// Allocate a new [`FamilyId`] pinning `base_image` with a single family-level reference,
    /// validating `base_image` and durably persisting if backed by `state_dir`.
    pub fn try_create_family(&self, base_image: Option<BlobId>) -> Result<FamilyId, RegistryError> {
        if let Some(base) = &base_image {
            validate_blob_id(base)?;
        }
        let mut use_cache = self.closure_cache_enabled;
        loop {
            let checked_at = self.clock.now_unix_ms();
            let outcome = if let Some(base) = base_image {
                self.require_uploaded_incremental([base], None, checked_at, use_cache, false)?
            } else {
                ClosureCheckOutcome {
                    closure_checked: true,
                    vouchers_used: HashSet::new(),
                    newly_verified: Vec::new(),
                    root_scope: ClosureScope::SharedOnly,
                }
            };
            let committed = self.mutate_and_persist(|st| {
                let now = self.clock.now_unix_ms();
                if !outcome
                    .vouchers_used
                    .iter()
                    .all(|&v| st.is_voucher_live(v, now))
                {
                    return Ok((None, false));
                }
                let fid = FamilyId(st.next_family_id);
                st.next_family_id = st.next_family_id.checked_add(1).ok_or_else(|| {
                    RegistryError::StateFormat("family_id sequence exhausted u64".into())
                })?;
                st.families.insert(
                    fid,
                    FamilyRecord {
                        family_id: fid,
                        base_image,
                        live_snapshots: HashSet::new(),
                        total_written_bytes: 0,
                        dead_snapshot_bytes: 0,
                        created_unix_ms: now,
                        earliest_death_unix_ms: None,
                        last_death_unix_ms: None,
                    },
                );
                st.registry_writes += 1;
                Ok((Some((fid, now)), true))
            })?;
            match committed {
                Some((fid, now)) => {
                    if let Some(base_id) = base_image {
                        self.record_verified_indices(
                            outcome.newly_verified,
                            outcome.root_scope,
                            RootVoucher::BaseImage {
                                family_id: fid,
                                base_id,
                            },
                            now,
                        );
                    }
                    return Ok(fid);
                }
                None => {
                    debug_assert!(use_cache);
                    use_cache = false;
                }
            }
        }
    }

    /// Allocate a new [`FamilyId`] pinning `base_image` with a single family-level reference.
    ///
    /// Persists durably when opened via [`Self::open_or_create`]. Prefer
    /// [`Self::try_create_family`] when callers need explicit I/O or input validation errors.
    pub fn create_family(&self, base_image: Option<BlobId>) -> FamilyId {
        self.try_create_family(base_image)
            .expect("FamilyRegistry::create_family failed; use try_create_family for fallible error handling")
    }

    /// Stop pinning `family_id`'s base image once it is lost (it, or an index blob it references,
    /// is gone from every store global mark reads), so that it no longer aborts every global
    /// mark. Returns `false` for an unknown family. A base image that is still whole is refused
    /// with [`RegistryError::BaseImageInUse`]: the pin is what keeps it for snapshots not yet
    /// registered, and an idle family is reclaimed whole by family GC.
    pub fn try_clear_base_image(&self, family_id: FamilyId) -> Result<bool, RegistryError> {
        let Some(fam) = self.get_family(family_id) else {
            return Ok(false);
        };
        let Some(base) = fam.base_image else {
            return Ok(true);
        };
        match self.require_uploaded_uncached([base], None) {
            Ok(()) => return Err(RegistryError::BaseImageInUse(family_id)),
            Err(RegistryError::BlobNotUploaded(_)) => {}
            Err(err) => return Err(err),
        }
        self.mutate_and_persist(|st| {
            let Some(fam) = st.families.get_mut(&family_id) else {
                return Ok((false, false));
            };
            fam.base_image = None;
            st.registry_writes += 1;
            Ok((true, true))
        })
    }

    /// Register or extend a leased snapshot (1 registry write per snapshot, 0 per blob).
    ///
    /// - Returns an error if `snapshot_id` is invalid, if `family_id` references a non-existent
    ///   or already-purged family, or if `snapshot_id` is already registered in a different family.
    /// - Never downgrades an existing pinned snapshot to unpinned, never shortens an existing
    ///   lease deadline, and never double-counts `added_delta_bytes`.
    pub fn register_leased_snapshot(
        &self,
        snapshot_id: BlobId,
        family_id: Option<FamilyId>,
        ttl_ms: u64,
        added_delta_bytes: u64,
    ) -> Result<(), RegistryError> {
        validate_blob_id(&snapshot_id)?;
        validate_ttl_ms("snapshot lease", ttl_ms)?;
        let mut use_cache = self.closure_cache_enabled;
        loop {
            let checked_at = self.clock.now_unix_ms();
            let outcome =
                self.require_snapshot_uploaded(snapshot_id, family_id, checked_at, use_cache)?;
            let step = self.mutate_and_persist(|st| {
                let now = self.clock.now_unix_ms();
                let new_expiry = now.saturating_add(ttl_ms);
                if let Some(fid) = family_id
                    && !st.families.contains_key(&fid)
                {
                    return Err(unknown_family(snapshot_id, fid));
                }
                if let Some(pruned) = st.refuse_lapsed(snapshot_id, now, outcome.closure_checked) {
                    return Ok((Some(Err(RegistryError::LeaseLapsed(snapshot_id))), pruned));
                }
                if !outcome
                    .vouchers_used
                    .iter()
                    .all(|&v| st.is_voucher_live(v, now))
                {
                    return Ok((None, false));
                }

                if let Some(existing) = st.snapshots.get_mut(&snapshot_id) {
                    if existing.family_id != family_id {
                        return Err(RegistryError::InvalidInput(format!(
                            "snapshot {snapshot_id:?} already belongs to family {:?}, cannot re-register in {:?}",
                            existing.family_id, family_id
                        )));
                    }
                    if !existing.is_pinned() {
                        existing.lease_expires_ms = existing.lease_expires_ms.max(new_expiry);
                    }
                    st.registry_writes += 1;
                    return Ok((Some(Ok(None)), true));
                }

                let lease_gen = st.alloc_lease_gen();
                st.lease_gens.insert(snapshot_id, lease_gen);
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
                    fam.total_written_bytes =
                        fam.total_written_bytes.saturating_add(added_delta_bytes);
                }
                st.registry_writes += 1;
                Ok((Some(Ok(Some((lease_gen, now)))), true))
            })?;
            match step {
                Some(Ok(Some((lease_gen, now)))) => {
                    self.record_verified_indices(
                        outcome.newly_verified,
                        outcome.root_scope,
                        RootVoucher::Snapshot {
                            id: snapshot_id,
                            lease_gen,
                            family_id,
                        },
                        now,
                    );
                    return Ok(());
                }
                Some(Ok(None)) => return Ok(()),
                Some(Err(err)) => return Err(err),
                None => {
                    debug_assert!(use_cache);
                    use_cache = false;
                }
            }
        }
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
        validate_blob_id(&snapshot_id)?;
        let mut use_cache = self.closure_cache_enabled;
        loop {
            let checked_at = self.clock.now_unix_ms();
            let outcome =
                self.require_snapshot_uploaded(snapshot_id, family_id, checked_at, use_cache)?;
            let step = self.mutate_and_persist(|st| {
                let now = self.clock.now_unix_ms();
                if let Some(fid) = family_id
                    && !st.families.contains_key(&fid)
                {
                    return Err(unknown_family(snapshot_id, fid));
                }
                if let Some(pruned) = st.refuse_lapsed(snapshot_id, now, outcome.closure_checked) {
                    return Ok((Some(Err(RegistryError::LeaseLapsed(snapshot_id))), pruned));
                }
                if !outcome
                    .vouchers_used
                    .iter()
                    .all(|&v| st.is_voucher_live(v, now))
                {
                    return Ok((None, false));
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
                    return Ok((Some(Ok(None)), true));
                }

                let lease_gen = st.alloc_lease_gen();
                st.lease_gens.insert(snapshot_id, lease_gen);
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
                    fam.total_written_bytes =
                        fam.total_written_bytes.saturating_add(added_delta_bytes);
                }
                st.registry_writes += 1;
                Ok((Some(Ok(Some((lease_gen, now)))), true))
            })?;
            match step {
                Some(Ok(Some((lease_gen, now)))) => {
                    self.record_verified_indices(
                        outcome.newly_verified,
                        outcome.root_scope,
                        RootVoucher::Snapshot {
                            id: snapshot_id,
                            lease_gen,
                            family_id,
                        },
                        now,
                    );
                    return Ok(());
                }
                Some(Ok(None)) => return Ok(()),
                Some(Err(err)) => return Err(err),
                None => {
                    debug_assert!(use_cache);
                    use_cache = false;
                }
            }
        }
    }

    /// Fallible version of [`Self::renew_snapshot_lease`] returning persistence errors.
    pub fn try_renew_snapshot_lease(
        &self,
        snapshot_id: &BlobId,
        ttl_ms: u64,
    ) -> Result<bool, RegistryError> {
        validate_ttl_ms("snapshot lease", ttl_ms)?;
        self.mutate_and_persist(|st| {
            let now = self.clock.now_unix_ms();
            let new_expiry = now.saturating_add(ttl_ms);
            let Some(entry) = st.snapshots.get_mut(snapshot_id) else {
                return Ok((false, false));
            };
            if !entry.is_pinned() && entry.lease_expires_ms <= now {
                return Ok((false, false));
            }
            if !entry.is_pinned() {
                entry.lease_expires_ms = entry.lease_expires_ms.max(new_expiry);
            }
            st.registry_writes += 1;
            Ok((true, true))
        })
    }

    /// Renew a currently live snapshot's TTL monotonically (e.g. on build step cache hit).
    ///
    /// Returns `false` if the snapshot is missing or already expired (`lease_expires_ms <= now`),
    /// and never shortens an existing lease deadline.
    pub fn renew_snapshot_lease(&self, snapshot_id: &BlobId, ttl_ms: u64) -> bool {
        self.try_renew_snapshot_lease(snapshot_id, ttl_ms)
            .expect("FamilyRegistry::renew_snapshot_lease failed; use try_renew_snapshot_lease")
    }

    /// Fallible version of [`Self::drop_snapshot`] returning persistence errors.
    pub fn try_drop_snapshot(&self, snapshot_id: &BlobId) -> Result<bool, RegistryError> {
        let now = self.clock.now_unix_ms();
        self.mutate_and_persist(|st| {
            let Some(existing) = st.snapshots.get_mut(snapshot_id) else {
                return Ok((false, false));
            };
            if existing.pin_count > 1 {
                existing.pin_count -= 1;
                st.registry_writes += 1;
                return Ok((true, true));
            }
            st.lease_gens.remove(snapshot_id);
            let entry = st.snapshots.remove(snapshot_id).expect("checked present");
            if let Some(fid) = entry.family_id
                && let Some(fam) = st.families.get_mut(&fid)
            {
                fam.live_snapshots.remove(snapshot_id);
                fam.dead_snapshot_bytes = fam
                    .dead_snapshot_bytes
                    .saturating_add(entry.added_delta_bytes);
                fam.earliest_death_unix_ms =
                    Some(fam.earliest_death_unix_ms.map_or(now, |prev| prev.min(now)));
                fam.last_death_unix_ms =
                    Some(fam.last_death_unix_ms.map_or(now, |prev| prev.max(now)));
            }
            st.registry_writes += 1;
            Ok((true, true))
        })
    }

    /// Drop or unpin `snapshot_id` ONLY if it currently belongs to `family_id`.
    ///
    /// Returns `Ok(false)` if the snapshot does not exist or belongs to a different family.
    pub fn try_drop_family_snapshot(
        &self,
        family_id: FamilyId,
        snapshot_id: &BlobId,
    ) -> Result<bool, RegistryError> {
        let now = self.clock.now_unix_ms();
        self.mutate_and_persist(|st| {
            let Some(existing) = st.snapshots.get_mut(snapshot_id) else {
                return Ok((false, false));
            };
            if existing.family_id != Some(family_id) {
                return Ok((false, false));
            }
            if existing.pin_count > 1 {
                existing.pin_count -= 1;
                st.registry_writes += 1;
                return Ok((true, true));
            }
            st.lease_gens.remove(snapshot_id);
            let entry = st.snapshots.remove(snapshot_id).expect("checked present");
            if let Some(fam) = st.families.get_mut(&family_id) {
                fam.live_snapshots.remove(snapshot_id);
                fam.dead_snapshot_bytes = fam
                    .dead_snapshot_bytes
                    .saturating_add(entry.added_delta_bytes);
                fam.earliest_death_unix_ms =
                    Some(fam.earliest_death_unix_ms.map_or(now, |prev| prev.min(now)));
                fam.last_death_unix_ms =
                    Some(fam.last_death_unix_ms.map_or(now, |prev| prev.max(now)));
            }
            st.registry_writes += 1;
            Ok((true, true))
        })
    }

    /// Release one pin holder or drop an unpinned snapshot (e.g. an abandoned fork branch).
    ///
    /// For multi-pinned snapshots (`pin_count > 1`), decrements `pin_count` and leaves the
    /// snapshot live until the final holder drops.
    pub fn drop_snapshot(&self, snapshot_id: &BlobId) -> bool {
        self.try_drop_snapshot(snapshot_id)
            .expect("FamilyRegistry::drop_snapshot failed; use try_drop_snapshot")
    }

    /// Fallible version of [`Self::expire_leases`] returning persistence errors.
    pub fn try_expire_leases(&self) -> Result<usize, RegistryError> {
        let now = self.clock.now_unix_ms();
        self.mutate_and_persist(|st| {
            let mut expired = Vec::new();
            for (&id, lease) in &st.snapshots {
                if !lease.is_pinned() && lease.lease_expires_ms <= now {
                    expired.push(id);
                }
            }
            for id in &expired {
                st.expire_snapshot(id, now);
            }
            let profiles_before = st.profiles.len();
            // Prune expired profile hints to bound registry memory growth.
            st.profiles
                .retain(|_, hint| hint.lease_expires_unix_ms > now);
            let dirty = !expired.is_empty() || st.profiles.len() != profiles_before;
            Ok((expired.len(), dirty))
        })
    }

    /// Expire all unpinned snapshot leases whose `lease_expires_ms <= now`, prune expired
    /// `BlobProfile` hints, and update family liveness counters. Returns the number of newly
    /// expired snapshots.
    pub fn expire_leases(&self) -> usize {
        self.try_expire_leases()
            .expect("FamilyRegistry::expire_leases failed; use try_expire_leases")
    }

    /// Return all global shared-store GC root [`BlobId`]s owned by this [`FamilyRegistry`]:
    ///
    /// - Every active family's `base_image` (single family-level pin protecting function/template
    ///   base images while the family record exists, even before its first snapshot uploads or
    ///   while pinned by an active job),
    /// - Every active (unexpired) `BlobProfile` and optional `HotSetHintIndex` blob, and
    /// - Every live (pinned or unexpired) snapshot, in a family or not.
    ///
    /// A family-scoped snapshot's index blobs live in its family arena, but they reference blobs
    /// in the shared store (a parent snapshot, an `fs_root`, the tree it is a delta of) that
    /// nothing else need root. [`FamilyCollector`] sweeps only the arena and never follows those
    /// references, so global mark has to: it reads the snapshot from the arena and marks the
    /// shared blobs it reaches.
    pub fn global_roots(&self) -> Vec<BlobId> {
        self.global_roots_at(self.clock.now_unix_ms())
    }

    /// [`Self::global_roots`] evaluated at `now` (GC passes its `mark_start_ms`).
    pub fn global_roots_at(&self, now: u64) -> Vec<BlobId> {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        let mut seen = HashSet::new();
        let mut roots = Vec::new();

        for fam in st.families.values() {
            if let Some(base) = fam.base_image
                && seen.insert(base)
            {
                roots.push(base);
            }
        }
        for hint in st.profiles.values() {
            if hint.lease_expires_unix_ms > now {
                if seen.insert(hint.profile_blob_id) {
                    roots.push(hint.profile_blob_id);
                }
                if let Some(hot) = hint.hot_set_hint_blob_id
                    && seen.insert(hot)
                {
                    roots.push(hot);
                }
            }
        }
        for (&id, lease) in &st.snapshots {
            if lease.is_live_at(now) && seen.insert(id) {
                roots.push(id);
            }
        }
        roots
    }

    /// Return all currently live root snapshots (pinned or unexpired leased) plus single family
    /// base-image pins (only for families with >= 1 currently live member) and active leased
    /// `BlobProfile` / `HotSetHintIndex` blobs.
    pub fn collect_live_roots(&self) -> Vec<BlobId> {
        let now = self.clock.now_unix_ms();
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        let mut roots = Vec::new();
        for (&id, lease) in &st.snapshots {
            if lease.is_live_at(now) {
                roots.push(id);
            }
        }
        for fam in st.families.values() {
            let has_live_member = fam
                .live_snapshots
                .iter()
                .any(|sid| st.snapshots.get(sid).is_some_and(|l| l.is_live_at(now)));
            if has_live_member && let Some(base) = fam.base_image {
                roots.push(base);
            }
        }
        for hint in st.profiles.values() {
            if hint.lease_expires_unix_ms > now {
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
            if hint.lease_expires_unix_ms > now {
                out.push(hint.profile_blob_id);
                if let Some(hot) = hint.hot_set_hint_blob_id {
                    out.push(hot);
                }
            }
        }
        out
    }

    /// Fallible version of [`Self::dead_families`] propagating lease-expiry persistence errors.
    pub fn try_dead_families(&self, grace_period_ms: u64) -> Result<Vec<FamilyId>, RegistryError> {
        self.try_expire_leases()?;
        let now = self.clock.now_unix_ms();
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        Ok(st
            .families
            .values()
            .filter(|f| f.is_purgeable_at(now, grace_period_ms))
            .map(|f| f.family_id)
            .collect())
    }

    /// Return all families with zero live members whose creation / last-death timestamp is strictly
    /// older than `grace_period_ms` (eligible for O(1) prefix deletion).
    pub fn dead_families(&self, grace_period_ms: u64) -> Vec<FamilyId> {
        self.try_dead_families(grace_period_ms)
            .expect("FamilyRegistry::dead_families failed; use try_dead_families")
    }

    /// Fallible version of [`Self::families_needing_sweep`].
    pub fn try_families_needing_sweep(
        &self,
        dead_share_threshold: f64,
    ) -> Result<Vec<FamilyId>, RegistryError> {
        self.try_expire_leases()?;
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        Ok(st
            .families
            .values()
            .filter(|f| {
                !f.live_snapshots.is_empty()
                    && f.total_written_bytes > 0
                    && (f.dead_snapshot_bytes as f64 / f.total_written_bytes as f64)
                        >= dead_share_threshold
            })
            .map(|f| f.family_id)
            .collect())
    }

    /// Return live families whose `dead_snapshot_bytes` exceeds `dead_share_threshold` of
    /// `total_written_bytes` (eligible for intra-family scoped sweep).
    pub fn families_needing_sweep(&self, dead_share_threshold: f64) -> Vec<FamilyId> {
        self.try_families_needing_sweep(dead_share_threshold)
            .expect("FamilyRegistry::families_needing_sweep failed; use try_families_needing_sweep")
    }

    /// Fallible version of [`Self::family_live_roots`].
    pub fn try_family_live_roots(&self, family_id: FamilyId) -> Result<Vec<BlobId>, RegistryError> {
        self.try_expire_leases()?;
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        Ok(st
            .families
            .get(&family_id)
            .map(|f| f.live_snapshots.iter().copied().collect())
            .unwrap_or_default())
    }

    /// Snapshot the live member roots of a single family.
    pub fn family_live_roots(&self, family_id: FamilyId) -> Vec<BlobId> {
        self.try_family_live_roots(family_id)
            .expect("FamilyRegistry::family_live_roots failed; use try_family_live_roots")
    }

    /// Fallible version of [`Self::remove_dead_family`] returning persistence errors.
    pub fn try_remove_dead_family(
        &self,
        family_id: FamilyId,
        grace_period_ms: u64,
    ) -> Result<Option<FamilyRecord>, RegistryError> {
        let now = self.clock.now_unix_ms();
        self.mutate_and_persist(|st| {
            let eligible = st
                .families
                .get(&family_id)
                .is_some_and(|f| f.is_purgeable_at(now, grace_period_ms));
            if !eligible {
                return Ok((None, false));
            }
            let removed = st.families.remove(&family_id);
            Ok((removed, true))
        })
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
        self.try_remove_dead_family(family_id, grace_period_ms)
            .expect("FamilyRegistry::remove_dead_family failed; use try_remove_dead_family")
    }

    /// Fallible version of [`Self::note_family_swept`] returning persistence errors.
    pub fn try_note_family_swept(
        &self,
        family_id: FamilyId,
        reclaimed_bytes: u64,
        sweep_complete: bool,
        mark_start: u64,
    ) -> Result<Option<u64>, RegistryError> {
        self.mutate_and_persist(|st| {
            let Some(fam) = st.families.get_mut(&family_id) else {
                return Ok((None, false));
            };
            let prev_dead = fam.dead_snapshot_bytes;
            let prev_earliest = fam.earliest_death_unix_ms;
            let res = if sweep_complete {
                let had_concurrent_death = fam.last_death_unix_ms.is_some_and(|t| t >= mark_start);
                if !had_concurrent_death {
                    fam.dead_snapshot_bytes = 0;
                    fam.earliest_death_unix_ms.take()
                } else {
                    fam.dead_snapshot_bytes =
                        fam.dead_snapshot_bytes.saturating_sub(reclaimed_bytes);
                    fam.earliest_death_unix_ms
                }
            } else {
                fam.dead_snapshot_bytes = fam.dead_snapshot_bytes.saturating_sub(reclaimed_bytes);
                fam.earliest_death_unix_ms
            };
            let dirty =
                fam.dead_snapshot_bytes != prev_dead || fam.earliest_death_unix_ms != prev_earliest;
            Ok((res, dirty))
        })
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
        self.try_note_family_swept(family_id, reclaimed_bytes, sweep_complete, mark_start)
            .expect("FamilyRegistry::note_family_swept failed; use try_note_family_swept")
    }

    /// Validate and durably attach or update a tenant-isolated leased `BlobProfile` (+ optional
    /// contiguous hot-set hint blob) beside `key.target_blob`.
    pub fn try_put_profile_hint(
        &self,
        key: ProfileHintKey,
        profile_blob_id: BlobId,
        hot_set_hint_blob_id: Option<BlobId>,
        generation: u32,
        ttl_ms: u64,
    ) -> Result<LeasedProfileHint, RegistryError> {
        validate_workload_key(&key.workload_key).map_err(RegistryError::InvalidInput)?;
        validate_ttl_ms("profile", ttl_ms)?;
        validate_blob_id(&key.target_blob)?;
        for id in std::iter::once(&profile_blob_id).chain(&hot_set_hint_blob_id) {
            validate_blob_id(id)?;
            if id.tag.class() != BlobClass::Index {
                return Err(RegistryError::InvalidInput(format!(
                    "profile / hot-set blob {id:?} must be an index blob"
                )));
            }
        }
        self.require_uploaded_uncached(
            std::iter::once(profile_blob_id).chain(hot_set_hint_blob_id),
            None,
        )?;
        let now = self.clock.now_unix_ms();
        let hint = LeasedProfileHint {
            profile_blob_id,
            hot_set_hint_blob_id,
            generation,
            lease_expires_unix_ms: now.saturating_add(ttl_ms),
        };
        self.mutate_and_persist(|st| {
            st.profiles.insert(key, hint.clone());
            st.registry_writes += 1;
            Ok((hint, true))
        })
    }

    /// Remove the hint stored under `key`. Returns whether there was a live one, as
    /// [`Self::get_profile_hint`] would; an expired one is pruned all the same.
    pub fn try_remove_profile_hint(&self, key: &ProfileHintKey) -> Result<bool, RegistryError> {
        let now = self.clock.now_unix_ms();
        self.mutate_and_persist(|st| match st.profiles.remove(key) {
            Some(hint) => Ok((hint.lease_expires_unix_ms > now, true)),
            None => Ok((false, false)),
        })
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
        let _ = self
            .try_put_profile_hint(
                key,
                profile_blob_id,
                hot_set_hint_blob_id,
                generation,
                ttl_ms,
            )
            .expect("FamilyRegistry::put_profile_hint failed; use try_put_profile_hint");
    }

    /// Look up a live tenant-isolated `BlobProfile` hint (returns `None` if missing, expired,
    /// or belonging to a different tenant).
    pub fn get_profile_hint(&self, key: &ProfileHintKey) -> Option<LeasedProfileHint> {
        let now = self.clock.now_unix_ms();
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        st.profiles
            .get(key)
            .filter(|h| h.lease_expires_unix_ms > now)
            .cloned()
    }

    /// Snapshot all currently live (unexpired) tenant-isolated profile hints.
    pub fn list_profile_hints(&self) -> Vec<(ProfileHintKey, LeasedProfileHint)> {
        let now = self.clock.now_unix_ms();
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        st.profiles
            .iter()
            .filter(|(_, h)| h.lease_expires_unix_ms > now)
            .map(|(k, h)| (k.clone(), h.clone()))
            .collect()
    }

    /// Snapshot all active [`FamilyRecord`]s in ascending [`FamilyId`] order.
    pub fn list_families(&self) -> Vec<FamilyRecord> {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        st.families.values().cloned().collect()
    }

    /// Return every active [`FamilyId`] in ascending order.
    pub fn family_ids(&self) -> Vec<FamilyId> {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        st.families.keys().copied().collect()
    }

    /// Look up a single [`FamilyRecord`] by `family_id`.
    pub fn get_family(&self, family_id: FamilyId) -> Option<FamilyRecord> {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        st.families.get(&family_id).cloned()
    }

    /// Look up a single [`SnapshotLease`] by `snapshot_id`.
    pub fn get_snapshot_lease(&self, snapshot_id: &BlobId) -> Option<SnapshotLease> {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        st.snapshots.get(snapshot_id).cloned()
    }

    /// Return the next [`FamilyId`] integer that will be allocated.
    pub fn next_family_id(&self) -> u64 {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .next_family_id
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
    /// Families whose intra-family sweep failed, with the error. Such a family is left as it was;
    /// the others are still swept.
    pub failed_families: Vec<(FamilyId, String)>,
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
    volume_roots: Option<Arc<dyn VolumeRootSource>>,
    extra_shared_store: Option<Arc<dyn BlobStore>>,
    sweep_gate: Option<Arc<SweepGate>>,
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
            volume_roots: None,
            extra_shared_store: None,
            sweep_gate: None,
            grace_period_ms,
            dead_share_threshold,
        })
    }

    /// Attach a [`SweepGate`] so family sweeps fail closed while a planned region evacuation
    /// holds a sweep pause.
    pub fn with_sweep_gate(mut self, gate: Arc<SweepGate>) -> Self {
        self.sweep_gate = Some(gate);
        self
    }

    /// Attach an active-job [`LiveRootSource`] so running jobs protect their family arenas and
    /// snapshots even after registry snapshot leases expire.
    pub fn with_live_roots(mut self, live_roots: Arc<dyn LiveRootSource>) -> Self {
        self.live_roots = Some(live_roots);
        self
    }

    /// Attach a [`VolumeRootSource`] so live volume trees, snapshots, and unflushed tail blobs
    /// (and any family-arena blobs they reference) are protected in both Phase A dead-family
    /// prefix checks and Phase B intra-family sweeps, failing closed if the source errors.
    pub fn with_volume_roots(mut self, volume_roots: Arc<dyn VolumeRootSource>) -> Self {
        self.volume_roots = Some(volume_roots);
        self
    }

    /// Attach an additional shared [`BlobStore`] consulted during fail-closed intra-family mark
    /// when external shared blobs reside outside `arena.shared_store()` (for example a standalone
    /// `--blob-dir` root).
    pub fn with_shared_store(mut self, shared: Arc<dyn BlobStore>) -> Self {
        self.extra_shared_store = Some(shared);
        self
    }

    fn gather_active_job_roots(&self) -> Result<Vec<BlobId>, RegistryError> {
        match &self.live_roots {
            Some(src) => src.live_job_roots(),
            None => Ok(Vec::new()),
        }
    }

    fn gather_volume_protected_blobs(&self) -> Result<Vec<BlobId>, RegistryError> {
        let Some(src) = &self.volume_roots else {
            return Ok(Vec::new());
        };
        let roots = src.live_volume_roots()?;
        let mut protected = HashSet::new();
        let mut queue = VecDeque::new();
        for id in roots
            .root_index_blobs
            .into_iter()
            .chain(roots.unflushed_tail_blobs)
        {
            if protected.insert(id) {
                queue.push_back(id);
            }
        }
        // Expand volume root index blobs stored in shared stores so any referenced extent BlobId
        // residing inside a family arena is also protected in Phase A and Phase B.
        let shared = self.arena.shared_store();
        while let Some(id) = queue.pop_front() {
            if id.tag.class() != BlobClass::Index {
                continue;
            }
            let raw = match shared.get(&id) {
                Ok(bytes) => Some(bytes),
                Err(BlobError::NotFound(_)) => match self.extra_shared_store.as_deref() {
                    Some(extra) => match extra.get(&id) {
                        Ok(bytes) => Some(bytes),
                        Err(BlobError::NotFound(_)) => None,
                        Err(err) => return Err(RegistryError::Blob(err)),
                    },
                    None => None,
                },
                Err(err) => return Err(RegistryError::Blob(err)),
            };
            if let Some(raw) = raw {
                let (_kind, refs) = IndexEnvelope::parse_refs(&raw)?;
                for child in refs {
                    if protected.insert(child) {
                        queue.push_back(child);
                    }
                }
            }
        }
        Ok(protected.into_iter().collect())
    }

    /// Reclaim all dead families past `grace_period_ms` by prefix (zero mark, zero root
    /// enumeration) and sweep any long-lived family whose dead-snapshot byte share exceeds
    /// `dead_share_threshold` using direct grace-period deletion. A family whose sweep fails is
    /// listed in [`FamilyGcReport::failed_families`] and the rest are still swept.
    pub fn collect_direct(&self) -> Result<FamilyGcReport, RegistryError> {
        let _sweep_guard = match &self.sweep_gate {
            Some(gate) => Some(gate.try_enter_sweep()?),
            None => None,
        };

        let now = self.clock.now_unix_ms();
        let active_job_roots = self.gather_active_job_roots()?;
        let volume_protected = self.gather_volume_protected_blobs()?;
        let active_profile_blobs = self.registry.active_profile_blobs();
        let mut report = FamilyGcReport::default();

        // Phase A: Dead families past `grace_period_ms` -> O(1) prefix purge, zero metadata read!
        for fid in self.registry.try_dead_families(self.grace_period_ms)? {
            // Check whether any active running job, live profile hint, or live volume root still
            // references a blob in this family arena before deleting its prefix.
            let fam_dir = self.arena.family_dir(fid);
            if fam_dir.try_exists()?
                && (!active_job_roots.is_empty()
                    || !active_profile_blobs.is_empty()
                    || !volume_protected.is_empty())
            {
                let fam_store = self.arena.family_store(fid)?;
                let mut pinned = false;
                for id in active_job_roots
                    .iter()
                    .chain(&active_profile_blobs)
                    .chain(&volume_protected)
                {
                    if fam_store.head(id)?.is_some() {
                        pinned = true;
                        break;
                    }
                }
                if pinned {
                    continue;
                }
            }

            // Atomically remove the family record under the registry write lock ONLY if still dead
            // and past grace; never delete the prefix if a concurrent registration revived it!
            let Some(removed) = self
                .registry
                .try_remove_dead_family(fid, self.grace_period_ms)?
            else {
                continue;
            };
            let purged = self.arena.delete_family_prefix(fid)?;
            report.dead_families_purged += 1;
            report.blobs_deleted += purged.blobs_removed;
            report.bytes_deleted = report.bytes_deleted.saturating_add(purged.bytes_removed);
            if let Some(death_ms) = removed.earliest_death_unix_ms {
                report.max_reclaim_lag_ms =
                    report.max_reclaim_lag_ms.max(now.saturating_sub(death_ms));
            }
        }

        // Phase B: Long-lived families with partial survivors -> intra-family scoped mark + sweep.
        // A family's sweep reads and deletes only in its own arena, so one that fails (closed)
        // does not stop the others.
        for fid in self
            .registry
            .try_families_needing_sweep(self.dead_share_threshold)?
        {
            if let Err(err) = self.sweep_family_direct(
                fid,
                &active_job_roots,
                &active_profile_blobs,
                &volume_protected,
                &mut report,
            ) {
                report.failed_families.push((fid, err.to_string()));
            }
        }

        Ok(report)
    }

    fn sweep_family_direct(
        &self,
        fid: FamilyId,
        active_job_roots: &[BlobId],
        active_profile_blobs: &[BlobId],
        volume_protected: &[BlobId],
        report: &mut FamilyGcReport,
    ) -> Result<(), RegistryError> {
        let mark_start = self.clock.now_unix_ms();
        let fam_store = self.arena.family_store(fid)?;
        let mut live_roots = self.registry.try_family_live_roots(fid)?;
        for &id in active_job_roots
            .iter()
            .chain(active_profile_blobs)
            .chain(volume_protected)
        {
            if fam_store.head(&id)?.is_some() {
                live_roots.push(id);
            }
        }
        if live_roots.is_empty() {
            return Ok(());
        }
        let (marked, idx_reads, meta_bytes) = mark_family_closure(
            fam_store.as_ref(),
            self.arena.shared_store().as_ref(),
            self.extra_shared_store.as_deref(),
            &live_roots,
        )?;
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
        if let Some(death_ms) = self.registry.try_note_family_swept(
            fid,
            reclaimed_bytes,
            !deferred_unmarked,
            mark_start,
        )? && !deferred_unmarked
        {
            report.max_reclaim_lag_ms = report
                .max_reclaim_lag_ms
                .max(mark_start.saturating_sub(death_ms));
        }
        Ok(())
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
        let _sweep_guard = match &self.sweep_gate {
            Some(gate) => Some(gate.try_enter_sweep()?),
            None => None,
        };

        let mark_start = self.clock.now_unix_ms();
        let active_job_roots = self.gather_active_job_roots()?;
        let volume_protected = self.gather_volume_protected_blobs()?;
        let active_profile_blobs = self.registry.active_profile_blobs();
        let shared = self.arena.shared_store();
        let extra_shared = self.extra_shared_store.as_deref();

        let mut live_roots = self.registry.try_family_live_roots(family_id)?;
        for &id in active_job_roots
            .iter()
            .chain(&active_profile_blobs)
            .chain(&volume_protected)
        {
            if tier.main_store().head(&id)?.is_some() || tier.staging_store().head(&id)?.is_some() {
                live_roots.push(id);
            }
        }
        let mut report = FamilyGcReport::default();
        if live_roots.is_empty() {
            return Ok(report);
        }

        let (marked, idx_reads, meta_bytes) =
            mark_family_closure_with_staging(tier, shared.as_ref(), extra_shared, &live_roots)?;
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

        if let Some(death_ms) = self.registry.try_note_family_swept(
            family_id,
            reclaimed_bytes,
            !deferred_unmarked,
            mark_start,
        )? && !deferred_unmarked
        {
            report.max_reclaim_lag_ms = mark_start.saturating_sub(death_ms);
        }

        Ok(report)
    }
}

fn present_in_shared(
    shared_store: &LocalDirStore,
    extra_shared: Option<&dyn BlobStore>,
    id: &BlobId,
) -> Result<bool, RegistryError> {
    if shared_store.head(id)?.is_some() {
        return Ok(true);
    }
    if let Some(extra) = extra_shared
        && extra.head(id)?.is_some()
    {
        return Ok(true);
    }
    Ok(false)
}

/// Envelope-only BFS scoped strictly to blobs present inside `family_store`.
///
/// **Fail-closed:** if an index blob is `NotFound` in `family_store`, verifies via
/// `shared_store.head(&id)` (and optional `extra_shared`) that it legitimately resides in the
/// global shared store; if missing from BOTH stores, returns an error to abort the sweep rather
/// than deleting reachable family data blobs.
fn mark_family_closure<S: BlobStore + ?Sized>(
    family_store: &S,
    shared_store: &LocalDirStore,
    extra_shared: Option<&dyn BlobStore>,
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
                if !present_in_shared(shared_store, extra_shared, &id)? {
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
    extra_shared: Option<&dyn BlobStore>,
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
                if !present_in_shared(shared_store, extra_shared, &id)? {
                    return Err(RegistryError::Blob(BlobError::NotFound(id)));
                }
            }
            Err(err) => return Err(RegistryError::Blob(err)),
        }
    }

    Ok((marked, index_reads, meta_bytes))
}

// -----------------------------------------------------------------------------
// Binary persistence helpers for `families.bin`
// -----------------------------------------------------------------------------

fn write_len(out: &mut Vec<u8>, len: usize, field: &'static str) -> Result<(), RegistryError> {
    let n = u32::try_from(len)
        .map_err(|_| RegistryError::StateFormat(format!("{field} count exceeds u32")))?;
    out.extend_from_slice(&n.to_le_bytes());
    Ok(())
}

fn write_str(out: &mut Vec<u8>, s: &str, field: &'static str) -> Result<(), RegistryError> {
    write_len(out, s.len(), field)?;
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

fn write_opt_u64(out: &mut Vec<u8>, val: Option<u64>) {
    match val {
        None => out.push(0),
        Some(v) => {
            out.push(1);
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
}

struct FamilyDecoder<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> FamilyDecoder<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn is_empty(&self) -> bool {
        self.pos == self.buf.len()
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], RegistryError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| RegistryError::StateFormat("family state cursor overflow".into()))?;
        if end > self.buf.len() {
            return Err(RegistryError::StateFormat(format!(
                "unexpected EOF in family state: needed {len} bytes, {} remaining",
                self.remaining()
            )));
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, RegistryError> {
        Ok(self.read_bytes(1)?[0])
    }

    fn read_u32(&mut self) -> Result<u32, RegistryError> {
        let b: [u8; 4] = self.read_bytes(4)?.try_into().expect("4 bytes");
        Ok(u32::from_le_bytes(b))
    }

    fn read_u64(&mut self) -> Result<u64, RegistryError> {
        let b: [u8; 8] = self.read_bytes(8)?.try_into().expect("8 bytes");
        Ok(u64::from_le_bytes(b))
    }

    fn read_opt_u64(&mut self, field: &'static str) -> Result<Option<u64>, RegistryError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_u64()?)),
            other => Err(RegistryError::StateFormat(format!(
                "invalid optional u64 tag {other} for {field}"
            ))),
        }
    }

    fn read_count(&mut self, min_item_bytes: usize) -> Result<usize, RegistryError> {
        let count = self.read_u32()? as usize;
        if min_item_bytes > 0 && count > self.remaining() / min_item_bytes {
            return Err(RegistryError::StateFormat(format!(
                "count {count} exceeds remaining family state payload ({} bytes)",
                self.remaining()
            )));
        }
        Ok(count)
    }

    fn read_str(&mut self) -> Result<String, RegistryError> {
        let len = self.read_u32()? as usize;
        let bytes = self.read_bytes(len)?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| RegistryError::StateFormat("invalid UTF-8 string in family state".into()))
    }

    fn read_blob_id(&mut self) -> Result<BlobId, RegistryError> {
        let arr: [u8; BlobId::WIRE_LEN] = self
            .read_bytes(BlobId::WIRE_LEN)?
            .try_into()
            .expect("33 bytes");
        let id = BlobId::from_bytes(arr);
        validate_blob_id(&id).map_err(|e| RegistryError::StateFormat(e.to_string()))?;
        Ok(id)
    }
}
