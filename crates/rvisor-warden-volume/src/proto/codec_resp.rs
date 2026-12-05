//! `VolumeResponse` binary wire codecs.

use rvisor_protocol::{LeaderTerm, WireError};

use super::frame::{
    BinReader, BinWriter, decode_extent, decode_held_lease, decode_inode_attr,
    decode_ownership_map, decode_recall_notice, encode_extent, encode_held_lease,
    encode_inode_attr, encode_ownership_map, encode_recall_notice,
};
use super::{DirEntry, FileKind, LockResult, VolumeResponse};

pub(super) fn encode_response(w: &mut BinWriter, resp: &VolumeResponse) -> Result<(), WireError> {
    match resp {
        VolumeResponse::Unit => w.put_u16(1),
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

pub(super) fn decode_response(r: &mut BinReader<'_>) -> Result<VolumeResponse, WireError> {
    match r.get_u16()? {
        1 => Ok(VolumeResponse::Unit),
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
                let name = r.get_string()?;
                let inode = r.get_u64()?;
                let kind = FileKind::from_u8(r.get_u8()?)?;
                entries.push(DirEntry { name, inode, kind });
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
