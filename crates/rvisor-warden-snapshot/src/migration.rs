#![forbid(unsafe_code)]

//! M11 Live-Migration Kernel Prep:
//! - L1 transient peer-range migration manifests (`RVMG` wire codec)
//! - Chained-move peer-range residue tracker (`PeerResidueTracker`, `ResiduePullGuard`)
//! - L3 pre-copy background pass controller (`PreCopyPolicy`, `DirtySource`, `PeerRangePusher`, `PreCopySession`)
//! - L1 live-migration handover state machine with intent, monotonic placement epochs,
//!   lease/leader fencing, `CommitReceived` ack, and crash-injection hooks
//!   (`MigrationTransport`, `InMemoryMigrationTransport`, `SourceMigrationDriver`,
//!   `TargetMigrationDriver`, `MigrationCrashPoint`).

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;

use rvisor_blob::BlobId;
use rvisor_kernel_core::host;
use rvisor_kernel_frames::PAGE_SIZE;
use rvisor_protocol::{JobId, LeaderTerm, LeaseTerm, PlacementEpoch, WorkerId};

use crate::cpu_compat::GuestCpuFeatures;
use crate::error::SnapshotError;

/// Binary magic header for transient migration manifests (`"RVMG"`).
pub const MIGRATION_MANIFEST_MAGIC: [u8; 4] = *b"RVMG";

/// Current wire version for transient migration manifests.
pub const MIGRATION_MANIFEST_VERSION: u16 = 1;

/// Binary magic header for L1 migration control wire messages (`"RVMW"`).
pub const MIGRATION_WIRE_MAGIC: [u8; 4] = *b"RVMW";

/// Current wire protocol version for L1 migration control messages.
pub const MIGRATION_WIRE_VERSION: u16 = 1;

/// Maximum number of [`PeerRangeDescriptor`] entries permitted in one transient manifest.
pub const MAX_PEER_RANGES: usize = 65_536;

/// Maximum number of pinned [`GuestPageRange`] entries permitted in one transient manifest.
pub const MAX_PINNED_RANGES: usize = 16_384;

/// Maximum encoded byte length of a [`TransientMigrationManifest`] (16 MiB).
pub const MAX_MIGRATION_MANIFEST_BYTES: usize = 16 * 1024 * 1024;

/// Maximum encoded byte length of a single L1 [`MigrationMessage`] frame (16 MiB).
pub const MAX_MIGRATION_FRAME_BYTES: usize = 16 * 1024 * 1024;

const MAX_REASON_BYTES: usize = 4096;
const PAGE_SIZE_U64: u64 = PAGE_SIZE as u64;

// ===========================================================================
// Part 1: Peer-Range Descriptors, Transient Manifest Codec, & Residue Tracker
// ===========================================================================

/// Page-aligned guest virtual/physical page range within a memory space.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct GuestPageRange {
    /// Address-space / memory-space identifier.
    pub space_id: u64,
    /// Page-aligned starting guest address.
    pub guest_start: u64,
    /// Page-aligned non-zero byte length.
    pub len_bytes: u64,
}

impl GuestPageRange {
    /// Construct and validate a page-aligned, non-empty, non-overflowing guest page range.
    pub fn new(space_id: u64, guest_start: u64, len_bytes: u64) -> Result<Self, SnapshotError> {
        let range = Self {
            space_id,
            guest_start,
            len_bytes,
        };
        range.validate()?;
        Ok(range)
    }

    /// Validate page alignment, non-zero length, and absence of address overflow.
    pub fn validate(&self) -> Result<(), SnapshotError> {
        if self.len_bytes == 0 {
            return Err(SnapshotError::InvalidManifest(
                "guest page range len_bytes must be non-zero".into(),
            ));
        }
        if !self.guest_start.is_multiple_of(PAGE_SIZE_U64) {
            return Err(SnapshotError::InvalidManifest(format!(
                "guest_start {:#x} is not page-aligned ({PAGE_SIZE_U64} bytes)",
                self.guest_start
            )));
        }
        if !self.len_bytes.is_multiple_of(PAGE_SIZE_U64) {
            return Err(SnapshotError::InvalidManifest(format!(
                "len_bytes {:#x} is not page-aligned ({PAGE_SIZE_U64} bytes)",
                self.len_bytes
            )));
        }
        if self.guest_start.checked_add(self.len_bytes).is_none() {
            return Err(SnapshotError::InvalidManifest(format!(
                "guest page range overflows u64: start={:#x}, len={:#x}",
                self.guest_start, self.len_bytes
            )));
        }
        Ok(())
    }

    /// Exclusive end address (`guest_start + len_bytes`), checked for overflow.
    pub fn end_exclusive(&self) -> Result<u64, SnapshotError> {
        self.guest_start.checked_add(self.len_bytes).ok_or_else(|| {
            SnapshotError::InvalidManifest(format!(
                "guest page range overflows u64: start={:#x}, len={:#x}",
                self.guest_start, self.len_bytes
            ))
        })
    }
}

/// Sort, deduplicate, and coalesce overlapping or adjacent [`GuestPageRange`]s
/// into canonical non-overlapping ranges ordered by `(space_id, guest_start)`.
pub fn canonicalize_guest_ranges(
    ranges: impl IntoIterator<Item = GuestPageRange>,
) -> Result<Vec<GuestPageRange>, SnapshotError> {
    let mut sorted: Vec<GuestPageRange> = ranges.into_iter().collect();
    for r in &sorted {
        r.validate()?;
    }
    sorted.sort_unstable_by_key(|r| (r.space_id, r.guest_start, r.len_bytes));

    let mut out: Vec<GuestPageRange> = Vec::with_capacity(sorted.len());
    for r in sorted {
        let r_end = r.end_exclusive()?;
        if let Some(last) = out.last_mut()
            && last.space_id == r.space_id
        {
            let last_end = last.end_exclusive()?;
            if r.guest_start <= last_end {
                let merged_end = last_end.max(r_end);
                last.len_bytes = merged_end.checked_sub(last.guest_start).ok_or_else(|| {
                    SnapshotError::InvalidManifest("range merge underflow".into())
                })?;
                continue;
            }
        }
        out.push(r);
    }
    Ok(out)
}

/// Descriptor for an unhashed peer-backed page range held on a source worker
/// during and after an M11 live migration.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct PeerRangeDescriptor {
    /// Address-space / memory-space identifier.
    pub space_id: u64,
    /// Page-aligned guest start address.
    pub guest_start: u64,
    /// Page-aligned non-zero length in bytes.
    pub len_bytes: u64,
    /// Origin worker holding the unhashed pages for this range.
    pub source_worker_id: WorkerId,
    /// Capability token authorizing the target pager to pull this range.
    pub move_token: [u8; 32],
    /// Placement epoch under which this range was exported.
    pub placement_epoch: PlacementEpoch,
    /// Monotonic source-side generation number for this range.
    pub source_generation: u64,
    /// Identifier of the move that exported this peer hold (preserved across chained moves).
    pub origin_move_id: u64,
}

impl PeerRangeDescriptor {
    /// Validate page alignment, non-zero length, non-overflowing bounds, and origin IDs.
    pub fn validate(&self) -> Result<(), SnapshotError> {
        self.guest_range().validate()?;
        if self.source_worker_id == 0 {
            return Err(SnapshotError::InvalidManifest(
                "peer range source_worker_id must be non-zero".into(),
            ));
        }
        if self.origin_move_id == 0 {
            return Err(SnapshotError::InvalidManifest(
                "peer range origin_move_id must be non-zero".into(),
            ));
        }
        Ok(())
    }

    /// Return the underlying [`GuestPageRange`].
    #[inline]
    pub const fn guest_range(&self) -> GuestPageRange {
        GuestPageRange {
            space_id: self.space_id,
            guest_start: self.guest_start,
            len_bytes: self.len_bytes,
        }
    }

    /// Exclusive end address (`guest_start + len_bytes`), checked for overflow.
    pub fn end_exclusive(&self) -> Result<u64, SnapshotError> {
        self.guest_start.checked_add(self.len_bytes).ok_or_else(|| {
            SnapshotError::InvalidManifest(format!(
                "peer range overflows u64: start={:#x}, len={:#x}",
                self.guest_start, self.len_bytes
            ))
        })
    }

    /// Returns `true` if `self` and `other` belong to the same memory space and
    /// share identical origin peer metadata (so adjacent ranges may be coalesced).
    #[inline]
    pub fn same_origin(&self, other: &Self) -> bool {
        self.space_id == other.space_id
            && self.source_worker_id == other.source_worker_id
            && self.move_token == other.move_token
            && self.placement_epoch == other.placement_epoch
            && self.source_generation == other.source_generation
            && self.origin_move_id == other.origin_move_id
    }

    /// Return the [`ReleasedPeer`] identity owning this descriptor.
    #[inline]
    pub const fn peer_key(&self) -> ReleasedPeer {
        ReleasedPeer {
            move_id: self.origin_move_id,
            source_worker_id: self.source_worker_id,
        }
    }
}

/// Versioned, transient migration manifest (`RVMG`) describing unhashed peer ranges,
/// optional durable base manifest reference, placement epoch, move ID, and pinned ranges.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TransientMigrationManifest {
    /// Sandbox/job identifier being migrated.
    pub job_id: JobId,
    /// Unique non-zero identifier for this live migration attempt.
    pub move_id: u64,
    /// Target placement epoch (`from_epoch + 1`).
    pub placement_epoch: PlacementEpoch,
    /// Optional content-addressed base durable snapshot manifest.
    pub base_manifest_id: Option<BlobId>,
    /// Non-overlapping unhashed peer ranges to be lazily pulled or background-drained.
    pub peer_ranges: Vec<PeerRangeDescriptor>,
    /// Non-overlapping driver/GPU-pinned ranges captured at freeze.
    pub pinned_ranges: Vec<GuestPageRange>,
}

impl TransientMigrationManifest {
    /// Strictly validate all invariants: non-zero `move_id`, bounded counts,
    /// page alignment, checked bounds, and zero overlaps within each `space_id`.
    pub fn validate(&self) -> Result<(), SnapshotError> {
        if self.move_id == 0 {
            return Err(SnapshotError::InvalidManifest(
                "transient migration manifest move_id must be non-zero".into(),
            ));
        }
        if self.peer_ranges.len() > MAX_PEER_RANGES {
            return Err(SnapshotError::InvalidManifest(format!(
                "peer_ranges count {} exceeds limit {MAX_PEER_RANGES}",
                self.peer_ranges.len()
            )));
        }
        if self.pinned_ranges.len() > MAX_PINNED_RANGES {
            return Err(SnapshotError::InvalidManifest(format!(
                "pinned_ranges count {} exceeds limit {MAX_PINNED_RANGES}",
                self.pinned_ranges.len()
            )));
        }

        // Validate and check for overlapping peer ranges per space_id.
        let mut peer_order: Vec<(u64, u64, u64)> = Vec::with_capacity(self.peer_ranges.len());
        for desc in &self.peer_ranges {
            desc.validate()?;
            let end = desc.end_exclusive()?;
            peer_order.push((desc.space_id, desc.guest_start, end));
        }
        peer_order.sort_unstable_by_key(|&(space, start, end)| (space, start, end));
        for pair in peer_order.windows(2) {
            let (s0, _, e0) = pair[0];
            let (s1, start1, _) = pair[1];
            if s0 == s1 && start1 < e0 {
                return Err(SnapshotError::InvalidManifest(format!(
                    "overlapping peer ranges in space {s0}: previous ends at {e0:#x}, next starts at {start1:#x}"
                )));
            }
        }

        // Validate and check for overlapping pinned ranges per space_id.
        let mut pinned_order: Vec<(u64, u64, u64)> = Vec::with_capacity(self.pinned_ranges.len());
        for r in &self.pinned_ranges {
            r.validate()?;
            let end = r.end_exclusive()?;
            pinned_order.push((r.space_id, r.guest_start, end));
        }
        pinned_order.sort_unstable_by_key(|&(space, start, end)| (space, start, end));
        for pair in pinned_order.windows(2) {
            let (s0, _, e0) = pair[0];
            let (s1, start1, _) = pair[1];
            if s0 == s1 && start1 < e0 {
                return Err(SnapshotError::InvalidManifest(format!(
                    "overlapping pinned ranges in space {s0}: previous ends at {e0:#x}, next starts at {start1:#x}"
                )));
            }
        }

        // Verify total peer bytes fits in u64.
        let _ = self.total_peer_bytes()?;
        Ok(())
    }

    /// Checked total byte length of all `peer_ranges` in this manifest.
    pub fn total_peer_bytes(&self) -> Result<u64, SnapshotError> {
        let mut total: u64 = 0;
        for desc in &self.peer_ranges {
            total = total.checked_add(desc.len_bytes).ok_or_else(|| {
                SnapshotError::InvalidManifest("total peer_ranges bytes overflows u64".into())
            })?;
        }
        Ok(total)
    }

    /// Encode this manifest into a versioned `RVMG` binary payload.
    pub fn encode(&self) -> Result<Vec<u8>, SnapshotError> {
        self.validate()?;
        let mut out = Vec::with_capacity(
            64 + self.peer_ranges.len().saturating_mul(88)
                + self.pinned_ranges.len().saturating_mul(24),
        );
        out.extend_from_slice(&MIGRATION_MANIFEST_MAGIC);
        out.extend_from_slice(&MIGRATION_MANIFEST_VERSION.to_le_bytes());
        out.extend_from_slice(&self.job_id.to_le_bytes());
        out.extend_from_slice(&self.move_id.to_le_bytes());
        out.extend_from_slice(&self.placement_epoch.0.to_le_bytes());

        match &self.base_manifest_id {
            None => out.push(0),
            Some(id) => {
                out.push(1);
                out.extend_from_slice(&id.to_bytes());
            }
        }

        let peer_count = u32::try_from(self.peer_ranges.len()).map_err(|_| {
            SnapshotError::InvalidManifest("peer_ranges count exceeds u32::MAX".into())
        })?;
        out.extend_from_slice(&peer_count.to_le_bytes());
        for desc in &self.peer_ranges {
            out.extend_from_slice(&desc.space_id.to_le_bytes());
            out.extend_from_slice(&desc.guest_start.to_le_bytes());
            out.extend_from_slice(&desc.len_bytes.to_le_bytes());
            out.extend_from_slice(&desc.source_worker_id.to_le_bytes());
            out.extend_from_slice(&desc.move_token);
            out.extend_from_slice(&desc.placement_epoch.0.to_le_bytes());
            out.extend_from_slice(&desc.source_generation.to_le_bytes());
            out.extend_from_slice(&desc.origin_move_id.to_le_bytes());
        }

        let pinned_count = u32::try_from(self.pinned_ranges.len()).map_err(|_| {
            SnapshotError::InvalidManifest("pinned_ranges count exceeds u32::MAX".into())
        })?;
        out.extend_from_slice(&pinned_count.to_le_bytes());
        for r in &self.pinned_ranges {
            out.extend_from_slice(&r.space_id.to_le_bytes());
            out.extend_from_slice(&r.guest_start.to_le_bytes());
            out.extend_from_slice(&r.len_bytes.to_le_bytes());
        }

        if out.len() > MAX_MIGRATION_MANIFEST_BYTES {
            return Err(SnapshotError::InvalidManifest(format!(
                "encoded transient migration manifest exceeds max size: {} > {MAX_MIGRATION_MANIFEST_BYTES}",
                out.len()
            )));
        }
        Ok(out)
    }

    /// Decode and strictly validate a versioned `RVMG` binary payload.
    pub fn decode(bytes: &[u8]) -> Result<Self, SnapshotError> {
        if bytes.len() > MAX_MIGRATION_MANIFEST_BYTES {
            return Err(SnapshotError::InvalidManifest(format!(
                "transient migration manifest exceeds max size: {} > {MAX_MIGRATION_MANIFEST_BYTES}",
                bytes.len()
            )));
        }
        let mut cursor = bytes;
        let magic = take_fixed_manifest::<4>(&mut cursor, "magic")?;
        if magic != MIGRATION_MANIFEST_MAGIC {
            return Err(SnapshotError::InvalidManifest(format!(
                "invalid transient migration manifest magic: expected {:?}, got {:?}",
                MIGRATION_MANIFEST_MAGIC, magic
            )));
        }
        let version = u16::from_le_bytes(take_fixed_manifest::<2>(&mut cursor, "version")?);
        if version != MIGRATION_MANIFEST_VERSION {
            return Err(SnapshotError::InvalidManifest(format!(
                "unsupported transient migration manifest version {version} (expected {MIGRATION_MANIFEST_VERSION})"
            )));
        }

        let job_id = JobId::from_le_bytes(take_fixed_manifest::<{ JobId::WIRE_LEN }>(
            &mut cursor,
            "job_id",
        )?);
        let move_id = u64::from_le_bytes(take_fixed_manifest::<8>(&mut cursor, "move_id")?);
        let placement_epoch = PlacementEpoch(u64::from_le_bytes(take_fixed_manifest::<8>(
            &mut cursor,
            "placement_epoch",
        )?));

        let has_base = take_fixed_manifest::<1>(&mut cursor, "has_base_manifest")?[0];
        let base_manifest_id = match has_base {
            0 => None,
            1 => {
                let raw =
                    take_fixed_manifest::<{ BlobId::WIRE_LEN }>(&mut cursor, "base_manifest_id")?;
                Some(BlobId::from_bytes(raw))
            }
            other => {
                return Err(SnapshotError::InvalidManifest(format!(
                    "invalid has_base_manifest flag {other}"
                )));
            }
        };

        let peer_count =
            u32::from_le_bytes(take_fixed_manifest::<4>(&mut cursor, "peer_count")?) as usize;
        if peer_count > MAX_PEER_RANGES {
            return Err(SnapshotError::InvalidManifest(format!(
                "peer_count {peer_count} exceeds limit {MAX_PEER_RANGES}"
            )));
        }
        let mut peer_ranges = Vec::with_capacity(peer_count.min(1024));
        for _ in 0..peer_count {
            let space_id =
                u64::from_le_bytes(take_fixed_manifest::<8>(&mut cursor, "peer.space_id")?);
            let guest_start =
                u64::from_le_bytes(take_fixed_manifest::<8>(&mut cursor, "peer.guest_start")?);
            let len_bytes =
                u64::from_le_bytes(take_fixed_manifest::<8>(&mut cursor, "peer.len_bytes")?);
            let source_worker_id = u64::from_le_bytes(take_fixed_manifest::<8>(
                &mut cursor,
                "peer.source_worker_id",
            )?);
            let move_token = take_fixed_manifest::<32>(&mut cursor, "peer.move_token")?;
            let p_epoch = PlacementEpoch(u64::from_le_bytes(take_fixed_manifest::<8>(
                &mut cursor,
                "peer.placement_epoch",
            )?));
            let source_generation = u64::from_le_bytes(take_fixed_manifest::<8>(
                &mut cursor,
                "peer.source_generation",
            )?);
            let origin_move_id = u64::from_le_bytes(take_fixed_manifest::<8>(
                &mut cursor,
                "peer.origin_move_id",
            )?);
            peer_ranges.push(PeerRangeDescriptor {
                space_id,
                guest_start,
                len_bytes,
                source_worker_id,
                move_token,
                placement_epoch: p_epoch,
                source_generation,
                origin_move_id,
            });
        }

        let pinned_count =
            u32::from_le_bytes(take_fixed_manifest::<4>(&mut cursor, "pinned_count")?) as usize;
        if pinned_count > MAX_PINNED_RANGES {
            return Err(SnapshotError::InvalidManifest(format!(
                "pinned_count {pinned_count} exceeds limit {MAX_PINNED_RANGES}"
            )));
        }
        let mut pinned_ranges = Vec::with_capacity(pinned_count.min(1024));
        for _ in 0..pinned_count {
            let space_id =
                u64::from_le_bytes(take_fixed_manifest::<8>(&mut cursor, "pinned.space_id")?);
            let guest_start =
                u64::from_le_bytes(take_fixed_manifest::<8>(&mut cursor, "pinned.guest_start")?);
            let len_bytes =
                u64::from_le_bytes(take_fixed_manifest::<8>(&mut cursor, "pinned.len_bytes")?);
            pinned_ranges.push(GuestPageRange {
                space_id,
                guest_start,
                len_bytes,
            });
        }

        if !cursor.is_empty() {
            return Err(SnapshotError::InvalidManifest(format!(
                "trailing {} bytes after transient migration manifest",
                cursor.len()
            )));
        }

        let manifest = Self {
            job_id,
            move_id,
            placement_epoch,
            base_manifest_id,
            peer_ranges,
            pinned_ranges,
        };
        manifest.validate()?;
        Ok(manifest)
    }
}

fn take_fixed_manifest<const N: usize>(
    cursor: &mut &[u8],
    field: &str,
) -> Result<[u8; N], SnapshotError> {
    if cursor.len() < N {
        return Err(SnapshotError::InvalidManifest(format!(
            "truncated transient migration manifest while reading {field} (need {N} bytes, have {})",
            cursor.len()
        )));
    }
    let (head, rest) = cursor.split_at(N);
    *cursor = rest;
    let mut out = [0u8; N];
    out.copy_from_slice(head);
    Ok(out)
}

/// Identifies a source peer whose last unpulled range has just been drained,
/// signaling the target pager to issue a peer `release`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct ReleasedPeer {
    /// Origin move identifier under which the peer hold was created.
    pub move_id: u64,
    /// Source worker identifier holding the unhashed pages.
    pub source_worker_id: WorkerId,
}

#[derive(Debug, Default)]
struct ResidueInner {
    /// Non-overlapping unpulled peer ranges indexed by `space_id -> guest_start`.
    spaces: BTreeMap<u64, BTreeMap<u64, PeerRangeDescriptor>>,
    /// Remaining unpulled bytes per `(move_id, source_worker_id)`.
    peer_bytes: HashMap<ReleasedPeer, u64>,
    /// Total outstanding unpulled bytes across all spaces and origin peers.
    total_pending_bytes: u64,
    /// Number of active [`ResiduePullGuard`] handles currently in flight.
    active_pull_guards: usize,
}

impl ResidueInner {
    fn insert_coalesced(&mut self, desc: PeerRangeDescriptor) -> Result<(), SnapshotError> {
        let new_start = desc.guest_start;
        let new_end = desc.end_exclusive()?;

        let space_map = self.spaces.entry(desc.space_id).or_default();

        // Check predecessor for overlap or coalescing.
        let prev_key = space_map
            .range(..=new_start)
            .next_back()
            .map(|(&k, &v)| (k, v));
        if let Some((_, prev)) = prev_key {
            let prev_end = prev.end_exclusive()?;
            if new_start < prev_end {
                return Err(SnapshotError::InvalidManifest(format!(
                    "overlapping residue range in space {}: existing [{:#x}, {:#x}) overlaps new [{:#x}, {:#x})",
                    desc.space_id, prev.guest_start, prev_end, new_start, new_end
                )));
            }
        }

        // Check successor for overlap.
        let next_key = space_map.range(new_start..).next().map(|(&k, &v)| (k, v));
        if let Some((_, next)) = next_key
            && new_end > next.guest_start
        {
            return Err(SnapshotError::InvalidManifest(format!(
                "overlapping residue range in space {}: new [{:#x}, {:#x}) overlaps existing [{:#x}, ..)",
                desc.space_id, new_start, new_end, next.guest_start
            )));
        }

        let peer = desc.peer_key();
        let new_total = self
            .total_pending_bytes
            .checked_add(desc.len_bytes)
            .ok_or_else(|| {
                SnapshotError::InvalidManifest("residue total_pending_bytes overflow".into())
            })?;
        let prev_peer_bytes = self.peer_bytes.get(&peer).copied().unwrap_or(0);
        let new_peer_bytes = prev_peer_bytes
            .checked_add(desc.len_bytes)
            .ok_or_else(|| SnapshotError::InvalidManifest("residue peer_bytes overflow".into()))?;

        // Merge with adjacent predecessor / successor if same origin.
        let mut merged = desc;
        if let Some((pk, prev)) = prev_key {
            let prev_end = prev.end_exclusive()?;
            if prev_end == merged.guest_start && prev.same_origin(&merged) {
                space_map.remove(&pk);
                merged.guest_start = prev.guest_start;
                merged.len_bytes =
                    merged
                        .len_bytes
                        .checked_add(prev.len_bytes)
                        .ok_or_else(|| {
                            SnapshotError::InvalidManifest("coalesced range len overflow".into())
                        })?;
            }
        }
        if let Some((nk, next)) = next_key {
            let merged_end = merged.end_exclusive()?;
            if merged_end == next.guest_start && merged.same_origin(&next) {
                space_map.remove(&nk);
                merged.len_bytes =
                    merged
                        .len_bytes
                        .checked_add(next.len_bytes)
                        .ok_or_else(|| {
                            SnapshotError::InvalidManifest("coalesced range len overflow".into())
                        })?;
            }
        }

        space_map.insert(merged.guest_start, merged);
        self.total_pending_bytes = new_total;
        self.peer_bytes.insert(peer, new_peer_bytes);
        Ok(())
    }

    fn subtract_range(
        &mut self,
        space_id: u64,
        pull_start: u64,
        pull_end: u64,
    ) -> Result<Vec<ReleasedPeer>, SnapshotError> {
        let Some(space_map) = self.spaces.get_mut(&space_id) else {
            return Ok(Vec::new());
        };

        // Collect all keys whose intervals intersect [pull_start, pull_end).
        let mut intersecting: Vec<u64> = Vec::new();
        if let Some((&k, &prev)) = space_map.range(..=pull_start).next_back() {
            let prev_end = prev.end_exclusive()?;
            if prev_end > pull_start {
                intersecting.push(k);
            }
        }
        for (&k, _) in space_map.range(pull_start..pull_end) {
            if intersecting.last().copied() != Some(k) {
                intersecting.push(k);
            }
        }

        let mut released: Vec<ReleasedPeer> = Vec::new();

        for key in intersecting {
            let Some(desc) = space_map.remove(&key) else {
                continue;
            };
            let d_start = desc.guest_start;
            let d_end = desc.end_exclusive()?;

            let ov_start = d_start.max(pull_start);
            let ov_end = d_end.min(pull_end);
            if ov_start >= ov_end {
                space_map.insert(d_start, desc);
                continue;
            }
            let removed = ov_end - ov_start;

            // Left remainder [d_start, ov_start).
            if d_start < ov_start {
                let mut left = desc;
                left.len_bytes = ov_start - d_start;
                space_map.insert(left.guest_start, left);
            }
            // Right remainder [ov_end, d_end).
            if ov_end < d_end {
                let mut right = desc;
                right.guest_start = ov_end;
                right.len_bytes = d_end - ov_end;
                space_map.insert(right.guest_start, right);
            }

            self.total_pending_bytes = self.total_pending_bytes.saturating_sub(removed);
            let peer = desc.peer_key();
            if let Some(rem) = self.peer_bytes.get_mut(&peer) {
                *rem = rem.saturating_sub(removed);
                if *rem == 0 {
                    self.peer_bytes.remove(&peer);
                    released.push(peer);
                }
            }
        }

        if space_map.is_empty() {
            self.spaces.remove(&space_id);
        }

        released.sort_unstable();
        released.dedup();
        Ok(released)
    }
}

#[derive(Debug, Default)]
struct ResidueState {
    inner: Mutex<ResidueInner>,
    drained_cv: Condvar,
}

/// Thread-safe tracker of outstanding unpulled peer-backed memory ranges across
/// one or multiple chained live migrations (`A -> B -> C`).
///
/// Enforces the M11 invariant:
/// - **Voluntary operations** (voluntary moves, durable snapshots, warden upgrades)
///   must wait until `pending_residue_bytes() == 0` ([`Self::can_start_voluntary_op`],
///   [`Self::wait_until_drained`]).
/// - **Involuntary/evacuation moves** may proceed immediately by forwarding
///   unpulled origin peer ranges via [`Self::export_chained_residue`].
#[derive(Clone, Debug, Default)]
pub struct PeerResidueTracker {
    state: Arc<ResidueState>,
}

impl PeerResidueTracker {
    /// Create an empty [`PeerResidueTracker`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Register all `peer_ranges` from a validated [`TransientMigrationManifest`].
    pub fn register_manifest(
        &self,
        manifest: &TransientMigrationManifest,
    ) -> Result<(), SnapshotError> {
        manifest.validate()?;
        self.register_ranges(&manifest.peer_ranges)
    }

    /// Register a slice of [`PeerRangeDescriptor`]s atomically (all-or-nothing on error).
    pub fn register_ranges(&self, ranges: &[PeerRangeDescriptor]) -> Result<(), SnapshotError> {
        for r in ranges {
            r.validate()?;
        }
        let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());

        // Validate against current state by staging into a temporary clone on non-empty
        // batches only if needed; check overlaps directly first for all-or-nothing safety.
        let mut staging: BTreeMap<u64, Vec<(u64, u64)>> = BTreeMap::new();
        for r in ranges {
            let end = r.end_exclusive()?;
            if let Some(space_map) = inner.spaces.get(&r.space_id) {
                if let Some((_, prev)) = space_map.range(..=r.guest_start).next_back()
                    && r.guest_start < prev.end_exclusive()?
                {
                    return Err(SnapshotError::InvalidManifest(format!(
                        "peer range [{:#x}, {:#x}) in space {} overlaps existing residue",
                        r.guest_start, end, r.space_id
                    )));
                }
                if let Some((_, next)) = space_map.range(r.guest_start..).next()
                    && end > next.guest_start
                {
                    return Err(SnapshotError::InvalidManifest(format!(
                        "peer range [{:#x}, {:#x}) in space {} overlaps existing residue",
                        r.guest_start, end, r.space_id
                    )));
                }
            }
            staging
                .entry(r.space_id)
                .or_default()
                .push((r.guest_start, end));
        }
        for (space_id, mut spans) in staging {
            spans.sort_unstable();
            for pair in spans.windows(2) {
                if pair[1].0 < pair[0].1 {
                    return Err(SnapshotError::InvalidManifest(format!(
                        "overlapping peer ranges in batch for space {space_id}"
                    )));
                }
            }
        }

        // Verify no total_pending_bytes overflow before mutating.
        let mut add_bytes: u64 = 0;
        for r in ranges {
            add_bytes = add_bytes.checked_add(r.len_bytes).ok_or_else(|| {
                SnapshotError::InvalidManifest("batch residue bytes overflow".into())
            })?;
        }
        if inner.total_pending_bytes.checked_add(add_bytes).is_none() {
            return Err(SnapshotError::InvalidManifest(
                "total residue bytes would overflow u64".into(),
            ));
        }

        for &r in ranges {
            inner.insert_coalesced(r)?;
        }
        Ok(())
    }

    /// Mark `[guest_start, guest_start + len_bytes)` in `space_id` as pulled,
    /// splitting any partially-covered peer ranges while preserving exact origin metadata.
    ///
    /// Returns all `(move_id, source_worker_id)` peers whose remaining byte count
    /// reached zero so the caller can issue pager `release` RPCs.
    pub fn mark_pulled(
        &self,
        space_id: u64,
        guest_start: u64,
        len_bytes: u64,
    ) -> Result<Vec<ReleasedPeer>, SnapshotError> {
        let range = GuestPageRange::new(space_id, guest_start, len_bytes)?;
        let pull_end = range.end_exclusive()?;

        let (released, is_drained) = {
            let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            let released = inner.subtract_range(space_id, guest_start, pull_end)?;
            (released, inner.total_pending_bytes == 0)
        };

        if is_drained {
            self.state.drained_cv.notify_all();
        }
        Ok(released)
    }

    /// Begin an in-flight pull guarded by a [`ResiduePullGuard`].
    ///
    /// If the guard is dropped without calling [`ResiduePullGuard::complete`],
    /// the range remains tracked as unpulled.
    pub fn begin_pull(
        &self,
        space_id: u64,
        guest_start: u64,
        len_bytes: u64,
    ) -> Result<ResiduePullGuard, SnapshotError> {
        let range = GuestPageRange::new(space_id, guest_start, len_bytes)?;
        {
            let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.active_pull_guards = inner.active_pull_guards.saturating_add(1);
        }
        Ok(ResiduePullGuard {
            tracker: self.clone(),
            range,
            completed: false,
        })
    }

    /// Total outstanding unpulled residue bytes across all origin peers.
    pub fn pending_residue_bytes(&self) -> u64 {
        self.state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .total_pending_bytes
    }

    /// Number of distinct `(move_id, source_worker_id)` origin peers still holding
    /// at least one unpulled page.
    pub fn pending_peer_count(&self) -> usize {
        self.state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .peer_bytes
            .len()
    }

    /// Number of active [`ResiduePullGuard`] handles currently in flight.
    pub fn active_pull_guards(&self) -> usize {
        self.state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_pull_guards
    }

    /// Snapshot of all currently unpulled [`PeerRangeDescriptor`]s sorted by
    /// `(space_id, guest_start)`.
    pub fn pending_ranges(&self) -> Vec<PeerRangeDescriptor> {
        let inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for space_map in inner.spaces.values() {
            out.extend(space_map.values().copied());
        }
        out
    }

    /// Returns `true` iff a voluntary operation (voluntary move, durable snapshot,
    /// or warden upgrade) is permitted to start (`pending_residue_bytes() == 0`).
    pub fn can_start_voluntary_op(&self) -> bool {
        self.pending_residue_bytes() == 0
    }

    /// Block until `pending_residue_bytes() == 0` or `timeout` elapses.
    ///
    /// Uses `rvisor_kernel_core::host().monotonic_nanos()` (Rule H1) and a
    /// `Condvar` to handle spurious wakeups without holding locks across callbacks.
    /// Returns `true` if drained, `false` if timed out.
    pub fn wait_until_drained(&self, timeout: Duration) -> bool {
        let timeout_ns = u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX);
        let deadline_ns = host().monotonic_nanos().saturating_add(timeout_ns);

        let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        while inner.total_pending_bytes > 0 {
            let now_ns = host().monotonic_nanos();
            if now_ns >= deadline_ns {
                return false;
            }
            let remaining = Duration::from_nanos(deadline_ns.saturating_sub(now_ns));
            let (guard, wait_res) = self
                .state
                .drained_cv
                .wait_timeout(inner, remaining)
                .unwrap_or_else(|e| e.into_inner());
            inner = guard;
            if inner.total_pending_bytes == 0 {
                return true;
            }
            if wait_res.timed_out() && host().monotonic_nanos() >= deadline_ns {
                return false;
            }
        }
        true
    }

    /// Export remaining unpulled origin peer ranges combined with `local_dirty`
    /// ranges owned by `local_worker_id` for an involuntary/evacuation chained
    /// move (`A -> B -> C`).
    ///
    /// - Unpulled ranges from `A` preserve `A`'s exact `source_worker_id`,
    ///   `move_token`, `placement_epoch`, `source_generation`, and `origin_move_id`.
    /// - Any bytes in `local_dirty` are emitted with `local_worker_id` and the new
    ///   move's metadata (and subtracted from any overlapping forwarded residue so
    ///   the exported descriptor list is guaranteed non-overlapping).
    /// - Adjacent descriptors sharing identical origin metadata are coalesced.
    pub fn export_chained_residue(
        &self,
        local_dirty: &[GuestPageRange],
        local_worker_id: WorkerId,
        new_move_id: u64,
        new_move_token: [u8; 32],
        new_epoch: PlacementEpoch,
        new_generation: u64,
    ) -> Result<Vec<PeerRangeDescriptor>, SnapshotError> {
        if local_worker_id == 0 {
            return Err(SnapshotError::InvalidManifest(
                "local_worker_id must be non-zero".into(),
            ));
        }
        if new_move_id == 0 {
            return Err(SnapshotError::InvalidManifest(
                "new_move_id must be non-zero".into(),
            ));
        }
        let canonical_local = canonicalize_guest_ranges(local_dirty.iter().copied())?;

        // Snapshot current unpulled residue into a local working ResidueInner so we
        // can subtract local_dirty cleanly without mutating live tracker state.
        let mut working = ResidueInner::default();
        {
            let inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            for space_map in inner.spaces.values() {
                for &desc in space_map.values() {
                    working.insert_coalesced(desc)?;
                }
            }
        }

        for r in &canonical_local {
            let end = r.end_exclusive()?;
            let _ = working.subtract_range(r.space_id, r.guest_start, end)?;
            working.insert_coalesced(PeerRangeDescriptor {
                space_id: r.space_id,
                guest_start: r.guest_start,
                len_bytes: r.len_bytes,
                source_worker_id: local_worker_id,
                move_token: new_move_token,
                placement_epoch: new_epoch,
                source_generation: new_generation,
                origin_move_id: new_move_id,
            })?;
        }

        let mut out = Vec::new();
        for space_map in working.spaces.values() {
            out.extend(space_map.values().copied());
        }
        Ok(out)
    }
}

/// RAII guard for an in-flight peer-range pull.
///
/// Calling [`Self::complete`] marks the range as pulled in the owning
/// [`PeerResidueTracker`] and returns any newly-released source peers.
/// Dropping without calling `complete` leaves the range pending so it can be
/// retried or forwarded on an evacuation move.
#[derive(Debug)]
pub struct ResiduePullGuard {
    tracker: PeerResidueTracker,
    range: GuestPageRange,
    completed: bool,
}

impl ResiduePullGuard {
    /// Return the guest page range covered by this pull guard.
    #[inline]
    pub const fn range(&self) -> GuestPageRange {
        self.range
    }

    /// Mark the guarded range as pulled and release the active pull guard.
    pub fn complete(mut self) -> Result<Vec<ReleasedPeer>, SnapshotError> {
        self.completed = true;
        let res = self.tracker.mark_pulled(
            self.range.space_id,
            self.range.guest_start,
            self.range.len_bytes,
        );
        self.decrement_guard();
        res
    }

    fn decrement_guard(&self) {
        let mut inner = self
            .tracker
            .state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        inner.active_pull_guards = inner.active_pull_guards.saturating_sub(1);
    }
}

impl Drop for ResiduePullGuard {
    fn drop(&mut self) {
        if !self.completed {
            self.decrement_guard();
        }
    }
}

// ===========================================================================
// Part 2: L3 Pre-Copy Background Pass Controller
// ===========================================================================

/// Policy controlling iterative L3 pre-copy background rounds before STW freeze.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct PreCopyPolicy {
    /// Maximum number of pre-copy rounds to execute before entering freeze.
    pub max_rounds: u32,
    /// Stop early when a round's dirty set drops at or below this byte threshold.
    pub stop_threshold_bytes: u64,
    /// Maximum cumulative bytes to push across all pre-copy rounds (`0` = unlimited).
    pub max_total_bytes: u64,
    /// Minimum fractional dirty-set reduction required between consecutive rounds
    /// (in `0.0..=1.0`, e.g. `0.15` requires at least 15% reduction to avoid stalling).
    pub min_progress_ratio: f64,
    /// Number of consecutive stalled rounds before stopping with [`PreCopyStopReason::Stalled`].
    pub max_consecutive_stalls: u32,
    /// Optional absolute monotonic deadline in nanoseconds (`host().monotonic_nanos()`).
    pub deadline_ns: Option<u64>,
    /// Safety margin before `deadline_ns` reserved for STW freeze + manifest handoff.
    pub freeze_reserve_ns: u64,
}

impl PreCopyPolicy {
    /// Sensible default policy for voluntary live migrations.
    pub const fn default_voluntary() -> Self {
        Self {
            max_rounds: 8,
            stop_threshold_bytes: 2 * 1024 * 1024, // 2 MiB
            max_total_bytes: 0,
            min_progress_ratio: 0.15,
            max_consecutive_stalls: 2,
            deadline_ns: None,
            freeze_reserve_ns: 0,
        }
    }

    /// Policy configured with an interruption/evacuation monotonic deadline.
    pub const fn evacuation(deadline_ns: u64, freeze_reserve_ns: u64) -> Self {
        Self {
            max_rounds: 8,
            stop_threshold_bytes: 2 * 1024 * 1024,
            max_total_bytes: 0,
            min_progress_ratio: 0.15,
            max_consecutive_stalls: 1,
            deadline_ns: Some(deadline_ns),
            freeze_reserve_ns,
        }
    }
}

/// Reason why [`PreCopySession::run_passes`] stopped iterating and handed off to freeze.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PreCopyStopReason {
    /// Dirty set converged to `<= stop_threshold_bytes` (or zero dirty pages).
    Converged,
    /// Executed `policy.max_rounds` rounds.
    MaxRoundsReached,
    /// Cumulative pushed bytes reached `policy.max_total_bytes`.
    MaxBytesReached,
    /// Dirty rate failed to drop by `policy.min_progress_ratio`.
    Stalled,
    /// Monotonic clock approached `policy.deadline_ns - policy.freeze_reserve_ns`.
    DeadlineApproaching,
}

/// Per-round telemetry recorded by [`PreCopySession`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PreCopyRoundStats {
    pub round: u32,
    pub dirty_bytes: u64,
    pub pushed_bytes: u64,
    pub ranges_pushed: usize,
    pub duration_ns: u64,
}

/// Aggregate statistics returned by [`PreCopySession::run_passes`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreCopyStats {
    pub rounds_completed: u32,
    pub dirty_bytes_per_round: Vec<u64>,
    pub round_details: Vec<PreCopyRoundStats>,
    pub total_bytes_pushed: u64,
    pub total_ranges_pushed: u64,
    pub total_duration_ns: u64,
    pub stop_reason: PreCopyStopReason,
}

/// Source of dirty guest page ranges and driver/GPU-pinned ranges for L3 pre-copy.
///
/// Abstracts both hardware/KVM `take_dirty` bitmaps and write-protect fault trackers.
/// [`Self::pinned_ranges`] are always merged into the final post-STW freeze residue set
/// so DMA/driver-pinned pages are never missed.
pub trait DirtySource {
    /// Sample and clear the current set of dirty guest page ranges.
    fn take_dirty_ranges(&mut self) -> Result<Vec<GuestPageRange>, SnapshotError>;

    /// Return any driver/GPU-pinned guest page ranges that may be mutated outside
    /// normal page-table dirty tracking and must always be included at freeze.
    fn pinned_ranges(&self) -> Vec<GuestPageRange>;
}

/// Sink for streaming unhashed dirty page ranges to the target peer worker during L3 pre-copy.
pub trait PeerRangePusher {
    /// Push one page-aligned dirty range to the target peer, returning bytes pushed.
    fn push_range(&mut self, range: GuestPageRange) -> Result<u64, SnapshotError>;
}

/// Iterative L3 pre-copy background pass controller.
#[derive(Clone, Debug)]
pub struct PreCopySession {
    policy: PreCopyPolicy,
}

impl PreCopySession {
    /// Create a new [`PreCopySession`] with the given [`PreCopyPolicy`].
    pub const fn new(policy: PreCopyPolicy) -> Self {
        Self { policy }
    }

    /// Return the configured [`PreCopyPolicy`].
    #[inline]
    pub const fn policy(&self) -> &PreCopyPolicy {
        &self.policy
    }

    #[inline]
    fn deadline_reached(&self, now_ns: u64) -> bool {
        match self.policy.deadline_ns {
            Some(deadline) => now_ns.saturating_add(self.policy.freeze_reserve_ns) >= deadline,
            None => false,
        }
    }

    /// Run iterative pre-copy background rounds until convergence, stall, byte/round
    /// cap, or evacuation deadline.
    pub fn run_passes(
        &mut self,
        dirty: &mut dyn DirtySource,
        pusher: &mut dyn PeerRangePusher,
    ) -> Result<PreCopyStats, SnapshotError> {
        let session_start_ns = host().monotonic_nanos();
        let mut rounds_completed: u32 = 0;
        let mut dirty_bytes_per_round: Vec<u64> = Vec::new();
        let mut round_details: Vec<PreCopyRoundStats> = Vec::new();
        let mut total_bytes_pushed: u64 = 0;
        let mut total_ranges_pushed: u64 = 0;
        let mut prev_dirty_bytes: Option<u64> = None;
        let mut consecutive_stalls: u32 = 0;

        let stall_limit = self.policy.max_consecutive_stalls.max(1);
        let progress_ratio = if self.policy.min_progress_ratio.is_finite() {
            self.policy.min_progress_ratio.clamp(0.0, 1.0)
        } else {
            0.0
        };

        let stop_reason = loop {
            let now_ns = host().monotonic_nanos();
            if self.deadline_reached(now_ns) {
                break PreCopyStopReason::DeadlineApproaching;
            }
            if rounds_completed >= self.policy.max_rounds {
                break PreCopyStopReason::MaxRoundsReached;
            }
            if self.policy.max_total_bytes > 0 && total_bytes_pushed >= self.policy.max_total_bytes
            {
                break PreCopyStopReason::MaxBytesReached;
            }

            let round_start_ns = now_ns;
            let raw_dirty = dirty.take_dirty_ranges()?;
            let canonical = canonicalize_guest_ranges(raw_dirty)?;

            let mut round_dirty_bytes: u64 = 0;
            for r in &canonical {
                round_dirty_bytes =
                    round_dirty_bytes.checked_add(r.len_bytes).ok_or_else(|| {
                        SnapshotError::InvalidManifest("pre-copy round dirty bytes overflow".into())
                    })?;
            }
            dirty_bytes_per_round.push(round_dirty_bytes);

            if round_dirty_bytes == 0 {
                let round_end_ns = host().monotonic_nanos();
                rounds_completed = rounds_completed.saturating_add(1);
                round_details.push(PreCopyRoundStats {
                    round: rounds_completed,
                    dirty_bytes: 0,
                    pushed_bytes: 0,
                    ranges_pushed: 0,
                    duration_ns: round_end_ns.saturating_sub(round_start_ns),
                });
                break PreCopyStopReason::Converged;
            }

            let mut round_pushed_bytes: u64 = 0;
            let mut round_ranges_pushed: usize = 0;
            let mut mid_round_stop: Option<PreCopyStopReason> = None;

            for range in canonical {
                if self.deadline_reached(host().monotonic_nanos()) {
                    mid_round_stop = Some(PreCopyStopReason::DeadlineApproaching);
                    break;
                }
                if self.policy.max_total_bytes > 0
                    && total_bytes_pushed >= self.policy.max_total_bytes
                {
                    mid_round_stop = Some(PreCopyStopReason::MaxBytesReached);
                    break;
                }

                let pushed = pusher.push_range(range)?;
                round_pushed_bytes = round_pushed_bytes.saturating_add(pushed);
                total_bytes_pushed = total_bytes_pushed.saturating_add(pushed);
                round_ranges_pushed = round_ranges_pushed.saturating_add(1);
                total_ranges_pushed = total_ranges_pushed.saturating_add(1);
            }

            let round_end_ns = host().monotonic_nanos();
            rounds_completed = rounds_completed.saturating_add(1);
            round_details.push(PreCopyRoundStats {
                round: rounds_completed,
                dirty_bytes: round_dirty_bytes,
                pushed_bytes: round_pushed_bytes,
                ranges_pushed: round_ranges_pushed,
                duration_ns: round_end_ns.saturating_sub(round_start_ns),
            });

            if let Some(reason) = mid_round_stop {
                break reason;
            }

            if round_dirty_bytes <= self.policy.stop_threshold_bytes {
                break PreCopyStopReason::Converged;
            }

            if let Some(prev) = prev_dirty_bytes
                && progress_ratio > 0.0
            {
                let required_max = (prev as f64) * (1.0 - progress_ratio);
                if (round_dirty_bytes as f64) > required_max {
                    consecutive_stalls = consecutive_stalls.saturating_add(1);
                    if consecutive_stalls >= stall_limit {
                        break PreCopyStopReason::Stalled;
                    }
                } else {
                    consecutive_stalls = 0;
                }
            }
            prev_dirty_bytes = Some(round_dirty_bytes);
        };

        let session_end_ns = host().monotonic_nanos();
        Ok(PreCopyStats {
            rounds_completed,
            dirty_bytes_per_round,
            round_details,
            total_bytes_pushed,
            total_ranges_pushed,
            total_duration_ns: session_end_ns.saturating_sub(session_start_ns),
            stop_reason,
        })
    }

    /// Finalize the post-STW freeze residue set by combining `dirty.take_dirty_ranges()`
    /// with `dirty.pinned_ranges()`, deduplicating/coalescing into canonical sorted
    /// non-overlapping [`PeerRangeDescriptor`]s.
    ///
    /// Guarantees that driver/GPU-pinned ranges are ALWAYS included in the final
    /// residue even when `take_dirty_ranges()` returns empty.
    pub fn finalize_residue(
        &self,
        dirty: &mut dyn DirtySource,
        source_worker_id: WorkerId,
        origin_move_id: u64,
        move_token: [u8; 32],
        placement_epoch: PlacementEpoch,
        source_generation: u64,
    ) -> Result<(Vec<PeerRangeDescriptor>, Vec<GuestPageRange>), SnapshotError> {
        if source_worker_id == 0 {
            return Err(SnapshotError::InvalidManifest(
                "finalize_residue source_worker_id must be non-zero".into(),
            ));
        }
        if origin_move_id == 0 {
            return Err(SnapshotError::InvalidManifest(
                "finalize_residue origin_move_id must be non-zero".into(),
            ));
        }

        let final_dirty = dirty.take_dirty_ranges()?;
        let pinned_raw = dirty.pinned_ranges();
        let canonical_pinned = canonicalize_guest_ranges(pinned_raw)?;
        let combined = canonicalize_guest_ranges(
            final_dirty
                .into_iter()
                .chain(canonical_pinned.iter().copied()),
        )?;

        let mut descriptors = Vec::with_capacity(combined.len());
        for r in combined {
            let desc = PeerRangeDescriptor {
                space_id: r.space_id,
                guest_start: r.guest_start,
                len_bytes: r.len_bytes,
                source_worker_id,
                move_token,
                placement_epoch,
                source_generation,
                origin_move_id,
            };
            desc.validate()?;
            descriptors.push(desc);
        }

        Ok((descriptors, canonical_pinned))
    }
}

// ===========================================================================
// Part 3: L1 Migration Handover State Machine & Crash-Injection Harness
// ===========================================================================

/// Structured error type for M11 L1 live-migration protocol operations.
#[derive(Debug)]
pub enum MigrationError {
    /// Wire framing or codec validation failed.
    Protocol(String),
    /// Underlying transport I/O or peer disconnect error.
    Transport(String),
    /// Illegal state machine transition attempted.
    InvalidTransition {
        from: MigrationPhase,
        to: MigrationPhase,
    },
    /// Monotonic epoch transition violated (`to_epoch != from_epoch + 1`).
    InvalidEpochTransition {
        from_epoch: PlacementEpoch,
        to_epoch: PlacementEpoch,
    },
    /// Stale placement epoch rejected by fence.
    StalePlacementEpoch {
        expected_min: PlacementEpoch,
        actual: PlacementEpoch,
    },
    /// Move ID mismatch on a protocol reply or commit.
    MoveIdMismatch { expected: u64, actual: u64 },
    /// Job ID mismatch between `PrepareIntent` and `FreezeAndManifest`.
    JobIdMismatch { expected: JobId, actual: JobId },
    /// Target host CPU features are not compatible with source `cpu_fingerprint`.
    IncompatibleCpu(String),
    /// Worker lease expired or was revoked before commit.
    LeaseExpired,
    /// Consensus leader term changed mid-move; move must be fenced.
    LeaderChanged {
        expected: LeaderTerm,
        actual: LeaderTerm,
    },
    /// Peer aborted the migration before commit.
    AbortedByPeer(String),
    /// Manifest or residue tracker error.
    Snapshot(SnapshotError),
    /// Source or target callback failure.
    Callback(String),
    /// Deterministic crash injected via [`MigrationCrashInjector`].
    InjectedCrash(MigrationCrashPoint),
}

impl From<SnapshotError> for MigrationError {
    fn from(err: SnapshotError) -> Self {
        Self::Snapshot(err)
    }
}

impl fmt::Display for MigrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Protocol(msg) => write!(f, "migration protocol error: {msg}"),
            Self::Transport(msg) => write!(f, "migration transport error: {msg}"),
            Self::InvalidTransition { from, to } => {
                write!(f, "illegal migration phase transition: {from:?} -> {to:?}")
            }
            Self::InvalidEpochTransition {
                from_epoch,
                to_epoch,
            } => write!(
                f,
                "invalid epoch transition: expected to_epoch == from_epoch + 1, got {} -> {}",
                from_epoch.0, to_epoch.0
            ),
            Self::StalePlacementEpoch {
                expected_min,
                actual,
            } => write!(
                f,
                "stale placement epoch: got {}, minimum required is {}",
                actual.0, expected_min.0
            ),
            Self::MoveIdMismatch { expected, actual } => {
                write!(f, "move_id mismatch: expected {expected}, got {actual}")
            }
            Self::JobIdMismatch { expected, actual } => {
                write!(f, "job_id mismatch: expected {expected:?}, got {actual:?}")
            }
            Self::IncompatibleCpu(reason) => {
                write!(f, "incompatible target CPU for migration: {reason}")
            }
            Self::LeaseExpired => write!(f, "migration lease fence expired or revoked"),
            Self::LeaderChanged { expected, actual } => write!(
                f,
                "leader term changed mid-migration: expected {}, actual {}",
                expected.0, actual.0
            ),
            Self::AbortedByPeer(reason) => write!(f, "migration aborted by peer: {reason}"),
            Self::Snapshot(err) => write!(f, "migration snapshot/manifest error: {err}"),
            Self::Callback(msg) => write!(f, "migration callback error: {msg}"),
            Self::InjectedCrash(point) => write!(f, "injected migration crash at {point:?}"),
        }
    }
}

impl std::error::Error for MigrationError {}

/// Lease and leader fencing token carried in `FreezeAndManifest` and `Commit`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MigrationLeaseFence {
    /// Worker membership lease term.
    pub lease_term: LeaseTerm,
    /// Log-shard consensus leader term.
    pub leader_term: LeaderTerm,
    /// Monotonic expiration timestamp in nanoseconds (`host().monotonic_nanos()`).
    pub expires_at_ns: u64,
    /// Whether this lease has been explicitly revoked.
    pub revoked: bool,
}

impl MigrationLeaseFence {
    /// Construct an active fence with the given terms and monotonic expiration timestamp.
    pub const fn new(lease_term: LeaseTerm, leader_term: LeaderTerm, expires_at_ns: u64) -> Self {
        Self {
            lease_term,
            leader_term,
            expires_at_ns,
            revoked: false,
        }
    }

    /// Returns `true` if the fence is neither revoked nor past `now_ns`.
    #[inline]
    pub const fn is_valid_at(&self, now_ns: u64) -> bool {
        !self.revoked && now_ns < self.expires_at_ns
    }
}

/// Shared cluster/worker fence state validated at `PrepareIntent`, `FreezeAndManifest`,
/// and `Commit` boundaries.
#[derive(Clone, Debug)]
pub struct MigrationFenceAuthority {
    inner: Arc<Mutex<FenceAuthorityInner>>,
}

#[derive(Debug)]
struct FenceAuthorityInner {
    min_placement_epoch: PlacementEpoch,
    commit_in_progress: Option<PlacementEpoch>,
    current_leader_term: LeaderTerm,
    min_lease_term: LeaseTerm,
    lease_revoked: bool,
    lease_expires_at_ns: u64,
}

/// RAII guard for a two-phase placement-epoch commit on [`MigrationFenceAuthority`].
///
/// Acquired by [`MigrationFenceAuthority::try_begin_commit_epoch`] before sending
/// `CommitReceived`. While held, `commit_in_progress` fences any concurrent commit
/// attempt without prematurely advancing `min_placement_epoch`.
///
/// Calling [`Self::commit`] advances `min_placement_epoch` to `to_epoch` and clears
/// `commit_in_progress`. Dropping the guard without calling [`Self::commit`] clears
/// `commit_in_progress` and leaves `min_placement_epoch` unchanged so a retry of
/// `from_epoch -> to_epoch` can succeed.
#[must_use = "call commit() after CommitReceived succeeds, or drop to roll back"]
#[derive(Debug)]
pub struct CommitEpochGuard<'a> {
    authority: &'a MigrationFenceAuthority,
    to_epoch: PlacementEpoch,
    committed: bool,
}

impl CommitEpochGuard<'_> {
    /// Finalize the epoch transition, advancing `min_placement_epoch` to `to_epoch`
    /// and clearing `commit_in_progress`.
    pub fn commit(mut self) {
        let mut g = self
            .authority
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.to_epoch > g.min_placement_epoch {
            g.min_placement_epoch = self.to_epoch;
        }
        g.commit_in_progress = None;
        self.committed = true;
    }
}

impl Drop for CommitEpochGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let mut g = self
                .authority
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if g.commit_in_progress == Some(self.to_epoch) {
                g.commit_in_progress = None;
            }
        }
    }
}

impl MigrationFenceAuthority {
    /// Create a new fence authority with initial epoch, leader term, lease term, and expiry.
    pub fn new(
        min_placement_epoch: PlacementEpoch,
        current_leader_term: LeaderTerm,
        min_lease_term: LeaseTerm,
        lease_expires_at_ns: u64,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(FenceAuthorityInner {
                min_placement_epoch,
                commit_in_progress: None,
                current_leader_term,
                min_lease_term,
                lease_revoked: false,
                lease_expires_at_ns,
            })),
        }
    }

    /// Snapshot the current [`MigrationLeaseFence`] token.
    pub fn current_fence(&self) -> MigrationLeaseFence {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        MigrationLeaseFence {
            lease_term: g.min_lease_term,
            leader_term: g.current_leader_term,
            expires_at_ns: g.lease_expires_at_ns,
            revoked: g.lease_revoked,
        }
    }

    /// Return the current minimum accepted placement epoch.
    pub fn min_placement_epoch(&self) -> PlacementEpoch {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .min_placement_epoch
    }

    /// Expire/revoke the worker lease (used to fence a move on lease loss).
    pub fn expire_lease(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.lease_revoked = true;
        g.lease_expires_at_ns = 0;
    }

    /// Advance the consensus leader term (fencing any in-flight move from an older leader).
    pub fn advance_leader_term(&self) -> LeaderTerm {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.current_leader_term = LeaderTerm(g.current_leader_term.0.saturating_add(1));
        g.current_leader_term
    }

    /// Verify strict monotonic epoch transition (`to_epoch == from_epoch + 1`) and
    /// `from_epoch >= min_placement_epoch`.
    pub fn verify_epoch_transition(
        &self,
        from_epoch: PlacementEpoch,
        to_epoch: PlacementEpoch,
    ) -> Result<(), MigrationError> {
        let expected_to = from_epoch.0.checked_add(1).map(PlacementEpoch).ok_or(
            MigrationError::InvalidEpochTransition {
                from_epoch,
                to_epoch,
            },
        )?;
        if to_epoch != expected_to {
            return Err(MigrationError::InvalidEpochTransition {
                from_epoch,
                to_epoch,
            });
        }
        let min_epoch = self.min_placement_epoch();
        if from_epoch < min_epoch {
            return Err(MigrationError::StalePlacementEpoch {
                expected_min: min_epoch,
                actual: from_epoch,
            });
        }
        Ok(())
    }

    /// Verify that `fence` matches the active leader term, lease term, and has not expired.
    pub fn verify_fence(&self, fence: &MigrationLeaseFence) -> Result<(), MigrationError> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if fence.leader_term != g.current_leader_term {
            return Err(MigrationError::LeaderChanged {
                expected: g.current_leader_term,
                actual: fence.leader_term,
            });
        }
        let now_ns = host().monotonic_nanos();
        if g.lease_revoked
            || fence.revoked
            || fence.lease_term < g.min_lease_term
            || now_ns >= g.lease_expires_at_ns
            || now_ns >= fence.expires_at_ns
        {
            return Err(MigrationError::LeaseExpired);
        }
        Ok(())
    }

    /// Advance the minimum placement epoch floor to `committed_epoch` after commit.
    pub fn advance_epoch(&self, committed_epoch: PlacementEpoch) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if committed_epoch > g.min_placement_epoch {
            g.min_placement_epoch = committed_epoch;
        }
    }

    /// Phase 1 of an atomic two-phase placement-epoch commit.
    ///
    /// Under a single lock acquisition, verifies `fence` and the strict monotonic epoch
    /// transition (`to_epoch == from_epoch + 1`, `from_epoch >= min_placement_epoch`),
    /// and rejects any concurrent in-flight commit (`commit_in_progress.is_some()`).
    ///
    /// Records `commit_in_progress = Some(to_epoch)` without advancing `min_placement_epoch`
    /// yet. Call [`CommitEpochGuard::commit`] once `CommitReceived` has been sent to
    /// finalize the epoch advancement, or drop the guard on failure to roll back cleanly.
    pub fn try_begin_commit_epoch(
        &self,
        from_epoch: PlacementEpoch,
        to_epoch: PlacementEpoch,
        fence: &MigrationLeaseFence,
    ) -> Result<CommitEpochGuard<'_>, MigrationError> {
        let expected_to = from_epoch.0.checked_add(1).map(PlacementEpoch).ok_or(
            MigrationError::InvalidEpochTransition {
                from_epoch,
                to_epoch,
            },
        )?;
        if to_epoch != expected_to {
            return Err(MigrationError::InvalidEpochTransition {
                from_epoch,
                to_epoch,
            });
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if fence.leader_term != g.current_leader_term {
            return Err(MigrationError::LeaderChanged {
                expected: g.current_leader_term,
                actual: fence.leader_term,
            });
        }
        let now_ns = host().monotonic_nanos();
        if g.lease_revoked
            || fence.revoked
            || fence.lease_term < g.min_lease_term
            || now_ns >= g.lease_expires_at_ns
            || now_ns >= fence.expires_at_ns
        {
            return Err(MigrationError::LeaseExpired);
        }
        if from_epoch < g.min_placement_epoch {
            return Err(MigrationError::StalePlacementEpoch {
                expected_min: g.min_placement_epoch,
                actual: from_epoch,
            });
        }
        if let Some(in_flight) = g.commit_in_progress {
            return Err(MigrationError::StalePlacementEpoch {
                expected_min: in_flight,
                actual: from_epoch,
            });
        }
        g.commit_in_progress = Some(to_epoch);
        Ok(CommitEpochGuard {
            authority: self,
            to_epoch,
            committed: false,
        })
    }

    /// Atomically verify `fence` and the strict monotonic epoch transition
    /// (`to_epoch == from_epoch + 1`, `from_epoch >= min_placement_epoch`), and advance
    /// `min_placement_epoch` to `to_epoch`.
    pub fn try_commit_epoch(
        &self,
        from_epoch: PlacementEpoch,
        to_epoch: PlacementEpoch,
        fence: &MigrationLeaseFence,
    ) -> Result<(), MigrationError> {
        self.try_begin_commit_epoch(from_epoch, to_epoch, fence)?
            .commit();
        Ok(())
    }
}

/// Explicit lifecycle phases of an M11 L1 live migration.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum MigrationPhase {
    Idle,
    IntentSent,
    Prepared,
    Frozen,
    TargetReady,
    /// Target acknowledged `Commit` via `CommitReceived`; Source MUST NOT thaw!
    CommitSent,
    /// Target has installed residue and resumed the sandbox.
    Committed,
    /// Source cleanly exited / released sandbox without thawing.
    SourceExited,
    /// Migration aborted strictly before `CommitReceived`; Source resumed cleanly.
    Aborted,
    /// Migration fenced due to lease expiration or leader change mid-move.
    Fenced,
}

/// Wire messages exchanged between [`SourceMigrationDriver`] and [`TargetMigrationDriver`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MigrationMessage {
    /// Source -> Target: declare migration intent, epoch transition, and CPU fingerprint.
    PrepareIntent {
        move_id: u64,
        job_id: JobId,
        from_epoch: PlacementEpoch,
        to_epoch: PlacementEpoch,
        cpu_fingerprint: GuestCpuFeatures,
    },
    /// Target -> Source: intent validated (epoch + CPU compatible); ready for freeze.
    PrepareAck {
        move_id: u64,
        to_epoch: PlacementEpoch,
    },
    /// Source -> Target: guest frozen (STW); transfer transient peer-range manifest + fence.
    FreezeAndManifest {
        transient_manifest: TransientMigrationManifest,
        lease_fence: MigrationLeaseFence,
    },
    /// Target -> Source: manifest staged and verified; waiting for atomic `Commit`.
    TargetReady {
        move_id: u64,
        to_epoch: PlacementEpoch,
    },
    /// Source -> Target: THE SINGLE ATOMIC COMMIT POINT.
    Commit {
        move_id: u64,
        to_epoch: PlacementEpoch,
        lease_fence: MigrationLeaseFence,
    },
    /// Target -> Source: immediate commit-receipt confirmation sent strictly BEFORE
    /// Target resumes the sandbox (eliminates buffered-transport orphan races).
    CommitReceived {
        move_id: u64,
        to_epoch: PlacementEpoch,
    },
    /// Target -> Source: best-effort completion acknowledgement sent AFTER Target resumes.
    CommitAck {
        move_id: u64,
        to_epoch: PlacementEpoch,
    },
    /// Either side -> Peer: explicit abort before commit.
    Abort { move_id: u64, reason: String },
}

const MMSG_PREPARE_INTENT: u8 = 1;
const MMSG_PREPARE_ACK: u8 = 2;
const MMSG_FREEZE_AND_MANIFEST: u8 = 3;
const MMSG_TARGET_READY: u8 = 4;
const MMSG_COMMIT: u8 = 5;
const MMSG_COMMIT_RECEIVED: u8 = 6;
const MMSG_COMMIT_ACK: u8 = 7;
const MMSG_ABORT: u8 = 8;

impl MigrationMessage {
    /// Encode this message into a versioned `RVMW` binary frame.
    pub fn encode(&self) -> Result<Vec<u8>, MigrationError> {
        let mut out = Vec::with_capacity(128);
        out.extend_from_slice(&MIGRATION_WIRE_MAGIC);
        out.extend_from_slice(&MIGRATION_WIRE_VERSION.to_le_bytes());

        match self {
            Self::PrepareIntent {
                move_id,
                job_id,
                from_epoch,
                to_epoch,
                cpu_fingerprint,
            } => {
                out.push(MMSG_PREPARE_INTENT);
                out.extend_from_slice(&move_id.to_le_bytes());
                out.extend_from_slice(&job_id.to_le_bytes());
                out.extend_from_slice(&from_epoch.0.to_le_bytes());
                out.extend_from_slice(&to_epoch.0.to_le_bytes());
                let cpu_bytes = cpu_fingerprint.encode_bytes();
                let cpu_len = u32::try_from(cpu_bytes.len()).map_err(|_| {
                    MigrationError::Protocol("cpu_fingerprint length exceeds u32::MAX".into())
                })?;
                out.extend_from_slice(&cpu_len.to_le_bytes());
                out.extend_from_slice(&cpu_bytes);
            }
            Self::PrepareAck { move_id, to_epoch } => {
                out.push(MMSG_PREPARE_ACK);
                out.extend_from_slice(&move_id.to_le_bytes());
                out.extend_from_slice(&to_epoch.0.to_le_bytes());
            }
            Self::FreezeAndManifest {
                transient_manifest,
                lease_fence,
            } => {
                out.push(MMSG_FREEZE_AND_MANIFEST);
                let manifest_bytes = transient_manifest.encode()?;
                let m_len = u32::try_from(manifest_bytes.len()).map_err(|_| {
                    MigrationError::Protocol("manifest length exceeds u32::MAX".into())
                })?;
                out.extend_from_slice(&m_len.to_le_bytes());
                out.extend_from_slice(&manifest_bytes);
                encode_lease_fence(&mut out, lease_fence);
            }
            Self::TargetReady { move_id, to_epoch } => {
                out.push(MMSG_TARGET_READY);
                out.extend_from_slice(&move_id.to_le_bytes());
                out.extend_from_slice(&to_epoch.0.to_le_bytes());
            }
            Self::Commit {
                move_id,
                to_epoch,
                lease_fence,
            } => {
                out.push(MMSG_COMMIT);
                out.extend_from_slice(&move_id.to_le_bytes());
                out.extend_from_slice(&to_epoch.0.to_le_bytes());
                encode_lease_fence(&mut out, lease_fence);
            }
            Self::CommitReceived { move_id, to_epoch } => {
                out.push(MMSG_COMMIT_RECEIVED);
                out.extend_from_slice(&move_id.to_le_bytes());
                out.extend_from_slice(&to_epoch.0.to_le_bytes());
            }
            Self::CommitAck { move_id, to_epoch } => {
                out.push(MMSG_COMMIT_ACK);
                out.extend_from_slice(&move_id.to_le_bytes());
                out.extend_from_slice(&to_epoch.0.to_le_bytes());
            }
            Self::Abort { move_id, reason } => {
                out.push(MMSG_ABORT);
                out.extend_from_slice(&move_id.to_le_bytes());
                if reason.len() > MAX_REASON_BYTES {
                    return Err(MigrationError::Protocol(format!(
                        "abort reason exceeds max length: {} > {MAX_REASON_BYTES}",
                        reason.len()
                    )));
                }
                let r_len = u32::try_from(reason.len()).map_err(|_| {
                    MigrationError::Protocol("abort reason length exceeds u32::MAX".into())
                })?;
                out.extend_from_slice(&r_len.to_le_bytes());
                out.extend_from_slice(reason.as_bytes());
            }
        }

        if out.len() > MAX_MIGRATION_FRAME_BYTES {
            return Err(MigrationError::Protocol(format!(
                "encoded migration message exceeds max size: {} > {MAX_MIGRATION_FRAME_BYTES}",
                out.len()
            )));
        }
        Ok(out)
    }

    /// Decode and strictly validate a versioned `RVMW` binary frame.
    pub fn decode(bytes: &[u8]) -> Result<Self, MigrationError> {
        if bytes.len() > MAX_MIGRATION_FRAME_BYTES {
            return Err(MigrationError::Protocol(format!(
                "migration frame exceeds max size: {} > {MAX_MIGRATION_FRAME_BYTES}",
                bytes.len()
            )));
        }
        let mut cursor = bytes;
        let magic = take_fixed_wire::<4>(&mut cursor, "magic")?;
        if magic != MIGRATION_WIRE_MAGIC {
            return Err(MigrationError::Protocol(format!(
                "invalid migration wire magic: expected {:?}, got {:?}",
                MIGRATION_WIRE_MAGIC, magic
            )));
        }
        let version = u16::from_le_bytes(take_fixed_wire::<2>(&mut cursor, "version")?);
        if version != MIGRATION_WIRE_VERSION {
            return Err(MigrationError::Protocol(format!(
                "unsupported migration wire version {version} (expected {MIGRATION_WIRE_VERSION})"
            )));
        }
        let tag = take_fixed_wire::<1>(&mut cursor, "message tag")?[0];
        let msg = match tag {
            MMSG_PREPARE_INTENT => {
                let move_id = u64::from_le_bytes(take_fixed_wire::<8>(&mut cursor, "move_id")?);
                let job_id = JobId::from_le_bytes(take_fixed_wire::<{ JobId::WIRE_LEN }>(
                    &mut cursor,
                    "job_id",
                )?);
                let from_epoch = PlacementEpoch(u64::from_le_bytes(take_fixed_wire::<8>(
                    &mut cursor,
                    "from_epoch",
                )?));
                let to_epoch = PlacementEpoch(u64::from_le_bytes(take_fixed_wire::<8>(
                    &mut cursor,
                    "to_epoch",
                )?));
                let cpu_len =
                    u32::from_le_bytes(take_fixed_wire::<4>(&mut cursor, "cpu_len")?) as usize;
                if cpu_len > 256 {
                    return Err(MigrationError::Protocol(format!(
                        "cpu_fingerprint length {cpu_len} exceeds limit 256"
                    )));
                }
                let cpu_slice = take_slice_wire(&mut cursor, cpu_len, "cpu_fingerprint")?;
                let cpu_fingerprint = GuestCpuFeatures::decode_bytes(cpu_slice)?;
                Self::PrepareIntent {
                    move_id,
                    job_id,
                    from_epoch,
                    to_epoch,
                    cpu_fingerprint,
                }
            }
            MMSG_PREPARE_ACK => {
                let move_id = u64::from_le_bytes(take_fixed_wire::<8>(&mut cursor, "move_id")?);
                let to_epoch = PlacementEpoch(u64::from_le_bytes(take_fixed_wire::<8>(
                    &mut cursor,
                    "to_epoch",
                )?));
                Self::PrepareAck { move_id, to_epoch }
            }
            MMSG_FREEZE_AND_MANIFEST => {
                let m_len =
                    u32::from_le_bytes(take_fixed_wire::<4>(&mut cursor, "manifest_len")?) as usize;
                if m_len > MAX_MIGRATION_MANIFEST_BYTES {
                    return Err(MigrationError::Protocol(format!(
                        "manifest length {m_len} exceeds limit {MAX_MIGRATION_MANIFEST_BYTES}"
                    )));
                }
                let m_slice = take_slice_wire(&mut cursor, m_len, "transient_manifest")?;
                let transient_manifest = TransientMigrationManifest::decode(m_slice)?;
                let lease_fence = decode_lease_fence(&mut cursor)?;
                Self::FreezeAndManifest {
                    transient_manifest,
                    lease_fence,
                }
            }
            MMSG_TARGET_READY => {
                let move_id = u64::from_le_bytes(take_fixed_wire::<8>(&mut cursor, "move_id")?);
                let to_epoch = PlacementEpoch(u64::from_le_bytes(take_fixed_wire::<8>(
                    &mut cursor,
                    "to_epoch",
                )?));
                Self::TargetReady { move_id, to_epoch }
            }
            MMSG_COMMIT => {
                let move_id = u64::from_le_bytes(take_fixed_wire::<8>(&mut cursor, "move_id")?);
                let to_epoch = PlacementEpoch(u64::from_le_bytes(take_fixed_wire::<8>(
                    &mut cursor,
                    "to_epoch",
                )?));
                let lease_fence = decode_lease_fence(&mut cursor)?;
                Self::Commit {
                    move_id,
                    to_epoch,
                    lease_fence,
                }
            }
            MMSG_COMMIT_RECEIVED => {
                let move_id = u64::from_le_bytes(take_fixed_wire::<8>(&mut cursor, "move_id")?);
                let to_epoch = PlacementEpoch(u64::from_le_bytes(take_fixed_wire::<8>(
                    &mut cursor,
                    "to_epoch",
                )?));
                Self::CommitReceived { move_id, to_epoch }
            }
            MMSG_COMMIT_ACK => {
                let move_id = u64::from_le_bytes(take_fixed_wire::<8>(&mut cursor, "move_id")?);
                let to_epoch = PlacementEpoch(u64::from_le_bytes(take_fixed_wire::<8>(
                    &mut cursor,
                    "to_epoch",
                )?));
                Self::CommitAck { move_id, to_epoch }
            }
            MMSG_ABORT => {
                let move_id = u64::from_le_bytes(take_fixed_wire::<8>(&mut cursor, "move_id")?);
                let r_len =
                    u32::from_le_bytes(take_fixed_wire::<4>(&mut cursor, "reason_len")?) as usize;
                if r_len > MAX_REASON_BYTES {
                    return Err(MigrationError::Protocol(format!(
                        "abort reason length {r_len} exceeds limit {MAX_REASON_BYTES}"
                    )));
                }
                let r_slice = take_slice_wire(&mut cursor, r_len, "abort reason")?;
                let reason = String::from_utf8(r_slice.to_vec()).map_err(|_| {
                    MigrationError::Protocol("abort reason is not valid UTF-8".into())
                })?;
                Self::Abort { move_id, reason }
            }
            other => {
                return Err(MigrationError::Protocol(format!(
                    "unknown migration message tag {other}"
                )));
            }
        };

        if !cursor.is_empty() {
            return Err(MigrationError::Protocol(format!(
                "trailing {} bytes after migration message",
                cursor.len()
            )));
        }
        Ok(msg)
    }
}

fn encode_lease_fence(out: &mut Vec<u8>, fence: &MigrationLeaseFence) {
    out.extend_from_slice(&fence.lease_term.0.to_le_bytes());
    out.extend_from_slice(&fence.leader_term.0.to_le_bytes());
    out.extend_from_slice(&fence.expires_at_ns.to_le_bytes());
    out.push(u8::from(fence.revoked));
}

fn decode_lease_fence(cursor: &mut &[u8]) -> Result<MigrationLeaseFence, MigrationError> {
    let lease_term = LeaseTerm(u64::from_le_bytes(take_fixed_wire::<8>(
        cursor,
        "lease_fence.lease_term",
    )?));
    let leader_term = LeaderTerm(u64::from_le_bytes(take_fixed_wire::<8>(
        cursor,
        "lease_fence.leader_term",
    )?));
    let expires_at_ns =
        u64::from_le_bytes(take_fixed_wire::<8>(cursor, "lease_fence.expires_at_ns")?);
    let revoked_byte = take_fixed_wire::<1>(cursor, "lease_fence.revoked")?[0];
    let revoked = match revoked_byte {
        0 => false,
        1 => true,
        other => {
            return Err(MigrationError::Protocol(format!(
                "invalid lease_fence.revoked flag {other}"
            )));
        }
    };
    Ok(MigrationLeaseFence {
        lease_term,
        leader_term,
        expires_at_ns,
        revoked,
    })
}

fn take_fixed_wire<const N: usize>(
    cursor: &mut &[u8],
    field: &str,
) -> Result<[u8; N], MigrationError> {
    if cursor.len() < N {
        return Err(MigrationError::Protocol(format!(
            "truncated migration frame while reading {field} (need {N} bytes, have {})",
            cursor.len()
        )));
    }
    let (head, rest) = cursor.split_at(N);
    *cursor = rest;
    let mut out = [0u8; N];
    out.copy_from_slice(head);
    Ok(out)
}

fn take_slice_wire<'a>(
    cursor: &mut &'a [u8],
    len: usize,
    field: &str,
) -> Result<&'a [u8], MigrationError> {
    if cursor.len() < len {
        return Err(MigrationError::Protocol(format!(
            "truncated migration frame while reading {field} (need {len} bytes, have {})",
            cursor.len()
        )));
    }
    let (head, rest) = cursor.split_at(len);
    *cursor = rest;
    Ok(head)
}

/// Transport abstraction for exchanging framed L1 [`MigrationMessage`]s between
/// source and target wardens/workers.
pub trait MigrationTransport {
    /// Send one serialized binary frame.
    fn send_frame(&mut self, payload: &[u8]) -> Result<(), MigrationError>;

    /// Receive one serialized binary frame.
    fn recv_frame(&mut self) -> Result<Vec<u8>, MigrationError>;

    /// Encode and send a typed [`MigrationMessage`].
    fn send_message(&mut self, msg: &MigrationMessage) -> Result<(), MigrationError> {
        let bytes = msg.encode()?;
        self.send_frame(&bytes)
    }

    /// Receive and decode a typed [`MigrationMessage`].
    fn recv_message(&mut self) -> Result<MigrationMessage, MigrationError> {
        let bytes = self.recv_frame()?;
        MigrationMessage::decode(&bytes)
    }

    /// Close this endpoint so the peer observes EOF promptly.
    fn close(&mut self) {}
}

/// Deterministic in-memory bidirectional [`MigrationTransport`] backed by `mpsc` channels.
pub struct InMemoryMigrationTransport {
    tx: Option<mpsc::Sender<Vec<u8>>>,
    rx: Option<mpsc::Receiver<Vec<u8>>>,
}

impl InMemoryMigrationTransport {
    /// Create a connected `(source_end, target_end)` transport pair.
    pub fn pair() -> (Self, Self) {
        let (tx_a, rx_b) = mpsc::channel();
        let (tx_b, rx_a) = mpsc::channel();
        (
            Self {
                tx: Some(tx_a),
                rx: Some(rx_a),
            },
            Self {
                tx: Some(tx_b),
                rx: Some(rx_b),
            },
        )
    }
}

impl MigrationTransport for InMemoryMigrationTransport {
    fn send_frame(&mut self, payload: &[u8]) -> Result<(), MigrationError> {
        if payload.len() > MAX_MIGRATION_FRAME_BYTES {
            return Err(MigrationError::Protocol(format!(
                "migration frame exceeds max size: {} > {MAX_MIGRATION_FRAME_BYTES}",
                payload.len()
            )));
        }
        let Some(tx) = self.tx.as_ref() else {
            return Err(MigrationError::Transport(
                "in-memory migration channel closed".into(),
            ));
        };
        tx.send(payload.to_vec()).map_err(|_| {
            MigrationError::Transport("peer closed in-memory migration channel".into())
        })
    }

    fn recv_frame(&mut self) -> Result<Vec<u8>, MigrationError> {
        let Some(rx) = self.rx.as_ref() else {
            return Err(MigrationError::Transport(
                "in-memory migration channel closed".into(),
            ));
        };
        rx.recv().map_err(|_| {
            MigrationError::Transport("peer closed in-memory migration channel".into())
        })
    }

    fn close(&mut self) {
        self.tx = None;
        self.rx = None;
    }
}

/// Deterministic crash- and fault-injection points covering every pre-commit,
/// fencing, and post-commit boundary of the L1 live-migration protocol.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum MigrationCrashPoint {
    SourceBeforePrepare,
    TargetBeforePrepareAck,
    SourceBeforeFreeze,
    TargetBeforeReady,
    TargetAfterReadyBeforeCommit,
    SourceAfterSendCommitBeforeAck,
    TargetAfterCommitBeforeAck,
    LeaseExpiredBeforeCommit,
    LeaderChangedMidMove,
}

impl MigrationCrashPoint {
    /// Complete list of all 9 crash/fault injection points for exhaustive tests.
    pub const ALL: [Self; 9] = [
        Self::SourceBeforePrepare,
        Self::TargetBeforePrepareAck,
        Self::SourceBeforeFreeze,
        Self::TargetBeforeReady,
        Self::TargetAfterReadyBeforeCommit,
        Self::SourceAfterSendCommitBeforeAck,
        Self::TargetAfterCommitBeforeAck,
        Self::LeaseExpiredBeforeCommit,
        Self::LeaderChangedMidMove,
    ];

    /// Returns `true` if this crash occurs strictly AFTER `CommitReceived` (so
    /// Target owns the sandbox and Source MUST NOT thaw).
    pub const fn is_post_commit(self) -> bool {
        matches!(
            self,
            Self::SourceAfterSendCommitBeforeAck | Self::TargetAfterCommitBeforeAck
        )
    }

    /// Returns `true` if this point injects a cluster fencing failure (lease expiry
    /// or leader change mid-move) where neither side may commit or resume.
    pub const fn is_fence_failure(self) -> bool {
        matches!(
            self,
            Self::LeaseExpiredBeforeCommit | Self::LeaderChangedMidMove
        )
    }
}

/// Thread-safe crash/fault injector for L1 live migration tests.
#[derive(Clone, Debug, Default)]
pub struct MigrationCrashInjector {
    armed: Option<MigrationCrashPoint>,
    triggered: Arc<Mutex<Vec<MigrationCrashPoint>>>,
}

impl MigrationCrashInjector {
    /// No-op injector for production migrations.
    pub fn none() -> Self {
        Self::default()
    }

    /// Arm a deterministic fault at `point`.
    pub fn at(point: MigrationCrashPoint) -> Self {
        Self {
            armed: Some(point),
            triggered: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Check whether `point` is armed; if so, record it and return `Err(InjectedCrash)`.
    pub fn check(&self, point: MigrationCrashPoint) -> Result<(), MigrationError> {
        if self.armed == Some(point) {
            self.triggered
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(point);
            return Err(MigrationError::InjectedCrash(point));
        }
        Ok(())
    }

    /// Return `true` if `point` is armed and record it without returning an error
    /// (used for fence-mutation points like `LeaseExpiredBeforeCommit`).
    pub fn trigger_if_armed(&self, point: MigrationCrashPoint) -> bool {
        if self.armed == Some(point) {
            self.triggered
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(point);
            return true;
        }
        false
    }

    /// Return all crash points triggered during execution.
    pub fn triggered(&self) -> Vec<MigrationCrashPoint> {
        self.triggered
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Source-side callbacks invoked by [`SourceMigrationDriver`].
pub trait SourceMigrationCallbacks {
    /// Freeze the guest (STW) and produce the [`TransientMigrationManifest`].
    fn freeze_and_build_manifest(&mut self) -> Result<TransientMigrationManifest, MigrationError>;

    /// Thaw and resume the guest on Source after a pre-commit abort/crash while the
    /// lease is still valid. NEVER called after `CommitReceived` or when fenced.
    fn thaw_on_abort(&mut self);

    /// Tear down or fence Source without thawing/resuming the guest.
    fn exit_without_thaw(&mut self);
}

/// Target-side callbacks invoked by [`TargetMigrationDriver`].
pub trait TargetMigrationCallbacks {
    /// Stage the transferred transient manifest (without resuming the guest yet).
    fn stage_manifest(
        &mut self,
        manifest: &TransientMigrationManifest,
    ) -> Result<(), MigrationError>;

    /// Resume the sandbox on Target after `CommitReceived` has been sent and residue
    /// has been installed into `residue_tracker`.
    fn resume_guest(
        &mut self,
        manifest: &TransientMigrationManifest,
        residue_tracker: &PeerResidueTracker,
    ) -> Result<(), MigrationError>;

    /// Discard any staged state if migration aborts before commit.
    fn abort_staged(&mut self);
}

/// Outcome summary returned by [`SourceMigrationDriver::run`].
#[derive(Debug)]
pub struct SourceMigrationOutcome {
    pub final_phase: MigrationPhase,
    /// `true` iff Source still owns the running sandbox (never thawed after commit or fence).
    pub guest_owned_by_source: bool,
    /// `true` iff Source observed `CommitReceived` from Target.
    pub commit_confirmed: bool,
    /// `true` iff Source received the best-effort `CommitAck`.
    pub ack_received: bool,
    /// `true` iff Source thawed the frozen guest on a pre-commit abort.
    pub rolled_back: bool,
    /// `true` iff Source was fenced due to expired lease or leader change mid-move.
    pub fenced: bool,
    /// `true` iff Source tore down without thawing.
    pub exited_without_thaw: bool,
    pub error: Option<MigrationError>,
}

/// Outcome summary returned by [`TargetMigrationDriver::run`].
#[derive(Debug)]
pub struct TargetMigrationOutcome {
    pub final_phase: MigrationPhase,
    /// `true` iff Target owns the running sandbox (`resumed == true`).
    pub guest_owned_by_target: bool,
    /// `true` iff Target resumed the sandbox after sending `CommitReceived`.
    pub resumed: bool,
    /// `true` iff Target sent `CommitAck`.
    pub ack_sent: bool,
    /// `true` iff Target aborted before commit (e.g. CPU mismatch, stale epoch, fence).
    pub aborted: bool,
    /// Installed [`PeerResidueTracker`] populated on commit (empty if aborted).
    pub residue_tracker: PeerResidueTracker,
    pub error: Option<MigrationError>,
}

/// Configuration and driver for the source side of an L1 live migration.
#[derive(Clone, Debug)]
pub struct SourceMigrationDriver {
    pub move_id: u64,
    pub job_id: JobId,
    pub from_epoch: PlacementEpoch,
    pub to_epoch: PlacementEpoch,
    pub cpu_fingerprint: GuestCpuFeatures,
}

impl SourceMigrationDriver {
    /// Construct a new [`SourceMigrationDriver`] targeting `from_epoch + 1`.
    pub fn new(
        move_id: u64,
        job_id: JobId,
        from_epoch: PlacementEpoch,
        to_epoch: PlacementEpoch,
        cpu_fingerprint: GuestCpuFeatures,
    ) -> Self {
        Self {
            move_id,
            job_id,
            from_epoch,
            to_epoch,
            cpu_fingerprint,
        }
    }

    /// Execute the source side of the L1 live-migration protocol.
    pub fn run<T: MigrationTransport>(
        &self,
        transport: &mut T,
        fence_authority: &MigrationFenceAuthority,
        injector: &MigrationCrashInjector,
        callbacks: &mut dyn SourceMigrationCallbacks,
    ) -> SourceMigrationOutcome {
        // Pre-prepare crash point (guest has not been frozen yet).
        if let Err(err) = injector.check(MigrationCrashPoint::SourceBeforePrepare) {
            transport.close();
            return SourceMigrationOutcome {
                final_phase: MigrationPhase::Aborted,
                guest_owned_by_source: true,
                commit_confirmed: false,
                ack_received: false,
                rolled_back: false,
                fenced: false,
                exited_without_thaw: false,
                error: Some(err),
            };
        }

        if self.move_id == 0 {
            transport.close();
            return SourceMigrationOutcome {
                final_phase: MigrationPhase::Aborted,
                guest_owned_by_source: true,
                commit_confirmed: false,
                ack_received: false,
                rolled_back: false,
                fenced: false,
                exited_without_thaw: false,
                error: Some(MigrationError::Protocol("move_id must be non-zero".into())),
            };
        }

        // Validate monotonic epoch transition before sending intent.
        if let Err(err) = fence_authority.verify_epoch_transition(self.from_epoch, self.to_epoch) {
            transport.close();
            return SourceMigrationOutcome {
                final_phase: MigrationPhase::Aborted,
                guest_owned_by_source: true,
                commit_confirmed: false,
                ack_received: false,
                rolled_back: false,
                fenced: false,
                exited_without_thaw: false,
                error: Some(err),
            };
        }

        // Capture the move's initial lease/leader fence so mid-move leader changes are detected.
        let move_fence = fence_authority.current_fence();
        if let Err(err) = fence_authority.verify_fence(&move_fence) {
            transport.close();
            callbacks.exit_without_thaw();
            return SourceMigrationOutcome {
                final_phase: MigrationPhase::Fenced,
                guest_owned_by_source: false,
                commit_confirmed: false,
                ack_received: false,
                rolled_back: false,
                fenced: true,
                exited_without_thaw: true,
                error: Some(err),
            };
        }

        // 1. Send `PrepareIntent`.
        let intent = MigrationMessage::PrepareIntent {
            move_id: self.move_id,
            job_id: self.job_id,
            from_epoch: self.from_epoch,
            to_epoch: self.to_epoch,
            cpu_fingerprint: self.cpu_fingerprint,
        };
        if let Err(err) = transport.send_message(&intent) {
            transport.close();
            return SourceMigrationOutcome {
                final_phase: MigrationPhase::Aborted,
                guest_owned_by_source: true,
                commit_confirmed: false,
                ack_received: false,
                rolled_back: false,
                fenced: false,
                exited_without_thaw: false,
                error: Some(err),
            };
        }

        // 2. Await `PrepareAck` (or `Abort`).
        match transport.recv_message() {
            Ok(MigrationMessage::PrepareAck { move_id, to_epoch }) => {
                if move_id != self.move_id {
                    let _ = transport.send_message(&MigrationMessage::Abort {
                        move_id: self.move_id,
                        reason: "move_id mismatch in PrepareAck".into(),
                    });
                    transport.close();
                    return SourceMigrationOutcome {
                        final_phase: MigrationPhase::Aborted,
                        guest_owned_by_source: true,
                        commit_confirmed: false,
                        ack_received: false,
                        rolled_back: false,
                        fenced: false,
                        exited_without_thaw: false,
                        error: Some(MigrationError::MoveIdMismatch {
                            expected: self.move_id,
                            actual: move_id,
                        }),
                    };
                }
                if to_epoch != self.to_epoch {
                    let _ = transport.send_message(&MigrationMessage::Abort {
                        move_id: self.move_id,
                        reason: "to_epoch mismatch in PrepareAck".into(),
                    });
                    transport.close();
                    return SourceMigrationOutcome {
                        final_phase: MigrationPhase::Aborted,
                        guest_owned_by_source: true,
                        commit_confirmed: false,
                        ack_received: false,
                        rolled_back: false,
                        fenced: false,
                        exited_without_thaw: false,
                        error: Some(MigrationError::StalePlacementEpoch {
                            expected_min: self.to_epoch,
                            actual: to_epoch,
                        }),
                    };
                }
            }
            Ok(MigrationMessage::Abort { reason, .. }) => {
                transport.close();
                return SourceMigrationOutcome {
                    final_phase: MigrationPhase::Aborted,
                    guest_owned_by_source: true,
                    commit_confirmed: false,
                    ack_received: false,
                    rolled_back: false,
                    fenced: false,
                    exited_without_thaw: false,
                    error: Some(MigrationError::AbortedByPeer(reason)),
                };
            }
            Ok(other) => {
                transport.close();
                return SourceMigrationOutcome {
                    final_phase: MigrationPhase::Aborted,
                    guest_owned_by_source: true,
                    commit_confirmed: false,
                    ack_received: false,
                    rolled_back: false,
                    fenced: false,
                    exited_without_thaw: false,
                    error: Some(MigrationError::Protocol(format!(
                        "expected PrepareAck or Abort, got {other:?}"
                    ))),
                };
            }
            Err(err) => {
                transport.close();
                return SourceMigrationOutcome {
                    final_phase: MigrationPhase::Aborted,
                    guest_owned_by_source: true,
                    commit_confirmed: false,
                    ack_received: false,
                    rolled_back: false,
                    fenced: false,
                    exited_without_thaw: false,
                    error: Some(err),
                };
            }
        }

        // Crash point before STW freeze (guest still running on Source).
        if let Err(err) = injector.check(MigrationCrashPoint::SourceBeforeFreeze) {
            let _ = transport.send_message(&MigrationMessage::Abort {
                move_id: self.move_id,
                reason: err.to_string(),
            });
            transport.close();
            return SourceMigrationOutcome {
                final_phase: MigrationPhase::Aborted,
                guest_owned_by_source: true,
                commit_confirmed: false,
                ack_received: false,
                rolled_back: false,
                fenced: false,
                exited_without_thaw: false,
                error: Some(err),
            };
        }

        // Helper for pre-commit rollback once guest is frozen.
        // Re-checks the lease/leader fence before thawing so a fenced worker NEVER thaws.
        let abort_frozen = |transport: &mut T,
                            callbacks: &mut dyn SourceMigrationCallbacks,
                            send_abort: bool,
                            err: MigrationError|
         -> SourceMigrationOutcome {
            if send_abort {
                let _ = transport.send_message(&MigrationMessage::Abort {
                    move_id: self.move_id,
                    reason: err.to_string(),
                });
            }
            transport.close();
            if let Err(fence_err) = fence_authority.verify_fence(&move_fence) {
                callbacks.exit_without_thaw();
                return SourceMigrationOutcome {
                    final_phase: MigrationPhase::Fenced,
                    guest_owned_by_source: false,
                    commit_confirmed: false,
                    ack_received: false,
                    rolled_back: false,
                    fenced: true,
                    exited_without_thaw: true,
                    error: Some(fence_err),
                };
            }
            callbacks.thaw_on_abort();
            SourceMigrationOutcome {
                final_phase: MigrationPhase::Aborted,
                guest_owned_by_source: true,
                commit_confirmed: false,
                ack_received: false,
                rolled_back: true,
                fenced: false,
                exited_without_thaw: false,
                error: Some(err),
            }
        };

        // Helper for fencing when lease expired or leader changed mid-move.
        let fence_frozen = |transport: &mut T,
                            callbacks: &mut dyn SourceMigrationCallbacks,
                            err: MigrationError|
         -> SourceMigrationOutcome {
            let _ = transport.send_message(&MigrationMessage::Abort {
                move_id: self.move_id,
                reason: err.to_string(),
            });
            transport.close();
            callbacks.exit_without_thaw();
            SourceMigrationOutcome {
                final_phase: MigrationPhase::Fenced,
                guest_owned_by_source: false,
                commit_confirmed: false,
                ack_received: false,
                rolled_back: false,
                fenced: true,
                exited_without_thaw: true,
                error: Some(err),
            }
        };

        // 3. Freeze guest (STW) and build transient manifest.
        let manifest = match callbacks.freeze_and_build_manifest() {
            Ok(m) => m,
            Err(err) => return abort_frozen(transport, callbacks, true, err),
        };
        if let Err(err) = manifest.validate() {
            return abort_frozen(transport, callbacks, true, err.into());
        }
        if manifest.move_id != self.move_id {
            return abort_frozen(
                transport,
                callbacks,
                true,
                MigrationError::MoveIdMismatch {
                    expected: self.move_id,
                    actual: manifest.move_id,
                },
            );
        }
        if manifest.job_id != self.job_id {
            return abort_frozen(
                transport,
                callbacks,
                true,
                MigrationError::JobIdMismatch {
                    expected: self.job_id,
                    actual: manifest.job_id,
                },
            );
        }
        if manifest.placement_epoch != self.to_epoch {
            return abort_frozen(
                transport,
                callbacks,
                true,
                MigrationError::StalePlacementEpoch {
                    expected_min: self.to_epoch,
                    actual: manifest.placement_epoch,
                },
            );
        }

        // Inject mid-move leader change if armed.
        if injector.trigger_if_armed(MigrationCrashPoint::LeaderChangedMidMove) {
            let _ = fence_authority.advance_leader_term();
        }
        if let Err(err) = fence_authority.verify_fence(&move_fence) {
            return fence_frozen(transport, callbacks, err);
        }

        // 4. Send `FreezeAndManifest`.
        let freeze_msg = MigrationMessage::FreezeAndManifest {
            transient_manifest: manifest,
            lease_fence: move_fence,
        };
        if let Err(err) = transport.send_message(&freeze_msg) {
            return abort_frozen(transport, callbacks, false, err);
        }

        // 5. Await `TargetReady` (or `Abort`).
        match transport.recv_message() {
            Ok(MigrationMessage::TargetReady { move_id, to_epoch }) => {
                if move_id != self.move_id {
                    return abort_frozen(
                        transport,
                        callbacks,
                        true,
                        MigrationError::MoveIdMismatch {
                            expected: self.move_id,
                            actual: move_id,
                        },
                    );
                }
                if to_epoch != self.to_epoch {
                    return abort_frozen(
                        transport,
                        callbacks,
                        true,
                        MigrationError::StalePlacementEpoch {
                            expected_min: self.to_epoch,
                            actual: to_epoch,
                        },
                    );
                }
            }
            Ok(MigrationMessage::Abort { reason, .. }) => {
                return abort_frozen(
                    transport,
                    callbacks,
                    false,
                    MigrationError::AbortedByPeer(reason),
                );
            }
            Ok(other) => {
                return abort_frozen(
                    transport,
                    callbacks,
                    true,
                    MigrationError::Protocol(format!(
                        "expected TargetReady or Abort, got {other:?}"
                    )),
                );
            }
            Err(err) => {
                return abort_frozen(transport, callbacks, false, err);
            }
        }

        // 6. Final pre-commit lease & leader fence check.
        if injector.trigger_if_armed(MigrationCrashPoint::LeaseExpiredBeforeCommit) {
            fence_authority.expire_lease();
        }
        if let Err(err) = fence_authority.verify_fence(&move_fence) {
            return fence_frozen(transport, callbacks, err);
        }

        // 7. THE SINGLE ATOMIC COMMIT POINT:
        //    Send `Commit` and await `CommitReceived`.
        //    Target sends `CommitReceived` strictly BEFORE resuming the guest, so:
        //    - EOF/Abort before `CommitReceived` guarantees Target never resumed -> safe to thaw.
        //    - Observing `CommitReceived` guarantees Target is resuming -> Source MUST NEVER thaw!
        let commit_msg = MigrationMessage::Commit {
            move_id: self.move_id,
            to_epoch: self.to_epoch,
            lease_fence: move_fence,
        };
        if let Err(err) = transport.send_message(&commit_msg) {
            return abort_frozen(transport, callbacks, false, err);
        }

        match transport.recv_message() {
            Ok(MigrationMessage::CommitReceived { move_id, to_epoch })
                if move_id == self.move_id && to_epoch == self.to_epoch => {}
            Ok(MigrationMessage::CommitReceived { move_id, to_epoch }) => {
                let err = if move_id != self.move_id {
                    MigrationError::MoveIdMismatch {
                        expected: self.move_id,
                        actual: move_id,
                    }
                } else {
                    MigrationError::StalePlacementEpoch {
                        expected_min: self.to_epoch,
                        actual: to_epoch,
                    }
                };
                return abort_frozen(transport, callbacks, false, err);
            }
            Ok(MigrationMessage::Abort { reason, .. }) => {
                return abort_frozen(
                    transport,
                    callbacks,
                    false,
                    MigrationError::AbortedByPeer(reason),
                );
            }
            Ok(other) => {
                return abort_frozen(
                    transport,
                    callbacks,
                    false,
                    MigrationError::Protocol(format!(
                        "expected CommitReceived after Commit, got {other:?}"
                    )),
                );
            }
            Err(err) => {
                // Target died before sending `CommitReceived` (e.g. `TargetAfterReadyBeforeCommit`):
                // Target NEVER resumed -> Source safely rolls back and thaws (zero orphan).
                return abort_frozen(transport, callbacks, false, err);
            }
        }

        // Commit is confirmed! Advance epoch and NEVER thaw Source from here onward.
        fence_authority.advance_epoch(self.to_epoch);

        if let Err(err) = injector.check(MigrationCrashPoint::SourceAfterSendCommitBeforeAck) {
            transport.close();
            callbacks.exit_without_thaw();
            return SourceMigrationOutcome {
                final_phase: MigrationPhase::SourceExited,
                guest_owned_by_source: false,
                commit_confirmed: true,
                ack_received: false,
                rolled_back: false,
                fenced: false,
                exited_without_thaw: true,
                error: Some(err),
            };
        }

        // 8. Best-effort wait for `CommitAck`. Loss of `CommitAck` MUST NOT thaw Source.
        let (ack_received, ack_err) = match transport.recv_message() {
            Ok(MigrationMessage::CommitAck { move_id, to_epoch })
                if move_id == self.move_id && to_epoch == self.to_epoch =>
            {
                (true, None)
            }
            Ok(MigrationMessage::CommitAck { move_id, to_epoch }) => {
                let err = if move_id != self.move_id {
                    MigrationError::MoveIdMismatch {
                        expected: self.move_id,
                        actual: move_id,
                    }
                } else {
                    MigrationError::StalePlacementEpoch {
                        expected_min: self.to_epoch,
                        actual: to_epoch,
                    }
                };
                (false, Some(err))
            }
            Ok(other) => (
                false,
                Some(MigrationError::Protocol(format!(
                    "expected CommitAck after CommitReceived, got {other:?}"
                ))),
            ),
            Err(err) => (false, Some(err)),
        };

        callbacks.exit_without_thaw();
        SourceMigrationOutcome {
            final_phase: MigrationPhase::SourceExited,
            guest_owned_by_source: false,
            commit_confirmed: true,
            ack_received,
            rolled_back: false,
            fenced: false,
            exited_without_thaw: true,
            error: ack_err,
        }
    }
}

/// Configuration and driver for the target side of an L1 live migration.
#[derive(Clone, Debug)]
pub struct TargetMigrationDriver {
    /// Target host's CPU feature view used to validate `PrepareIntent::cpu_fingerprint`.
    pub host_cpu: GuestCpuFeatures,
}

impl TargetMigrationDriver {
    /// Construct a new [`TargetMigrationDriver`] with the target host's CPU features.
    pub const fn new(host_cpu: GuestCpuFeatures) -> Self {
        Self { host_cpu }
    }

    /// Execute the target side of the L1 live-migration protocol.
    pub fn run<T: MigrationTransport>(
        &self,
        transport: &mut T,
        fence_authority: &MigrationFenceAuthority,
        injector: &MigrationCrashInjector,
        callbacks: &mut dyn TargetMigrationCallbacks,
    ) -> TargetMigrationOutcome {
        let residue_tracker = PeerResidueTracker::new();

        let abort_target = |transport: &mut T,
                            callbacks: &mut dyn TargetMigrationCallbacks,
                            residue_tracker: PeerResidueTracker,
                            move_id: Option<u64>,
                            err: MigrationError|
         -> TargetMigrationOutcome {
            if let Some(id) = move_id {
                let _ = transport.send_message(&MigrationMessage::Abort {
                    move_id: id,
                    reason: err.to_string(),
                });
            }
            transport.close();
            callbacks.abort_staged();
            TargetMigrationOutcome {
                final_phase: MigrationPhase::Aborted,
                guest_owned_by_target: false,
                resumed: false,
                ack_sent: false,
                aborted: true,
                residue_tracker,
                error: Some(err),
            }
        };

        // 1. Receive `PrepareIntent`.
        let (move_id, job_id, from_epoch, to_epoch, cpu_fingerprint) =
            match transport.recv_message() {
                Ok(MigrationMessage::PrepareIntent {
                    move_id,
                    job_id,
                    from_epoch,
                    to_epoch,
                    cpu_fingerprint,
                }) => (move_id, job_id, from_epoch, to_epoch, cpu_fingerprint),
                Ok(MigrationMessage::Abort { reason, .. }) => {
                    return abort_target(
                        transport,
                        callbacks,
                        residue_tracker,
                        None,
                        MigrationError::AbortedByPeer(reason),
                    );
                }
                Ok(other) => {
                    return abort_target(
                        transport,
                        callbacks,
                        residue_tracker,
                        None,
                        MigrationError::Protocol(format!("expected PrepareIntent, got {other:?}")),
                    );
                }
                Err(err) => {
                    return abort_target(transport, callbacks, residue_tracker, None, err);
                }
            };

        if move_id == 0 {
            return abort_target(
                transport,
                callbacks,
                residue_tracker,
                Some(move_id),
                MigrationError::Protocol("move_id must be non-zero".into()),
            );
        }

        // Validate monotonic epoch transition (`to_epoch == from_epoch + 1`) and epoch floor.
        if let Err(err) = fence_authority.verify_epoch_transition(from_epoch, to_epoch) {
            return abort_target(transport, callbacks, residue_tracker, Some(move_id), err);
        }

        // Fail-closed on incompatible CPU fingerprint (or any CPU validation error)!
        if let Err(err) = cpu_fingerprint.is_compatible_with_host(&self.host_cpu) {
            let mig_err = match err {
                SnapshotError::IncompatibleGuestCpu(reason) => {
                    MigrationError::IncompatibleCpu(reason)
                }
                other => MigrationError::Snapshot(other),
            };
            return abort_target(
                transport,
                callbacks,
                residue_tracker,
                Some(move_id),
                mig_err,
            );
        }

        // Crash point before sending `PrepareAck`.
        if let Err(err) = injector.check(MigrationCrashPoint::TargetBeforePrepareAck) {
            return abort_target(transport, callbacks, residue_tracker, None, err);
        }

        // 2. Send `PrepareAck`.
        if let Err(err) =
            transport.send_message(&MigrationMessage::PrepareAck { move_id, to_epoch })
        {
            return abort_target(transport, callbacks, residue_tracker, None, err);
        }

        // 3. Receive `FreezeAndManifest`.
        let (manifest, freeze_fence) = match transport.recv_message() {
            Ok(MigrationMessage::FreezeAndManifest {
                transient_manifest,
                lease_fence,
            }) => (transient_manifest, lease_fence),
            Ok(MigrationMessage::Abort { reason, .. }) => {
                return abort_target(
                    transport,
                    callbacks,
                    residue_tracker,
                    None,
                    MigrationError::AbortedByPeer(reason),
                );
            }
            Ok(other) => {
                return abort_target(
                    transport,
                    callbacks,
                    residue_tracker,
                    Some(move_id),
                    MigrationError::Protocol(format!(
                        "expected FreezeAndManifest or Abort, got {other:?}"
                    )),
                );
            }
            Err(err) => {
                return abort_target(transport, callbacks, residue_tracker, None, err);
            }
        };

        if let Err(err) = manifest.validate() {
            return abort_target(
                transport,
                callbacks,
                residue_tracker,
                Some(move_id),
                err.into(),
            );
        }
        if manifest.move_id != move_id {
            return abort_target(
                transport,
                callbacks,
                residue_tracker,
                Some(move_id),
                MigrationError::MoveIdMismatch {
                    expected: move_id,
                    actual: manifest.move_id,
                },
            );
        }
        if manifest.job_id != job_id {
            return abort_target(
                transport,
                callbacks,
                residue_tracker,
                Some(move_id),
                MigrationError::JobIdMismatch {
                    expected: job_id,
                    actual: manifest.job_id,
                },
            );
        }
        if manifest.placement_epoch != to_epoch {
            return abort_target(
                transport,
                callbacks,
                residue_tracker,
                Some(move_id),
                MigrationError::StalePlacementEpoch {
                    expected_min: to_epoch,
                    actual: manifest.placement_epoch,
                },
            );
        }
        if let Err(err) = fence_authority.verify_fence(&freeze_fence) {
            return abort_target(transport, callbacks, residue_tracker, Some(move_id), err);
        }

        // Stage manifest (guest NOT resumed yet).
        if let Err(err) = callbacks.stage_manifest(&manifest) {
            return abort_target(transport, callbacks, residue_tracker, Some(move_id), err);
        }

        // Crash point before sending `TargetReady`.
        if let Err(err) = injector.check(MigrationCrashPoint::TargetBeforeReady) {
            return abort_target(transport, callbacks, residue_tracker, None, err);
        }

        // 4. Send `TargetReady`.
        if let Err(err) =
            transport.send_message(&MigrationMessage::TargetReady { move_id, to_epoch })
        {
            return abort_target(transport, callbacks, residue_tracker, None, err);
        }

        // Crash point after sending `TargetReady` and strictly BEFORE reading `Commit`.
        if let Err(err) = injector.check(MigrationCrashPoint::TargetAfterReadyBeforeCommit) {
            return abort_target(transport, callbacks, residue_tracker, None, err);
        }

        // 5. Await `Commit` (or `Abort` / EOF). Target NEVER resumes without `Commit`!
        let commit_fence = match transport.recv_message() {
            Ok(MigrationMessage::Commit {
                move_id: rx_move_id,
                to_epoch: rx_epoch,
                lease_fence,
            }) => {
                if rx_move_id != move_id {
                    return abort_target(
                        transport,
                        callbacks,
                        residue_tracker,
                        Some(move_id),
                        MigrationError::MoveIdMismatch {
                            expected: move_id,
                            actual: rx_move_id,
                        },
                    );
                }
                if rx_epoch != to_epoch {
                    return abort_target(
                        transport,
                        callbacks,
                        residue_tracker,
                        Some(move_id),
                        MigrationError::StalePlacementEpoch {
                            expected_min: to_epoch,
                            actual: rx_epoch,
                        },
                    );
                }
                lease_fence
            }
            Ok(MigrationMessage::Abort { reason, .. }) => {
                return abort_target(
                    transport,
                    callbacks,
                    residue_tracker,
                    None,
                    MigrationError::AbortedByPeer(reason),
                );
            }
            Ok(other) => {
                return abort_target(
                    transport,
                    callbacks,
                    residue_tracker,
                    Some(move_id),
                    MigrationError::Protocol(format!("expected Commit or Abort, got {other:?}")),
                );
            }
            Err(err) => {
                return abort_target(transport, callbacks, residue_tracker, None, err);
            }
        };

        // Re-verify lease, leader fence, and monotonic epoch transition on `Commit`
        // before registering residue.
        if let Err(err) = fence_authority.verify_fence(&commit_fence) {
            return abort_target(transport, callbacks, residue_tracker, Some(move_id), err);
        }
        if let Err(err) = fence_authority.verify_epoch_transition(from_epoch, to_epoch) {
            return abort_target(transport, callbacks, residue_tracker, Some(move_id), err);
        }

        // Register unpulled peer ranges into `residue_tracker` before sending `CommitReceived`
        // so any registration error aborts cleanly before ownership transfers.
        if let Err(err) = residue_tracker.register_manifest(&manifest) {
            return abort_target(
                transport,
                callbacks,
                PeerResidueTracker::new(),
                Some(move_id),
                err.into(),
            );
        }

        // Atomically re-check fence + epoch and reserve the in-flight commit slot right before
        // sending `CommitReceived` so concurrent duplicate moves sharing `fence_authority`
        // are fenced cleanly without advancing `min_placement_epoch` prematurely.
        let commit_guard =
            match fence_authority.try_begin_commit_epoch(from_epoch, to_epoch, &commit_fence) {
                Ok(guard) => guard,
                Err(err) => {
                    return abort_target(
                        transport,
                        callbacks,
                        PeerResidueTracker::new(),
                        Some(move_id),
                        err,
                    );
                }
            };

        // 6. Send `CommitReceived` strictly BEFORE resuming the sandbox!
        //    If sending fails, Source will not observe `CommitReceived` and will roll back,
        //    so Target drops `commit_guard` (leaving `min_placement_epoch == from_epoch`),
        //    MUST NOT resume, and aborted outcomes return an empty `residue_tracker`.
        if let Err(err) =
            transport.send_message(&MigrationMessage::CommitReceived { move_id, to_epoch })
        {
            drop(commit_guard);
            return abort_target(transport, callbacks, PeerResidueTracker::new(), None, err);
        }

        // `CommitReceived` succeeded: finalize the epoch advancement immediately before
        // resuming the guest.
        commit_guard.commit();

        // 7. Resume the sandbox on Target!
        if let Err(err) = callbacks.resume_guest(&manifest, &residue_tracker) {
            transport.close();
            return TargetMigrationOutcome {
                final_phase: MigrationPhase::Committed,
                guest_owned_by_target: false,
                resumed: false,
                ack_sent: false,
                aborted: false,
                residue_tracker,
                error: Some(err),
            };
        }

        // Post-commit crash point before sending `CommitAck`. Guest IS running on Target!
        if let Err(err) = injector.check(MigrationCrashPoint::TargetAfterCommitBeforeAck) {
            transport.close();
            return TargetMigrationOutcome {
                final_phase: MigrationPhase::Committed,
                guest_owned_by_target: true,
                resumed: true,
                ack_sent: false,
                aborted: false,
                residue_tracker,
                error: Some(err),
            };
        }

        // 8. Best-effort `CommitAck`.
        let ack_sent = transport
            .send_message(&MigrationMessage::CommitAck { move_id, to_epoch })
            .is_ok();

        TargetMigrationOutcome {
            final_phase: MigrationPhase::Committed,
            guest_owned_by_target: true,
            resumed: true,
            ack_sent,
            aborted: false,
            residue_tracker,
            error: None,
        }
    }
}
