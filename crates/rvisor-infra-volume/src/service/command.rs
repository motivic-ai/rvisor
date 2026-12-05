//! Replicated [`LogCommand`] wire codec and pure domain helpers (locks, extents, inode reads).

use std::collections::BTreeMap;

use rvisor_blob::{BlobSlice, BlobStore};
use rvisor_protocol::{BlobId, JobId, LeaderTerm, PlacementEpoch, ProjectId, WireError};

use super::state::LockedInterval;
use crate::bucket::ExternalObjectStore;
use crate::error::VolumeError;
use crate::proto::{
    BinReader, BinWriter, DirLeaseEpoch, EXTENT_ALIGN, Extent, ExtentBacking, ExtentDelta,
    ExternalExtentRef, FileKind, HeldLease, InodeId, LeaseEpoch, LockKind, RecallReason, SessionId,
    SnapshotId, VolumeConfig, VolumeId, VolumeRequest, decode_extent_backing, decode_extent_delta,
    decode_held_lease, decode_request, decode_volume_config, encode_extent_backing,
    encode_extent_delta, encode_held_lease, encode_request, encode_volume_config,
};
use crate::tree::TreeInode;

pub(super) const LOG_CMD_VERSION: u16 = 6;

#[derive(Clone, Debug)]
pub(super) struct ResolvedImportFile {
    pub(super) rel_path: Vec<String>,
    pub(super) size: u64,
    pub(super) mtime_unix_ms: u64,
    pub(super) extents: Vec<ExtentDelta>,
}

#[derive(Clone, Debug)]
pub(super) struct MaterializedLiveExtent {
    pub(super) volume_id: VolumeId,
    pub(super) inode: InodeId,
    pub(super) file_offset: u64,
    pub(super) new_backing: ExtentBacking,
}

#[derive(Clone, Debug)]
pub(super) enum LogCommand {
    CreateVolume {
        volume_id: VolumeId,
        config: VolumeConfig,
        initial_root_blob: BlobId,
        created_unix_ms: u64,
    },
    OpenSession {
        volume_id: VolumeId,
        tenant_id: ProjectId,
        job_id: JobId,
        placement_epoch: PlacementEpoch,
        client_instance: u64,
        now_unix_ms: u64,
        resumed_recall_deadline_ms: u64,
        held_leases: Vec<HeldLease>,
    },
    SessionOp {
        session_id: SessionId,
        seq: u64,
        now_unix_ms: u64,
        recall_deadline_ms: u64,
        max_session_dedup_entries: u32,
        request: VolumeRequest,
    },
    AnnouncePause {
        job_id: JobId,
        until_unix_ms: u64,
        announced_epoch: PlacementEpoch,
    },
    IssueFileRecall {
        volume_id: VolumeId,
        inode: InodeId,
        targets: Vec<JobId>,
        reason: RecallReason,
        issued_at_ms: u64,
        silence_deadline_ms: u64,
    },
    IssueDirRecall {
        volume_id: VolumeId,
        dir_inode: InodeId,
        reason: RecallReason,
        issued_at_ms: u64,
        silence_deadline_ms: u64,
    },
    StartQuiesce {
        volume_id: VolumeId,
        issued_at_ms: u64,
        silence_deadline_ms: u64,
    },
    CommitSnapshot {
        volume_id: VolumeId,
        snapshot_id: SnapshotId,
        root_blob: BlobId,
        log_index: u64,
        created_unix_ms: u64,
    },
    RootFlushed {
        volume_id: VolumeId,
        root_blob: BlobId,
        log_index: u64,
    },
    RevokeFileLease {
        volume_id: VolumeId,
        inode: InodeId,
        job_id: JobId,
        epoch: LeaseEpoch,
    },
    RevokeDirLease {
        volume_id: VolumeId,
        dir_inode: InodeId,
        epoch: DirLeaseEpoch,
    },
    LeaderChange {
        new_term: LeaderTerm,
        grace_until_ms: u64,
    },
    ApplyImport {
        volume_id: VolumeId,
        target_dir: InodeId,
        now_unix_ms: u64,
        files: Vec<ResolvedImportFile>,
    },
    ExportMaterialized {
        rewritten_snapshots: Vec<(VolumeId, SnapshotId, BlobId)>,
        materialized_extents: Vec<MaterializedLiveExtent>,
    },
    PruneExpiredPauses {
        now_unix_ms: u64,
    },
    OpenSnapshotSession {
        volume_id: VolumeId,
        tenant_id: ProjectId,
        job_id: JobId,
        placement_epoch: PlacementEpoch,
        client_instance: u64,
        snapshot_root: BlobId,
    },
}

impl LogCommand {
    pub(super) fn encode(&self) -> Result<Vec<u8>, VolumeError> {
        let mut w = BinWriter::new();
        w.put_u16(LOG_CMD_VERSION);
        match self {
            Self::CreateVolume {
                volume_id,
                config,
                initial_root_blob,
                created_unix_ms,
            } => {
                w.put_u8(1);
                w.put_u64(*volume_id);
                encode_volume_config(&mut w, config);
                w.put_blob_id(initial_root_blob);
                w.put_u64(*created_unix_ms);
            }
            Self::OpenSession {
                volume_id,
                tenant_id,
                job_id,
                placement_epoch,
                client_instance,
                now_unix_ms,
                resumed_recall_deadline_ms,
                held_leases,
            } => {
                w.put_u8(2);
                w.put_u64(*volume_id);
                w.put_u64(*tenant_id);
                w.put_job_id(*job_id);
                w.put_u64(placement_epoch.0);
                w.put_u64(*client_instance);
                w.put_u64(*now_unix_ms);
                w.put_u64(*resumed_recall_deadline_ms);
                w.put_len(held_leases.len())?;
                for l in held_leases {
                    encode_held_lease(&mut w, l);
                }
            }
            Self::SessionOp {
                session_id,
                seq,
                now_unix_ms,
                recall_deadline_ms,
                max_session_dedup_entries,
                request,
            } => {
                w.put_u8(3);
                w.put_u64(*session_id);
                w.put_u64(*seq);
                w.put_u64(*now_unix_ms);
                w.put_u64(*recall_deadline_ms);
                w.put_u32(*max_session_dedup_entries);
                encode_request(&mut w, request)?;
            }
            Self::AnnouncePause {
                job_id,
                until_unix_ms,
                announced_epoch,
            } => {
                w.put_u8(4);
                w.put_job_id(*job_id);
                w.put_u64(*until_unix_ms);
                w.put_u64(announced_epoch.0);
            }
            Self::IssueFileRecall {
                volume_id,
                inode,
                targets,
                reason,
                issued_at_ms,
                silence_deadline_ms,
            } => {
                w.put_u8(5);
                w.put_u64(*volume_id);
                w.put_u64(*inode);
                w.put_len(targets.len())?;
                for &j in targets {
                    w.put_job_id(j);
                }
                w.put_u8(*reason as u8);
                w.put_u64(*issued_at_ms);
                w.put_u64(*silence_deadline_ms);
            }
            Self::IssueDirRecall {
                volume_id,
                dir_inode,
                reason,
                issued_at_ms,
                silence_deadline_ms,
            } => {
                w.put_u8(6);
                w.put_u64(*volume_id);
                w.put_u64(*dir_inode);
                w.put_u8(*reason as u8);
                w.put_u64(*issued_at_ms);
                w.put_u64(*silence_deadline_ms);
            }
            Self::StartQuiesce {
                volume_id,
                issued_at_ms,
                silence_deadline_ms,
            } => {
                w.put_u8(7);
                w.put_u64(*volume_id);
                w.put_u64(*issued_at_ms);
                w.put_u64(*silence_deadline_ms);
            }
            Self::CommitSnapshot {
                volume_id,
                snapshot_id,
                root_blob,
                log_index,
                created_unix_ms,
            } => {
                w.put_u8(8);
                w.put_u64(*volume_id);
                w.put_u64(*snapshot_id);
                w.put_blob_id(root_blob);
                w.put_u64(*log_index);
                w.put_u64(*created_unix_ms);
            }
            Self::RootFlushed {
                volume_id,
                root_blob,
                log_index,
            } => {
                w.put_u8(9);
                w.put_u64(*volume_id);
                w.put_blob_id(root_blob);
                w.put_u64(*log_index);
            }
            Self::RevokeFileLease {
                volume_id,
                inode,
                job_id,
                epoch,
            } => {
                w.put_u8(10);
                w.put_u64(*volume_id);
                w.put_u64(*inode);
                w.put_job_id(*job_id);
                w.put_u64(*epoch);
            }
            Self::RevokeDirLease {
                volume_id,
                dir_inode,
                epoch,
            } => {
                w.put_u8(11);
                w.put_u64(*volume_id);
                w.put_u64(*dir_inode);
                w.put_u64(*epoch);
            }
            Self::LeaderChange {
                new_term,
                grace_until_ms,
            } => {
                w.put_u8(12);
                w.put_u64(new_term.0);
                w.put_u64(*grace_until_ms);
            }
            Self::ApplyImport {
                volume_id,
                target_dir,
                now_unix_ms,
                files,
            } => {
                w.put_u8(13);
                w.put_u64(*volume_id);
                w.put_u64(*target_dir);
                w.put_u64(*now_unix_ms);
                w.put_len(files.len())?;
                for f in files {
                    w.put_len(f.rel_path.len())?;
                    for seg in &f.rel_path {
                        w.put_str(seg)?;
                    }
                    w.put_u64(f.size);
                    w.put_u64(f.mtime_unix_ms);
                    w.put_len(f.extents.len())?;
                    for d in &f.extents {
                        encode_extent_delta(&mut w, d)?;
                    }
                }
            }
            Self::ExportMaterialized {
                rewritten_snapshots,
                materialized_extents,
            } => {
                w.put_u8(14);
                w.put_len(rewritten_snapshots.len())?;
                for &(vid, sid, blob) in rewritten_snapshots {
                    w.put_u64(vid);
                    w.put_u64(sid);
                    w.put_blob_id(&blob);
                }
                w.put_len(materialized_extents.len())?;
                for m in materialized_extents {
                    w.put_u64(m.volume_id);
                    w.put_u64(m.inode);
                    w.put_u64(m.file_offset);
                    encode_extent_backing(&mut w, &m.new_backing)?;
                }
            }
            Self::PruneExpiredPauses { now_unix_ms } => {
                w.put_u8(15);
                w.put_u64(*now_unix_ms);
            }
            Self::OpenSnapshotSession {
                volume_id,
                tenant_id,
                job_id,
                placement_epoch,
                client_instance,
                snapshot_root,
            } => {
                w.put_u8(16);
                w.put_u64(*volume_id);
                w.put_u64(*tenant_id);
                w.put_job_id(*job_id);
                w.put_u64(placement_epoch.0);
                w.put_u64(*client_instance);
                w.put_blob_id(snapshot_root);
            }
        }
        Ok(w.into_vec())
    }

    pub(super) fn decode(bytes: &[u8]) -> Result<Self, VolumeError> {
        let mut r = BinReader::new(bytes);
        let version = r.get_u16()?;
        if version != LOG_CMD_VERSION {
            return Err(VolumeError::Wire(WireError::UnsupportedVersion(version)));
        }
        let cmd = match r.get_u8()? {
            1 => Self::CreateVolume {
                volume_id: r.get_u64()?,
                config: decode_volume_config(&mut r)?,
                initial_root_blob: r.get_blob_id()?,
                created_unix_ms: r.get_u64()?,
            },
            2 => {
                let volume_id = r.get_u64()?;
                let tenant_id = r.get_u64()?;
                let job_id = r.get_job_id()?;
                let placement_epoch = PlacementEpoch(r.get_u64()?);
                let client_instance = r.get_u64()?;
                let now_unix_ms = r.get_u64()?;
                let resumed_recall_deadline_ms = r.get_u64()?;
                let n = r.get_len(17)?;
                let mut held_leases = Vec::with_capacity(n);
                for _ in 0..n {
                    held_leases.push(decode_held_lease(&mut r)?);
                }
                Self::OpenSession {
                    volume_id,
                    tenant_id,
                    job_id,
                    placement_epoch,
                    client_instance,
                    now_unix_ms,
                    resumed_recall_deadline_ms,
                    held_leases,
                }
            }
            3 => Self::SessionOp {
                session_id: r.get_u64()?,
                seq: r.get_u64()?,
                now_unix_ms: r.get_u64()?,
                recall_deadline_ms: r.get_u64()?,
                max_session_dedup_entries: r.get_u32()?,
                request: decode_request(&mut r)?,
            },
            4 => Self::AnnouncePause {
                job_id: r.get_job_id()?,
                until_unix_ms: r.get_u64()?,
                announced_epoch: PlacementEpoch(r.get_u64()?),
            },
            5 => {
                let volume_id = r.get_u64()?;
                let inode = r.get_u64()?;
                let n = r.get_len(10)?;
                let mut targets = Vec::with_capacity(n);
                for _ in 0..n {
                    targets.push(r.get_job_id()?);
                }
                let reason = RecallReason::from_u8(r.get_u8()?)?;
                let issued_at_ms = r.get_u64()?;
                let silence_deadline_ms = r.get_u64()?;
                Self::IssueFileRecall {
                    volume_id,
                    inode,
                    targets,
                    reason,
                    issued_at_ms,
                    silence_deadline_ms,
                }
            }
            6 => Self::IssueDirRecall {
                volume_id: r.get_u64()?,
                dir_inode: r.get_u64()?,
                reason: RecallReason::from_u8(r.get_u8()?)?,
                issued_at_ms: r.get_u64()?,
                silence_deadline_ms: r.get_u64()?,
            },
            7 => Self::StartQuiesce {
                volume_id: r.get_u64()?,
                issued_at_ms: r.get_u64()?,
                silence_deadline_ms: r.get_u64()?,
            },
            8 => Self::CommitSnapshot {
                volume_id: r.get_u64()?,
                snapshot_id: r.get_u64()?,
                root_blob: r.get_blob_id()?,
                log_index: r.get_u64()?,
                created_unix_ms: r.get_u64()?,
            },
            9 => Self::RootFlushed {
                volume_id: r.get_u64()?,
                root_blob: r.get_blob_id()?,
                log_index: r.get_u64()?,
            },
            10 => Self::RevokeFileLease {
                volume_id: r.get_u64()?,
                inode: r.get_u64()?,
                job_id: r.get_job_id()?,
                epoch: r.get_u64()?,
            },
            11 => Self::RevokeDirLease {
                volume_id: r.get_u64()?,
                dir_inode: r.get_u64()?,
                epoch: r.get_u64()?,
            },
            12 => Self::LeaderChange {
                new_term: LeaderTerm(r.get_u64()?),
                grace_until_ms: r.get_u64()?,
            },
            13 => {
                let volume_id = r.get_u64()?;
                let target_dir = r.get_u64()?;
                let now_unix_ms = r.get_u64()?;
                let nf = r.get_len(24)?;
                let mut files = Vec::with_capacity(nf);
                for _ in 0..nf {
                    let np = r.get_len(4)?;
                    let mut rel_path = Vec::with_capacity(np);
                    for _ in 0..np {
                        rel_path.push(r.get_string()?);
                    }
                    let size = r.get_u64()?;
                    let mtime_unix_ms = r.get_u64()?;
                    let ne = r.get_len(17)?;
                    let mut extents = Vec::with_capacity(ne);
                    for _ in 0..ne {
                        extents.push(decode_extent_delta(&mut r)?);
                    }
                    files.push(ResolvedImportFile {
                        rel_path,
                        size,
                        mtime_unix_ms,
                        extents,
                    });
                }
                Self::ApplyImport {
                    volume_id,
                    target_dir,
                    now_unix_ms,
                    files,
                }
            }
            14 => {
                let ns = r.get_len(16 + BlobId::WIRE_LEN)?;
                let mut rewritten_snapshots = Vec::with_capacity(ns);
                for _ in 0..ns {
                    rewritten_snapshots.push((r.get_u64()?, r.get_u64()?, r.get_blob_id()?));
                }
                let ne = r.get_len(25)?;
                let mut materialized_extents = Vec::with_capacity(ne);
                for _ in 0..ne {
                    materialized_extents.push(MaterializedLiveExtent {
                        volume_id: r.get_u64()?,
                        inode: r.get_u64()?,
                        file_offset: r.get_u64()?,
                        new_backing: decode_extent_backing(&mut r)?,
                    });
                }
                Self::ExportMaterialized {
                    rewritten_snapshots,
                    materialized_extents,
                }
            }
            15 => Self::PruneExpiredPauses {
                now_unix_ms: r.get_u64()?,
            },
            16 => Self::OpenSnapshotSession {
                volume_id: r.get_u64()?,
                tenant_id: r.get_u64()?,
                job_id: r.get_job_id()?,
                placement_epoch: PlacementEpoch(r.get_u64()?),
                client_instance: r.get_u64()?,
                snapshot_root: r.get_blob_id()?,
            },
            other => {
                return Err(VolumeError::Wire(WireError::InvalidDiscriminant {
                    field: "log_command",
                    value: u64::from(other),
                }));
            }
        };
        r.finish()?;
        Ok(cmd)
    }
}

// ---------------------------------------------------------------------------
// POSIX advisory byte-range lock interval arithmetic
// ---------------------------------------------------------------------------

pub(super) fn lock_range_inclusive(start: u64, len: u64) -> (u64, u64) {
    if len == 0 {
        (start, u64::MAX)
    } else {
        (start, start.saturating_add(len - 1))
    }
}

pub(super) fn intervals_overlap(a_lo: u64, a_hi: u64, b_lo: u64, b_hi: u64) -> bool {
    a_lo <= b_hi && b_lo <= a_hi
}

pub(super) fn has_lock_conflict(
    inode_locks: &BTreeMap<(JobId, u64), Vec<LockedInterval>>,
    requester: (JobId, u64),
    kind: LockKind,
    lo: u64,
    hi: u64,
) -> bool {
    if kind == LockKind::Unlock {
        return false;
    }
    for (&owner, intervals) in inode_locks {
        if owner == requester {
            continue;
        }
        for iv in intervals {
            if !intervals_overlap(lo, hi, iv.lo, iv.hi) {
                continue;
            }
            match (kind, iv.kind) {
                (LockKind::Shared, LockKind::Shared) => {}
                _ => return true,
            }
        }
    }
    false
}

/// Apply `LockKind::{Shared, Exclusive, Unlock}` over inclusive `[lo, hi]` for one owner,
/// splitting overlapping locks cleanly and coalescing adjacent/overlapping locks of the same kind.
pub(super) fn apply_owner_lock(
    intervals: &mut Vec<LockedInterval>,
    kind: LockKind,
    lo: u64,
    hi: u64,
) {
    let mut updated = Vec::with_capacity(intervals.len() + 2);
    for iv in intervals.drain(..) {
        if !intervals_overlap(iv.lo, iv.hi, lo, hi) {
            updated.push(iv);
            continue;
        }
        if iv.lo < lo {
            updated.push(LockedInterval {
                kind: iv.kind,
                lo: iv.lo,
                hi: lo - 1,
            });
        }
        if iv.hi > hi {
            updated.push(LockedInterval {
                kind: iv.kind,
                lo: hi + 1,
                hi: iv.hi,
            });
        }
    }

    if kind != LockKind::Unlock {
        updated.push(LockedInterval { kind, lo, hi });
    }

    updated.sort_by_key(|iv| (iv.lo, iv.hi));

    // Coalesce adjacent or overlapping intervals of identical LockKind.
    let mut merged: Vec<LockedInterval> = Vec::with_capacity(updated.len());
    for iv in updated {
        if let Some(last) = merged.last_mut()
            && last.kind == iv.kind
            && (iv.lo <= last.hi || (last.hi < u64::MAX && last.hi + 1 == iv.lo))
        {
            last.hi = last.hi.max(iv.hi);
            continue;
        }
        merged.push(iv);
    }

    *intervals = merged;
}

// ---------------------------------------------------------------------------
// Filename, extent, and backing helpers
// ---------------------------------------------------------------------------

pub(super) fn validate_name(name: &str) -> Result<(), VolumeError> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err(VolumeError::InvalidArgument(format!(
            "invalid filename: {name:?}"
        )));
    }
    Ok(())
}

pub(super) fn validate_extent_delta(delta: &ExtentDelta) -> Result<(), VolumeError> {
    if !delta.file_offset.is_multiple_of(EXTENT_ALIGN) {
        return Err(VolumeError::InvalidArgument(format!(
            "extent file_offset {} is not {EXTENT_ALIGN}-byte aligned",
            delta.file_offset
        )));
    }
    if delta.len == 0 {
        return Err(VolumeError::InvalidArgument(
            "extent delta len must be > 0".into(),
        ));
    }
    if delta.backing.byte_len() != delta.len {
        return Err(VolumeError::InvalidArgument(format!(
            "extent delta len {} does not match backing len {}",
            delta.len,
            delta.backing.byte_len()
        )));
    }
    if delta.file_offset.checked_add(delta.len).is_none() {
        return Err(VolumeError::InvalidArgument(
            "extent file_offset + len overflow".into(),
        ));
    }
    Ok(())
}

pub(super) fn slice_backing(
    backing: &ExtentBacking,
    rel_offset: u64,
    new_len: u64,
) -> Result<ExtentBacking, VolumeError> {
    match backing {
        ExtentBacking::Blob(slice) => {
            let off_u32 = u32::try_from(rel_offset)
                .ok()
                .and_then(|r| slice.offset.checked_add(r))
                .ok_or_else(|| VolumeError::InvalidArgument("blob slice offset overflow".into()))?;
            let len_u32 = u32::try_from(new_len).map_err(|_| {
                VolumeError::InvalidArgument("blob slice length exceeds u32".into())
            })?;
            Ok(ExtentBacking::Blob(BlobSlice {
                blob_id: slice.blob_id,
                offset: off_u32,
                len: len_u32,
            }))
        }
        ExtentBacking::External(ext) => {
            let new_off = ext.offset.checked_add(rel_offset).ok_or_else(|| {
                VolumeError::InvalidArgument("external extent offset overflow".into())
            })?;
            Ok(ExtentBacking::External(ExternalExtentRef {
                grant_id: ext.grant_id,
                bucket: ext.bucket.clone(),
                key: ext.key.clone(),
                pin: ext.pin.clone(),
                offset: new_off,
                len: new_len,
            }))
        }
    }
}

pub(super) fn extent_version_at(extents: &BTreeMap<u64, Extent>, offset: u64) -> u64 {
    if let Some((_, ext)) = extents.range(..=offset).next_back()
        && offset < ext.file_offset.saturating_add(ext.len)
    {
        return ext.version;
    }
    0
}

pub(super) fn apply_extent_delta(
    extents: &mut BTreeMap<u64, Extent>,
    delta: ExtentDelta,
) -> Result<(u64, u64), VolumeError> {
    validate_extent_delta(&delta)?;
    let d_start = delta.file_offset;
    let d_end = d_start + delta.len;

    let overlapping_keys: Vec<u64> = extents
        .iter()
        .filter(|(_, e)| e.file_offset < d_end && e.file_offset + e.len > d_start)
        .map(|(&k, _)| k)
        .collect();

    // Pre-validate that no right-hand split falls on an unaligned offset.
    for &k in &overlapping_keys {
        let e = &extents[&k];
        if e.file_offset + e.len > d_end && !d_end.is_multiple_of(EXTENT_ALIGN) {
            return Err(VolumeError::InvalidArgument(format!(
                "non-4KiB-aligned delta end {d_end} cannot split existing extent [{}, {})",
                e.file_offset,
                e.file_offset + e.len
            )));
        }
    }

    let mut max_prev_version = 0u64;
    let mut reinserts = Vec::new();
    for k in overlapping_keys {
        let e = extents.remove(&k).expect("key collected from map");
        max_prev_version = max_prev_version.max(e.version);
        let e_start = e.file_offset;
        let e_end = e_start + e.len;

        if e_start < d_start {
            let left_len = d_start - e_start;
            let left_backing = slice_backing(&e.backing, 0, left_len)?;
            reinserts.push(Extent {
                file_offset: e_start,
                len: left_len,
                backing: left_backing,
                version: e.version,
            });
        }
        if e_end > d_end {
            let right_rel = d_end - e_start;
            let right_len = e_end - d_end;
            let right_backing = slice_backing(&e.backing, right_rel, right_len)?;
            reinserts.push(Extent {
                file_offset: d_end,
                len: right_len,
                backing: right_backing,
                version: e.version,
            });
        }
    }

    for r in reinserts {
        extents.insert(r.file_offset, r);
    }

    let new_version = max_prev_version.saturating_add(1);
    extents.insert(
        d_start,
        Extent {
            file_offset: d_start,
            len: delta.len,
            backing: delta.backing,
            version: new_version,
        },
    );
    Ok((d_start, new_version))
}

pub(super) fn truncate_extents(
    extents: &mut BTreeMap<u64, Extent>,
    new_size: u64,
) -> Result<(), VolumeError> {
    let to_remove: Vec<u64> = extents.range(new_size..).map(|(&k, _)| k).collect();
    for k in to_remove {
        extents.remove(&k);
    }
    if let Some((&k, ext)) = extents.range(..new_size).next_back()
        && k + ext.len > new_size
    {
        let trimmed_len = new_size - k;
        let trimmed_backing = slice_backing(&ext.backing, 0, trimmed_len)?;
        let new_ver = ext.version.saturating_add(1);
        let entry = extents.get_mut(&k).expect("key exists");
        entry.len = trimmed_len;
        entry.backing = trimmed_backing;
        entry.version = new_ver;
    }
    Ok(())
}

pub(super) fn read_inode_bytes(
    store: &dyn BlobStore,
    external_store: Option<&dyn ExternalObjectStore>,
    node: &TreeInode,
) -> Result<Vec<u8>, VolumeError> {
    if node.attr.kind != FileKind::Regular {
        return Err(VolumeError::IsDir(node.attr.inode));
    }
    let size = usize::try_from(node.attr.size)
        .map_err(|_| VolumeError::InvalidArgument("file size exceeds platform usize".into()))?;
    let mut out = vec![0u8; size];
    for ext in node.extents.values() {
        if ext.file_offset >= node.attr.size {
            continue;
        }
        let copy_len = ext.len.min(node.attr.size - ext.file_offset) as usize;
        if copy_len == 0 {
            continue;
        }
        let bytes = match &ext.backing {
            ExtentBacking::Blob(slice) => {
                store.get_range(&slice.blob_id, u64::from(slice.offset), copy_len)?
            }
            ExtentBacking::External(ext_ref) => {
                let Some(ext_store) = external_store else {
                    return Err(VolumeError::ExternalStore(
                        "external object store not configured for external extent read".into(),
                    ));
                };
                ext_store.get_range_pinned(
                    &ext_ref.bucket,
                    &ext_ref.key,
                    &ext_ref.pin,
                    ext_ref.offset,
                    copy_len as u64,
                )?
            }
        };
        let dst_start = ext.file_offset as usize;
        out[dst_start..dst_start + copy_len].copy_from_slice(&bytes);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
