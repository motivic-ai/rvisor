//! `VolumeResponse` wire validation and binary codecs.

use rvisor_protocol::{BlobId, LeaderTerm, WireError};

use super::frame::{
    BinReader, BinWriter, decode_extent, decode_held_lease, decode_inode_attr,
    decode_ownership_map, decode_recall_notice, decode_volume_config, encode_extent,
    encode_held_lease, encode_inode_attr, encode_ownership_map, encode_recall_notice,
    encode_volume_config, validate_extent_wire_limits, validate_wire_len, validate_wire_str,
};
use super::{DirEntry, FileKind, LockResult, VolumeGcRoots, VolumeResponse};

pub(crate) fn validate_response_wire_limits(resp: &VolumeResponse) -> Result<(), WireError> {
    match resp {
        VolumeResponse::Unit
        | VolumeResponse::VolumeCreated { .. }
        | VolumeResponse::VolumeInfo { .. }
        | VolumeResponse::LeasePendingRecall { .. }
        | VolumeResponse::DirLeaseGranted { .. }
        | VolumeResponse::DirLeasePendingRecall { .. }
        | VolumeResponse::PublishDirBatch { .. }
        | VolumeResponse::Snapshot { .. }
        | VolumeResponse::ImportBucket { .. }
        | VolumeResponse::ExportBucket { .. }
        | VolumeResponse::WritableSharedMmapAllowed { .. }
        | VolumeResponse::Unlinked { .. } => {}
        VolumeResponse::SessionOpened { revoked_leases, .. } => {
            validate_wire_len(revoked_leases.len())?;
        }
        VolumeResponse::Attr { attr } | VolumeResponse::Renamed { attr, .. } => {
            attr.checked_target()?;
        }
        VolumeResponse::Getattr { attr, extents, .. } => {
            attr.checked_target()?;
            validate_wire_len(extents.len())?;
            for e in extents {
                validate_extent_wire_limits(e)?;
            }
        }
        VolumeResponse::Readdir { entries } => {
            validate_wire_len(entries.len())?;
            for e in entries {
                validate_wire_str(&e.name)?;
            }
        }
        VolumeResponse::LeaseGranted { extents, .. } => {
            validate_wire_len(extents.len())?;
            for e in extents {
                validate_extent_wire_limits(e)?;
            }
        }
        VolumeResponse::Extents { extents, .. } => {
            validate_wire_len(extents.len())?;
            for e in extents {
                validate_extent_wire_limits(e)?;
            }
        }
        VolumeResponse::Publish {
            committed_versions, ..
        } => {
            validate_wire_len(committed_versions.len())?;
        }
        VolumeResponse::Lock {
            extent_versions, ..
        } => {
            validate_wire_len(extent_versions.len())?;
        }
        VolumeResponse::Compact {
            swapped_offsets,
            skipped_offsets,
        } => {
            validate_wire_len(swapped_offsets.len())?;
            validate_wire_len(skipped_offsets.len())?;
        }
        VolumeResponse::GcRoots(roots) => {
            validate_wire_len(roots.root_index_blobs.len())?;
            validate_wire_len(roots.unflushed_tail_blobs.len())?;
        }
        VolumeResponse::Recalls { notices } => {
            validate_wire_len(notices.len())?;
        }
        VolumeResponse::AllGcRoots { roots, .. } => {
            validate_wire_len(roots.len())?;
        }
    }
    Ok(())
}

pub(crate) fn encode_response(w: &mut BinWriter, resp: &VolumeResponse) -> Result<(), WireError> {
    match resp {
        VolumeResponse::Unit => w.put_u16(1),
        VolumeResponse::VolumeCreated {
            volume_id,
            root_inode,
            root_blob,
        } => {
            w.put_u16(2);
            w.put_u64(*volume_id);
            w.put_u64(*root_inode);
            w.put_blob_id(root_blob);
        }
        VolumeResponse::VolumeInfo {
            volume_id,
            config,
            committed_root,
            log_index,
            used_bytes,
            used_inodes,
            snapshot_count,
        } => {
            w.put_u16(3);
            w.put_u64(*volume_id);
            encode_volume_config(w, config);
            w.put_blob_id(committed_root);
            w.put_u64(*log_index);
            w.put_u64(*used_bytes);
            w.put_u64(*used_inodes);
            w.put_u64(*snapshot_count);
        }
        VolumeResponse::SessionOpened {
            session_id,
            leader_term,
            revoked_leases,
        } => {
            w.put_u16(4);
            w.put_u64(*session_id);
            w.put_u64(leader_term.0);
            w.put_len(revoked_leases.len())?;
            for l in revoked_leases {
                encode_held_lease(w, l);
            }
        }
        VolumeResponse::Attr { attr } => {
            w.put_u16(5);
            encode_inode_attr(w, attr)?;
        }
        VolumeResponse::Getattr {
            attr,
            extents,
            has_more_extents,
        } => {
            w.put_u16(6);
            encode_inode_attr(w, attr)?;
            w.put_len(extents.len())?;
            for e in extents {
                encode_extent(w, e)?;
            }
            w.put_bool(*has_more_extents);
        }
        VolumeResponse::Readdir { entries } => {
            w.put_u16(7);
            w.put_len(entries.len())?;
            for e in entries {
                w.put_str(&e.name)?;
                w.put_u64(e.inode);
                w.put_u8(e.kind as u8);
            }
        }
        VolumeResponse::LeaseGranted {
            epoch,
            size,
            extents,
            has_more_extents,
        } => {
            w.put_u16(8);
            w.put_u64(*epoch);
            w.put_u64(*size);
            w.put_len(extents.len())?;
            for e in extents {
                encode_extent(w, e)?;
            }
            w.put_bool(*has_more_extents);
        }
        VolumeResponse::LeasePendingRecall { holder_job_id } => {
            w.put_u16(9);
            w.put_job_id(*holder_job_id);
        }
        VolumeResponse::Publish {
            new_size,
            committed_versions,
        } => {
            w.put_u16(10);
            w.put_u64(*new_size);
            w.put_u64_pairs(committed_versions)?;
        }
        VolumeResponse::Lock {
            result,
            revalidated_size,
            extent_versions,
            extent_versions_truncated,
        } => {
            w.put_u16(11);
            w.put_u8(*result as u8);
            w.put_u64(*revalidated_size);
            w.put_u64_pairs(extent_versions)?;
            w.put_bool(*extent_versions_truncated);
        }
        VolumeResponse::DirLeaseGranted {
            epoch,
            ino_start,
            ino_count,
            ownership,
        } => {
            w.put_u16(12);
            w.put_u64(*epoch);
            w.put_u64(*ino_start);
            w.put_u32(*ino_count);
            encode_ownership_map(w, ownership);
        }
        VolumeResponse::DirLeasePendingRecall { holder_job_id } => {
            w.put_u16(13);
            w.put_job_id(*holder_job_id);
        }
        VolumeResponse::PublishDirBatch { applied } => {
            w.put_u16(14);
            w.put_u32(*applied);
        }
        VolumeResponse::Snapshot {
            snapshot_id,
            root_blob,
            log_index,
        } => {
            w.put_u16(15);
            w.put_u64(*snapshot_id);
            w.put_blob_id(root_blob);
            w.put_u64(*log_index);
        }
        VolumeResponse::Compact {
            swapped_offsets,
            skipped_offsets,
        } => {
            w.put_u16(16);
            w.put_len(swapped_offsets.len())?;
            for &off in swapped_offsets {
                w.put_u64(off);
            }
            w.put_len(skipped_offsets.len())?;
            for &off in skipped_offsets {
                w.put_u64(off);
            }
        }
        VolumeResponse::ImportBucket {
            files_imported,
            dirs_created,
            bytes_imported,
        } => {
            w.put_u16(17);
            w.put_u64(*files_imported);
            w.put_u64(*dirs_created);
            w.put_u64(*bytes_imported);
        }
        VolumeResponse::ExportBucket {
            files_exported,
            bytes_exported,
            materialized_extents,
            rewritten_snapshots,
        } => {
            w.put_u16(18);
            w.put_u64(*files_exported);
            w.put_u64(*bytes_exported);
            w.put_u64(*materialized_extents);
            w.put_u64(*rewritten_snapshots);
        }
        VolumeResponse::GcRoots(roots) => {
            w.put_u16(19);
            w.put_len(roots.root_index_blobs.len())?;
            for id in &roots.root_index_blobs {
                w.put_blob_id(id);
            }
            w.put_len(roots.unflushed_tail_blobs.len())?;
            for id in &roots.unflushed_tail_blobs {
                w.put_blob_id(id);
            }
        }
        VolumeResponse::Recalls { notices } => {
            w.put_u16(20);
            w.put_len(notices.len())?;
            for n in notices {
                encode_recall_notice(w, n);
            }
        }
        VolumeResponse::WritableSharedMmapAllowed {
            allowed,
            holder_epoch,
        } => {
            w.put_u16(21);
            w.put_bool(*allowed);
            w.put_opt_u64(*holder_epoch);
        }
        VolumeResponse::AllGcRoots {
            roots,
            has_more,
            root_set_epoch,
        } => {
            w.put_u16(22);
            w.put_len(roots.len())?;
            for id in roots {
                w.put_blob_id(id);
            }
            w.put_bool(*has_more);
            w.put_u64(*root_set_epoch);
        }
        VolumeResponse::Unlinked { deleted_inode } => {
            w.put_u16(23);
            w.put_u64(*deleted_inode);
        }
        VolumeResponse::Renamed {
            attr,
            replaced_inode,
        } => {
            w.put_u16(24);
            encode_inode_attr(w, attr)?;
            w.put_opt_u64(*replaced_inode);
        }
        VolumeResponse::Extents {
            size,
            extents,
            has_more,
        } => {
            w.put_u16(25);
            w.put_u64(*size);
            w.put_len(extents.len())?;
            for e in extents {
                encode_extent(w, e)?;
            }
            w.put_bool(*has_more);
        }
    }
    Ok(())
}

pub(crate) fn decode_response(r: &mut BinReader<'_>) -> Result<VolumeResponse, WireError> {
    match r.get_u16()? {
        1 => Ok(VolumeResponse::Unit),
        2 => Ok(VolumeResponse::VolumeCreated {
            volume_id: r.get_u64()?,
            root_inode: r.get_u64()?,
            root_blob: r.get_blob_id()?,
        }),
        3 => Ok(VolumeResponse::VolumeInfo {
            volume_id: r.get_u64()?,
            config: decode_volume_config(r)?,
            committed_root: r.get_blob_id()?,
            log_index: r.get_u64()?,
            used_bytes: r.get_u64()?,
            used_inodes: r.get_u64()?,
            snapshot_count: r.get_u64()?,
        }),
        4 => {
            let session_id = r.get_u64()?;
            let leader_term = LeaderTerm(r.get_u64()?);
            let n = r.get_len(17)?;
            let mut revoked_leases = Vec::with_capacity(n);
            for _ in 0..n {
                revoked_leases.push(decode_held_lease(r)?);
            }
            Ok(VolumeResponse::SessionOpened {
                session_id,
                leader_term,
                revoked_leases,
            })
        }
        5 => Ok(VolumeResponse::Attr {
            attr: decode_inode_attr(r)?,
        }),
        6 => {
            let attr = decode_inode_attr(r)?;
            let n = r.get_len(25)?;
            let mut extents = Vec::with_capacity(n);
            for _ in 0..n {
                extents.push(decode_extent(r)?);
            }
            let has_more_extents = r.get_bool()?;
            Ok(VolumeResponse::Getattr {
                attr,
                extents,
                has_more_extents,
            })
        }
        7 => {
            let n = r.get_len(13)?;
            let mut entries = Vec::with_capacity(n);
            for _ in 0..n {
                entries.push(DirEntry {
                    name: r.get_string()?,
                    inode: r.get_u64()?,
                    kind: FileKind::from_u8(r.get_u8()?)?,
                });
            }
            Ok(VolumeResponse::Readdir { entries })
        }
        8 => {
            let epoch = r.get_u64()?;
            let size = r.get_u64()?;
            let n = r.get_len(25)?;
            let mut extents = Vec::with_capacity(n);
            for _ in 0..n {
                extents.push(decode_extent(r)?);
            }
            let has_more_extents = r.get_bool()?;
            Ok(VolumeResponse::LeaseGranted {
                epoch,
                size,
                extents,
                has_more_extents,
            })
        }
        9 => Ok(VolumeResponse::LeasePendingRecall {
            holder_job_id: r.get_job_id()?,
        }),
        10 => Ok(VolumeResponse::Publish {
            new_size: r.get_u64()?,
            committed_versions: r.get_u64_pairs()?,
        }),
        11 => Ok(VolumeResponse::Lock {
            result: LockResult::from_u8(r.get_u8()?)?,
            revalidated_size: r.get_u64()?,
            extent_versions: r.get_u64_pairs()?,
            extent_versions_truncated: r.get_bool()?,
        }),
        12 => Ok(VolumeResponse::DirLeaseGranted {
            epoch: r.get_u64()?,
            ino_start: r.get_u64()?,
            ino_count: r.get_u32()?,
            ownership: decode_ownership_map(r)?,
        }),
        13 => Ok(VolumeResponse::DirLeasePendingRecall {
            holder_job_id: r.get_job_id()?,
        }),
        14 => Ok(VolumeResponse::PublishDirBatch {
            applied: r.get_u32()?,
        }),
        15 => Ok(VolumeResponse::Snapshot {
            snapshot_id: r.get_u64()?,
            root_blob: r.get_blob_id()?,
            log_index: r.get_u64()?,
        }),
        16 => {
            let n_swapped = r.get_len(8)?;
            let mut swapped_offsets = Vec::with_capacity(n_swapped);
            for _ in 0..n_swapped {
                swapped_offsets.push(r.get_u64()?);
            }
            let n_skipped = r.get_len(8)?;
            let mut skipped_offsets = Vec::with_capacity(n_skipped);
            for _ in 0..n_skipped {
                skipped_offsets.push(r.get_u64()?);
            }
            Ok(VolumeResponse::Compact {
                swapped_offsets,
                skipped_offsets,
            })
        }
        17 => Ok(VolumeResponse::ImportBucket {
            files_imported: r.get_u64()?,
            dirs_created: r.get_u64()?,
            bytes_imported: r.get_u64()?,
        }),
        18 => Ok(VolumeResponse::ExportBucket {
            files_exported: r.get_u64()?,
            bytes_exported: r.get_u64()?,
            materialized_extents: r.get_u64()?,
            rewritten_snapshots: r.get_u64()?,
        }),
        19 => {
            let n_roots = r.get_len(BlobId::WIRE_LEN)?;
            let mut root_index_blobs = Vec::with_capacity(n_roots);
            for _ in 0..n_roots {
                root_index_blobs.push(r.get_blob_id()?);
            }
            let n_tail = r.get_len(BlobId::WIRE_LEN)?;
            let mut unflushed_tail_blobs = Vec::with_capacity(n_tail);
            for _ in 0..n_tail {
                unflushed_tail_blobs.push(r.get_blob_id()?);
            }
            Ok(VolumeResponse::GcRoots(VolumeGcRoots {
                root_index_blobs,
                unflushed_tail_blobs,
            }))
        }
        20 => {
            let n = r.get_len(26)?;
            let mut notices = Vec::with_capacity(n);
            for _ in 0..n {
                notices.push(decode_recall_notice(r)?);
            }
            Ok(VolumeResponse::Recalls { notices })
        }
        21 => Ok(VolumeResponse::WritableSharedMmapAllowed {
            allowed: r.get_bool()?,
            holder_epoch: r.get_opt_u64()?,
        }),
        22 => {
            let n = r.get_len(BlobId::WIRE_LEN)?;
            let mut roots = Vec::with_capacity(n);
            for _ in 0..n {
                roots.push(r.get_blob_id()?);
            }
            let has_more = r.get_bool()?;
            let root_set_epoch = r.get_u64()?;
            Ok(VolumeResponse::AllGcRoots {
                roots,
                has_more,
                root_set_epoch,
            })
        }
        23 => Ok(VolumeResponse::Unlinked {
            deleted_inode: r.get_u64()?,
        }),
        24 => Ok(VolumeResponse::Renamed {
            attr: decode_inode_attr(r)?,
            replaced_inode: r.get_opt_u64()?,
        }),
        25 => {
            let size = r.get_u64()?;
            let n = r.get_len(25)?;
            let mut extents = Vec::with_capacity(n);
            for _ in 0..n {
                extents.push(decode_extent(r)?);
            }
            let has_more = r.get_bool()?;
            Ok(VolumeResponse::Extents {
                size,
                extents,
                has_more,
            })
        }
        other => Err(WireError::InvalidDiscriminant {
            field: "volume_response",
            value: u64::from(other),
        }),
    }
}
