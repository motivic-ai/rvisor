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
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use rvisor_protocol::{BlobClass, BlobId, JobId, PlacementEpoch, WorkerId};

use crate::error::BlobError;
use crate::hash::LeafManifest;
use crate::split::{ExtentPacker, split_fixed};
use crate::store::{BlobMeta, BlobStore, LocalDirStore};
use crate::{DEFAULT_BLOB_CAP, IndexEnvelope, IndexKind};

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

const NODE_KIND_LEAF: u8 = 1;
const NODE_KIND_INTERNAL: u8 = 2;

const SRC_KIND_ZERO: u8 = 0;
const SRC_KIND_BLOB: u8 = 1;
const SRC_KIND_PEER: u8 = 2;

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

/// Encoded radix node stored as an [`IndexKind::ExtentTreeNode`] blob.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExtentTreeNode {
    /// Leaf covering `[bucket_index * EXTENT_LEAF_SPAN, (bucket_index + 1) * EXTENT_LEAF_SPAN)`.
    Leaf {
        bucket_index: u64,
        runs: Vec<ExtentRun>,
    },
    /// Internal radix node at `level >= 1` (`level == 1` children are leaves) with sparse
    /// `(slot in 0..EXTENT_INTERNAL_FANOUT, child_blob_id)` entries.
    Internal {
        level: u8,
        base_bucket: u64,
        children: Vec<(u8, BlobId)>,
    },
}

impl ExtentTreeNode {
    /// Wrap this node in an [`IndexEnvelope`] of kind [`IndexKind::ExtentTreeNode`] with every
    /// referenced data or child-node [`BlobId`] placed in `envelope.refs`.
    pub fn to_envelope(&self) -> Result<IndexEnvelope, BlobError> {
        let mut refs: Vec<BlobId> = Vec::new();
        let mut ref_map: HashMap<BlobId, u32> = HashMap::new();
        let mut intern = |id: BlobId| -> Result<u32, BlobError> {
            if let Some(&idx) = ref_map.get(&id) {
                return Ok(idx);
            }
            let idx = u32::try_from(refs.len()).map_err(|_| {
                BlobError::InvalidFormat("ExtentTreeNode ref count exceeds u32".into())
            })?;
            refs.push(id);
            ref_map.insert(id, idx);
            Ok(idx)
        };

        let mut payload = Vec::new();
        payload.extend_from_slice(&EXTENT_TREE_MAGIC);
        payload.extend_from_slice(&EXTENT_TREE_VERSION.to_le_bytes());

        match self {
            Self::Leaf { bucket_index, runs } => {
                payload.push(NODE_KIND_LEAF);
                payload.push(0); // level = 0
                payload.extend_from_slice(&bucket_index.to_le_bytes());
                let count = u32::try_from(runs.len()).map_err(|_| {
                    BlobError::InvalidFormat("ExtentTreeNode leaf run count exceeds u32".into())
                })?;
                payload.extend_from_slice(&count.to_le_bytes());
                payload.extend_from_slice(&0u32.to_le_bytes()); // reserved

                for run in runs {
                    payload.extend_from_slice(&run.guest_offset.to_le_bytes());
                    payload.extend_from_slice(&run.len.to_le_bytes());
                    match run.source {
                        ExtentSource::Zero => {
                            payload.push(SRC_KIND_ZERO);
                            payload.extend_from_slice(&[0u8; 7]);
                        }
                        ExtentSource::Blob {
                            blob_id,
                            blob_offset,
                        } => {
                            let ridx = intern(blob_id)?;
                            payload.push(SRC_KIND_BLOB);
                            payload.extend_from_slice(&[0u8; 3]);
                            payload.extend_from_slice(&ridx.to_le_bytes());
                            payload.extend_from_slice(&blob_offset.to_le_bytes());
                        }
                        ExtentSource::Peer {
                            worker_id,
                            job_id,
                            placement_epoch,
                            src_offset,
                        } => {
                            payload.push(SRC_KIND_PEER);
                            payload.extend_from_slice(&[0u8; 3]);
                            payload.extend_from_slice(&worker_id.to_le_bytes());
                            payload.extend_from_slice(&job_id.to_le_bytes());
                            payload.extend_from_slice(&placement_epoch.0.to_le_bytes());
                            payload.extend_from_slice(&src_offset.to_le_bytes());
                        }
                    }
                }
            }
            Self::Internal {
                level,
                base_bucket,
                children,
            } => {
                if *level == 0 {
                    return Err(BlobError::InvalidFormat(
                        "Internal ExtentTreeNode must have level >= 1".into(),
                    ));
                }
                payload.push(NODE_KIND_INTERNAL);
                payload.push(*level);
                payload.extend_from_slice(&base_bucket.to_le_bytes());
                let count = u32::try_from(children.len()).map_err(|_| {
                    BlobError::InvalidFormat("ExtentTreeNode child count exceeds u32".into())
                })?;
                payload.extend_from_slice(&count.to_le_bytes());
                payload.extend_from_slice(&0u32.to_le_bytes()); // reserved

                for &(slot, child_id) in children {
                    if usize::from(slot) >= EXTENT_INTERNAL_FANOUT {
                        return Err(BlobError::InvalidFormat(format!(
                            "ExtentTreeNode child slot {slot} >= {EXTENT_INTERNAL_FANOUT}"
                        )));
                    }
                    let ridx = intern(child_id)?;
                    payload.push(slot);
                    payload.extend_from_slice(&[0u8; 3]);
                    payload.extend_from_slice(&ridx.to_le_bytes());
                }
            }
        }

        Ok(IndexEnvelope::new(IndexKind::ExtentTreeNode, refs, payload))
    }

    /// Decode and validate an [`ExtentTreeNode`] from its [`IndexEnvelope`].
    pub fn from_envelope(env: &IndexEnvelope) -> Result<Self, BlobError> {
        if env.kind != IndexKind::ExtentTreeNode {
            return Err(BlobError::InvalidFormat(format!(
                "expected IndexKind::ExtentTreeNode, got {:?}",
                env.kind
            )));
        }
        let p = &env.payload;
        if p.len() < 24 {
            return Err(BlobError::BufferTooShort {
                expected: 24,
                actual: p.len(),
            });
        }
        let magic: [u8; 4] = p[0..4].try_into().expect("4 bytes");
        if magic != EXTENT_TREE_MAGIC {
            return Err(BlobError::InvalidMagic {
                expected: EXTENT_TREE_MAGIC,
                actual: magic,
            });
        }
        let version = u16::from_le_bytes([p[4], p[5]]);
        if version != EXTENT_TREE_VERSION {
            return Err(BlobError::UnsupportedVersion {
                kind: "extent_tree_node",
                version,
            });
        }
        let node_kind = p[6];
        let level = p[7];
        let base_bucket = u64::from_le_bytes(p[8..16].try_into().expect("8 bytes"));
        let count = u32::from_le_bytes(p[16..20].try_into().expect("4 bytes")) as usize;
        let reserved = u32::from_le_bytes(p[20..24].try_into().expect("4 bytes"));
        if reserved != 0 {
            return Err(BlobError::NonZeroFlags {
                kind: "extent_tree_node",
                flags: reserved,
            });
        }

        let mut cursor = 24usize;
        match node_kind {
            NODE_KIND_LEAF => {
                if level != 0 {
                    return Err(BlobError::InvalidFormat(format!(
                        "leaf ExtentTreeNode must have level 0, got {level}"
                    )));
                }
                if count > EXTENT_MAX_LEAF_RUNS {
                    return Err(BlobError::InvalidFormat(format!(
                        "leaf ExtentTreeNode run count {count} exceeds max {EXTENT_MAX_LEAF_RUNS}"
                    )));
                }
                let bucket_start = base_bucket.checked_mul(EXTENT_LEAF_SPAN).ok_or_else(|| {
                    BlobError::InvalidFormat(format!(
                        "leaf ExtentTreeNode bucket_index {base_bucket} overflows byte offset"
                    ))
                })?;
                let bucket_end = bucket_start.saturating_add(EXTENT_LEAF_SPAN);
                let mut prev_end = bucket_start;
                let mut used_refs = vec![false; env.refs.len()];
                let mut runs = Vec::with_capacity(count);
                for _ in 0..count {
                    if p.len() - cursor < 17 {
                        return Err(BlobError::BufferTooShort {
                            expected: cursor + 17,
                            actual: p.len(),
                        });
                    }
                    let guest_offset =
                        u64::from_le_bytes(p[cursor..cursor + 8].try_into().expect("8 bytes"));
                    let len =
                        u64::from_le_bytes(p[cursor + 8..cursor + 16].try_into().expect("8 bytes"));
                    let src_kind = p[cursor + 16];
                    cursor += 17;

                    if len == 0 {
                        return Err(BlobError::InvalidFormat(
                            "ExtentTreeNode leaf run len cannot be 0".into(),
                        ));
                    }
                    validate_page_aligned_len(guest_offset)?;
                    validate_page_aligned_len(len)?;
                    let run_end = guest_offset.checked_add(len).ok_or_else(|| {
                        BlobError::InvalidFormat(
                            "ExtentTreeNode leaf run guest_offset + len overflow".into(),
                        )
                    })?;
                    if guest_offset < bucket_start || run_end > bucket_end {
                        return Err(BlobError::InvalidFormat(format!(
                            "ExtentTreeNode leaf run [{guest_offset:#x}..{run_end:#x}) outside bucket {base_bucket} [{bucket_start:#x}..{bucket_end:#x})"
                        )));
                    }
                    if guest_offset < prev_end {
                        return Err(BlobError::InvalidFormat(format!(
                            "ExtentTreeNode leaf runs unsorted or overlapping at {guest_offset:#x} < {prev_end:#x}"
                        )));
                    }
                    prev_end = run_end;

                    let source = match src_kind {
                        SRC_KIND_ZERO => {
                            if p.len() - cursor < 7 {
                                return Err(BlobError::BufferTooShort {
                                    expected: cursor + 7,
                                    actual: p.len(),
                                });
                            }
                            if p[cursor..cursor + 7] != [0u8; 7] {
                                return Err(BlobError::InvalidFormat(
                                    "non-zero padding in Zero ExtentRun".into(),
                                ));
                            }
                            cursor += 7;
                            ExtentSource::Zero
                        }
                        SRC_KIND_BLOB => {
                            if p.len() - cursor < 11 {
                                return Err(BlobError::BufferTooShort {
                                    expected: cursor + 11,
                                    actual: p.len(),
                                });
                            }
                            if p[cursor..cursor + 3] != [0u8; 3] {
                                return Err(BlobError::InvalidFormat(
                                    "non-zero padding in Blob ExtentRun".into(),
                                ));
                            }
                            let ridx = u32::from_le_bytes(
                                p[cursor + 3..cursor + 7].try_into().expect("4 bytes"),
                            ) as usize;
                            let blob_offset = u32::from_le_bytes(
                                p[cursor + 7..cursor + 11].try_into().expect("4 bytes"),
                            );
                            cursor += 11;
                            let blob_id = *env.refs.get(ridx).ok_or_else(|| {
                                BlobError::InvalidFormat(format!(
                                    "ExtentTreeNode leaf ref_index {ridx} out of bounds"
                                ))
                            })?;
                            if blob_id.tag.class() != BlobClass::Data {
                                return Err(BlobError::InvalidFormat(format!(
                                    "ExtentTreeNode leaf Blob run ref {blob_id:?} must be BlobClass::Data"
                                )));
                            }
                            validate_page_aligned_len(u64::from(blob_offset))?;
                            if u64::from(blob_offset)
                                .checked_add(len)
                                .is_none_or(|e| e > u64::from(u32::MAX))
                            {
                                return Err(BlobError::InvalidFormat(
                                    "ExtentTreeNode leaf Blob run blob_offset + len overflows u32"
                                        .into(),
                                ));
                            }
                            used_refs[ridx] = true;
                            ExtentSource::Blob {
                                blob_id,
                                blob_offset,
                            }
                        }
                        SRC_KIND_PEER => {
                            if p.len() - cursor < 37 {
                                return Err(BlobError::BufferTooShort {
                                    expected: cursor + 37,
                                    actual: p.len(),
                                });
                            }
                            if p[cursor..cursor + 3] != [0u8; 3] {
                                return Err(BlobError::InvalidFormat(
                                    "non-zero padding in Peer ExtentRun".into(),
                                ));
                            }
                            let worker_id = u64::from_le_bytes(
                                p[cursor + 3..cursor + 11].try_into().expect("8 bytes"),
                            );
                            let job_id = JobId::from_le_bytes(
                                p[cursor + 11..cursor + 21].try_into().expect("10 bytes"),
                            );
                            let placement_epoch = PlacementEpoch(u64::from_le_bytes(
                                p[cursor + 21..cursor + 29].try_into().expect("8 bytes"),
                            ));
                            let src_offset = u64::from_le_bytes(
                                p[cursor + 29..cursor + 37].try_into().expect("8 bytes"),
                            );
                            cursor += 37;
                            if src_offset.checked_add(len).is_none() {
                                return Err(BlobError::InvalidFormat(
                                    "ExtentTreeNode leaf Peer run src_offset + len overflows u64"
                                        .into(),
                                ));
                            }
                            ExtentSource::Peer {
                                worker_id,
                                job_id,
                                placement_epoch,
                                src_offset,
                            }
                        }
                        other => {
                            return Err(BlobError::InvalidDiscriminant {
                                field: "extent_run.source_kind",
                                value: other as u64,
                            });
                        }
                    };
                    runs.push(ExtentRun {
                        guest_offset,
                        len,
                        source,
                    });
                }
                if cursor != p.len() {
                    return Err(BlobError::InvalidFormat(format!(
                        "ExtentTreeNode leaf has {} trailing bytes",
                        p.len() - cursor
                    )));
                }
                if used_refs.iter().any(|&u| !u) {
                    return Err(BlobError::InvalidFormat(
                        "ExtentTreeNode leaf has unused entries in IndexEnvelope.refs".into(),
                    ));
                }
                Ok(Self::Leaf {
                    bucket_index: base_bucket,
                    runs,
                })
            }
            NODE_KIND_INTERNAL => {
                if level == 0 || level > EXTENT_MAX_HEIGHT {
                    return Err(BlobError::InvalidFormat(format!(
                        "internal ExtentTreeNode level {level} outside valid 1..={EXTENT_MAX_HEIGHT}"
                    )));
                }
                if count > EXTENT_INTERNAL_FANOUT {
                    return Err(BlobError::InvalidFormat(format!(
                        "internal ExtentTreeNode child count {count} exceeds fanout {EXTENT_INTERNAL_FANOUT}"
                    )));
                }
                let fanout = EXTENT_INTERNAL_FANOUT as u64;
                if let Some(span_buckets) = fanout.checked_pow(u32::from(level))
                    && !base_bucket.is_multiple_of(span_buckets)
                {
                    return Err(BlobError::InvalidFormat(format!(
                        "internal ExtentTreeNode base_bucket {base_bucket} not aligned to {span_buckets}"
                    )));
                }
                let expected_len = 24usize
                    .checked_add(count.checked_mul(8).ok_or_else(|| {
                        BlobError::InvalidFormat("internal node size overflow".into())
                    })?)
                    .ok_or_else(|| {
                        BlobError::InvalidFormat("internal node size overflow".into())
                    })?;
                if p.len() != expected_len {
                    return Err(BlobError::InvalidFormat(format!(
                        "internal ExtentTreeNode length {} != expected {expected_len}",
                        p.len()
                    )));
                }
                let mut children = Vec::with_capacity(count);
                let mut prev_slot: Option<u8> = None;
                let mut used_refs = vec![false; env.refs.len()];
                for _ in 0..count {
                    let slot = p[cursor];
                    if usize::from(slot) >= EXTENT_INTERNAL_FANOUT {
                        return Err(BlobError::InvalidFormat(format!(
                            "internal ExtentTreeNode child slot {slot} >= {EXTENT_INTERNAL_FANOUT}"
                        )));
                    }
                    if let Some(prev) = prev_slot
                        && slot <= prev
                    {
                        return Err(BlobError::InvalidFormat(format!(
                            "internal ExtentTreeNode child slots must be strictly ascending ({slot} <= {prev})"
                        )));
                    }
                    prev_slot = Some(slot);
                    if p[cursor + 1..cursor + 4] != [0u8; 3] {
                        return Err(BlobError::InvalidFormat(
                            "non-zero padding in internal ExtentTreeNode child".into(),
                        ));
                    }
                    let ridx =
                        u32::from_le_bytes(p[cursor + 4..cursor + 8].try_into().expect("4 bytes"))
                            as usize;
                    cursor += 8;
                    let child_id = *env.refs.get(ridx).ok_or_else(|| {
                        BlobError::InvalidFormat(format!(
                            "internal ExtentTreeNode ref_index {ridx} out of bounds"
                        ))
                    })?;
                    if child_id.tag.class() != BlobClass::Index {
                        return Err(BlobError::InvalidFormat(format!(
                            "internal ExtentTreeNode child ref {child_id:?} must be BlobClass::Index"
                        )));
                    }
                    used_refs[ridx] = true;
                    children.push((slot, child_id));
                }
                if used_refs.iter().any(|&u| !u) {
                    return Err(BlobError::InvalidFormat(
                        "internal ExtentTreeNode has unused entries in IndexEnvelope.refs".into(),
                    ));
                }
                Ok(Self::Internal {
                    level,
                    base_bucket,
                    children,
                })
            }
            other => Err(BlobError::InvalidDiscriminant {
                field: "extent_tree_node.kind",
                value: other as u64,
            }),
        }
    }
}

/// Persistent, copy-on-write 64-way radix extent tree mapping a sparse guest address space
/// to immutable blob ranges, zeros, or same-host peer ranges.
///
/// Each bucket covers [`EXTENT_LEAF_SPAN`] (`512 KiB`). Delta writes rewrite ONLY modified
/// buckets and their ancestor path to the new root; reads resolve directly from `root_blob`
/// without ever walking parent snapshots.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtentTree {
    root_blob: BlobId,
    height: u8,
    total_size: u64,
    /// Per-bucket cached `(leaf_blob_id, runs)` for O(log N) in-memory delta construction and
    /// instant resolution without re-parsing unchanged leaves.
    leaves: BTreeMap<u64, (BlobId, Vec<ExtentRun>)>,
    /// Internal node cache `(level, base_bucket) -> node_blob_id` for O(log N) structural sharing.
    internals: BTreeMap<(u8, u64), BlobId>,
}

impl ExtentTree {
    /// Return the content-addressed root [`IndexKind::ExtentTreeNode`] [`BlobId`].
    pub const fn root_blob(&self) -> BlobId {
        self.root_blob
    }

    /// Return the tree height (`0` = single leaf root, `1` = 1 internal level over leaves, etc.).
    pub const fn height(&self) -> u8 {
        self.height
    }

    /// Return the total logical address-space byte length represented by this tree.
    pub const fn total_size(&self) -> u64 {
        self.total_size
    }

    /// Return the number of non-empty 512 KiB leaf buckets currently populated.
    pub fn leaf_count(&self) -> usize {
        self.leaves.len()
    }

    /// Iterate over all non-zero [`ExtentRun`]s across the entire tree in ascending `guest_offset`
    /// order.
    pub fn all_runs(&self) -> Vec<ExtentRun> {
        let mut out = Vec::new();
        for (_, runs) in self.leaves.values() {
            for run in runs {
                if let Some(last) = out.last_mut()
                    && ExtentRun::can_coalesce_with(last, run)
                {
                    last.len += run.len;
                    continue;
                }
                out.push(*run);
            }
        }
        out
    }

    /// Write a brand-new full [`ExtentTree`] from dense `data` (length must be a multiple of
    /// [`EXTENT_PAGE_SIZE`]), cutting blobs at fixed `blob_cap` offsets via [`split_fixed`].
    ///
    /// If `preferred_hot_ranges` is non-empty (e.g. from a [`BlobProfile`] ordered by first touch),
    /// non-zero hot ranges are packed contiguously at the front of the full snapshot's blobs first
    /// so sequential cold restore reads them in minimal contiguous requests, and remaining cold
    /// pages follow at fixed `blob_cap` cuts.
    pub fn write_full<S: BlobStore + ?Sized>(
        store: &S,
        data: &[u8],
        blob_cap: usize,
        preferred_hot_ranges: &[(u64, u64)],
    ) -> Result<(Self, ExtentWriteStats), BlobError> {
        validate_page_aligned_len(data.len() as u64)?;
        let cap = if blob_cap == 0 {
            DEFAULT_BLOB_CAP
        } else {
            blob_cap
        };
        validate_blob_cap(cap)?;

        let total_size = data.len() as u64;
        let mut stats = ExtentWriteStats {
            dirty_bytes_submitted: total_size,
            ..ExtentWriteStats::default()
        };

        let mut raw_runs: Vec<ExtentRun> = Vec::new();
        let mut written_mask = vec![false; (total_size / EXTENT_PAGE_SIZE) as usize];
        let mut seen_blobs = HashMap::<BlobId, u64>::new();

        // 1. If a hot-set layout order is provided, pack non-zero hot runs contiguously first.
        if !preferred_hot_ranges.is_empty() {
            let mut hot_segments: Vec<(u64, u64)> = Vec::new();
            for &(off, len) in preferred_hot_ranges {
                if len == 0 || off >= total_size {
                    continue;
                }
                let start = (off / EXTENT_PAGE_SIZE) * EXTENT_PAGE_SIZE;
                let end = off
                    .saturating_add(len)
                    .div_ceil(EXTENT_PAGE_SIZE)
                    .saturating_mul(EXTENT_PAGE_SIZE)
                    .min(total_size);
                let mut cur = start;
                while cur < end {
                    let page_idx = (cur / EXTENT_PAGE_SIZE) as usize;
                    if !written_mask[page_idx]
                        && !is_all_zero(&data[cur as usize..(cur + EXTENT_PAGE_SIZE) as usize])
                    {
                        written_mask[page_idx] = true;
                        if let Some(last) = hot_segments.last_mut()
                            && last.0 + last.1 == cur
                        {
                            last.1 += EXTENT_PAGE_SIZE;
                        } else {
                            hot_segments.push((cur, EXTENT_PAGE_SIZE));
                        }
                    }
                    cur += EXTENT_PAGE_SIZE;
                }
            }

            if !hot_segments.is_empty() {
                let mut packer = ExtentPacker::new(store, cap)?;
                for &(off, len) in &hot_segments {
                    packer.push(&data[off as usize..(off + len) as usize])?;
                }
                let packed_runs = packer.finish()?;
                for ((off, _len), slices) in hot_segments.into_iter().zip(packed_runs) {
                    let mut cur = off;
                    for s in slices {
                        let blob_end = u64::from(s.offset) + u64::from(s.len);
                        seen_blobs
                            .entry(s.blob_id)
                            .and_modify(|m| *m = (*m).max(blob_end))
                            .or_insert(blob_end);
                        raw_runs.push(ExtentRun {
                            guest_offset: cur,
                            len: u64::from(s.len),
                            source: ExtentSource::Blob {
                                blob_id: s.blob_id,
                                blob_offset: s.offset,
                            },
                        });
                        cur += u64::from(s.len);
                    }
                }
            }
        }

        // 2. Write remaining non-zero ranges cut cleanly at fixed `cap` boundaries.
        let mut cursor = 0u64;
        while cursor < total_size {
            let chunk_end = (cursor + cap as u64).min(total_size);
            let mut seg_start: Option<u64> = None;
            let mut pos = cursor;
            while pos < chunk_end {
                let page_idx = (pos / EXTENT_PAGE_SIZE) as usize;
                let need_write = !written_mask[page_idx]
                    && !is_all_zero(&data[pos as usize..(pos + EXTENT_PAGE_SIZE) as usize]);
                if need_write {
                    written_mask[page_idx] = true;
                    if seg_start.is_none() {
                        seg_start = Some(pos);
                    }
                } else if let Some(s) = seg_start.take() {
                    let slices = split_fixed(store, &data[s as usize..pos as usize], cap)?;
                    let mut cur = s;
                    for sl in slices {
                        let blob_end = u64::from(sl.offset) + u64::from(sl.len);
                        seen_blobs
                            .entry(sl.blob_id)
                            .and_modify(|m| *m = (*m).max(blob_end))
                            .or_insert(blob_end);
                        raw_runs.push(ExtentRun {
                            guest_offset: cur,
                            len: u64::from(sl.len),
                            source: ExtentSource::Blob {
                                blob_id: sl.blob_id,
                                blob_offset: sl.offset,
                            },
                        });
                        cur += u64::from(sl.len);
                    }
                }
                pos += EXTENT_PAGE_SIZE;
            }
            if let Some(s) = seg_start.take() {
                let slices = split_fixed(store, &data[s as usize..chunk_end as usize], cap)?;
                let mut cur = s;
                for sl in slices {
                    let blob_end = u64::from(sl.offset) + u64::from(sl.len);
                    seen_blobs
                        .entry(sl.blob_id)
                        .and_modify(|m| *m = (*m).max(blob_end))
                        .or_insert(blob_end);
                    raw_runs.push(ExtentRun {
                        guest_offset: cur,
                        len: u64::from(sl.len),
                        source: ExtentSource::Blob {
                            blob_id: sl.blob_id,
                            blob_offset: sl.offset,
                        },
                    });
                    cur += u64::from(sl.len);
                }
            }
            cursor = chunk_end;
        }
        stats.data_blobs_written = seen_blobs.len();
        stats.data_bytes_written = seen_blobs.values().sum();

        raw_runs.sort_by_key(|r| r.guest_offset);
        let bucketed = split_runs_into_buckets(&raw_runs);
        let height = required_height(total_size);
        let tree = Self::persist_from_buckets(
            store,
            total_size,
            height,
            BTreeMap::new(),
            BTreeMap::new(),
            bucketed,
            &mut stats,
        )?;
        Ok((tree, stats))
    }

    /// Write an incremental delta [`ExtentTree`] on top of `self`.
    ///
    /// - `dirty_writes`: `(guest_offset, bytes)` pairs (each page-aligned, `len % 4096 == 0`).
    /// - `base_image`: optional full base byte slice (or `None` to disable content comparison);
    ///   when supplied, pages whose content is identical to `base_image` are suppressed as false
    ///   dirt and recorded in [`ExtentWriteStats::false_dirt_skipped_bytes`].
    /// - Only truly modified runs are packed into new blobs in `delta_store` via [`ExtentPacker`],
    ///   and ONLY modified leaf buckets and their ancestor path to the root are written.
    pub fn write_delta<S: BlobStore + ?Sized>(
        &self,
        delta_store: &S,
        dirty_writes: &[(u64, &[u8])],
        base_bytes: Option<&[u8]>,
        blob_cap: usize,
    ) -> Result<(Self, ExtentWriteStats), BlobError> {
        let cap = if blob_cap == 0 {
            DEFAULT_BLOB_CAP
        } else {
            blob_cap
        };
        validate_blob_cap(cap)?;
        if let Some(base) = base_bytes
            && base.len() as u64 != self.total_size
        {
            return Err(BlobError::InvalidFormat(format!(
                "write_delta base_bytes length {} != tree total_size {}",
                base.len(),
                self.total_size
            )));
        }

        let mut stats = ExtentWriteStats::default();
        // Deduplicate & sort dirty pages by guest_offset (last write wins if overlapping).
        let mut page_writes: BTreeMap<u64, &[u8]> = BTreeMap::new();
        for &(offset, bytes) in dirty_writes {
            validate_page_aligned_len(offset)?;
            validate_page_aligned_len(bytes.len() as u64)?;
            let end = offset
                .checked_add(bytes.len() as u64)
                .ok_or(BlobError::OutOfBounds {
                    offset,
                    len: bytes.len() as u64,
                    total: self.total_size,
                })?;
            if end > self.total_size {
                return Err(BlobError::OutOfBounds {
                    offset,
                    len: bytes.len() as u64,
                    total: self.total_size,
                });
            }
            stats.dirty_bytes_submitted += bytes.len() as u64;
            let mut off = offset;
            let (chunks, _) = bytes.as_chunks::<{ EXTENT_PAGE_SIZE as usize }>();
            for chunk in chunks {
                page_writes.insert(off, chunk.as_slice());
                off += EXTENT_PAGE_SIZE;
            }
        }

        // Filter out false-dirt pages (identical bytes to base) and group contiguous non-zero
        // writes into packed runs vs zeroed-out runs.
        let mut non_zero_runs: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut zero_pages: Vec<u64> = Vec::new();

        for (off, page) in page_writes {
            if let Some(base) = base_bytes {
                let start = off as usize;
                let base_slice = &base[start..start + EXTENT_PAGE_SIZE as usize];
                if base_slice == page {
                    stats.false_dirt_pages += 1;
                    stats.false_dirt_skipped_bytes += EXTENT_PAGE_SIZE;
                    continue;
                }
            }
            if is_all_zero(page) {
                zero_pages.push(off);
            } else if let Some(last) = non_zero_runs.last_mut()
                && last.0 + last.1.len() as u64 == off
                && last.1.len() + EXTENT_PAGE_SIZE as usize <= cap
            {
                last.1.extend_from_slice(page);
            } else {
                non_zero_runs.push((off, page.to_vec()));
            }
        }

        // Pack all truly changed non-zero runs into cap-sized data blobs in `delta_store`.
        let mut new_runs: Vec<ExtentRun> = Vec::new();
        if !non_zero_runs.is_empty() {
            let mut packer = ExtentPacker::new(delta_store, cap)?;
            for (_, data) in &non_zero_runs {
                packer.push(data)?;
            }
            let packed = packer.finish()?;
            let mut blob_sizes: HashMap<BlobId, u64> = HashMap::new();
            for ((off, _), slices) in non_zero_runs.into_iter().zip(packed) {
                let mut cur = off;
                for s in slices {
                    let blob_end = u64::from(s.offset) + u64::from(s.len);
                    blob_sizes
                        .entry(s.blob_id)
                        .and_modify(|m| *m = (*m).max(blob_end))
                        .or_insert(blob_end);
                    new_runs.push(ExtentRun {
                        guest_offset: cur,
                        len: u64::from(s.len),
                        source: ExtentSource::Blob {
                            blob_id: s.blob_id,
                            blob_offset: s.offset,
                        },
                    });
                    cur += u64::from(s.len);
                }
            }
            stats.data_blobs_written = blob_sizes.len();
            stats.data_bytes_written = blob_sizes.values().sum();
        }
        for off in zero_pages {
            new_runs.push(ExtentRun {
                guest_offset: off,
                len: EXTENT_PAGE_SIZE,
                source: ExtentSource::Zero,
            });
        }

        // Fast path: 100% false dirt -> zero bytes written, reuse exact root!
        if new_runs.is_empty() {
            stats.subtrees_reused = self.leaves.len();
            return Ok((self.clone(), stats));
        }

        // Apply overrides ONLY to affected 512 KiB buckets.
        let mut overrides_by_bucket: BTreeMap<u64, Vec<ExtentRun>> = BTreeMap::new();
        for run in split_runs_to_leaf_boundaries(&new_runs) {
            let bucket = run.guest_offset / EXTENT_LEAF_SPAN;
            overrides_by_bucket.entry(bucket).or_default().push(run);
        }

        let mut updated_buckets: BTreeMap<u64, Vec<ExtentRun>> = BTreeMap::new();
        for (bucket, ov_runs) in overrides_by_bucket {
            let existing = self
                .leaves
                .get(&bucket)
                .map(|(_, r)| r.as_slice())
                .unwrap_or(&[]);
            let merged = apply_bucket_overrides(existing, &ov_runs);
            if merged != existing {
                updated_buckets.insert(bucket, merged);
            }
        }

        // If every override (e.g. zeroing already-zero pages) produced an identical leaf, reuse root!
        if updated_buckets.is_empty() {
            stats.subtrees_reused = self.leaves.len();
            return Ok((self.clone(), stats));
        }

        stats.subtrees_reused = self
            .leaves
            .keys()
            .filter(|b| !updated_buckets.contains_key(b))
            .count();

        let tree = Self::persist_from_buckets(
            delta_store,
            self.total_size,
            self.height,
            self.leaves.clone(),
            self.internals.clone(),
            updated_buckets,
            &mut stats,
        )?;
        Ok((tree, stats))
    }

    /// Construct same-host instant fork [`ExtentRun`]s pointing directly at `parent`'s frozen
    /// extents via [`ExtentSource::Peer`] (zero bytes hashed or uploaded!).
    pub fn fork_peer_local(
        total_size: u64,
        worker_id: WorkerId,
        parent_job_id: JobId,
        placement_epoch: PlacementEpoch,
    ) -> Result<Vec<ExtentRun>, BlobError> {
        validate_page_aligned_len(total_size)?;
        if total_size == 0 {
            return Ok(Vec::new());
        }
        Ok(vec![ExtentRun {
            guest_offset: 0,
            len: total_size,
            source: ExtentSource::Peer {
                worker_id,
                job_id: parent_job_id,
                placement_epoch,
                src_offset: 0,
            },
        }])
    }

    /// Load a complete [`ExtentTree`] directly from its root [`BlobId`] (never walks any parent).
    pub fn load<S: BlobStore + ?Sized>(
        store: &S,
        root_blob: BlobId,
        total_size: u64,
    ) -> Result<Self, BlobError> {
        validate_page_aligned_len(total_size)?;
        let min_height = required_height(total_size);
        let mut leaves = BTreeMap::new();
        let mut internals = BTreeMap::new();
        let root_node = ExtentTreeNode::from_envelope(&store.get_index(&root_blob)?)?;
        let height = match &root_node {
            ExtentTreeNode::Leaf { bucket_index, .. } => {
                if *bucket_index != 0 {
                    return Err(BlobError::InvalidFormat(format!(
                        "ExtentTree leaf root must have bucket_index 0, got {bucket_index}"
                    )));
                }
                0
            }
            ExtentTreeNode::Internal {
                level, base_bucket, ..
            } => {
                if *base_bucket != 0 {
                    return Err(BlobError::InvalidFormat(format!(
                        "ExtentTree internal root must have base_bucket 0, got {base_bucket}"
                    )));
                }
                *level
            }
        };
        if height < min_height || height > EXTENT_MAX_HEIGHT {
            return Err(BlobError::InvalidFormat(format!(
                "ExtentTree root height {height} invalid for total_size {total_size} (need {min_height}..={EXTENT_MAX_HEIGHT})"
            )));
        }
        load_node_recursive(
            store,
            root_blob,
            root_node,
            height,
            0,
            total_size,
            &mut leaves,
            &mut internals,
        )?;
        Ok(Self {
            root_blob,
            height,
            total_size,
            leaves,
            internals,
        })
    }

    /// Resolve a logical byte range `[guest_offset, guest_offset + len)` directly through this
    /// snapshot's own [`ExtentTree`] without touching any parent snapshot.
    ///
    /// Returns ordered [`ExtentRun`] slices covering the exact requested range (including
    /// [`ExtentSource::Zero`] runs for holes).
    pub fn resolve_range(&self, guest_offset: u64, len: u64) -> Result<Vec<ExtentRun>, BlobError> {
        let end = guest_offset
            .checked_add(len)
            .ok_or(BlobError::OutOfBounds {
                offset: guest_offset,
                len,
                total: self.total_size,
            })?;
        if end > self.total_size {
            return Err(BlobError::OutOfBounds {
                offset: guest_offset,
                len,
                total: self.total_size,
            });
        }
        if len == 0 {
            return Ok(Vec::new());
        }

        let first_bucket = guest_offset / EXTENT_LEAF_SPAN;
        let last_bucket = (end - 1) / EXTENT_LEAF_SPAN;
        let mut out: Vec<ExtentRun> = Vec::new();
        let mut cur = guest_offset;

        for bucket in first_bucket..=last_bucket {
            let bucket_end = bucket
                .saturating_add(1)
                .saturating_mul(EXTENT_LEAF_SPAN)
                .min(end);
            if let Some((_, runs)) = self.leaves.get(&bucket) {
                for run in runs {
                    if run.end() <= cur {
                        continue;
                    }
                    if run.guest_offset >= bucket_end {
                        break;
                    }
                    if run.guest_offset > cur {
                        push_coalesced(
                            &mut out,
                            ExtentRun {
                                guest_offset: cur,
                                len: run.guest_offset - cur,
                                source: ExtentSource::Zero,
                            },
                        );
                        cur = run.guest_offset;
                    }
                    let ov_end = run.end().min(bucket_end);
                    let delta = cur - run.guest_offset;
                    let slice_len = ov_end - cur;
                    let sliced_src = slice_extent_source(run.source, delta)?;
                    push_coalesced(
                        &mut out,
                        ExtentRun {
                            guest_offset: cur,
                            len: slice_len,
                            source: sliced_src,
                        },
                    );
                    cur = ov_end;
                }
            }
            if cur < bucket_end {
                push_coalesced(
                    &mut out,
                    ExtentRun {
                        guest_offset: cur,
                        len: bucket_end - cur,
                        source: ExtentSource::Zero,
                    },
                );
                cur = bucket_end;
            }
        }

        Ok(out)
    }

    /// Read exact bytes for `[guest_offset, guest_offset + len)` from `store` (zero-filling holes).
    ///
    /// Returns [`BlobError::InvalidFormat`] if the range contains [`ExtentSource::Peer`] runs that
    /// cannot be satisfied from a plain [`BlobStore`].
    pub fn read_bytes<S: BlobStore + ?Sized>(
        &self,
        store: &S,
        guest_offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, BlobError> {
        let runs = self.resolve_range(guest_offset, len as u64)?;
        let mut out = vec![0u8; len];
        for run in runs {
            match run.source {
                ExtentSource::Zero => {}
                ExtentSource::Blob {
                    blob_id,
                    blob_offset,
                } => {
                    let data =
                        store.get_range(&blob_id, u64::from(blob_offset), run.len as usize)?;
                    let dst = (run.guest_offset - guest_offset) as usize;
                    out[dst..dst + run.len as usize].copy_from_slice(&data);
                }
                ExtentSource::Peer {
                    worker_id,
                    job_id,
                    placement_epoch,
                    ..
                } => {
                    return Err(BlobError::InvalidFormat(format!(
                        "cannot read_bytes across ExtentSource::Peer run (worker={worker_id}, job={job_id:?}, epoch={}) without peer transport",
                        placement_epoch.0
                    )));
                }
            }
        }
        Ok(out)
    }

    /// Resolve a logical range directly from `store` starting from `root_blob` (cold index path,
    /// without pre-loading the full tree into memory). Returns `(runs, index_nodes_read)`.
    pub fn resolve_range_cold<S: BlobStore + ?Sized>(
        store: &S,
        root_blob: BlobId,
        guest_offset: u64,
        len: u64,
        total_size: u64,
    ) -> Result<(Vec<ExtentRun>, usize), BlobError> {
        let end = guest_offset
            .checked_add(len)
            .ok_or(BlobError::OutOfBounds {
                offset: guest_offset,
                len,
                total: total_size,
            })?;
        if end > total_size {
            return Err(BlobError::OutOfBounds {
                offset: guest_offset,
                len,
                total: total_size,
            });
        }
        if len == 0 {
            return Ok((Vec::new(), 0));
        }

        let mut node_cache: HashMap<BlobId, ExtentTreeNode> = HashMap::new();
        let mut reads = 0usize;
        let first_bucket = guest_offset / EXTENT_LEAF_SPAN;
        let last_bucket = (end - 1) / EXTENT_LEAF_SPAN;
        let mut out = Vec::new();
        let mut cur = guest_offset;

        for bucket in first_bucket..=last_bucket {
            let bucket_end = bucket
                .saturating_add(1)
                .saturating_mul(EXTENT_LEAF_SPAN)
                .min(end);
            let leaf_runs =
                fetch_bucket_cold(store, root_blob, bucket, &mut node_cache, &mut reads)?;
            if let Some(runs) = leaf_runs {
                for run in runs {
                    if run.end() <= cur {
                        continue;
                    }
                    if run.guest_offset >= bucket_end {
                        break;
                    }
                    if run.guest_offset > cur {
                        push_coalesced(
                            &mut out,
                            ExtentRun {
                                guest_offset: cur,
                                len: run.guest_offset - cur,
                                source: ExtentSource::Zero,
                            },
                        );
                        cur = run.guest_offset;
                    }
                    let ov_end = run.end().min(bucket_end);
                    let delta = cur - run.guest_offset;
                    let slice_len = ov_end - cur;
                    let sliced_src = slice_extent_source(run.source, delta)?;
                    push_coalesced(
                        &mut out,
                        ExtentRun {
                            guest_offset: cur,
                            len: slice_len,
                            source: sliced_src,
                        },
                    );
                    cur = ov_end;
                }
            }
            if cur < bucket_end {
                push_coalesced(
                    &mut out,
                    ExtentRun {
                        guest_offset: cur,
                        len: bucket_end - cur,
                        source: ExtentSource::Zero,
                    },
                );
                cur = bucket_end;
            }
        }

        Ok((out, reads))
    }

    fn persist_from_buckets<S: BlobStore + ?Sized>(
        store: &S,
        total_size: u64,
        height: u8,
        mut leaves: BTreeMap<u64, (BlobId, Vec<ExtentRun>)>,
        mut internals: BTreeMap<(u8, u64), BlobId>,
        changed_buckets: BTreeMap<u64, Vec<ExtentRun>>,
        stats: &mut ExtentWriteStats,
    ) -> Result<Self, BlobError> {
        let mut dirty_parents: BTreeMap<u64, ()> = BTreeMap::new();

        for (bucket, runs) in changed_buckets {
            if runs.is_empty() {
                leaves.remove(&bucket);
            } else {
                let node = ExtentTreeNode::Leaf {
                    bucket_index: bucket,
                    runs: runs.clone(),
                };
                let env = node.to_envelope()?;
                let raw = env.encode()?;
                let (id, _) = store.put_index(&env)?;
                stats.index_nodes_written += 1;
                stats.index_bytes_written += raw.len() as u64;
                leaves.insert(bucket, (id, runs));
            }
            dirty_parents.insert(bucket / EXTENT_INTERNAL_FANOUT as u64, ());
        }

        if height == 0 {
            let root_blob = if let Some((id, _)) = leaves.get(&0) {
                *id
            } else {
                let empty_leaf = ExtentTreeNode::Leaf {
                    bucket_index: 0,
                    runs: Vec::new(),
                };
                let env = empty_leaf.to_envelope()?;
                let raw = env.encode()?;
                let (id, _) = store.put_index(&env)?;
                stats.index_nodes_written += 1;
                stats.index_bytes_written += raw.len() as u64;
                id
            };
            return Ok(Self {
                root_blob,
                height: 0,
                total_size,
                leaves,
                internals,
            });
        }

        // Propagate dirty internal nodes bottom-up from level 1 to `height`.
        let fanout = EXTENT_INTERNAL_FANOUT as u64;
        let mut cur_dirty = dirty_parents;
        if cur_dirty.is_empty() && !internals.contains_key(&(height, 0)) {
            cur_dirty.insert(0, ());
        }

        for level in 1..=height {
            let mut next_dirty: BTreeMap<u64, ()> = BTreeMap::new();
            let span_buckets = fanout.pow(u32::from(level));
            let child_span_buckets = fanout.pow(u32::from(level - 1));

            for parent_idx in cur_dirty.keys().copied() {
                let base_bucket = parent_idx * span_buckets;
                let mut children: Vec<(u8, BlobId)> = Vec::new();
                for slot in 0..EXTENT_INTERNAL_FANOUT {
                    let child_base = base_bucket + (slot as u64) * child_span_buckets;
                    let child_id = if level == 1 {
                        leaves.get(&child_base).map(|(id, _)| *id)
                    } else {
                        internals.get(&(level - 1, child_base)).copied()
                    };
                    if let Some(cid) = child_id {
                        children.push((slot as u8, cid));
                    }
                }

                if children.is_empty() && level < height {
                    internals.remove(&(level, base_bucket));
                } else {
                    let node = ExtentTreeNode::Internal {
                        level,
                        base_bucket,
                        children,
                    };
                    let env = node.to_envelope()?;
                    let raw = env.encode()?;
                    let (id, _) = store.put_index(&env)?;
                    stats.index_nodes_written += 1;
                    stats.index_bytes_written += raw.len() as u64;
                    internals.insert((level, base_bucket), id);
                }

                if level < height {
                    next_dirty.insert(parent_idx / fanout, ());
                }
            }
            cur_dirty = next_dirty;
        }

        let root_blob = *internals.get(&(height, 0)).ok_or_else(|| {
            BlobError::InvalidFormat("missing root internal node after persist".into())
        })?;

        Ok(Self {
            root_blob,
            height,
            total_size,
            leaves,
            internals,
        })
    }

    /// Create a streaming [`ExtentTreeWriter`] that builds a full [`ExtentTree`] of `total_size`
    /// bytes in bounded `O(blob_cap)` memory without holding the whole image in RAM.
    pub fn writer<S: BlobStore + ?Sized>(
        store: &S,
        total_size: u64,
        blob_cap: usize,
    ) -> Result<ExtentTreeWriter<'_, S>, BlobError> {
        ExtentTreeWriter::new(store, total_size, blob_cap)
    }

    /// Create a streaming [`ExtentDeltaWriter`] that builds an incremental delta [`ExtentTree`]
    /// over `self` in bounded `O(blob_cap)` memory, sharing every untouched leaf and internal
    /// subtree directly with `self`.
    pub fn delta_writer<'a, S: BlobStore + ?Sized>(
        &'a self,
        store: &'a S,
        blob_cap: usize,
    ) -> Result<ExtentDeltaWriter<'a, S>, BlobError> {
        ExtentDeltaWriter::new(self, store, blob_cap)
    }
}

/// Bounded-memory streaming blob packer shared by [`ExtentTreeWriter`] and [`ExtentDeltaWriter`].
struct StreamingBlobPacker<'a, S: BlobStore + ?Sized> {
    store: &'a S,
    cap: usize,
    buf: Vec<u8>,
    /// Coalesced `(guest_offset, buf_offset, len)` segments currently buffered in `buf`.
    pending: Vec<(u64, u32, u32)>,
    seen_blobs: HashMap<BlobId, u64>,
}

impl<'a, S: BlobStore + ?Sized> StreamingBlobPacker<'a, S> {
    fn new(store: &'a S, cap: usize) -> Self {
        Self {
            store,
            cap,
            buf: Vec::new(),
            pending: Vec::new(),
            seen_blobs: HashMap::new(),
        }
    }

    fn push_page(
        &mut self,
        guest_offset: u64,
        page: &[u8; EXTENT_PAGE_SIZE as usize],
        buckets: &mut BTreeMap<u64, Vec<ExtentRun>>,
    ) -> Result<(), BlobError> {
        if self.buf.capacity() == 0 {
            self.buf.reserve_exact(self.cap);
        }
        let buf_offset = self.buf.len() as u32;
        self.buf.extend_from_slice(page);
        let page_len = EXTENT_PAGE_SIZE as u32;
        if let Some(last) = self.pending.last_mut()
            && last.0 + u64::from(last.2) == guest_offset
            && last.1 + last.2 == buf_offset
        {
            last.2 += page_len;
        } else {
            self.pending.push((guest_offset, buf_offset, page_len));
        }
        if self.buf.len() >= self.cap {
            self.flush(buckets)?;
        }
        Ok(())
    }

    fn flush(&mut self, buckets: &mut BTreeMap<u64, Vec<ExtentRun>>) -> Result<(), BlobError> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let (blob_id, _) = self.store.put_data(&self.buf)?;
        let blob_len = self.buf.len() as u64;
        self.seen_blobs
            .entry(blob_id)
            .and_modify(|m| *m = (*m).max(blob_len))
            .or_insert(blob_len);

        for (guest_offset, blob_offset, len) in self.pending.drain(..) {
            let run = ExtentRun {
                guest_offset,
                len: u64::from(len),
                source: ExtentSource::Blob {
                    blob_id,
                    blob_offset,
                },
            };
            push_run_into_buckets(buckets, run);
        }
        self.buf.clear();
        Ok(())
    }

    fn record_stats(&self, stats: &mut ExtentWriteStats) {
        stats.data_blobs_written = self.seen_blobs.len();
        stats.data_bytes_written = self.seen_blobs.values().sum();
    }
}

fn push_run_into_buckets(buckets: &mut BTreeMap<u64, Vec<ExtentRun>>, run: ExtentRun) {
    let mut cur = run.guest_offset;
    let end = run.end();
    while cur < end {
        let bucket = cur / EXTENT_LEAF_SPAN;
        let bucket_end = bucket.saturating_add(1).saturating_mul(EXTENT_LEAF_SPAN);
        let piece_end = end.min(bucket_end);
        let delta = cur - run.guest_offset;
        let len = piece_end - cur;
        let source = slice_extent_source(run.source, delta)
            .expect("validated ExtentRun slice offset must not overflow");
        push_coalesced(
            buckets.entry(bucket).or_default(),
            ExtentRun {
                guest_offset: cur,
                len,
                source,
            },
        );
        cur = piece_end;
    }
}

#[inline]
fn is_page_all_zero(page: &[u8; EXTENT_PAGE_SIZE as usize]) -> bool {
    let (words, _) = page.as_chunks::<8>();
    words.iter().all(|w| u64::from_ne_bytes(*w) == 0)
}

/// Streaming full [`ExtentTree`] writer operating in bounded `O(blob_cap)` memory.
///
/// Callers feed non-overlapping, page-aligned ranges in strictly ascending `guest_offset` order
/// via [`Self::write_range`]. Unwritten gaps and all-zero 4 KiB pages become zero runs and store
/// no data blobs. Non-zero pages are packed contiguously into exact `blob_cap`-byte data blobs
/// (with a shorter final blob if needed), so the resulting blobs and tree root are identical for
/// the same logical content regardless of how the caller chunks or skips holes.
///
/// Any error returned by [`Self::write_range`] poisons the writer: all subsequent `write_range`
/// and `finish` calls fail closed without putting any further blobs.
pub struct ExtentTreeWriter<'a, S: BlobStore + ?Sized> {
    packer: StreamingBlobPacker<'a, S>,
    total_size: u64,
    cursor: u64,
    buckets: BTreeMap<u64, Vec<ExtentRun>>,
    zero_pages_skipped: u64,
    poisoned: bool,
}

impl<'a, S: BlobStore + ?Sized> ExtentTreeWriter<'a, S> {
    /// Start a new streaming writer for an image of `total_size` bytes (a multiple of
    /// [`EXTENT_PAGE_SIZE`]). Passing `blob_cap == 0` uses [`DEFAULT_BLOB_CAP`].
    pub fn new(store: &'a S, total_size: u64, blob_cap: usize) -> Result<Self, BlobError> {
        validate_page_aligned_len(total_size)?;
        let cap = if blob_cap == 0 {
            DEFAULT_BLOB_CAP
        } else {
            blob_cap
        };
        validate_blob_cap(cap)?;
        Ok(Self {
            packer: StreamingBlobPacker::new(store, cap),
            total_size,
            cursor: 0,
            buckets: BTreeMap::new(),
            zero_pages_skipped: 0,
            poisoned: false,
        })
    }

    /// Return the number of all-zero 4 KiB pages encountered inside supplied `write_range` slices.
    pub const fn zero_pages_skipped(&self) -> u64 {
        self.zero_pages_skipped
    }

    /// Feed a page-aligned slice covering `[guest_offset, guest_offset + data.len())`.
    ///
    /// `guest_offset` must be `>=` the end of the previous range (any skipped gap is treated as
    /// zero runs), and `guest_offset + data.len()` must not exceed `total_size`.
    ///
    /// Any error returned by this method poisons the writer.
    pub fn write_range(&mut self, guest_offset: u64, data: &[u8]) -> Result<(), BlobError> {
        if self.poisoned {
            return Err(BlobError::InvalidFormat(
                "ExtentTreeWriter is poisoned after a prior write_range error".into(),
            ));
        }
        let res = self.write_range_inner(guest_offset, data);
        if res.is_err() {
            self.poisoned = true;
        }
        res
    }

    fn write_range_inner(&mut self, guest_offset: u64, data: &[u8]) -> Result<(), BlobError> {
        validate_page_aligned_len(guest_offset)?;
        validate_page_aligned_len(data.len() as u64)?;
        let end = guest_offset
            .checked_add(data.len() as u64)
            .ok_or(BlobError::OutOfBounds {
                offset: guest_offset,
                len: data.len() as u64,
                total: self.total_size,
            })?;
        if end > self.total_size {
            return Err(BlobError::OutOfBounds {
                offset: guest_offset,
                len: data.len() as u64,
                total: self.total_size,
            });
        }
        if guest_offset < self.cursor {
            return Err(BlobError::InvalidFormat(format!(
                "ExtentTreeWriter range start {guest_offset} precedes cursor {}",
                self.cursor
            )));
        }

        let (pages, _) = data.as_chunks::<{ EXTENT_PAGE_SIZE as usize }>();
        let mut off = guest_offset;
        for page in pages {
            if is_page_all_zero(page) {
                self.zero_pages_skipped += 1;
            } else {
                self.packer.push_page(off, page, &mut self.buckets)?;
            }
            off += EXTENT_PAGE_SIZE;
        }
        self.cursor = end;
        Ok(())
    }

    /// Flush any buffered data blob, persist the radix tree once, and return `(tree, stats)`.
    pub fn finish(mut self) -> Result<(ExtentTree, ExtentWriteStats), BlobError> {
        if self.poisoned {
            return Err(BlobError::InvalidFormat(
                "ExtentTreeWriter is poisoned after a prior write_range error".into(),
            ));
        }
        self.packer.flush(&mut self.buckets)?;
        let mut stats = ExtentWriteStats {
            dirty_bytes_submitted: self.total_size,
            ..ExtentWriteStats::default()
        };
        self.packer.record_stats(&mut stats);
        let height = required_height(self.total_size);
        let tree = ExtentTree::persist_from_buckets(
            self.packer.store,
            self.total_size,
            height,
            BTreeMap::new(),
            BTreeMap::new(),
            self.buckets,
            &mut stats,
        )?;
        Ok((tree, stats))
    }
}

/// Streaming incremental delta [`ExtentTree`] writer operating in bounded `O(blob_cap)` memory.
///
/// Callers feed non-overlapping, page-aligned dirty ranges in strictly ascending `guest_offset`
/// order via [`Self::write_range`]. All-zero dirty pages become zero overrides (writing no data
/// blobs), non-zero dirty pages are packed into exact `blob_cap`-byte data blobs, and untouched
/// leaves and internal subtrees are reused directly from the base tree.
///
/// Any error returned by [`Self::write_range`] poisons the writer: all subsequent `write_range`
/// and `finish` calls fail closed without putting any further blobs.
pub struct ExtentDeltaWriter<'a, S: BlobStore + ?Sized> {
    base: &'a ExtentTree,
    packer: StreamingBlobPacker<'a, S>,
    cursor: u64,
    dirty_bytes_submitted: u64,
    zero_pages_skipped: u64,
    overrides_by_bucket: BTreeMap<u64, Vec<ExtentRun>>,
    poisoned: bool,
}

impl<'a, S: BlobStore + ?Sized> ExtentDeltaWriter<'a, S> {
    /// Start a new streaming delta writer relative to `base`. Passing `blob_cap == 0` uses
    /// [`DEFAULT_BLOB_CAP`].
    pub fn new(base: &'a ExtentTree, store: &'a S, blob_cap: usize) -> Result<Self, BlobError> {
        let cap = if blob_cap == 0 {
            DEFAULT_BLOB_CAP
        } else {
            blob_cap
        };
        validate_blob_cap(cap)?;
        Ok(Self {
            base,
            packer: StreamingBlobPacker::new(store, cap),
            cursor: 0,
            dirty_bytes_submitted: 0,
            zero_pages_skipped: 0,
            overrides_by_bucket: BTreeMap::new(),
            poisoned: false,
        })
    }

    /// Number of supplied all-zero 4 KiB pages written as zero overrides.
    pub const fn zero_pages_skipped(&self) -> u64 {
        self.zero_pages_skipped
    }

    /// Feed a page-aligned dirty slice covering `[guest_offset, guest_offset + data.len())`.
    ///
    /// `guest_offset` must be `>=` the end of the previous range, and `guest_offset + data.len()`
    /// must not exceed `base.total_size()`.
    ///
    /// Any error returned by this method poisons the writer.
    pub fn write_range(&mut self, guest_offset: u64, data: &[u8]) -> Result<(), BlobError> {
        if self.poisoned {
            return Err(BlobError::InvalidFormat(
                "ExtentDeltaWriter is poisoned after a prior write_range error".into(),
            ));
        }
        let res = self.write_range_inner(guest_offset, data);
        if res.is_err() {
            self.poisoned = true;
        }
        res
    }

    fn write_range_inner(&mut self, guest_offset: u64, data: &[u8]) -> Result<(), BlobError> {
        validate_page_aligned_len(guest_offset)?;
        validate_page_aligned_len(data.len() as u64)?;
        let end = guest_offset
            .checked_add(data.len() as u64)
            .ok_or(BlobError::OutOfBounds {
                offset: guest_offset,
                len: data.len() as u64,
                total: self.base.total_size,
            })?;
        if end > self.base.total_size {
            return Err(BlobError::OutOfBounds {
                offset: guest_offset,
                len: data.len() as u64,
                total: self.base.total_size,
            });
        }
        if guest_offset < self.cursor {
            return Err(BlobError::InvalidFormat(format!(
                "ExtentDeltaWriter range start {guest_offset} precedes cursor {}",
                self.cursor
            )));
        }

        self.dirty_bytes_submitted += data.len() as u64;
        let (pages, _) = data.as_chunks::<{ EXTENT_PAGE_SIZE as usize }>();
        let mut off = guest_offset;
        for page in pages {
            if is_page_all_zero(page) {
                self.zero_pages_skipped += 1;
                push_run_into_buckets(
                    &mut self.overrides_by_bucket,
                    ExtentRun {
                        guest_offset: off,
                        len: EXTENT_PAGE_SIZE,
                        source: ExtentSource::Zero,
                    },
                );
            } else {
                self.packer
                    .push_page(off, page, &mut self.overrides_by_bucket)?;
            }
            off += EXTENT_PAGE_SIZE;
        }
        self.cursor = end;
        Ok(())
    }

    /// Flush any buffered data blob, apply overrides to modified leaves, persist modified subtrees
    /// once, and return `(tree, stats)`.
    pub fn finish(mut self) -> Result<(ExtentTree, ExtentWriteStats), BlobError> {
        if self.poisoned {
            return Err(BlobError::InvalidFormat(
                "ExtentDeltaWriter is poisoned after a prior write_range error".into(),
            ));
        }
        self.packer.flush(&mut self.overrides_by_bucket)?;
        let mut stats = ExtentWriteStats {
            dirty_bytes_submitted: self.dirty_bytes_submitted,
            ..ExtentWriteStats::default()
        };
        self.packer.record_stats(&mut stats);

        if self.overrides_by_bucket.is_empty() {
            stats.subtrees_reused = self.base.leaves.len();
            return Ok((self.base.clone(), stats));
        }

        let mut updated_buckets: BTreeMap<u64, Vec<ExtentRun>> = BTreeMap::new();
        for (bucket, ov_runs) in self.overrides_by_bucket {
            let existing = self
                .base
                .leaves
                .get(&bucket)
                .map(|(_, r)| r.as_slice())
                .unwrap_or(&[]);
            let merged = apply_bucket_overrides(existing, &ov_runs);
            if merged != existing {
                updated_buckets.insert(bucket, merged);
            }
        }

        if updated_buckets.is_empty() {
            stats.subtrees_reused = self.base.leaves.len();
            return Ok((self.base.clone(), stats));
        }

        stats.subtrees_reused = self
            .base
            .leaves
            .keys()
            .filter(|b| !updated_buckets.contains_key(b))
            .count();

        let tree = ExtentTree::persist_from_buckets(
            self.packer.store,
            self.base.total_size,
            self.base.height,
            self.base.leaves.clone(),
            self.base.internals.clone(),
            updated_buckets,
            &mut stats,
        )?;
        Ok((tree, stats))
    }
}

/// Unified snapshot / image manifest (`IndexKind::Manifest`, magic `"RVMF"`).
///
/// - `parts` declares which parts are present (`FILESYSTEM` always; `GPU` requires `MEMORY`).
/// - `parent_snapshot` is stored in the payload ONLY for provenance/lineage and is **not**
///   included in `IndexEnvelope::refs`, so dropping a parent never pins obsolete parent-only
///   blobs during GC.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotManifest {
    pub parts: SnapshotParts,
    pub mode: SnapshotMode,
    pub kind: SnapshotKind,
    pub family_id: Option<FamilyId>,
    /// Lineage provenance only (never read on restore, never placed in `IndexEnvelope::refs`).
    pub parent_snapshot: Option<BlobId>,
    /// Optional shared base image pinned by one reference.
    pub base_image: Option<BlobId>,
    /// Filesystem root (`ImageIndex` or filesystem tree index blob; always present).
    pub fs_root: BlobId,
    /// Guest memory [`ExtentTree`] root blob (present iff `parts.contains(MEMORY)`).
    pub memory_tree_root: Option<BlobId>,
    /// Logical byte size of guest memory address space (`0` if no memory part).
    pub memory_size: u64,
    /// GPU memory/state [`ExtentTree`] root blob (present iff `parts.contains(GPU)`).
    pub gpu_tree_root: Option<BlobId>,
    /// Logical byte size of GPU memory (`0` if no GPU part).
    pub gpu_size: u64,
    pub schema_epoch: u32,
    pub arch: u16,
    pub created_unix_ms: u64,
}

impl SnapshotManifest {
    /// Validate part flags and structural references.
    pub fn validate(&self) -> Result<(), BlobError> {
        self.parts.validate()?;
        if self.fs_root.is_zero() {
            return Err(BlobError::InvalidFormat(
                "SnapshotManifest fs_root cannot be zero".into(),
            ));
        }
        validate_blob_id_tag(&self.fs_root, "snapshot_manifest.fs_root")?;
        if let Some(base) = self.base_image {
            if base.is_zero() {
                return Err(BlobError::InvalidFormat(
                    "SnapshotManifest base_image cannot be zero".into(),
                ));
            }
            validate_blob_id_tag(&base, "snapshot_manifest.base_image")?;
        }
        if let Some(parent) = self.parent_snapshot {
            if parent.is_zero() {
                return Err(BlobError::InvalidFormat(
                    "SnapshotManifest parent_snapshot cannot be zero".into(),
                ));
            }
            validate_blob_id_tag(&parent, "snapshot_manifest.parent_snapshot")?;
        }
        if self.parts.contains(SnapshotParts::MEMORY) != self.memory_tree_root.is_some() {
            return Err(BlobError::InvalidFormat(
                "SnapshotManifest MEMORY flag must match memory_tree_root presence".into(),
            ));
        }
        if let Some(mem) = self.memory_tree_root {
            if mem.is_zero() {
                return Err(BlobError::InvalidFormat(
                    "SnapshotManifest memory_tree_root cannot be zero".into(),
                ));
            }
            validate_blob_id_tag(&mem, "snapshot_manifest.memory_tree_root")?;
            validate_page_aligned_len(self.memory_size)?;
        } else if self.memory_size != 0 {
            return Err(BlobError::InvalidFormat(
                "SnapshotManifest memory_size must be 0 when MEMORY part is absent".into(),
            ));
        }
        if self.parts.contains(SnapshotParts::GPU) != self.gpu_tree_root.is_some() {
            return Err(BlobError::InvalidFormat(
                "SnapshotManifest GPU flag must match gpu_tree_root presence".into(),
            ));
        }
        if let Some(gpu) = self.gpu_tree_root {
            if gpu.is_zero() {
                return Err(BlobError::InvalidFormat(
                    "SnapshotManifest gpu_tree_root cannot be zero".into(),
                ));
            }
            validate_blob_id_tag(&gpu, "snapshot_manifest.gpu_tree_root")?;
            validate_page_aligned_len(self.gpu_size)?;
        } else if self.gpu_size != 0 {
            return Err(BlobError::InvalidFormat(
                "SnapshotManifest gpu_size must be 0 when GPU part is absent".into(),
            ));
        }
        if self.mode == SnapshotMode::Full && self.family_id.is_some() {
            return Err(BlobError::InvalidFormat(
                "Full SnapshotManifest must not belong to a delta family arena".into(),
            ));
        }
        Ok(())
    }

    /// Encode this manifest into an [`IndexEnvelope`] of kind [`IndexKind::Manifest`].
    ///
    /// `refs` contains ONLY `fs_root`, optional `base_image`, optional `memory_tree_root`, and
    /// optional `gpu_tree_root`. `parent_snapshot` stays strictly in payload provenance.
    pub fn to_envelope(&self) -> Result<IndexEnvelope, BlobError> {
        self.validate()?;

        let mut refs: Vec<BlobId> = Vec::with_capacity(4);
        let mut push_ref = |id: BlobId| -> u32 {
            if let Some(pos) = refs.iter().position(|x| *x == id) {
                pos as u32
            } else {
                let idx = refs.len() as u32;
                refs.push(id);
                idx
            }
        };

        let fs_idx = push_ref(self.fs_root);
        let base_idx = self.base_image.map(&mut push_ref);
        let mem_idx = self.memory_tree_root.map(&mut push_ref);
        let gpu_idx = self.gpu_tree_root.map(&mut push_ref);

        let mut p = Vec::with_capacity(128);
        p.extend_from_slice(&SNAPSHOT_MANIFEST_MAGIC);
        p.extend_from_slice(&SNAPSHOT_MANIFEST_VERSION.to_le_bytes());
        p.push(self.mode as u8);
        p.push(self.kind as u8);
        p.extend_from_slice(&self.parts.0.to_le_bytes());
        p.extend_from_slice(&self.schema_epoch.to_le_bytes());
        p.extend_from_slice(&self.arch.to_le_bytes());
        p.extend_from_slice(&0u16.to_le_bytes()); // reserved
        p.extend_from_slice(&self.created_unix_ms.to_le_bytes());

        // Family ID (1 byte presence + 8 bytes value)
        match self.family_id {
            Some(fid) => {
                p.push(1);
                p.extend_from_slice(&fid.0.to_le_bytes());
            }
            None => {
                p.push(0);
                p.extend_from_slice(&0u64.to_le_bytes());
            }
        }
        // Parent provenance (1 byte presence + 33 bytes BlobId, NOT in envelope.refs)
        match self.parent_snapshot {
            Some(pid) => {
                p.push(1);
                p.extend_from_slice(&pid.to_bytes());
            }
            None => {
                p.push(0);
                p.extend_from_slice(&[0u8; BlobId::WIRE_LEN]);
            }
        }
        p.extend_from_slice(&fs_idx.to_le_bytes());
        encode_opt_u32(&mut p, base_idx);
        encode_opt_u32(&mut p, mem_idx);
        p.extend_from_slice(&self.memory_size.to_le_bytes());
        encode_opt_u32(&mut p, gpu_idx);
        p.extend_from_slice(&self.gpu_size.to_le_bytes());

        Ok(IndexEnvelope::new(IndexKind::Manifest, refs, p))
    }

    /// Decode and validate a [`SnapshotManifest`] from its [`IndexEnvelope`].
    pub fn from_envelope(env: &IndexEnvelope) -> Result<Self, BlobError> {
        if env.kind != IndexKind::Manifest {
            return Err(BlobError::InvalidFormat(format!(
                "expected IndexKind::Manifest, got {:?}",
                env.kind
            )));
        }
        let p = &env.payload;
        const EXPECTED_LEN: usize =
            4 + 2 + 1 + 1 + 4 + 4 + 2 + 2 + 8 + 9 + 34 + 4 + 5 + 5 + 8 + 5 + 8;
        if p.len() != EXPECTED_LEN {
            return Err(BlobError::InvalidFormat(format!(
                "SnapshotManifest payload length {} != expected {EXPECTED_LEN}",
                p.len()
            )));
        }
        let magic: [u8; 4] = p[0..4].try_into().expect("4 bytes");
        if magic != SNAPSHOT_MANIFEST_MAGIC {
            return Err(BlobError::InvalidMagic {
                expected: SNAPSHOT_MANIFEST_MAGIC,
                actual: magic,
            });
        }
        let version = u16::from_le_bytes([p[4], p[5]]);
        if version != SNAPSHOT_MANIFEST_VERSION {
            return Err(BlobError::UnsupportedVersion {
                kind: "snapshot_manifest",
                version,
            });
        }
        let mode = SnapshotMode::from_u8(p[6])?;
        let kind = SnapshotKind::from_u8(p[7])?;
        let parts = SnapshotParts(u32::from_le_bytes(p[8..12].try_into().expect("4 bytes")));
        let schema_epoch = u32::from_le_bytes(p[12..16].try_into().expect("4 bytes"));
        let arch = u16::from_le_bytes([p[16], p[17]]);
        if p[18..20] != [0, 0] {
            return Err(BlobError::NonZeroFlags {
                kind: "snapshot_manifest",
                flags: u32::from(u16::from_le_bytes([p[18], p[19]])),
            });
        }
        let created_unix_ms = u64::from_le_bytes(p[20..28].try_into().expect("8 bytes"));

        let family_id = match p[28] {
            0 => {
                if p[29..37] != [0u8; 8] {
                    return Err(BlobError::InvalidFormat(
                        "SnapshotManifest non-zero padding for absent family_id".into(),
                    ));
                }
                None
            }
            1 => Some(FamilyId(u64::from_le_bytes(
                p[29..37].try_into().expect("8 bytes"),
            ))),
            other => {
                return Err(BlobError::InvalidDiscriminant {
                    field: "snapshot_manifest.has_family",
                    value: other as u64,
                });
            }
        };
        let parent_snapshot = match p[37] {
            0 => {
                if p[38..71] != [0u8; BlobId::WIRE_LEN] {
                    return Err(BlobError::InvalidFormat(
                        "SnapshotManifest non-zero padding for absent parent_snapshot".into(),
                    ));
                }
                None
            }
            1 => {
                let raw: [u8; BlobId::WIRE_LEN] = p[38..71].try_into().expect("33 bytes");
                let pid = BlobId::from_bytes(raw);
                validate_blob_id_tag(&pid, "snapshot_manifest.parent_snapshot")?;
                Some(pid)
            }
            other => {
                return Err(BlobError::InvalidDiscriminant {
                    field: "snapshot_manifest.has_parent",
                    value: other as u64,
                });
            }
        };

        let mut c = 71usize;
        let mut used_refs = vec![false; env.refs.len()];
        let mut get_ref = |idx: u32| -> Result<BlobId, BlobError> {
            let id = *env.refs.get(idx as usize).ok_or_else(|| {
                BlobError::InvalidFormat(format!("SnapshotManifest ref index {idx} out of bounds"))
            })?;
            used_refs[idx as usize] = true;
            Ok(id)
        };

        let fs_idx = u32::from_le_bytes(p[c..c + 4].try_into().expect("4 bytes"));
        c += 4;
        let fs_root = get_ref(fs_idx)?;

        let base_image = decode_opt_u32(p, &mut c)?.map(&mut get_ref).transpose()?;
        let memory_tree_root = decode_opt_u32(p, &mut c)?.map(&mut get_ref).transpose()?;
        let memory_size = u64::from_le_bytes(p[c..c + 8].try_into().expect("8 bytes"));
        c += 8;
        let gpu_tree_root = decode_opt_u32(p, &mut c)?.map(&mut get_ref).transpose()?;
        let gpu_size = u64::from_le_bytes(p[c..c + 8].try_into().expect("8 bytes"));

        if used_refs.iter().any(|&u| !u) {
            return Err(BlobError::InvalidFormat(
                "SnapshotManifest has unused entries in IndexEnvelope.refs".into(),
            ));
        }

        let manifest = Self {
            parts,
            mode,
            kind,
            family_id,
            parent_snapshot,
            base_image,
            fs_root,
            memory_tree_root,
            memory_size,
            gpu_tree_root,
            gpu_size,
            schema_epoch,
            arch,
            created_unix_ms,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    /// Encode and persist this manifest into `store`.
    pub fn store_to<S: BlobStore + ?Sized>(
        &self,
        store: &S,
    ) -> Result<(BlobId, BlobMeta), BlobError> {
        let env = self.to_envelope()?;
        store.put_index(&env)
    }

    /// Fetch, verify, and decode a [`SnapshotManifest`] from `store`.
    pub fn load_from<S: BlobStore + ?Sized>(store: &S, id: &BlobId) -> Result<Self, BlobError> {
        let env = store.get_index(id)?;
        Self::from_envelope(&env)
    }
}

/// Statistics returned by [`FamilyArenaStore::delete_family_prefix`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct FamilyPurgeStats {
    pub family_id: FamilyId,
    pub blobs_removed: usize,
    pub bytes_removed: u64,
    pub metadata_bytes_read: u64,
}

/// Statistics returned by [`FamilyArenaStore::copy_out_to_full`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct CopyOutStats {
    pub source_manifest: BlobId,
    pub full_manifest: BlobId,
    pub memory_size: u64,
    pub write_stats: ExtentWriteStats,
    pub blobs_read_from_family: usize,
}

/// Combined read view falling back from a family arena store to the global shared blob store.
pub struct FamilyOverlayStore {
    family_store: Arc<dyn BlobStore>,
    shared_store: Arc<dyn BlobStore>,
}

impl FamilyOverlayStore {
    pub fn new(family_store: Arc<dyn BlobStore>, shared_store: Arc<dyn BlobStore>) -> Self {
        Self {
            family_store,
            shared_store,
        }
    }
}

impl BlobStore for FamilyOverlayStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.family_store.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        match self.family_store.get(id) {
            Ok(bytes) => Ok(bytes),
            Err(BlobError::NotFound(_)) => self.shared_store.get(id),
            Err(err) => Err(err),
        }
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        match self.family_store.get_range(id, offset, len) {
            Ok(bytes) => Ok(bytes),
            Err(BlobError::NotFound(_)) => self.shared_store.get_range(id, offset, len),
            Err(err) => Err(err),
        }
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        if let Some(meta) = self.family_store.head(id)? {
            return Ok(Some(meta));
        }
        self.shared_store.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.family_store.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        let mut merged: BTreeMap<BlobId, BlobMeta> = BTreeMap::new();
        for (id, meta) in self.shared_store.list(class)? {
            merged.insert(id, meta);
        }
        // Family arena shadows shared store if a blob exists in both.
        for (id, meta) in self.family_store.list(class)? {
            merged.insert(id, meta);
        }
        Ok(merged.into_iter().collect())
    }

    fn store_leaf_manifest(&self, id: &BlobId, manifest: &LeafManifest) -> Result<(), BlobError> {
        self.family_store.store_leaf_manifest(id, manifest)
    }
}

/// Local filesystem arena manager keeping a global shared blob pool (`<root>/shared`) separate
/// from isolated per-family delta arenas (`<root>/families/<family_hex>`).
///
/// Packed delta blobs written into a family arena can never be referenced by any snapshot outside
/// that family. When all members of a family expire or exit, [`Self::delete_family_prefix`]
/// deletes the entire family directory in one prefix purge with zero mark traversal.
pub struct FamilyArenaStore {
    root: PathBuf,
    shared: Arc<LocalDirStore>,
    families: RwLock<HashMap<FamilyId, Arc<LocalDirStore>>>,
}

impl fmt::Debug for FamilyArenaStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self
            .families
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        f.debug_struct("FamilyArenaStore")
            .field("root", &self.root)
            .field("open_families", &count)
            .finish()
    }
}

impl FamilyArenaStore {
    /// Open or create a [`FamilyArenaStore`] rooted at `root`.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, BlobError> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(root.join("families"))?;
        let shared = Arc::new(LocalDirStore::open(root.join("shared"))?);
        Ok(Self {
            root,
            shared,
            families: RwLock::new(HashMap::new()),
        })
    }

    /// Return the global shared [`LocalDirStore`] (used for base images & full snapshots).
    pub fn shared_store(&self) -> Arc<LocalDirStore> {
        Arc::clone(&self.shared)
    }

    /// Return the isolated directory path for `family_id`.
    pub fn family_dir(&self, family_id: FamilyId) -> PathBuf {
        self.root.join("families").join(family_id.hex_dir_name())
    }

    /// Open or return the isolated [`LocalDirStore`] for `family_id`.
    pub fn family_store(&self, family_id: FamilyId) -> Result<Arc<LocalDirStore>, BlobError> {
        if let Some(existing) = self
            .families
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&family_id)
        {
            return Ok(Arc::clone(existing));
        }
        let mut guard = self.families.write().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(&family_id) {
            return Ok(Arc::clone(existing));
        }
        let dir = self.family_dir(family_id);
        let store = Arc::new(LocalDirStore::open(dir)?);
        guard.insert(family_id, Arc::clone(&store));
        Ok(store)
    }

    /// Return an overlay [`BlobStore`] writing new blobs into `family_id` while reading from
    /// `family_id` first and falling back to the global shared store.
    pub fn overlay_store(&self, family_id: FamilyId) -> Result<Arc<FamilyOverlayStore>, BlobError> {
        let fam = self.family_store(family_id)?;
        Ok(Arc::new(FamilyOverlayStore::new(
            fam,
            Arc::clone(&self.shared) as Arc<dyn BlobStore>,
        )))
    }

    /// Return `(blob_count, total_bytes)` currently stored inside `family_id`'s arena.
    pub fn family_usage(&self, family_id: FamilyId) -> Result<(usize, u64), BlobError> {
        let dir = self.family_dir(family_id);
        if !dir.try_exists()? {
            return Ok((0, 0));
        }
        let fam = self.family_store(family_id)?;
        let items = fam.list(None)?;
        let bytes: u64 = items.iter().map(|(_, m)| m.size).sum();
        Ok((items.len(), bytes))
    }

    /// Delete an entire dead family arena by prefix with zero mark traversal and zero global
    /// root enumeration.
    pub fn delete_family_prefix(&self, family_id: FamilyId) -> Result<FamilyPurgeStats, BlobError> {
        // Hold the write lock across directory removal so concurrent `family_store(family_id)`
        // cannot reopen the directory while it is being unlinked.
        let mut guard = self.families.write().unwrap_or_else(|e| e.into_inner());
        guard.remove(&family_id);
        let dir = self.family_dir(family_id);
        if !dir.try_exists()? {
            return Ok(FamilyPurgeStats {
                family_id,
                blobs_removed: 0,
                bytes_removed: 0,
                metadata_bytes_read: 0,
            });
        }
        let (blobs_removed, bytes_removed) = count_dir_files(&dir)?;
        fs::remove_dir_all(&dir)?;
        Ok(FamilyPurgeStats {
            family_id,
            blobs_removed,
            bytes_removed,
            metadata_bytes_read: 0,
        })
    }

    /// Copy one snapshot out of `family_id` into a standalone [`SnapshotMode::Full`] snapshot
    /// in the global shared store (depending on ZERO family blobs so the family arena may then
    /// be dropped).
    pub fn copy_out_to_full(
        &self,
        family_id: FamilyId,
        snapshot_manifest_id: &BlobId,
        blob_cap: usize,
        preferred_hot_ranges: &[(u64, u64)],
    ) -> Result<CopyOutStats, BlobError> {
        let cap = if blob_cap == 0 {
            DEFAULT_BLOB_CAP
        } else {
            blob_cap
        };
        validate_blob_cap(cap)?;
        let fam = self.family_store(family_id)?;
        let overlay = FamilyOverlayStore::new(
            Arc::clone(&fam) as Arc<dyn BlobStore>,
            Arc::clone(&self.shared) as Arc<dyn BlobStore>,
        );
        let manifest = SnapshotManifest::load_from(&overlay, snapshot_manifest_id)?;

        // Ensure fs_root (and optional base_image) closures exist in shared store — fail closed!
        let mut family_blobs_read = std::collections::HashSet::<BlobId>::new();
        copy_closure_to_shared(
            &fam,
            &self.shared,
            &manifest.fs_root,
            &mut family_blobs_read,
        )?;
        if let Some(base_img) = manifest.base_image {
            copy_closure_to_shared(&fam, &self.shared, &base_img, &mut family_blobs_read)?;
        }

        let (full_mem_root, write_stats) = if let Some(mem_root) = manifest.memory_tree_root {
            let tree = ExtentTree::load(&overlay, mem_root, manifest.memory_size)?;
            let (full_tree, wstats) = rewrite_extent_tree_sparse(
                &tree,
                &fam,
                &overlay,
                self.shared.as_ref(),
                cap,
                preferred_hot_ranges,
                &mut family_blobs_read,
            )?;
            (Some(full_tree.root_blob()), wstats)
        } else {
            (None, ExtentWriteStats::default())
        };

        let full_gpu_root = if let Some(gpu_root) = manifest.gpu_tree_root {
            let gtree = ExtentTree::load(&overlay, gpu_root, manifest.gpu_size)?;
            let (full_gtree, _) = rewrite_extent_tree_sparse(
                &gtree,
                &fam,
                &overlay,
                self.shared.as_ref(),
                cap,
                &[],
                &mut family_blobs_read,
            )?;
            Some(full_gtree.root_blob())
        } else {
            None
        };

        let full_manifest = SnapshotManifest {
            parts: manifest.parts,
            mode: SnapshotMode::Full,
            kind: SnapshotKind::Durable,
            family_id: None,
            parent_snapshot: Some(*snapshot_manifest_id),
            base_image: manifest.base_image,
            fs_root: manifest.fs_root,
            memory_tree_root: full_mem_root,
            memory_size: manifest.memory_size,
            gpu_tree_root: full_gpu_root,
            gpu_size: manifest.gpu_size,
            schema_epoch: manifest.schema_epoch,
            arch: manifest.arch,
            created_unix_ms: manifest.created_unix_ms,
        };
        let (full_manifest_id, _) = full_manifest.store_to(self.shared.as_ref())?;

        Ok(CopyOutStats {
            source_manifest: *snapshot_manifest_id,
            full_manifest: full_manifest_id,
            memory_size: manifest.memory_size,
            write_stats,
            blobs_read_from_family: family_blobs_read.len(),
        })
    }
}

/// Rewrite a sparse [`ExtentTree`] from `overlay` into fresh cap-sized blobs in `dst` without
/// ever allocating a dense buffer sized to `tree.total_size()`.
///
/// Tracks every unique data blob read from `family` in `family_blobs_read`, and fails closed if
/// any [`ExtentSource::Peer`] run is encountered.
fn rewrite_extent_tree_sparse<S: BlobStore + ?Sized>(
    tree: &ExtentTree,
    family: &LocalDirStore,
    overlay: &FamilyOverlayStore,
    dst: &S,
    cap: usize,
    preferred_hot_ranges: &[(u64, u64)],
    family_blobs_read: &mut std::collections::HashSet<BlobId>,
) -> Result<(ExtentTree, ExtentWriteStats), BlobError> {
    let total_size = tree.total_size();
    let mut stats = ExtentWriteStats {
        dirty_bytes_submitted: total_size,
        ..ExtentWriteStats::default()
    };
    let mut raw_runs: Vec<ExtentRun> = Vec::new();
    let mut seen_blobs: HashMap<BlobId, u64> = HashMap::new();
    let mut written_pages: std::collections::HashSet<u64> = std::collections::HashSet::new();

    // Helper to read a sub-slice from an ExtentTree run while tracking family blob reads.
    let mut read_run_bytes = |run: &ExtentRun| -> Result<Vec<u8>, BlobError> {
        match run.source {
            ExtentSource::Zero => Ok(vec![0u8; run.len as usize]),
            ExtentSource::Blob {
                blob_id,
                blob_offset,
            } => {
                if !family_blobs_read.contains(&blob_id) && family.head(&blob_id)?.is_some() {
                    family_blobs_read.insert(blob_id);
                }
                overlay.get_range(&blob_id, u64::from(blob_offset), run.len as usize)
            }
            ExtentSource::Peer {
                worker_id,
                job_id,
                placement_epoch,
                ..
            } => Err(BlobError::InvalidFormat(format!(
                "cannot copy_out_to_full across ExtentSource::Peer run (worker={worker_id}, job={job_id:?}, epoch={})",
                placement_epoch.0
            ))),
        }
    };

    // 1. Pack non-zero hot ranges contiguously first if requested.
    if !preferred_hot_ranges.is_empty() {
        let mut hot_segments: Vec<(u64, Vec<u8>)> = Vec::new();
        for &(off, len) in preferred_hot_ranges {
            if len == 0 || off >= total_size {
                continue;
            }
            let start = (off / EXTENT_PAGE_SIZE) * EXTENT_PAGE_SIZE;
            let end = off
                .saturating_add(len)
                .div_ceil(EXTENT_PAGE_SIZE)
                .saturating_mul(EXTENT_PAGE_SIZE)
                .min(total_size);
            if end <= start {
                continue;
            }
            for run in tree.resolve_range(start, end - start)? {
                if run.source == ExtentSource::Zero {
                    continue;
                }
                let bytes = read_run_bytes(&run)?;
                let mut rel = 0usize;
                while rel < bytes.len() {
                    let page_off = run.guest_offset + rel as u64;
                    let page = &bytes[rel..rel + EXTENT_PAGE_SIZE as usize];
                    if !is_all_zero(page) && written_pages.insert(page_off) {
                        if let Some(last) = hot_segments.last_mut()
                            && last.0 + last.1.len() as u64 == page_off
                            && last.1.len() + EXTENT_PAGE_SIZE as usize <= cap
                        {
                            last.1.extend_from_slice(page);
                        } else {
                            hot_segments.push((page_off, page.to_vec()));
                        }
                    }
                    rel += EXTENT_PAGE_SIZE as usize;
                }
            }
        }
        if !hot_segments.is_empty() {
            let mut packer = ExtentPacker::new(dst, cap)?;
            for (_, data) in &hot_segments {
                packer.push(data)?;
            }
            let packed = packer.finish()?;
            for ((off, _), slices) in hot_segments.into_iter().zip(packed) {
                let mut cur = off;
                for s in slices {
                    let blob_end = u64::from(s.offset) + u64::from(s.len);
                    seen_blobs
                        .entry(s.blob_id)
                        .and_modify(|m| *m = (*m).max(blob_end))
                        .or_insert(blob_end);
                    raw_runs.push(ExtentRun {
                        guest_offset: cur,
                        len: u64::from(s.len),
                        source: ExtentSource::Blob {
                            blob_id: s.blob_id,
                            blob_offset: s.offset,
                        },
                    });
                    cur += u64::from(s.len);
                }
            }
        }
    }

    // 2. Stream remaining non-zero runs in cap-sized chunks so even huge sparse trees use O(cap) RAM.
    let mut packer = ExtentPacker::new(dst, cap)?;
    let mut pending_offsets: Vec<(u64, u64)> = Vec::new();
    for run in tree.all_runs() {
        if run.source == ExtentSource::Zero {
            continue;
        }
        // Process each run in at most `cap`-sized pieces.
        let mut r_off = 0u64;
        while r_off < run.len {
            let piece_len = (run.len - r_off).min(cap as u64);
            let sub_src = slice_extent_source(run.source, r_off)?;
            let sub_run = ExtentRun {
                guest_offset: run.guest_offset + r_off,
                len: piece_len,
                source: sub_src,
            };
            let bytes = read_run_bytes(&sub_run)?;
            let mut rel = 0usize;
            while rel < bytes.len() {
                let page_off = sub_run.guest_offset + rel as u64;
                let page = &bytes[rel..rel + EXTENT_PAGE_SIZE as usize];
                if !is_all_zero(page) && written_pages.insert(page_off) {
                    packer.push(page)?;
                    pending_offsets.push((page_off, EXTENT_PAGE_SIZE));
                }
                rel += EXTENT_PAGE_SIZE as usize;
            }
            r_off += piece_len;
        }
    }
    if !pending_offsets.is_empty() {
        let packed = packer.finish()?;
        for ((off, _), slices) in pending_offsets.into_iter().zip(packed) {
            let mut cur = off;
            for s in slices {
                let blob_end = u64::from(s.offset) + u64::from(s.len);
                seen_blobs
                    .entry(s.blob_id)
                    .and_modify(|m| *m = (*m).max(blob_end))
                    .or_insert(blob_end);
                raw_runs.push(ExtentRun {
                    guest_offset: cur,
                    len: u64::from(s.len),
                    source: ExtentSource::Blob {
                        blob_id: s.blob_id,
                        blob_offset: s.offset,
                    },
                });
                cur += u64::from(s.len);
            }
        }
    }

    stats.data_blobs_written = seen_blobs.len();
    stats.data_bytes_written = seen_blobs.values().sum();
    raw_runs.sort_by_key(|r| r.guest_offset);
    let bucketed = split_runs_into_buckets(&raw_runs);
    let height = required_height(total_size);
    let new_tree = ExtentTree::persist_from_buckets(
        dst,
        total_size,
        height,
        BTreeMap::new(),
        BTreeMap::new(),
        bucketed,
        &mut stats,
    )?;
    Ok((new_tree, stats))
}

fn copy_closure_to_shared(
    family: &LocalDirStore,
    shared: &LocalDirStore,
    root: &BlobId,
    family_blobs_read: &mut std::collections::HashSet<BlobId>,
) -> Result<(), BlobError> {
    let mut stack = vec![*root];
    let mut seen = std::collections::HashSet::new();
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        if shared.head(&id)?.is_some() {
            continue;
        }
        // Fail closed: if the blob is not in `shared`, it MUST be readable and valid in `family`.
        let bytes = family.get(&id)?;
        family_blobs_read.insert(id);
        if id.tag.class() == BlobClass::Index {
            let (_, refs) = IndexEnvelope::parse_refs(&bytes)?;
            for child in refs {
                stack.push(child);
            }
        }
        shared.put(&id, &bytes)?;
    }
    Ok(())
}

fn count_dir_files(dir: &Path) -> Result<(usize, u64), BlobError> {
    let mut count = 0usize;
    let mut bytes = 0u64;
    for sub in ["d", "i"] {
        let p = dir.join(sub);
        if !p.try_exists()? {
            continue;
        }
        for entry in fs::read_dir(&p)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if meta.is_file() {
                let name = entry.file_name();
                if let Some(s) = name.to_str()
                    && !s.starts_with('.')
                    && !s.ends_with(".lm")
                {
                    count += 1;
                    bytes = bytes.saturating_add(meta.len());
                }
            }
        }
    }
    Ok((count, bytes))
}

fn validate_page_aligned_len(val: u64) -> Result<(), BlobError> {
    if !val.is_multiple_of(EXTENT_PAGE_SIZE) {
        return Err(BlobError::InvalidFormat(format!(
            "extent offset/length {val} is not {EXTENT_PAGE_SIZE}-byte page aligned"
        )));
    }
    Ok(())
}

fn validate_blob_cap(cap: usize) -> Result<(), BlobError> {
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

fn validate_blob_id_tag(id: &BlobId, field: &str) -> Result<(), BlobError> {
    id.tag
        .algorithm()
        .map_err(|e| BlobError::InvalidFormat(format!("{field} invalid BlobTag: {e}")))?;
    Ok(())
}

fn slice_extent_source(source: ExtentSource, delta: u64) -> Result<ExtentSource, BlobError> {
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

fn is_all_zero(bytes: &[u8]) -> bool {
    bytes.iter().all(|&b| b == 0)
}

fn required_height(total_size: u64) -> u8 {
    let buckets = total_size.div_ceil(EXTENT_LEAF_SPAN).max(1);
    let mut height = 0u8;
    let mut cap = 1u64;
    while cap < buckets {
        cap = cap.saturating_mul(EXTENT_INTERNAL_FANOUT as u64);
        height += 1;
    }
    height
}

fn push_coalesced(out: &mut Vec<ExtentRun>, run: ExtentRun) {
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

fn split_runs_to_leaf_boundaries(runs: &[ExtentRun]) -> Vec<ExtentRun> {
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

fn split_runs_into_buckets(runs: &[ExtentRun]) -> BTreeMap<u64, Vec<ExtentRun>> {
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

fn apply_bucket_overrides(existing: &[ExtentRun], overrides: &[ExtentRun]) -> Vec<ExtentRun> {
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

fn expand_run_into_pages(run: &ExtentRun, pages: &mut BTreeMap<u64, ExtentSource>) {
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
fn load_node_recursive<S: BlobStore + ?Sized>(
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

fn fetch_bucket_cold<S: BlobStore + ?Sized>(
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

fn encode_opt_u32(out: &mut Vec<u8>, val: Option<u32>) {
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

fn decode_opt_u32(p: &[u8], cursor: &mut usize) -> Result<Option<u32>, BlobError> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestTempDir {
        path: PathBuf,
    }

    impl TestTempDir {
        fn new(label: &str) -> Self {
            let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rvisor-blob-snapshot-{label}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create test temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn family_arena_exists_checks_fail_closed_on_enotdir() {
        let tmp = TestTempDir::new("arena-enotdir");
        let arena = FamilyArenaStore::open(tmp.path().join("arena")).unwrap();
        let fid = FamilyId(7);

        // Truly absent family returns empty usage / zero purged.
        assert_eq!(arena.family_usage(fid).unwrap(), (0, 0));
        let purged = arena.delete_family_prefix(fid).unwrap();
        assert_eq!(purged.blobs_removed, 0);
        assert_eq!(purged.bytes_removed, 0);

        // Replace `families/` parent directory with a regular file so stat on `families/7`
        // fails with ENOTDIR (works deterministically even when running as root).
        let families_dir = arena.family_dir(fid).parent().unwrap().to_path_buf();
        fs::remove_dir_all(&families_dir).unwrap();
        fs::write(&families_dir, b"not a directory").unwrap();

        assert!(
            matches!(arena.family_usage(fid), Err(BlobError::Io(_))),
            "family_usage must propagate ENOTDIR instead of returning Ok((0, 0))"
        );
        assert!(
            matches!(arena.delete_family_prefix(fid), Err(BlobError::Io(_))),
            "delete_family_prefix must propagate ENOTDIR instead of returning Ok(0)"
        );

        // Also verify `count_dir_files` fails closed when given a regular file (ENOTDIR on subdirs).
        assert!(
            matches!(count_dir_files(&families_dir), Err(BlobError::Io(_))),
            "count_dir_files must propagate ENOTDIR instead of skipping subdirs"
        );

        // Restore `families/` as a directory and put a regular file at `families/7`:
        // `dir.try_exists()` is Ok(true), then `count_dir_files(&dir)` must fail closed on `d`/`i`.
        fs::remove_file(&families_dir).unwrap();
        fs::create_dir_all(&families_dir).unwrap();
        fs::write(arena.family_dir(fid), b"not a family dir").unwrap();
        assert!(
            matches!(arena.delete_family_prefix(fid), Err(BlobError::Io(_))),
            "delete_family_prefix must fail closed when count_dir_files hits ENOTDIR"
        );
    }

    #[cfg(unix)]
    #[test]
    fn family_arena_exists_checks_fail_closed_on_eacces() {
        use std::os::unix::fs::PermissionsExt;

        struct RestorePerms(PathBuf);
        impl Drop for RestorePerms {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
            }
        }

        let tmp = TestTempDir::new("arena-eacces");
        let arena = FamilyArenaStore::open(tmp.path().join("arena")).unwrap();
        let fid = FamilyId(9);
        let families_dir = arena.family_dir(fid).parent().unwrap().to_path_buf();
        fs::create_dir_all(&families_dir).unwrap();

        let _restore = RestorePerms(families_dir.clone());
        fs::set_permissions(&families_dir, fs::Permissions::from_mode(0o000)).unwrap();

        // Skip assertion if running as root (CAP_DAC_OVERRIDE bypasses 0o000).
        if fs::metadata(arena.family_dir(fid))
            .err()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
        {
            assert!(
                matches!(arena.family_usage(fid), Err(BlobError::Io(e)) if e.kind() == std::io::ErrorKind::PermissionDenied),
                "family_usage must propagate EACCES"
            );
            assert!(
                matches!(arena.delete_family_prefix(fid), Err(BlobError::Io(e)) if e.kind() == std::io::ErrorKind::PermissionDenied),
                "delete_family_prefix must propagate EACCES"
            );
        }
    }

    #[test]
    fn extent_tree_writer_is_window_size_invariant_and_handles_sparse_and_empty() {
        let tmp = TestTempDir::new("stream-writer");
        let store_a = LocalDirStore::open(tmp.path().join("a")).unwrap();
        let store_b = LocalDirStore::open(tmp.path().join("b")).unwrap();
        let store_c = LocalDirStore::open(tmp.path().join("c")).unwrap();

        let total = 3 * EXTENT_LEAF_SPAN as usize; // 1.5 MiB (height 1)
        let mut img = vec![0u8; total];
        // Data at [0..16K), zero hole inside data at [16K..24K), data at [24K..40K),
        // gap to [512K+4K..512K+64K), and non-zero last page.
        for (i, b) in img[0..16 * 1024].iter_mut().enumerate() {
            *b = ((i * 7 + 1) & 0xff).max(1) as u8;
        }
        for (i, b) in img[24 * 1024..40 * 1024].iter_mut().enumerate() {
            *b = ((i * 13 + 3) & 0xff).max(1) as u8;
        }
        for (i, b) in img[512 * 1024 + 4096..512 * 1024 + 64 * 1024]
            .iter_mut()
            .enumerate()
        {
            *b = ((i * 17 + 5) & 0xff).max(1) as u8;
        }
        img[total - 4096..].fill(0xab);

        let blob_cap = 32 * 1024; // 32 KiB cap forces multiple blobs across runs

        // Write in 12 KiB windows.
        let mut wa = ExtentTree::writer(&store_a, total as u64, blob_cap).unwrap();
        for (idx, chunk) in img.chunks(12 * 1024).enumerate() {
            wa.write_range((idx * 12 * 1024) as u64, chunk).unwrap();
        }
        let (tree_a, stats_a) = wa.finish().unwrap();

        // Write in 64 KiB windows.
        let mut wb = ExtentTree::writer(&store_b, total as u64, blob_cap).unwrap();
        for (idx, chunk) in img.chunks(64 * 1024).enumerate() {
            wb.write_range((idx * 64 * 1024) as u64, chunk).unwrap();
        }
        let (tree_b, stats_b) = wb.finish().unwrap();

        // Write only the non-zero ranges (simulating SEEK_DATA/SEEK_HOLE skipping).
        let mut wc = ExtentTree::writer(&store_c, total as u64, blob_cap).unwrap();
        wc.write_range(0, &img[0..40 * 1024]).unwrap();
        wc.write_range(
            512 * 1024 + 4096,
            &img[512 * 1024 + 4096..512 * 1024 + 64 * 1024],
        )
        .unwrap();
        wc.write_range((total - 4096) as u64, &img[total - 4096..])
            .unwrap();
        let (tree_c, stats_c) = wc.finish().unwrap();

        assert_eq!(tree_a.root_blob(), tree_b.root_blob());
        assert_eq!(tree_a.root_blob(), tree_c.root_blob());
        assert_eq!(tree_a, tree_b);
        assert_eq!(tree_a, tree_c);
        assert_eq!(stats_a, stats_b);
        assert_eq!(stats_a, stats_c);
        assert_eq!(tree_a.read_bytes(&store_a, 0, total).unwrap(), img);

        // Reload from root and verify exact bytes.
        let reloaded = ExtentTree::load(&store_a, tree_a.root_blob(), total as u64).unwrap();
        assert_eq!(reloaded.read_bytes(&store_a, 0, total).unwrap(), img);

        // All-zero non-empty and zero-length trees store zero data blobs.
        let store_z = LocalDirStore::open(tmp.path().join("z")).unwrap();
        let (zero_tree, zero_stats) = ExtentTree::writer(&store_z, 1024 * 1024, blob_cap)
            .unwrap()
            .finish()
            .unwrap();
        assert_eq!(zero_stats.data_blobs_written, 0);
        assert_eq!(zero_stats.data_bytes_written, 0);
        assert!(store_z.list(Some(BlobClass::Data)).unwrap().is_empty());
        assert_eq!(
            zero_tree.read_bytes(&store_z, 0, 1024 * 1024).unwrap(),
            vec![0u8; 1024 * 1024]
        );

        let (empty_tree, empty_stats) = ExtentTree::writer(&store_z, 0, blob_cap)
            .unwrap()
            .finish()
            .unwrap();
        assert_eq!(empty_tree.total_size(), 0);
        assert_eq!(empty_stats.data_blobs_written, 0);

        // Reject unaligned total_size, out-of-order range, and OOB range (each write_range error
        // poisons the writer, so test each refusal on a fresh writer and confirm poisoning).
        assert!(ExtentTree::writer(&store_z, 4097, blob_cap).is_err());

        let mut w_order = ExtentTree::writer(&store_z, 16 * 1024, blob_cap).unwrap();
        w_order.write_range(4096, &[1u8; 4096]).unwrap();
        let err = w_order
            .write_range(0, &[1u8; 4096])
            .expect_err("descending range must fail");
        assert!(matches!(err, BlobError::InvalidFormat(ref m) if m.contains("precedes cursor")));
        assert!(
            w_order
                .write_range(8192, &[1u8; 4096])
                .unwrap_err()
                .to_string()
                .contains("poisoned")
        );
        assert!(
            w_order
                .finish()
                .unwrap_err()
                .to_string()
                .contains("poisoned")
        );

        let mut w_oob = ExtentTree::writer(&store_z, 16 * 1024, blob_cap).unwrap();
        assert!(matches!(
            w_oob.write_range(16 * 1024, &[1u8; 4096]),
            Err(BlobError::OutOfBounds { .. })
        ));
        assert!(w_oob.finish().unwrap_err().to_string().contains("poisoned"));

        // Verify crate-root re-exports exist beside ExtentTree.
        let _root_writer: crate::ExtentTreeWriter<'_, LocalDirStore> =
            crate::ExtentTree::writer(&store_z, 0, blob_cap).unwrap();
        let _root_delta: crate::ExtentDeltaWriter<'_, LocalDirStore> =
            empty_tree.delta_writer(&store_z, blob_cap).unwrap();
    }

    #[test]
    fn extent_delta_writer_shares_untouched_subtrees_and_handles_zeroing() {
        let tmp = TestTempDir::new("delta-writer");
        let store = LocalDirStore::open(tmp.path().join("store")).unwrap();
        let total = 2 * EXTENT_LEAF_SPAN as usize; // 1 MiB (2 leaf buckets)
        let mut base_img = vec![0u8; total];
        base_img[0..8192].fill(0x11);
        base_img[EXTENT_LEAF_SPAN as usize..EXTENT_LEAF_SPAN as usize + 8192].fill(0x22);

        let mut bw = ExtentTree::writer(&store, total as u64, 32 * 1024).unwrap();
        bw.write_range(0, &base_img).unwrap();
        let (base_tree, _) = bw.finish().unwrap();

        // No writes -> exact same root, zero bytes written.
        let (same_tree, same_stats) = base_tree
            .delta_writer(&store, 32 * 1024)
            .unwrap()
            .finish()
            .unwrap();
        assert_eq!(same_tree.root_blob(), base_tree.root_blob());
        assert_eq!(same_stats.total_bytes_written(), 0);
        assert_eq!(same_stats.subtrees_reused, base_tree.leaf_count());

        // Zeroing an already-zero page -> exact same root, zero bytes written.
        let mut zw = base_tree.delta_writer(&store, 32 * 1024).unwrap();
        zw.write_range(16 * 1024, &[0u8; 4096]).unwrap();
        let (z_tree, z_stats) = zw.finish().unwrap();
        assert_eq!(z_tree.root_blob(), base_tree.root_blob());
        assert_eq!(z_stats.total_bytes_written(), 0);

        // Overwrite page 0 with zeros and write page 2 with new data; bucket 1 is untouched.
        let mut dw = base_tree.delta_writer(&store, 32 * 1024).unwrap();
        dw.write_range(0, &[0u8; 4096]).unwrap();
        dw.write_range(8192, &[0x99u8; 4096]).unwrap();
        let (delta_tree, delta_stats) = dw.finish().unwrap();

        assert_eq!(delta_stats.data_blobs_written, 1);
        assert_eq!(delta_stats.data_bytes_written, 4096);
        assert_eq!(delta_stats.subtrees_reused, 1);

        let mut expected = base_img.clone();
        expected[0..4096].fill(0);
        expected[8192..12 * 1024].fill(0x99);
        assert_eq!(delta_tree.read_bytes(&store, 0, total).unwrap(), expected);
    }

    struct FailOncePutDataStore<S> {
        inner: S,
        fail_on_data_put: usize,
        data_put_attempts: std::sync::atomic::AtomicUsize,
        index_put_attempts: std::sync::atomic::AtomicUsize,
        total_put_attempts: std::sync::atomic::AtomicUsize,
    }

    impl<S> FailOncePutDataStore<S> {
        fn new(inner: S, fail_on_data_put: usize) -> Self {
            Self {
                inner,
                fail_on_data_put,
                data_put_attempts: std::sync::atomic::AtomicUsize::new(0),
                index_put_attempts: std::sync::atomic::AtomicUsize::new(0),
                total_put_attempts: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn total_puts(&self) -> usize {
            self.total_put_attempts
                .load(std::sync::atomic::Ordering::SeqCst)
        }

        fn index_puts(&self) -> usize {
            self.index_put_attempts
                .load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl<S: BlobStore> BlobStore for FailOncePutDataStore<S> {
        fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
            self.total_put_attempts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match id.tag.class() {
                BlobClass::Data => {
                    let n = self
                        .data_put_attempts
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                        + 1;
                    if n == self.fail_on_data_put {
                        return Err(BlobError::Io(std::io::Error::other(
                            "injected mid-stream put_data failure",
                        )));
                    }
                }
                BlobClass::Index => {
                    self.index_put_attempts
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }
            self.inner.put(id, data)
        }

        fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
            self.inner.get(id)
        }

        fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
            self.inner.get_range(id, offset, len)
        }

        fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
            self.inner.head(id)
        }

        fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
            self.inner.delete(id, expected_version)
        }

        fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
            self.inner.list(class)
        }
    }

    #[test]
    fn streaming_writers_poison_after_mid_stream_put_data_error() {
        let tmp = TestTempDir::new("stream-poison");
        let blob_cap = 16 * 1024; // 4 pages per data blob
        let total = 64 * 1024u64;
        let chunk_a = vec![0x11u8; blob_cap];
        let chunk_b = vec![0x22u8; blob_cap];
        let chunk_c = vec![0x33u8; blob_cap];

        // 1. ExtentTreeWriter: fail once on the 2nd put_data call.
        let store_full =
            FailOncePutDataStore::new(LocalDirStore::open(tmp.path().join("full")).unwrap(), 2);
        let mut w = ExtentTree::writer(&store_full, total, blob_cap).unwrap();
        w.write_range(0, &chunk_a).expect("1st blob must succeed");
        assert_eq!(store_full.total_puts(), 1);

        let err = w
            .write_range(blob_cap as u64, &chunk_b)
            .expect_err("2nd blob must return injected store error");
        assert!(
            matches!(err, BlobError::Io(ref io_err) if io_err.to_string().contains("injected mid-stream put_data failure")),
            "expected store error, got {err:?}"
        );
        let puts_after_fail = store_full.total_puts();
        assert_eq!(puts_after_fail, 2);

        // Retry of the exact same range must fail closed without putting anything more.
        let retry_err = w
            .write_range(blob_cap as u64, &chunk_b)
            .expect_err("retry after error must fail closed");
        assert!(
            retry_err.to_string().contains("poisoned"),
            "expected poisoned error on retry, got {retry_err}"
        );
        assert_eq!(store_full.total_puts(), puts_after_fail);

        // Subsequent range must also fail closed.
        let next_err = w
            .write_range((2 * blob_cap) as u64, &chunk_c)
            .expect_err("later write_range must fail closed");
        assert!(
            next_err.to_string().contains("poisoned"),
            "expected poisoned error on later range, got {next_err}"
        );
        assert_eq!(store_full.total_puts(), puts_after_fail);

        // finish() must fail closed, produce no tree, and write no index or data blobs.
        let fin_err = w
            .finish()
            .expect_err("finish after error must fail closed and produce no tree");
        assert!(
            fin_err.to_string().contains("poisoned"),
            "expected poisoned error on finish, got {fin_err}"
        );
        assert_eq!(store_full.total_puts(), puts_after_fail);
        assert_eq!(store_full.index_puts(), 0);

        // 2. ExtentDeltaWriter: fail once on the 2nd put_data call.
        let base_store = LocalDirStore::open(tmp.path().join("delta")).unwrap();
        let (base_tree, _) =
            ExtentTree::write_full(&base_store, &vec![0x01u8; total as usize], blob_cap, &[])
                .unwrap();

        let store_delta = FailOncePutDataStore::new(base_store, 2);
        let mut dw = base_tree.delta_writer(&store_delta, blob_cap).unwrap();
        dw.write_range(0, &chunk_a)
            .expect("1st delta blob must succeed");
        assert_eq!(store_delta.total_puts(), 1);

        let err = dw
            .write_range(blob_cap as u64, &chunk_b)
            .expect_err("2nd delta blob must return injected store error");
        assert!(
            matches!(err, BlobError::Io(ref io_err) if io_err.to_string().contains("injected mid-stream put_data failure")),
            "expected store error, got {err:?}"
        );
        let delta_puts_after_fail = store_delta.total_puts();
        assert_eq!(delta_puts_after_fail, 2);

        let retry_err = dw
            .write_range(blob_cap as u64, &chunk_b)
            .expect_err("delta retry after error must fail closed");
        assert!(
            retry_err.to_string().contains("poisoned"),
            "expected poisoned error on delta retry, got {retry_err}"
        );
        assert_eq!(store_delta.total_puts(), delta_puts_after_fail);

        let fin_err = dw
            .finish()
            .expect_err("delta finish after error must fail closed and produce no tree");
        assert!(
            fin_err.to_string().contains("poisoned"),
            "expected poisoned error on delta finish, got {fin_err}"
        );
        assert_eq!(store_delta.total_puts(), delta_puts_after_fail);
        assert_eq!(store_delta.index_puts(), 0);
    }

    #[test]
    fn extent_tree_writer_matches_write_full_bytes_for_dense_sparse_and_all_zero() {
        let tmp = TestTempDir::new("stream-vs-full");
        let total = 2 * EXTENT_LEAF_SPAN as usize; // 1 MiB
        let blob_cap = 64 * 1024;

        // 1. Dense image (every page non-zero).
        let mut dense = vec![0u8; total];
        for (i, b) in dense.iter_mut().enumerate() {
            *b = (((i.wrapping_mul(31)) ^ (i >> 8)) as u8).max(1);
        }
        let store_full_d = LocalDirStore::open(tmp.path().join("full-dense")).unwrap();
        let store_stream_d = LocalDirStore::open(tmp.path().join("stream-dense")).unwrap();
        let (full_d, _) = ExtentTree::write_full(&store_full_d, &dense, blob_cap, &[]).unwrap();
        let mut w_d = ExtentTree::writer(&store_stream_d, total as u64, blob_cap).unwrap();
        for (idx, chunk) in dense.chunks(20 * 1024).enumerate() {
            w_d.write_range((idx * 20 * 1024) as u64, chunk).unwrap();
        }
        let (stream_d, _) = w_d.finish().unwrap();
        assert_eq!(
            stream_d.read_bytes(&store_stream_d, 0, total).unwrap(),
            dense
        );
        assert_eq!(
            stream_d.read_bytes(&store_stream_d, 0, total).unwrap(),
            full_d.read_bytes(&store_full_d, 0, total).unwrap()
        );

        // 2. Sparse image (non-zero segments separated by zero holes across blob_cap & leaf spans).
        let mut sparse = vec![0u8; total];
        for (i, b) in sparse[0..24 * 1024].iter_mut().enumerate() {
            *b = ((i * 7 + 3) as u8).max(1);
        }
        for (i, b) in sparse[40 * 1024..96 * 1024].iter_mut().enumerate() {
            *b = ((i * 11 + 5) as u8).max(1);
        }
        for (i, b) in sparse
            [EXTENT_LEAF_SPAN as usize + 8192..EXTENT_LEAF_SPAN as usize + 80 * 1024]
            .iter_mut()
            .enumerate()
        {
            *b = ((i * 17 + 9) as u8).max(1);
        }
        sparse[total - 4096..].fill(0xcd);

        let store_full_s = LocalDirStore::open(tmp.path().join("full-sparse")).unwrap();
        let store_stream_s = LocalDirStore::open(tmp.path().join("stream-sparse")).unwrap();
        let (full_s, _) = ExtentTree::write_full(&store_full_s, &sparse, blob_cap, &[]).unwrap();
        let mut w_s = ExtentTree::writer(&store_stream_s, total as u64, blob_cap).unwrap();
        for (idx, chunk) in sparse.chunks(28 * 1024).enumerate() {
            w_s.write_range((idx * 28 * 1024) as u64, chunk).unwrap();
        }
        let (stream_s, _) = w_s.finish().unwrap();

        // Roots are intentionally not compared for sparse images: `ExtentTree::write_full` cuts
        // non-zero segments at fixed `blob_cap` guest-offset boundaries and emits separate blobs
        // around zero gaps, whereas `ExtentTreeWriter` packs non-zero pages contiguously across
        // holes and `blob_cap` guest-offset boundaries into exact `blob_cap`-byte blobs.
        assert_ne!(stream_s.root_blob(), full_s.root_blob());
        assert_eq!(
            stream_s.read_bytes(&store_stream_s, 0, total).unwrap(),
            sparse
        );
        assert_eq!(
            stream_s.read_bytes(&store_stream_s, 0, total).unwrap(),
            full_s.read_bytes(&store_full_s, 0, total).unwrap()
        );

        // 3. All-zero image.
        let zeros = vec![0u8; total];
        let store_full_z = LocalDirStore::open(tmp.path().join("full-zero")).unwrap();
        let store_stream_z = LocalDirStore::open(tmp.path().join("stream-zero")).unwrap();
        let (full_z, _) = ExtentTree::write_full(&store_full_z, &zeros, blob_cap, &[]).unwrap();
        let mut w_z = ExtentTree::writer(&store_stream_z, total as u64, blob_cap).unwrap();
        w_z.write_range(0, &zeros).unwrap();
        let (stream_z, _) = w_z.finish().unwrap();
        assert_eq!(
            stream_z.read_bytes(&store_stream_z, 0, total).unwrap(),
            zeros
        );
        assert_eq!(
            stream_z.read_bytes(&store_stream_z, 0, total).unwrap(),
            full_z.read_bytes(&store_full_z, 0, total).unwrap()
        );
        assert_eq!(stream_z.root_blob(), full_z.root_blob());
    }

    #[test]
    fn extent_delta_writer_matches_write_delta_bytes() {
        let tmp = TestTempDir::new("stream-vs-delta");
        let total = 2 * EXTENT_LEAF_SPAN as usize; // 1 MiB
        let blob_cap = 32 * 1024;

        let mut base = vec![0u8; total];
        for (i, b) in base[0..64 * 1024].iter_mut().enumerate() {
            *b = ((i * 5 + 1) as u8).max(1);
        }
        for (i, b) in base[EXTENT_LEAF_SPAN as usize - 8192..EXTENT_LEAF_SPAN as usize + 32 * 1024]
            .iter_mut()
            .enumerate()
        {
            *b = ((i * 13 + 7) as u8).max(1);
        }

        let store_batch = LocalDirStore::open(tmp.path().join("batch")).unwrap();
        let store_stream = LocalDirStore::open(tmp.path().join("stream")).unwrap();
        let (base_batch, _) = ExtentTree::write_full(&store_batch, &base, blob_cap, &[]).unwrap();
        let (base_stream, _) = ExtentTree::write_full(&store_stream, &base, blob_cap, &[]).unwrap();

        // Dirty ranges: overwrite + zeroing + crossing the leaf boundary + writing into a hole.
        let d1 = vec![0x42u8; 8192]; // [4096..12288)
        let d2 = vec![0u8; 8192]; // [16384..24576) zeroing existing data
        let mut d3 = vec![0x77u8; 16 * 1024]; // [512K - 4K .. 512K + 12K) crossing leaf boundary
        d3[4096..8192].fill(0); // interior zero page
        let d4 = vec![0x99u8; 12 * 1024]; // [768K .. 780K) into previously zero region

        let dirty: &[(u64, &[u8])] = &[
            (4096, &d1),
            (16 * 1024, &d2),
            (EXTENT_LEAF_SPAN - 4096, &d3),
            (768 * 1024, &d4),
        ];

        let (delta_batch, _) = base_batch
            .write_delta(&store_batch, dirty, None, blob_cap)
            .unwrap();
        let mut dw = base_stream.delta_writer(&store_stream, blob_cap).unwrap();
        for &(off, bytes) in dirty {
            dw.write_range(off, bytes).unwrap();
        }
        let (delta_stream, _) = dw.finish().unwrap();

        let mut expected = base.clone();
        for &(off, bytes) in dirty {
            expected[off as usize..off as usize + bytes.len()].copy_from_slice(bytes);
        }
        assert_eq!(
            delta_stream.read_bytes(&store_stream, 0, total).unwrap(),
            expected
        );
        assert_eq!(
            delta_stream.read_bytes(&store_stream, 0, total).unwrap(),
            delta_batch.read_bytes(&store_batch, 0, total).unwrap()
        );
    }

    #[test]
    fn extent_delta_writer_reuses_untouched_leaf_and_internal_nodes_across_boundaries() {
        let tmp = TestTempDir::new("delta-boundaries");
        let store = LocalDirStore::open(tmp.path().join("store")).unwrap();
        let fanout = EXTENT_INTERNAL_FANOUT as u64;
        let internal_span = fanout * EXTENT_LEAF_SPAN; // 32 MiB per level-1 internal node
        let total = 3 * internal_span; // 96 MiB -> height 2 (3 level-1 internals under 1 root)
        let blob_cap = 32 * 1024;

        // Populate buckets across all 3 level-1 internal subtrees:
        // - internal (1, 0): buckets 0, 10, 11, 62, 63
        // - internal (1, 64): buckets 64, 65, 100
        // - internal (1, 128): buckets 128, 150
        let populated_buckets: &[u64] = &[0, 10, 11, 62, 63, 64, 65, 100, 128, 150];
        let mut bw = ExtentTree::writer(&store, total, blob_cap).unwrap();
        for &b in populated_buckets {
            let page = vec![(b as u8).wrapping_add(1); EXTENT_PAGE_SIZE as usize];
            bw.write_range(b * EXTENT_LEAF_SPAN, &page).unwrap();
        }
        let (base_tree, _) = bw.finish().unwrap();
        assert_eq!(base_tree.height(), 2);
        assert_eq!(base_tree.leaves.len(), populated_buckets.len());
        assert!(base_tree.internals.contains_key(&(1, 0)));
        assert!(base_tree.internals.contains_key(&(1, fanout)));
        assert!(base_tree.internals.contains_key(&(1, 2 * fanout)));
        assert!(base_tree.internals.contains_key(&(2, 0)));

        // Delta touching:
        // 1. Leaf boundary between bucket 10 and bucket 11 (within internal (1, 0)).
        // 2. Internal-node boundary between bucket 63 (last of internal (1, 0)) and bucket 64
        //    (first of internal (1, 64)).
        let leaf_cross_off = 11 * EXTENT_LEAF_SPAN - EXTENT_PAGE_SIZE;
        let leaf_cross_data = vec![0xaau8; (2 * EXTENT_PAGE_SIZE) as usize];
        let internal_cross_off = internal_span - EXTENT_PAGE_SIZE;
        let internal_cross_data = vec![0xbbu8; (2 * EXTENT_PAGE_SIZE) as usize];

        let mut dw = base_tree.delta_writer(&store, blob_cap).unwrap();
        dw.write_range(leaf_cross_off, &leaf_cross_data).unwrap();
        dw.write_range(internal_cross_off, &internal_cross_data)
            .unwrap();
        let (delta_tree, stats) = dw.finish().unwrap();

        let touched_buckets: &[u64] = &[10, 11, 63, 64];
        assert_eq!(
            stats.subtrees_reused,
            populated_buckets.len() - touched_buckets.len()
        );

        // Reload from persisted root to verify the actual stored tree nodes match in-memory state.
        let reloaded = ExtentTree::load(&store, delta_tree.root_blob(), total).unwrap();
        assert_eq!(reloaded.leaves, delta_tree.leaves);
        assert_eq!(reloaded.internals, delta_tree.internals);

        // Every untouched leaf keeps the exact base BlobId; every touched leaf has a new BlobId.
        for &b in populated_buckets {
            let base_id = base_tree.leaves[&b].0;
            let delta_id = reloaded.leaves[&b].0;
            if touched_buckets.contains(&b) {
                assert_ne!(delta_id, base_id, "touched leaf bucket {b} must be new");
            } else {
                assert_eq!(
                    delta_id, base_id,
                    "untouched leaf bucket {b} must reuse base BlobId"
                );
            }
        }

        // Internal nodes: (1, 0), (1, 64), and root (2, 0) are new; (1, 128) is reused by BlobId.
        assert_ne!(
            reloaded.internals[&(1, 0)],
            base_tree.internals[&(1, 0)],
            "touched internal (1, 0) must be new"
        );
        assert_ne!(
            reloaded.internals[&(1, fanout)],
            base_tree.internals[&(1, fanout)],
            "touched internal (1, 64) must be new"
        );
        assert_eq!(
            reloaded.internals[&(1, 2 * fanout)],
            base_tree.internals[&(1, 2 * fanout)],
            "untouched internal (1, 128) must reuse base BlobId"
        );
        assert_ne!(
            reloaded.internals[&(2, 0)],
            base_tree.internals[&(2, 0)],
            "root internal (2, 0) must be new"
        );

        // Verify bytes at the boundary crossings and at an untouched subtree.
        assert_eq!(
            reloaded
                .read_bytes(&store, leaf_cross_off, leaf_cross_data.len())
                .unwrap(),
            leaf_cross_data
        );
        assert_eq!(
            reloaded
                .read_bytes(&store, internal_cross_off, internal_cross_data.len())
                .unwrap(),
            internal_cross_data
        );
        assert_eq!(
            reloaded
                .read_bytes(&store, 128 * EXTENT_LEAF_SPAN, EXTENT_PAGE_SIZE as usize)
                .unwrap(),
            vec![129u8; EXTENT_PAGE_SIZE as usize]
        );
    }

    #[test]
    fn extent_delta_writer_rejects_overlapping_descending_unaligned_and_oob_ranges() {
        let tmp = TestTempDir::new("delta-reject");
        let store = LocalDirStore::open(tmp.path().join("store")).unwrap();
        let total = 32 * 1024u64;
        let blob_cap = 16 * 1024;
        let (base_tree, _) = ExtentTree::writer(&store, total, blob_cap)
            .unwrap()
            .finish()
            .unwrap();

        // Overlapping range: [4096..12288) followed by [8192..16384).
        let mut dw = base_tree.delta_writer(&store, blob_cap).unwrap();
        dw.write_range(4096, &[1u8; 8192]).unwrap();
        let err = dw
            .write_range(8192, &[2u8; 8192])
            .expect_err("overlapping range must be refused");
        assert!(
            matches!(err, BlobError::InvalidFormat(ref m) if m.contains("precedes cursor")),
            "expected overlapping precedes-cursor error, got {err:?}"
        );
        assert!(
            dw.write_range(12288, &[3u8; 4096])
                .unwrap_err()
                .to_string()
                .contains("poisoned")
        );
        assert!(dw.finish().unwrap_err().to_string().contains("poisoned"));

        // Descending range: [8192..12288) followed by [0..4096).
        let mut dw = base_tree.delta_writer(&store, blob_cap).unwrap();
        dw.write_range(8192, &[1u8; 4096]).unwrap();
        let err = dw
            .write_range(0, &[2u8; 4096])
            .expect_err("descending range must be refused");
        assert!(
            matches!(err, BlobError::InvalidFormat(ref m) if m.contains("precedes cursor")),
            "expected descending precedes-cursor error, got {err:?}"
        );

        // Unaligned guest_offset.
        let mut dw = base_tree.delta_writer(&store, blob_cap).unwrap();
        let err = dw
            .write_range(512, &[1u8; 4096])
            .expect_err("unaligned offset must be refused");
        assert!(
            matches!(err, BlobError::InvalidFormat(ref m) if m.contains("page aligned")),
            "expected page-aligned error for offset, got {err:?}"
        );

        // Unaligned data length.
        let mut dw = base_tree.delta_writer(&store, blob_cap).unwrap();
        let err = dw
            .write_range(0, &[1u8; 512])
            .expect_err("unaligned length must be refused");
        assert!(
            matches!(err, BlobError::InvalidFormat(ref m) if m.contains("page aligned")),
            "expected page-aligned error for len, got {err:?}"
        );

        // Out-of-range end > total_size.
        let mut dw = base_tree.delta_writer(&store, blob_cap).unwrap();
        let err = dw
            .write_range(total - 4096, &[1u8; 8192])
            .expect_err("out-of-range write must be refused");
        assert!(
            matches!(
                err,
                BlobError::OutOfBounds {
                    offset,
                    len: 8192,
                    total: t
                } if offset == total - 4096 && t == total
            ),
            "expected OutOfBounds, got {err:?}"
        );

        // Overflowing guest_offset + len.
        let mut dw = base_tree.delta_writer(&store, blob_cap).unwrap();
        let err = dw
            .write_range(u64::MAX - 4095, &[1u8; 4096])
            .expect_err("overflowing range must be refused");
        assert!(
            matches!(err, BlobError::OutOfBounds { .. }),
            "expected OutOfBounds on overflow, got {err:?}"
        );
    }
}
