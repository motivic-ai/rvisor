use rvisor_blob::BlobId;
use rvisor_protocol::{JobId, PlacementEpoch, WorkerId};

use super::{
    MAX_MIGRATION_MANIFEST_BYTES, MAX_PEER_RANGES, MAX_PINNED_RANGES, MIGRATION_MANIFEST_MAGIC,
    MIGRATION_MANIFEST_VERSION, PAGE_SIZE_U64, ReleasedPeer,
};
use crate::error::SnapshotError;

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
