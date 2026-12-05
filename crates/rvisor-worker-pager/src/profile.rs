//! Generalized [`BlobProfile`] and contiguous [`HotSetHintBlob`] working-set preloader
//! (`Issue #100`).
//!
//! Generalizes `WorkingSetList` (M4 Package P6) beyond templates:
//! - Attached **beside** an immutable image or snapshot under a registry lease (never embedded
//!   inside the immutable manifest), keyed by `(target_blob, workload_key, tenant_id)` so:
//!   - Multiple functions on the same base image each maintain their own profile.
//!   - Profiles are strictly **tenant-isolated** even on shared base images.
//!   - Profiles can be refined across runs (`BlobProfile::merge_refinement`).
//! - Records **logical ranges** (`LogicalRange`: guest memory or filesystem mount ranges) ordered
//!   strictly by **first touch**, and resolves them against any [`ExtentTree`] at load time:
//!   - A profile **survives full repacks** (`ExtentTree::write_full`).
//!   - A **child snapshot** starts from its parent's profile immediately.
//!   - A loader with a byte budget takes the front prefix (`entries_within_budget`).
//!   - The same ordered ranges can drive full-snapshot blob layout (`preferred_hot_ranges`).
//! - Supports writing an optional **contiguous [`HotSetHintBlob`]** beside a scattered delta
//!   snapshot so the next restore (on the same worker or a different cold worker) fetches the
//!   working set in a single contiguous read instead of many scattered delta-blob reads.

use std::collections::{HashMap, HashSet};

use rvisor_blob::{
    BlobClass, BlobId, BlobMeta, BlobStore, DEFAULT_LEAF_SIZE, ExtentSource, ExtentTree,
    IndexEnvelope, IndexKind, LeafManifest,
};
use rvisor_protocol::ProjectId;

use crate::cache::{PagerBlobStore, PagerCache};
use crate::error::PagerError;
use crate::proto::PrefetchRange;

/// Fixed magic identifying a [`BlobProfile`] payload inside `IndexKind::WorkingSetList` (`"RVBP"`).
pub const BLOB_PROFILE_MAGIC: [u8; 4] = *b"RVBP";

/// Current binary payload version for [`BlobProfile`].
pub const BLOB_PROFILE_VERSION: u16 = 1;

/// Fixed magic identifying a [`HotSetHintIndex`] payload inside `IndexKind::WorkingSetList` (`"RVHH"`).
pub const HOT_SET_HINT_MAGIC: [u8; 4] = rvisor_protocol::magic::HOT_SET_HINT_MAGIC;

/// Current binary payload version for [`HotSetHintIndex`].
pub const HOT_SET_HINT_VERSION: u16 = 1;

/// Job-lifecycle window during which a [`BlobProfile`] was captured.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum ProfileTrigger {
    /// Template warm-up recording (M4 P6).
    TemplateWarmup = 1,
    /// Serverless function from cold boot until first request served (for warm scale-up).
    FunctionBootToServed = 2,
    /// Restored sandbox from restore start until fault rate goes quiet.
    SnapshotRestoreToQuiet = 3,
    /// Image-build or workflow step execution window.
    WorkflowStep = 4,
}

impl ProfileTrigger {
    pub fn from_u8(v: u8) -> Result<Self, PagerError> {
        match v {
            1 => Ok(Self::TemplateWarmup),
            2 => Ok(Self::FunctionBootToServed),
            3 => Ok(Self::SnapshotRestoreToQuiet),
            4 => Ok(Self::WorkflowStep),
            other => Err(PagerError::Protocol(format!(
                "invalid ProfileTrigger discriminant: {other}"
            ))),
        }
    }
}

/// Tenant-isolated lookup key for attaching one or more [`BlobProfile`]s beside an image or
/// snapshot.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct BlobProfileKey {
    /// Immutable base image or snapshot manifest [`BlobId`].
    pub target_blob: BlobId,
    /// Workload / function / entrypoint discriminator (allows multiple profiles per base image).
    pub workload_key: String,
    /// Owning tenant (profiles are NEVER shared across tenants, even on shared base images).
    pub tenant_id: ProjectId,
}

impl BlobProfileKey {
    pub fn new(target_blob: BlobId, workload_key: impl Into<String>, tenant_id: ProjectId) -> Self {
        Self {
            target_blob,
            workload_key: workload_key.into(),
            tenant_id,
        }
    }
}

/// Logical address space named by a [`LogicalRange`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum LogicalSpace {
    /// Guest virtual/physical memory extent tree.
    Memory,
    /// Filesystem mount table index `mount_idx`.
    Filesystem(u32),
}

/// Single logical byte range in first-touch order (decoupled from physical packed-blob IDs so
/// profiles survive repacks and transfer from parent to child snapshots).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct LogicalRange {
    pub space: LogicalSpace,
    pub offset: u64,
    pub len: u64,
}

/// First-touch logical range recorder producing a [`BlobProfile`].
#[derive(Clone, Debug)]
pub struct BlobProfileRecorder {
    key: BlobProfileKey,
    trigger: ProfileTrigger,
    generation: u32,
    seen: HashSet<LogicalRange>,
    ranges: Vec<LogicalRange>,
}

impl BlobProfileRecorder {
    /// Start recording logical range touches for `key` under `trigger`.
    pub fn new(key: BlobProfileKey, trigger: ProfileTrigger) -> Self {
        Self {
            key,
            trigger,
            generation: 1,
            seen: HashSet::new(),
            ranges: Vec::new(),
        }
    }

    /// Record a logical range access, deduplicating while preserving strict first-touch order.
    pub fn record(&mut self, space: LogicalSpace, offset: u64, len: u64) -> bool {
        if len == 0 {
            return false;
        }
        let range = LogicalRange { space, offset, len };
        if self.seen.insert(range) {
            self.ranges.push(range);
            true
        } else {
            false
        }
    }

    /// Record a guest memory page/range touch.
    pub fn record_memory(&mut self, guest_offset: u64, len: u64) -> bool {
        self.record(LogicalSpace::Memory, guest_offset, len)
    }

    /// Record a filesystem mount logical range touch.
    pub fn record_filesystem(&mut self, mount_idx: u32, offset: u64, len: u64) -> bool {
        self.record(LogicalSpace::Filesystem(mount_idx), offset, len)
    }

    /// Return the profile lookup key associated with this recorder.
    pub fn key(&self) -> &BlobProfileKey {
        &self.key
    }

    /// Return the lifecycle [`ProfileTrigger`] for this recorder.
    pub const fn trigger(&self) -> ProfileTrigger {
        self.trigger
    }

    /// Return the number of unique logical ranges recorded so far.
    pub fn len(&self) -> usize {
        self.ranges.len()
    }

    /// Return `true` if no ranges have been recorded yet.
    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    /// Borrow the recorded logical ranges in strict first-touch order.
    pub fn ranges(&self) -> &[LogicalRange] {
        &self.ranges
    }

    /// Snapshot the currently recorded ranges into a [`BlobProfile`] without consuming the
    /// recorder.
    pub fn snapshot(&self) -> BlobProfile {
        BlobProfile {
            key: self.key.clone(),
            trigger: self.trigger,
            generation: self.generation,
            ranges: self.ranges.clone(),
        }
    }

    /// Consume the recorder and produce a [`BlobProfile`].
    pub fn finish(self) -> BlobProfile {
        BlobProfile {
            key: self.key,
            trigger: self.trigger,
            generation: self.generation,
            ranges: self.ranges,
        }
    }
}

/// Logical first-touch working-set profile stored beside an immutable image or snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BlobProfile {
    pub key: BlobProfileKey,
    pub trigger: ProfileTrigger,
    /// Monotonic refinement generation (incremented when merged with a new run's profile).
    pub generation: u32,
    /// Deduplicated logical ranges ordered strictly by first touch.
    pub ranges: Vec<LogicalRange>,
}

impl BlobProfile {
    /// Return the total logical byte span covered by this profile (saturating at `u64::MAX`).
    pub fn total_bytes(&self) -> u64 {
        self.ranges
            .iter()
            .fold(0u64, |acc, r| acc.saturating_add(r.len))
    }

    /// Return the front prefix of first-touch ranges fitting within `max_bytes`.
    pub fn entries_within_budget(&self, max_bytes: u64) -> Vec<LogicalRange> {
        let mut out = Vec::new();
        let mut acc = 0u64;
        for &r in &self.ranges {
            if acc.saturating_add(r.len) > max_bytes {
                break;
            }
            acc += r.len;
            out.push(r);
        }
        out
    }

    /// Return ordered `(guest_offset, len)` pairs for memory ranges, suitable for passing directly
    /// into [`ExtentTree::write_full`] as `preferred_hot_ranges`!
    pub fn memory_layout_order(&self) -> Vec<(u64, u64)> {
        self.ranges
            .iter()
            .filter(|r| r.space == LogicalSpace::Memory)
            .map(|r| (r.offset, r.len))
            .collect()
    }

    /// Re-bind this profile onto a child snapshot (or repacked full snapshot) for the SAME tenant,
    /// keeping the recorded first-touch logical ranges intact.
    pub fn inherit_for_child(&self, child_target: BlobId) -> Self {
        Self {
            key: BlobProfileKey {
                target_blob: child_target,
                workload_key: self.key.workload_key.clone(),
                tenant_id: self.key.tenant_id,
            },
            trigger: self.trigger,
            generation: self.generation,
            ranges: self.ranges.clone(),
        }
    }

    /// Refine this profile with touches observed in a subsequent run for the same tenant/workload:
    /// preserves ranges seen in both runs at the front (ordered by `newer`'s first-touch order),
    /// appends newly discovered ranges, and retains prior tail ranges up to `max_entries`.
    pub fn merge_refinement(&mut self, newer: &Self, max_entries: usize) -> Result<(), PagerError> {
        if self.key.tenant_id != newer.key.tenant_id {
            return Err(PagerError::Unauthorized(
                "cannot merge BlobProfiles belonging to different tenants".into(),
            ));
        }
        if self.key.workload_key != newer.key.workload_key {
            return Err(PagerError::InvalidRequest(format!(
                "cannot merge BlobProfiles with different workload_keys ('{}' vs '{}')",
                self.key.workload_key, newer.key.workload_key
            )));
        }
        let prev_set: HashSet<LogicalRange> = self.ranges.iter().copied().collect();
        let cap = self.ranges.len().max(newer.ranges.len()).min(max_entries);
        let mut merged = Vec::with_capacity(cap);
        let mut seen = HashSet::with_capacity(cap);

        // 1. Intersection ranges first (ordered by `newer`'s first-touch order).
        for &r in &newer.ranges {
            if merged.len() >= max_entries {
                break;
            }
            if prev_set.contains(&r) && seen.insert(r) {
                merged.push(r);
            }
        }
        // 2. Newly discovered ranges from `newer`.
        for &r in &newer.ranges {
            if merged.len() >= max_entries {
                break;
            }
            if seen.insert(r) {
                merged.push(r);
            }
        }
        // 3. Prior tail ranges from `self`.
        for &r in &self.ranges {
            if merged.len() >= max_entries {
                break;
            }
            if seen.insert(r) {
                merged.push(r);
            }
        }
        self.ranges = merged;
        self.generation = self.generation.saturating_add(1);
        Ok(())
    }

    /// Resolve all [`LogicalSpace::Memory`] entries (up to `max_bytes`, or unlimited if `None`)
    /// through `tree` into physical `(BlobId, offset, len)` [`PrefetchRange`]s in exact
    /// first-touch order (coalescing adjacent physical ranges in the same blob).
    pub fn resolve_memory_prefetch(
        &self,
        tree: &ExtentTree,
        max_bytes: Option<u64>,
    ) -> Result<Vec<PrefetchRange>, PagerError> {
        let budget = max_bytes.unwrap_or(u64::MAX);
        let mut used = 0u64;
        let mut out: Vec<PrefetchRange> = Vec::new();
        let mut seen: HashSet<(BlobId, u64, u64)> = HashSet::new();

        for r in &self.ranges {
            if r.space != LogicalSpace::Memory || r.len == 0 || r.offset >= tree.total_size() {
                continue;
            }
            let clamped_len = r.len.min(tree.total_size() - r.offset);
            if clamped_len == 0 {
                continue;
            }
            if used.saturating_add(clamped_len) > budget {
                break;
            }
            used = used.saturating_add(clamped_len);
            let runs = tree.resolve_range(r.offset, clamped_len)?;
            for run in runs {
                if let ExtentSource::Blob {
                    blob_id,
                    blob_offset,
                } = run.source
                {
                    let off = u64::from(blob_offset);
                    if !seen.insert((blob_id, off, run.len)) {
                        continue;
                    }
                    if let Some(last) = out.last_mut()
                        && last.blob_id == blob_id
                        && last.offset.checked_add(last.len) == Some(off)
                    {
                        last.len += run.len;
                    } else {
                        out.push(PrefetchRange {
                            blob_id,
                            offset: off,
                            len: run.len,
                        });
                    }
                }
            }
        }
        Ok(out)
    }

    /// Encode this [`BlobProfile`] into an [`IndexEnvelope`] of kind [`IndexKind::WorkingSetList`].
    ///
    /// Note: `target_blob` is stored in the payload as metadata rather than `envelope.refs` so
    /// an expired/leased profile hint never pins an unreferenced image, and `envelope.refs` stays
    /// empty (a logical profile references no packed data blobs directly!).
    pub fn to_envelope(&self) -> Result<IndexEnvelope, PagerError> {
        let wk = self.key.workload_key.as_bytes();
        let wk_len = u16::try_from(wk.len()).map_err(|_| {
            PagerError::InvalidRequest("BlobProfile workload_key exceeds u16::MAX".into())
        })?;
        let count = u32::try_from(self.ranges.len()).map_err(|_| {
            PagerError::InvalidRequest("BlobProfile range count exceeds u32::MAX".into())
        })?;

        let mut p = Vec::with_capacity(64 + wk.len() + self.ranges.len() * 21);
        p.extend_from_slice(&BLOB_PROFILE_MAGIC);
        p.extend_from_slice(&BLOB_PROFILE_VERSION.to_le_bytes());
        p.push(self.trigger as u8);
        p.push(0); // reserved
        p.extend_from_slice(&self.generation.to_le_bytes());
        p.extend_from_slice(&self.key.tenant_id.to_le_bytes());
        p.extend_from_slice(&self.key.target_blob.to_bytes());
        p.extend_from_slice(&wk_len.to_le_bytes());
        p.extend_from_slice(wk);
        p.extend_from_slice(&count.to_le_bytes());

        for r in &self.ranges {
            match r.space {
                LogicalSpace::Memory => {
                    p.push(1);
                    p.extend_from_slice(&0u32.to_le_bytes());
                }
                LogicalSpace::Filesystem(mount_idx) => {
                    p.push(2);
                    p.extend_from_slice(&mount_idx.to_le_bytes());
                }
            }
            p.extend_from_slice(&r.offset.to_le_bytes());
            p.extend_from_slice(&r.len.to_le_bytes());
        }

        Ok(IndexEnvelope::new(IndexKind::WorkingSetList, Vec::new(), p))
    }

    /// Decode and validate a [`BlobProfile`] from its [`IndexEnvelope`].
    pub fn from_envelope(env: &IndexEnvelope) -> Result<Self, PagerError> {
        if env.kind != IndexKind::WorkingSetList {
            return Err(PagerError::Protocol(format!(
                "expected IndexKind::WorkingSetList, got {:?}",
                env.kind
            )));
        }
        if !env.refs.is_empty() {
            return Err(PagerError::Protocol(format!(
                "BlobProfile envelope.refs must be empty, got {}",
                env.refs.len()
            )));
        }
        let p = &env.payload;
        let min_hdr = 4 + 2 + 1 + 1 + 4 + 8 + BlobId::WIRE_LEN + 2;
        if p.len() < min_hdr {
            return Err(PagerError::Protocol(format!(
                "BlobProfile payload too short: {} < {min_hdr}",
                p.len()
            )));
        }
        if p[0..4] != BLOB_PROFILE_MAGIC {
            return Err(PagerError::Protocol(format!(
                "invalid BlobProfile magic: {:?}",
                &p[0..4]
            )));
        }
        let version = u16::from_le_bytes([p[4], p[5]]);
        if version != BLOB_PROFILE_VERSION {
            return Err(PagerError::UnsupportedVersion {
                found: version,
                min: BLOB_PROFILE_VERSION,
                max: BLOB_PROFILE_VERSION,
            });
        }
        let trigger = ProfileTrigger::from_u8(p[6])?;
        if p[7] != 0 {
            return Err(PagerError::Protocol(
                "non-zero BlobProfile reserved byte".into(),
            ));
        }
        let generation = u32::from_le_bytes(p[8..12].try_into().expect("4 bytes"));
        let tenant_id = u64::from_le_bytes(p[12..20].try_into().expect("8 bytes"));
        let target_raw: [u8; BlobId::WIRE_LEN] =
            p[20..20 + BlobId::WIRE_LEN].try_into().expect("33 bytes");
        let target_blob = BlobId::from_bytes(target_raw);
        target_blob.tag.algorithm().map_err(|e| {
            PagerError::Protocol(format!("invalid BlobProfile target_blob tag: {e}"))
        })?;
        let mut c = 20 + BlobId::WIRE_LEN;
        let wk_len = u16::from_le_bytes([p[c], p[c + 1]]) as usize;
        c += 2;
        if p.len() < c + wk_len + 4 {
            return Err(PagerError::Protocol(
                "BlobProfile truncated in workload_key".into(),
            ));
        }
        let workload_key = std::str::from_utf8(&p[c..c + wk_len])
            .map_err(|_| PagerError::Protocol("BlobProfile workload_key not UTF-8".into()))?
            .to_owned();
        c += wk_len;
        let count = u32::from_le_bytes(p[c..c + 4].try_into().expect("4 bytes")) as usize;
        c += 4;
        let expected_len = c
            .checked_add(
                count.checked_mul(21).ok_or_else(|| {
                    PagerError::Protocol("BlobProfile entry count overflow".into())
                })?,
            )
            .ok_or_else(|| PagerError::Protocol("BlobProfile length overflow".into()))?;
        if p.len() != expected_len {
            return Err(PagerError::Protocol(format!(
                "BlobProfile length {} != expected {expected_len}",
                p.len()
            )));
        }

        let mut ranges = Vec::with_capacity(count);
        for _ in 0..count {
            let space_kind = p[c];
            let mount_idx = u32::from_le_bytes(p[c + 1..c + 5].try_into().expect("4 bytes"));
            let space = match space_kind {
                1 => {
                    if mount_idx != 0 {
                        return Err(PagerError::Protocol(format!(
                            "BlobProfile Memory range must have mount_idx 0, got {mount_idx}"
                        )));
                    }
                    LogicalSpace::Memory
                }
                2 => LogicalSpace::Filesystem(mount_idx),
                other => {
                    return Err(PagerError::Protocol(format!(
                        "invalid LogicalSpace kind: {other}"
                    )));
                }
            };
            let offset = u64::from_le_bytes(p[c + 5..c + 13].try_into().expect("8 bytes"));
            let len = u64::from_le_bytes(p[c + 13..c + 21].try_into().expect("8 bytes"));
            if len == 0 {
                return Err(PagerError::Protocol(
                    "BlobProfile LogicalRange len cannot be 0".into(),
                ));
            }
            if offset.checked_add(len).is_none() {
                return Err(PagerError::Protocol(
                    "BlobProfile LogicalRange offset + len overflow".into(),
                ));
            }
            c += 21;
            ranges.push(LogicalRange { space, offset, len });
        }

        Ok(Self {
            key: BlobProfileKey {
                target_blob,
                workload_key,
                tenant_id,
            },
            trigger,
            generation,
            ranges,
        })
    }

    /// Persist this [`BlobProfile`] as an index blob in `store`.
    pub fn store_to<S: BlobStore + ?Sized>(
        &self,
        store: &S,
    ) -> Result<(BlobId, BlobMeta), PagerError> {
        let env = self.to_envelope()?;
        Ok(store.put_index(&env)?)
    }

    /// Fetch, verify, and decode a [`BlobProfile`] from `store`.
    pub fn load_from<S: BlobStore + ?Sized>(store: &S, id: &BlobId) -> Result<Self, PagerError> {
        let env = store.get_index(id)?;
        Self::from_envelope(&env)
    }
}

/// Entry mapping a logical memory range to its contiguous offset inside a [`HotSetHintIndex`]'s
/// packed hot-set data blob.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct HotSetMapping {
    pub guest_offset: u64,
    pub hint_offset: u32,
    pub len: u32,
}

/// Optional contiguous working-set hint stored **beside** a scattered delta snapshot (never
/// inside the immutable manifest).
///
/// Packs all [`BlobProfile`] memory ranges into ONE contiguous data blob (`hint_data_blob` in
/// `IndexEnvelope::refs[0]`), so the next cold restore fetches the entire working set in one
/// contiguous blob read instead of N scattered delta-blob reads.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HotSetHintIndex {
    pub target_snapshot: BlobId,
    pub tenant_id: ProjectId,
    pub hint_data_blob: BlobId,
    pub total_hint_bytes: u32,
    pub mappings: Vec<HotSetMapping>,
}

impl HotSetHintIndex {
    /// Materialize the working set described by `profile` from `(tree, source_store)` into one
    /// contiguous packed data blob + one [`HotSetHintIndex`] index blob in `hint_store`.
    ///
    /// Returns `None` (and writes nothing) when no memory range fits within `max_bytes`.
    pub fn build_and_store<S: BlobStore + ?Sized, H: PagerBlobStore + ?Sized>(
        source_store: &S,
        hint_store: &H,
        target_snapshot: BlobId,
        tree: &ExtentTree,
        profile: &BlobProfile,
        max_bytes: usize,
    ) -> Result<Option<(BlobId, Self)>, PagerError> {
        let mut packed = Vec::new();
        let mut mappings = Vec::new();
        // Track covered non-overlapping `[start, end)` guest intervals so overlapping profile
        // entries never duplicate bytes inside `packed`.
        let mut covered_intervals: Vec<(u64, u64)> = Vec::new();

        for r in &profile.ranges {
            if r.space != LogicalSpace::Memory || r.len == 0 || r.offset >= tree.total_size() {
                continue;
            }
            let clamped_u64 = r.len.min(tree.total_size() - r.offset);
            if clamped_u64 == 0 {
                continue;
            }
            let range_end = r.offset.saturating_add(clamped_u64);
            let uncovered = subtract_covered_intervals(r.offset, range_end, &covered_intervals);
            let mut hit_cap = false;
            for (seg_start, seg_end) in uncovered {
                let seg_len_u64 = seg_end - seg_start;
                let Ok(seg_len) = usize::try_from(seg_len_u64) else {
                    hit_cap = true;
                    break;
                };
                if packed
                    .len()
                    .checked_add(seg_len)
                    .is_none_or(|total| total > max_bytes || u32::try_from(total).is_err())
                {
                    hit_cap = true;
                    break;
                }
                let bytes = tree.read_bytes(source_store, seg_start, seg_len)?;
                let hint_offset = u32::try_from(packed.len()).map_err(|_| {
                    PagerError::InvalidRequest("HotSetHintBlob size exceeds u32::MAX".into())
                })?;
                let len_u32 = u32::try_from(bytes.len()).map_err(|_| {
                    PagerError::InvalidRequest("HotSetHintBlob entry exceeds u32::MAX".into())
                })?;
                packed.extend_from_slice(&bytes);
                mappings.push(HotSetMapping {
                    guest_offset: seg_start,
                    hint_offset,
                    len: len_u32,
                });
                insert_covered_interval(&mut covered_intervals, seg_start, seg_end);
            }
            if hit_cap {
                break;
            }
        }

        if mappings.is_empty() {
            return Ok(None);
        }
        let total_hint_bytes = u32::try_from(packed.len()).map_err(|_| {
            PagerError::InvalidRequest("HotSetHintBlob total size exceeds u32::MAX".into())
        })?;
        let (hint_data_blob, manifest) =
            LeafManifest::compute(BlobClass::Data, &packed, DEFAULT_LEAF_SIZE)?;
        hint_store.put(&hint_data_blob, &packed)?;
        hint_store.put_leaf_manifest_sidecar(&hint_data_blob, &manifest)?;

        let idx = Self {
            target_snapshot,
            tenant_id: profile.key.tenant_id,
            hint_data_blob,
            total_hint_bytes,
            mappings,
        };
        let env = idx.to_envelope()?;
        let env_bytes = env.encode()?;
        let (idx_id, idx_manifest) =
            LeafManifest::compute(BlobClass::Index, &env_bytes, DEFAULT_LEAF_SIZE)?;
        hint_store.put(&idx_id, &env_bytes)?;
        hint_store.put_leaf_manifest_sidecar(&idx_id, &idx_manifest)?;
        Ok(Some((idx_id, idx)))
    }

    /// Encode this hint index into an [`IndexEnvelope`] (`IndexKind::WorkingSetList`) with
    /// `hint_data_blob` at `refs[0]`.
    pub fn to_envelope(&self) -> Result<IndexEnvelope, PagerError> {
        let count = u32::try_from(self.mappings.len()).map_err(|_| {
            PagerError::InvalidRequest("HotSetHintIndex mapping count exceeds u32".into())
        })?;
        let mut p = Vec::with_capacity(64 + self.mappings.len() * 16);
        p.extend_from_slice(&HOT_SET_HINT_MAGIC);
        p.extend_from_slice(&HOT_SET_HINT_VERSION.to_le_bytes());
        p.extend_from_slice(&0u16.to_le_bytes());
        p.extend_from_slice(&self.tenant_id.to_le_bytes());
        p.extend_from_slice(&self.target_snapshot.to_bytes());
        p.extend_from_slice(&self.total_hint_bytes.to_le_bytes());
        p.extend_from_slice(&count.to_le_bytes());
        for m in &self.mappings {
            p.extend_from_slice(&m.guest_offset.to_le_bytes());
            p.extend_from_slice(&m.hint_offset.to_le_bytes());
            p.extend_from_slice(&m.len.to_le_bytes());
        }
        Ok(IndexEnvelope::new(
            IndexKind::WorkingSetList,
            vec![self.hint_data_blob],
            p,
        ))
    }

    /// Decode and validate a [`HotSetHintIndex`] from its [`IndexEnvelope`].
    pub fn from_envelope(env: &IndexEnvelope) -> Result<Self, PagerError> {
        if env.kind != IndexKind::WorkingSetList {
            return Err(PagerError::Protocol(format!(
                "expected IndexKind::WorkingSetList, got {:?}",
                env.kind
            )));
        }
        if env.refs.len() != 1 {
            return Err(PagerError::Protocol(format!(
                "HotSetHintIndex must contain exactly 1 ref (hint_data_blob), got {}",
                env.refs.len()
            )));
        }
        let hint_data_blob = env.refs[0];
        hint_data_blob
            .tag
            .algorithm()
            .map_err(|e| PagerError::Protocol(format!("invalid HotSetHintIndex ref tag: {e}")))?;
        if hint_data_blob.tag.class() != BlobClass::Data {
            return Err(PagerError::Protocol(
                "HotSetHintIndex refs[0] must be BlobClass::Data".into(),
            ));
        }
        let p = &env.payload;
        let hdr_len = 4 + 2 + 2 + 8 + BlobId::WIRE_LEN + 4 + 4;
        if p.len() < hdr_len {
            return Err(PagerError::Protocol(
                "HotSetHintIndex payload truncated".into(),
            ));
        }
        if p[0..4] != HOT_SET_HINT_MAGIC {
            return Err(PagerError::Protocol(format!(
                "invalid HotSetHintIndex magic: {:?}",
                &p[0..4]
            )));
        }
        let version = u16::from_le_bytes([p[4], p[5]]);
        if version != HOT_SET_HINT_VERSION {
            return Err(PagerError::UnsupportedVersion {
                found: version,
                min: HOT_SET_HINT_VERSION,
                max: HOT_SET_HINT_VERSION,
            });
        }
        if p[6..8] != [0, 0] {
            return Err(PagerError::Protocol(
                "non-zero reserved bytes in HotSetHintIndex header".into(),
            ));
        }
        let tenant_id = u64::from_le_bytes(p[8..16].try_into().expect("8 bytes"));
        let target_raw: [u8; BlobId::WIRE_LEN] =
            p[16..16 + BlobId::WIRE_LEN].try_into().expect("33 bytes");
        let target_snapshot = BlobId::from_bytes(target_raw);
        target_snapshot.tag.algorithm().map_err(|e| {
            PagerError::Protocol(format!("invalid HotSetHintIndex target_snapshot tag: {e}"))
        })?;
        let c = 16 + BlobId::WIRE_LEN;
        let total_hint_bytes = u32::from_le_bytes(p[c..c + 4].try_into().expect("4 bytes"));
        let count = u32::from_le_bytes(p[c + 4..c + 8].try_into().expect("4 bytes")) as usize;
        let mut cursor = c + 8;
        let expected_len =
            cursor
                .checked_add(count.checked_mul(16).ok_or_else(|| {
                    PagerError::Protocol("HotSetHintIndex mapping overflow".into())
                })?)
                .ok_or_else(|| PagerError::Protocol("HotSetHintIndex length overflow".into()))?;
        if p.len() != expected_len {
            return Err(PagerError::Protocol(format!(
                "HotSetHintIndex length {} != expected {expected_len}",
                p.len()
            )));
        }
        let mut mappings = Vec::with_capacity(count);
        for _ in 0..count {
            let guest_offset =
                u64::from_le_bytes(p[cursor..cursor + 8].try_into().expect("8 bytes"));
            let hint_offset =
                u32::from_le_bytes(p[cursor + 8..cursor + 12].try_into().expect("4 bytes"));
            let len = u32::from_le_bytes(p[cursor + 12..cursor + 16].try_into().expect("4 bytes"));
            cursor += 16;
            if len == 0 {
                return Err(PagerError::Protocol(
                    "HotSetHintIndex mapping len cannot be 0".into(),
                ));
            }
            if hint_offset
                .checked_add(len)
                .is_none_or(|e| e > total_hint_bytes)
            {
                return Err(PagerError::Protocol(
                    "HotSetHintIndex mapping [hint_offset..hint_offset+len) exceeds total_hint_bytes"
                        .into(),
                ));
            }
            if guest_offset.checked_add(u64::from(len)).is_none() {
                return Err(PagerError::Protocol(
                    "HotSetHintIndex mapping guest_offset + len overflow".into(),
                ));
            }
            mappings.push(HotSetMapping {
                guest_offset,
                hint_offset,
                len,
            });
        }
        Ok(Self {
            target_snapshot,
            tenant_id,
            hint_data_blob,
            total_hint_bytes,
            mappings,
        })
    }

    /// Validate that this hint matches the expected snapshot, owning tenant, and memory bounds
    /// before materializing untrusted hint bytes into a guest address space.
    pub fn validate_for(
        &self,
        expected_snapshot: BlobId,
        expected_tenant: ProjectId,
        memory_size: u64,
    ) -> Result<(), PagerError> {
        if self.tenant_id != expected_tenant {
            return Err(PagerError::Unauthorized(format!(
                "HotSetHintIndex tenant {} does not match expected tenant {expected_tenant}",
                self.tenant_id
            )));
        }
        if self.target_snapshot != expected_snapshot {
            return Err(PagerError::InvalidRequest(format!(
                "HotSetHintIndex target_snapshot {:?} does not match expected {expected_snapshot:?}",
                self.target_snapshot
            )));
        }
        for m in &self.mappings {
            let end = m
                .guest_offset
                .checked_add(u64::from(m.len))
                .ok_or_else(|| {
                    PagerError::Protocol("HotSetHintIndex guest range overflow".into())
                })?;
            if end > memory_size {
                return Err(PagerError::InvalidRequest(format!(
                    "HotSetHintIndex mapping [{}..{end}) exceeds memory_size {memory_size}",
                    m.guest_offset
                )));
            }
        }
        Ok(())
    }

    /// Fetch, verify, and decode a [`HotSetHintIndex`] from `store`.
    pub fn load_from<S: BlobStore + ?Sized>(store: &S, id: &BlobId) -> Result<Self, PagerError> {
        let env = store.get_index(id)?;
        Self::from_envelope(&env)
    }

    /// Fetch the entire contiguous hint data blob into `cache` and return a map of
    /// `guest_offset -> bytes` for immediate warm restore (1 single blob fetch into cache!).
    ///
    /// Resolves the first chunk BEFORE allocating to verify `resolved.total_len == total_hint_bytes`
    /// so an untrusted header cannot trigger a multi-GiB pre-verification allocation.
    pub fn materialize_from_cache(
        &self,
        cache: &PagerCache,
        job_id: rvisor_protocol::JobId,
    ) -> Result<HashMap<u64, Vec<u8>>, PagerError> {
        if self.total_hint_bytes == 0 || self.mappings.is_empty() {
            return Ok(HashMap::new());
        }
        let total = u64::from(self.total_hint_bytes);
        let first = cache.resolve(job_id, self.hint_data_blob, 0, total)?;
        if first.total_len != total {
            return Err(PagerError::Protocol(format!(
                "HotSetHintIndex total_hint_bytes {total} != actual blob length {}",
                first.total_len
            )));
        }
        let total_usize = usize::try_from(total).map_err(|_| {
            PagerError::Protocol("HotSetHintIndex total_hint_bytes exceeds usize".into())
        })?;
        let mut raw = vec![0u8; total_usize];
        let mut off = 0u64;
        let mut current = Some(first);
        while off < total {
            let resolved = match current.take() {
                Some(r) => r,
                None => cache.resolve(job_id, self.hint_data_blob, off, total - off)?,
            };
            if resolved.total_len != total {
                return Err(PagerError::Protocol(format!(
                    "HotSetHintIndex blob length changed mid-read: {} != {total}",
                    resolved.total_len
                )));
            }
            let present_end = resolved.present_offset.saturating_add(resolved.present_len);
            let chunk_end = present_end.min(total);
            if resolved.present_offset > off || chunk_end <= off {
                return Err(PagerError::Protocol(format!(
                    "HotSetHintIndex resolve made no progress at offset {off} (present [{}..{present_end}))",
                    resolved.present_offset
                )));
            }
            let want = (chunk_end - off) as usize;
            read_file_exact_at(
                &resolved.file,
                &mut raw[off as usize..off as usize + want],
                off,
            )?;
            off = chunk_end;
        }
        let mut out = HashMap::with_capacity(self.mappings.len());
        for m in &self.mappings {
            let s = m.hint_offset as usize;
            let e = s.checked_add(m.len as usize).ok_or_else(|| {
                PagerError::Protocol("HotSetHintIndex mapping slice overflow".into())
            })?;
            if e > raw.len() {
                return Err(PagerError::Protocol(
                    "HotSetHintIndex mapping exceeds hint blob length".into(),
                ));
            }
            out.insert(m.guest_offset, raw[s..e].to_vec());
        }
        Ok(out)
    }
}

#[cfg(unix)]
fn read_file_exact_at(file: &std::fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(not(unix))]
fn read_file_exact_at(file: &std::fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut cloned = file.try_clone()?;
    cloned.seek(SeekFrom::Start(offset))?;
    cloned.read_exact(buf)
}

fn subtract_covered_intervals(start: u64, end: u64, covered: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut cur = start;
    let mut out = Vec::new();
    for &(cs, ce) in covered {
        if ce <= cur {
            continue;
        }
        if cs >= end {
            break;
        }
        if cs > cur {
            out.push((cur, cs));
        }
        cur = ce.min(end);
        if cur >= end {
            break;
        }
    }
    if cur < end {
        out.push((cur, end));
    }
    out
}

fn insert_covered_interval(covered: &mut Vec<(u64, u64)>, start: u64, end: u64) {
    covered.push((start, end));
    covered.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(covered.len());
    for (s, e) in covered.drain(..) {
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
        } else {
            merged.push((s, e));
        }
    }
    *covered = merged;
}
