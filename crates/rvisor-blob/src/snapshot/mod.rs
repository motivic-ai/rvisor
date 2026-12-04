//! Snapshot parts, delta-written / full-read copy-on-write [`ExtentTree`] (`RVET`),
//! [`SnapshotManifest`] (`RVMF`), and family-scoped arena blob storage (`Issue #100`).
//!
//! # Core Invariants
//! - **Parts (`SnapshotParts`):** Every snapshot declares which parts it holds. `FILESYSTEM` is
//!   always required; `GPU` is valid ONLY together with `MEMORY`. A filesystem-only snapshot is
//!   an image (started by cold boot on that filesystem).
//! - **Delta-written, full-read:** Every delta snapshot packs ONLY truly changed runs (with
//!   optional false-dirt suppression against base content) into new data blobs and rewrites ONLY
//!   the modified leaf/internal nodes of its 64-way radix [`ExtentTree`] (512 KiB leaf span,
//!   128 pages per leaf). Untouched subtrees keep their existing node [`BlobId`]s.
//!   Because every range is named directly by the snapshot's own tree root, restoring never walks
//!   a parent chain and has identical tree depth at delta depth 1, 10, and 100.
//! - **Provenance vs GC roots:** `SnapshotManifest::parent_snapshot` is recorded in the manifest
//!   payload as lineage provenance only and is **never** placed in `IndexEnvelope::refs`. Dropping
//!   a parent immediately makes parent-only blobs collectable while every live blob still used by
//!   a child remains reachable through the child's own `ExtentTree` root.
//! - **Family arenas (`FamilyArenaStore`):** Packed delta blobs are stored under an isolated
//!   per-family store/prefix (`families/<family_hex>/...`) so nothing outside a family can ever
//!   reference them. When a family has zero live members left, [`FamilyArenaStore::delete_family_prefix`]
//!   reclaims the entire family without tracing roots; anything meant to outlive its family is
//!   copied out via [`FamilyArenaStore::copy_out_to_full`] into globally deduplicated shared blobs.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use rvisor_protocol::{BlobId, JobId, PlacementEpoch, WorkerId};

use crate::error::BlobError;
use crate::store::BlobStore;

mod family_arena;
mod manifest;
mod node;
mod tree;
mod writer;

#[cfg(test)]
mod tests;

pub use family_arena::{CopyOutStats, FamilyArenaStore, FamilyOverlayStore, FamilyPurgeStats};
pub use manifest::SnapshotManifest;
pub use node::ExtentTreeNode;
pub use tree::ExtentTree;
pub use writer::{ExtentDeltaWriter, ExtentTreeWriter};

/// Fixed binary magic identifying an [`ExtentTreeNode`] payload (`"RVET"`).
pub const EXTENT_TREE_MAGIC: [u8; 4] = *b"RVET";

/// Current [`ExtentTreeNode`] binary payload format version.
pub const EXTENT_TREE_VERSION: u16 = 1;

/// Fixed binary magic identifying a [`SnapshotManifest`] payload (`"RVMF"`).
pub const SNAPSHOT_MANIFEST_MAGIC: [u8; 4] = *b"RVMF";

/// Current [`SnapshotManifest`] binary payload format version.
pub const SNAPSHOT_MANIFEST_VERSION: u16 = 1;

/// Required extent alignment granularity (4 KiB guest page).
pub const EXTENT_PAGE_SIZE: u64 = 4096;

/// Logical address span covered by one [`ExtentTree`] leaf node (`512 KiB` = 128 x 4 KiB pages).
///
/// With 128 maximum disjoint 4 KiB `Blob` runs (28 bytes/run in payload + 33 bytes per unique
/// `BlobId` in `IndexEnvelope::refs`), even a 100% fragmented leaf referencing 128 distinct delta
/// blobs stays bounded (~7.7 KiB worst case, and <= 3.6 KiB when sharing a few blobs).
pub const EXTENT_LEAF_SPAN: u64 = 512 * 1024;

/// Maximum number of runs in one valid leaf (`EXTENT_LEAF_SPAN / EXTENT_PAGE_SIZE = 128`).
pub const EXTENT_MAX_LEAF_RUNS: usize = (EXTENT_LEAF_SPAN / EXTENT_PAGE_SIZE) as usize;

/// Child fanout of each internal [`ExtentTree`] radix node (`64` children per internal node).
///
/// Depth 1 covers 512 KiB, depth 2 covers 32 MiB, depth 3 covers 2 GiB, depth 4 covers 128 GiB.
pub const EXTENT_INTERNAL_FANOUT: usize = 64;

/// Maximum valid internal node height (`64^8 * 512 KiB > u64::MAX`, avoiding `64^level` overflow).
pub const EXTENT_MAX_HEIGHT: u8 = 8;

pub(super) const NODE_KIND_LEAF: u8 = 1;
pub(super) const NODE_KIND_INTERNAL: u8 = 2;

pub(super) const SRC_KIND_ZERO: u8 = 0;
pub(super) const SRC_KIND_BLOB: u8 = 1;
pub(super) const SRC_KIND_PEER: u8 = 2;

/// Unique identifier for a snapshot family arena (a snapshot and all deltas derived from it
/// without an intervening full snapshot).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct FamilyId(pub u64);

impl FamilyId {
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    pub fn hex_dir_name(self) -> String {
        format!("{:016x}", self.0)
    }
}

impl fmt::Display for FamilyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

/// Bitmask declaring which state parts a snapshot contains.
///
/// - [`Self::FILESYSTEM`] is always required.
/// - [`Self::MEMORY`] captures guest address-space memory and kernel/task tables.
/// - [`Self::GPU`] captures GPU state and device memory and is valid ONLY together with
///   [`Self::MEMORY`].
///
/// Bit positions match [`rvisor_protocol::SnapshotParts`] 1-to-1; convert across the wire
/// boundary via [`TryFrom`] (or [`Self::from_wire`] / [`Self::to_wire`]), which enforce the
/// shared part-set invariants.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(transparent)]
pub struct SnapshotParts(pub u32);

impl SnapshotParts {
    pub const FILESYSTEM: Self = Self(1 << 0);
    pub const MEMORY: Self = Self(1 << 1);
    pub const GPU: Self = Self(1 << 2);
    /// Filesystem + guest memory snapshot.
    pub const FS_AND_MEMORY: Self = Self(Self::FILESYSTEM.0 | Self::MEMORY.0);
    /// Filesystem + guest memory + GPU snapshot.
    pub const FULL_GPU: Self = Self(Self::FILESYSTEM.0 | Self::MEMORY.0 | Self::GPU.0);

    const ALL_KNOWN_MASK: u32 = Self::FILESYSTEM.0 | Self::MEMORY.0 | Self::GPU.0;

    /// Combine two part sets.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Return `true` if all bits in `part` are set.
    pub const fn contains(self, part: Self) -> bool {
        (self.0 & part.0) == part.0
    }

    /// Return `true` if this snapshot carries only the filesystem part (i.e. an image).
    pub const fn is_image_only(self) -> bool {
        self.0 == Self::FILESYSTEM.0
    }

    /// Validate part invariants: unknown bits rejected, `FILESYSTEM` required, `GPU => MEMORY`.
    pub fn validate(self) -> Result<(), BlobError> {
        if self.0 & !Self::ALL_KNOWN_MASK != 0 {
            return Err(BlobError::InvalidFormat(format!(
                "unknown SnapshotParts bits: {:#x}",
                self.0
            )));
        }
        if !self.contains(Self::FILESYSTEM) {
            return Err(BlobError::InvalidFormat(
                "SnapshotParts must always include FILESYSTEM".into(),
            ));
        }
        if self.contains(Self::GPU) && !self.contains(Self::MEMORY) {
            return Err(BlobError::InvalidFormat(
                "SnapshotParts GPU requires MEMORY (GPU-only snapshots are invalid)".into(),
            ));
        }
        Ok(())
    }

    /// Convert a validated wire [`rvisor_protocol::SnapshotParts`] bitmask into blob
    /// [`SnapshotParts`].
    ///
    /// Rejects [`rvisor_protocol::SnapshotParts::NONE`], unknown reserved bits, and invalid
    /// combinations such as `GPU` without `MEMORY`.
    pub fn from_wire(wire: rvisor_protocol::SnapshotParts) -> Result<Self, BlobError> {
        Self::try_from(wire)
    }

    /// Convert a validated blob [`SnapshotParts`] bitmask into a wire
    /// [`rvisor_protocol::SnapshotParts`].
    pub fn to_wire(self) -> Result<rvisor_protocol::SnapshotParts, BlobError> {
        rvisor_protocol::SnapshotParts::try_from(self)
    }
}

impl TryFrom<rvisor_protocol::SnapshotParts> for SnapshotParts {
    type Error = BlobError;

    fn try_from(wire: rvisor_protocol::SnapshotParts) -> Result<Self, Self::Error> {
        let parts = Self(u32::from(wire.0));
        parts.validate()?;
        Ok(parts)
    }
}

impl TryFrom<SnapshotParts> for rvisor_protocol::SnapshotParts {
    type Error = BlobError;

    fn try_from(parts: SnapshotParts) -> Result<Self, Self::Error> {
        parts.validate()?;
        let raw = u8::try_from(parts.0).map_err(|_| {
            BlobError::InvalidFormat(format!(
                "SnapshotParts bits do not fit in wire u8: {:#x}",
                parts.0
            ))
        })?;
        let wire = Self(raw);
        wire.validate().map_err(|err| {
            BlobError::InvalidFormat(format!("invalid wire SnapshotParts {:#x}: {err}", raw))
        })?;
        Ok(wire)
    }
}

/// Whether a snapshot was written incrementally as a delta or rewritten in full.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum SnapshotMode {
    Delta = 1,
    Full = 2,
}

impl SnapshotMode {
    pub const fn from_u8(v: u8) -> Result<Self, BlobError> {
        match v {
            1 => Ok(Self::Delta),
            2 => Ok(Self::Full),
            other => Err(BlobError::InvalidDiscriminant {
                field: "snapshot_manifest.mode",
                value: other as u64,
            }),
        }
    }
}

/// Lifecycle class of a snapshot manifest.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum SnapshotKind {
    /// Durable snapshot (stop, fork, template, build step, spot pass).
    Durable = 1,
    /// Single-use transient snapshot for live move/upgrade (never a GC root).
    Transient = 2,
}

impl SnapshotKind {
    pub const fn from_u8(v: u8) -> Result<Self, BlobError> {
        match v {
            1 => Ok(Self::Durable),
            2 => Ok(Self::Transient),
            other => Err(BlobError::InvalidDiscriminant {
                field: "snapshot_manifest.kind",
                value: other as u64,
            }),
        }
    }
}

/// Backing source for one logical guest extent run inside an [`ExtentTree`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ExtentSource {
    /// Zero-filled pages (no backing blob bytes).
    Zero,
    /// Immutable content-addressed blob byte range.
    Blob { blob_id: BlobId, blob_offset: u32 },
    /// Unhashed live-source peer range on a host (same-host instant fork or live migration).
    Peer {
        worker_id: WorkerId,
        job_id: JobId,
        placement_epoch: PlacementEpoch,
        src_offset: u64,
    },
}

/// Single contiguous logical extent run within an [`ExtentTree`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct ExtentRun {
    pub guest_offset: u64,
    pub len: u64,
    pub source: ExtentSource,
}

impl ExtentRun {
    /// End logical offset (`guest_offset + len`, saturating at `u64::MAX`).
    pub const fn end(&self) -> u64 {
        self.guest_offset.saturating_add(self.len)
    }

    fn can_coalesce_with(&self, next: &Self) -> bool {
        if self.guest_offset.checked_add(self.len) != Some(next.guest_offset) {
            return false;
        }
        match (self.source, next.source) {
            (ExtentSource::Zero, ExtentSource::Zero) => true,
            (
                ExtentSource::Blob {
                    blob_id: a,
                    blob_offset: off_a,
                },
                ExtentSource::Blob {
                    blob_id: b,
                    blob_offset: off_b,
                },
            ) => a == b && u64::from(off_a).checked_add(self.len) == Some(u64::from(off_b)),
            (
                ExtentSource::Peer {
                    worker_id: wa,
                    job_id: ja,
                    placement_epoch: ea,
                    src_offset: sa,
                },
                ExtentSource::Peer {
                    worker_id: wb,
                    job_id: jb,
                    placement_epoch: eb,
                    src_offset: sb,
                },
            ) => wa == wb && ja == jb && ea == eb && sa.checked_add(self.len) == Some(sb),
            _ => false,
        }
    }
}

/// Statistics produced by [`ExtentTree::write_full`] and [`ExtentTree::write_delta`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ExtentWriteStats {
    /// Raw dirty bytes supplied by the caller before false-dirt filtering.
    pub dirty_bytes_submitted: u64,
    /// Bytes whose content matched the base snapshot and were skipped without writing.
    pub false_dirt_skipped_bytes: u64,
    /// Number of 4 KiB pages skipped due to false-dirt equality.
    pub false_dirt_pages: u64,
    /// New data blob bytes written to storage.
    pub data_bytes_written: u64,
    /// New encoded `ExtentTreeNode` index envelope bytes written to storage.
    pub index_bytes_written: u64,
    /// Number of new data blobs created.
    pub data_blobs_written: usize,
    /// Number of new `ExtentTreeNode` index blobs written.
    pub index_nodes_written: usize,
    /// Number of unchanged leaf/internal subtrees reused directly from the base tree.
    pub subtrees_reused: usize,
}

impl ExtentWriteStats {
    /// Total bytes written (`data_bytes_written + index_bytes_written`).
    pub const fn total_bytes_written(&self) -> u64 {
        self.data_bytes_written + self.index_bytes_written
    }
}

pub(super) fn validate_page_aligned_len(val: u64) -> Result<(), BlobError> {
    if !val.is_multiple_of(EXTENT_PAGE_SIZE) {
        return Err(BlobError::InvalidFormat(format!(
            "extent offset/length {val} is not {EXTENT_PAGE_SIZE}-byte page aligned"
        )));
    }
    Ok(())
}

pub(super) fn validate_blob_cap(cap: usize) -> Result<(), BlobError> {
    if cap < EXTENT_PAGE_SIZE as usize
        || !cap.is_multiple_of(EXTENT_PAGE_SIZE as usize)
        || u32::try_from(cap).is_err()
    {
        return Err(BlobError::InvalidFormat(format!(
            "blob_cap {cap} must be a non-zero multiple of {EXTENT_PAGE_SIZE} fitting in u32"
        )));
    }
    Ok(())
}

pub(super) fn validate_blob_id_tag(id: &BlobId, field: &str) -> Result<(), BlobError> {
    id.tag
        .algorithm()
        .map_err(|e| BlobError::InvalidFormat(format!("{field} invalid BlobTag: {e}")))?;
    Ok(())
}

pub(super) fn slice_extent_source(
    source: ExtentSource,
    delta: u64,
) -> Result<ExtentSource, BlobError> {
    match source {
        ExtentSource::Zero => Ok(ExtentSource::Zero),
        ExtentSource::Blob {
            blob_id,
            blob_offset,
        } => {
            let delta_u32 = u32::try_from(delta).map_err(|_| {
                BlobError::InvalidFormat(format!("extent blob slice delta {delta} overflows u32"))
            })?;
            let new_off = blob_offset.checked_add(delta_u32).ok_or_else(|| {
                BlobError::InvalidFormat("extent blob_offset + delta overflows u32".into())
            })?;
            Ok(ExtentSource::Blob {
                blob_id,
                blob_offset: new_off,
            })
        }
        ExtentSource::Peer {
            worker_id,
            job_id,
            placement_epoch,
            src_offset,
        } => {
            let new_off = src_offset.checked_add(delta).ok_or_else(|| {
                BlobError::InvalidFormat("extent peer src_offset + delta overflows u64".into())
            })?;
            Ok(ExtentSource::Peer {
                worker_id,
                job_id,
                placement_epoch,
                src_offset: new_off,
            })
        }
    }
}

pub(super) fn is_all_zero(bytes: &[u8]) -> bool {
    bytes.iter().all(|&b| b == 0)
}

pub(super) fn required_height(total_size: u64) -> u8 {
    let buckets = total_size.div_ceil(EXTENT_LEAF_SPAN).max(1);
    let mut height = 0u8;
    let mut cap = 1u64;
    while cap < buckets {
        cap = cap.saturating_mul(EXTENT_INTERNAL_FANOUT as u64);
        height += 1;
    }
    height
}

pub(super) fn push_coalesced(out: &mut Vec<ExtentRun>, run: ExtentRun) {
    if run.len == 0 {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.can_coalesce_with(&run)
    {
        last.len += run.len;
        return;
    }
    out.push(run);
}

pub(super) fn split_runs_to_leaf_boundaries(runs: &[ExtentRun]) -> Vec<ExtentRun> {
    let mut out = Vec::with_capacity(runs.len());
    for run in runs {
        let mut cur = run.guest_offset;
        let end = run.end();
        while cur < end {
            let bucket_end = (cur / EXTENT_LEAF_SPAN)
                .saturating_add(1)
                .saturating_mul(EXTENT_LEAF_SPAN);
            let piece_end = end.min(bucket_end);
            let delta = cur - run.guest_offset;
            let len = piece_end - cur;
            let source = slice_extent_source(run.source, delta)
                .expect("validated ExtentRun slice offset must not overflow");
            out.push(ExtentRun {
                guest_offset: cur,
                len,
                source,
            });
            cur = piece_end;
        }
    }
    out
}

pub(super) fn split_runs_into_buckets(runs: &[ExtentRun]) -> BTreeMap<u64, Vec<ExtentRun>> {
    let mut map: BTreeMap<u64, Vec<ExtentRun>> = BTreeMap::new();
    for run in split_runs_to_leaf_boundaries(runs) {
        if run.source == ExtentSource::Zero {
            continue;
        }
        let bucket = run.guest_offset / EXTENT_LEAF_SPAN;
        let entry = map.entry(bucket).or_default();
        push_coalesced(entry, run);
    }
    map
}

pub(super) fn apply_bucket_overrides(
    existing: &[ExtentRun],
    overrides: &[ExtentRun],
) -> Vec<ExtentRun> {
    // Expand to per-page map inside this 512 KiB bucket (<= 128 entries) and re-coalesce.
    // Simple, bug-free, O(128) = ~1 us per modified bucket.
    let mut pages: BTreeMap<u64, ExtentSource> = BTreeMap::new();
    for run in existing {
        expand_run_into_pages(run, &mut pages);
    }
    for run in overrides {
        if run.source == ExtentSource::Zero {
            let mut off = run.guest_offset;
            while off < run.end() {
                pages.remove(&off);
                off += EXTENT_PAGE_SIZE;
            }
        } else {
            expand_run_into_pages(run, &mut pages);
        }
    }

    let mut out = Vec::new();
    for (off, src) in pages {
        push_coalesced(
            &mut out,
            ExtentRun {
                guest_offset: off,
                len: EXTENT_PAGE_SIZE,
                source: src,
            },
        );
    }
    out
}

pub(super) fn expand_run_into_pages(run: &ExtentRun, pages: &mut BTreeMap<u64, ExtentSource>) {
    let mut delta = 0u64;
    while delta < run.len {
        let off = run.guest_offset + delta;
        let src = slice_extent_source(run.source, delta)
            .expect("validated ExtentRun page offset must not overflow");
        pages.insert(off, src);
        delta += EXTENT_PAGE_SIZE;
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn load_node_recursive<S: BlobStore + ?Sized>(
    store: &S,
    node_id: BlobId,
    node: ExtentTreeNode,
    expected_level: u8,
    expected_base_bucket: u64,
    total_size: u64,
    leaves: &mut BTreeMap<u64, (BlobId, Vec<ExtentRun>)>,
    internals: &mut BTreeMap<(u8, u64), BlobId>,
) -> Result<(), BlobError> {
    match node {
        ExtentTreeNode::Leaf { bucket_index, runs } => {
            if expected_level != 0 {
                return Err(BlobError::InvalidFormat(format!(
                    "expected internal ExtentTreeNode at level {expected_level}, got Leaf"
                )));
            }
            if bucket_index != expected_base_bucket {
                return Err(BlobError::InvalidFormat(format!(
                    "ExtentTreeNode leaf bucket_index {bucket_index} != expected {expected_base_bucket}"
                )));
            }
            if let Some(last) = runs.last()
                && last.end() > total_size
            {
                return Err(BlobError::InvalidFormat(format!(
                    "ExtentTreeNode leaf run end {} exceeds tree total_size {total_size}",
                    last.end()
                )));
            }
            if !runs.is_empty() {
                leaves.insert(bucket_index, (node_id, runs));
            }
        }
        ExtentTreeNode::Internal {
            level,
            base_bucket,
            children,
        } => {
            if expected_level == 0 || level != expected_level {
                return Err(BlobError::InvalidFormat(format!(
                    "ExtentTreeNode level {level} != expected {expected_level}"
                )));
            }
            if base_bucket != expected_base_bucket {
                return Err(BlobError::InvalidFormat(format!(
                    "ExtentTreeNode base_bucket {base_bucket} != expected {expected_base_bucket}"
                )));
            }
            internals.insert((level, base_bucket), node_id);
            let fanout = EXTENT_INTERNAL_FANOUT as u64;
            let child_span = fanout.checked_pow(u32::from(level - 1)).ok_or_else(|| {
                BlobError::InvalidFormat(format!(
                    "ExtentTreeNode child_span overflow at level {level}"
                ))
            })?;
            for (slot, child_id) in children {
                let child_base = base_bucket
                    .checked_add(u64::from(slot).checked_mul(child_span).ok_or_else(|| {
                        BlobError::InvalidFormat("ExtentTreeNode child bucket overflow".into())
                    })?)
                    .ok_or_else(|| {
                        BlobError::InvalidFormat("ExtentTreeNode child bucket overflow".into())
                    })?;
                let child_node = ExtentTreeNode::from_envelope(&store.get_index(&child_id)?)?;
                load_node_recursive(
                    store,
                    child_id,
                    child_node,
                    level - 1,
                    child_base,
                    total_size,
                    leaves,
                    internals,
                )?;
            }
        }
    }
    Ok(())
}

pub(super) fn fetch_bucket_cold<S: BlobStore + ?Sized>(
    store: &S,
    root_blob: BlobId,
    bucket: u64,
    cache: &mut HashMap<BlobId, ExtentTreeNode>,
    reads: &mut usize,
) -> Result<Option<Vec<ExtentRun>>, BlobError> {
    let mut cur_id = root_blob;
    let mut expected_level: Option<u8> = None;
    let mut expected_base: u64 = 0;

    for _hop in 0..=(EXTENT_MAX_HEIGHT as usize) {
        let node = if let Some(cached) = cache.get(&cur_id) {
            cached.clone()
        } else {
            let loaded = ExtentTreeNode::from_envelope(&store.get_index(&cur_id)?)?;
            *reads += 1;
            cache.insert(cur_id, loaded.clone());
            loaded
        };

        match node {
            ExtentTreeNode::Leaf { bucket_index, runs } => {
                if let Some(exp_lvl) = expected_level
                    && exp_lvl != 0
                {
                    return Err(BlobError::InvalidFormat(format!(
                        "cold ExtentTree walk expected internal level {exp_lvl}, got Leaf"
                    )));
                }
                if bucket_index != expected_base {
                    return Err(BlobError::InvalidFormat(format!(
                        "cold ExtentTree leaf bucket_index {bucket_index} != expected {expected_base}"
                    )));
                }
                if bucket_index == bucket {
                    return Ok(Some(runs));
                }
                return Ok(None);
            }
            ExtentTreeNode::Internal {
                level,
                base_bucket,
                children,
            } => {
                if let Some(exp_lvl) = expected_level {
                    if level != exp_lvl {
                        return Err(BlobError::InvalidFormat(format!(
                            "cold ExtentTree internal level {level} != expected {exp_lvl}"
                        )));
                    }
                } else if level == 0 || level > EXTENT_MAX_HEIGHT {
                    return Err(BlobError::InvalidFormat(format!(
                        "cold ExtentTree root level {level} outside 1..={EXTENT_MAX_HEIGHT}"
                    )));
                }
                if base_bucket != expected_base {
                    return Err(BlobError::InvalidFormat(format!(
                        "cold ExtentTree internal base_bucket {base_bucket} != expected {expected_base}"
                    )));
                }
                let fanout = EXTENT_INTERNAL_FANOUT as u64;
                let child_span = fanout.checked_pow(u32::from(level - 1)).ok_or_else(|| {
                    BlobError::InvalidFormat(format!(
                        "cold ExtentTree child_span overflow at level {level}"
                    ))
                })?;
                if bucket < base_bucket {
                    return Ok(None);
                }
                let slot_u64 = (bucket - base_bucket) / child_span;
                if slot_u64 >= fanout {
                    return Ok(None);
                }
                let slot = slot_u64 as u8;
                match children.binary_search_by_key(&slot, |&(s, _)| s) {
                    Ok(idx) => {
                        cur_id = children[idx].1;
                        expected_level = Some(level - 1);
                        expected_base = base_bucket + u64::from(slot) * child_span;
                    }
                    Err(_) => return Ok(None),
                }
            }
        }
    }

    Err(BlobError::InvalidFormat(
        "cold ExtentTree traversal exceeded maximum tree height (possible cycle)".into(),
    ))
}

pub(super) fn encode_opt_u32(out: &mut Vec<u8>, val: Option<u32>) {
    match val {
        Some(v) => {
            out.push(1);
            out.extend_from_slice(&v.to_le_bytes());
        }
        None => {
            out.push(0);
            out.extend_from_slice(&0u32.to_le_bytes());
        }
    }
}

pub(super) fn decode_opt_u32(p: &[u8], cursor: &mut usize) -> Result<Option<u32>, BlobError> {
    let flag = p[*cursor];
    let val = u32::from_le_bytes(p[*cursor + 1..*cursor + 5].try_into().expect("4 bytes"));
    *cursor += 5;
    match flag {
        0 => {
            if val != 0 {
                return Err(BlobError::InvalidFormat(format!(
                    "SnapshotManifest non-zero padding {val} for absent opt_ref"
                )));
            }
            Ok(None)
        }
        1 => Ok(Some(val)),
        other => Err(BlobError::InvalidDiscriminant {
            field: "snapshot_manifest.opt_ref",
            value: other as u64,
        }),
    }
}
