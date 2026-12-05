//! Request envelope and `VolumeRequest` binary wire codecs.

use rvisor_protocol::{PlacementEpoch, WireError};

use super::frame::{
    BinReader, BinWriter, decode_byte_range_lock, decode_compact_swap, decode_dir_batch_op,
    decode_extent_delta, decode_held_lease, decode_imported_object, decode_volume_config,
    encode_byte_range_lock, encode_compact_swap, encode_dir_batch_op, encode_extent_delta,
    encode_held_lease, encode_imported_object, encode_volume_config,
};
use super::{LeaseMode, LockKind, VolumeRequest, VolumeRequestEnvelope};

pub(crate) fn encode_request_envelope(
    w: &mut BinWriter,
    env: &VolumeRequestEnvelope,
) -> Result<(), WireError> {
    w.put_u64(env.session_id);
    w.put_u64(env.seq);
    encode_request(w, &env.request)
}

pub(crate) fn decode_request_envelope(
    r: &mut BinReader<'_>,
) -> Result<VolumeRequestEnvelope, WireError> {
    Ok(VolumeRequestEnvelope {
        session_id: r.get_u64()?,
        seq: r.get_u64()?,
        request: decode_request(r)?,
    })
}

pub(crate) fn encode_request(w: &mut BinWriter, req: &VolumeRequest) -> Result<(), WireError> {
    match req {
        VolumeRequest::CreateVolume { volume_id, config } => {
            w.put_u16(1);
            w.put_u64(*volume_id);
            encode_volume_config(w, config);
        }
        VolumeRequest::GetVolumeInfo { volume_id } => {
            w.put_u16(2);
            w.put_u64(*volume_id);
        }
        VolumeRequest::OpenSession {
            volume_id,
            tenant_id,
            job_id,
            placement_epoch,
            client_instance,
            held_leases,
        } => {
            w.put_u16(3);
            w.put_u64(*volume_id);
            w.put_u64(*tenant_id);
            w.put_job_id(*job_id);
            w.put_u64(placement_epoch.0);
            w.put_u64(*client_instance);
            w.put_len(held_leases.len())?;
            for l in held_leases {
                encode_held_lease(w, l);
            }
        }
        VolumeRequest::Lookup { parent, name } => {
            w.put_u16(4);
            w.put_u64(*parent);
            w.put_str(name)?;
        }
        VolumeRequest::Readdir { dir } => {
            w.put_u16(5);
            w.put_u64(*dir);
        }
        VolumeRequest::Getattr { inode } => {
            w.put_u16(6);
            w.put_u64(*inode);
        }
        VolumeRequest::Setattr {
            inode,
            mode,
            uid,
            gid,
            size,
            mtime_unix_ms,
            atime_unix_ms,
        } => {
            w.put_u16(7);
            w.put_u64(*inode);
            w.put_opt_u32(*mode);
            w.put_opt_u32(*uid);
            w.put_opt_u32(*gid);
            w.put_opt_u64(*size);
            w.put_opt_u64(*mtime_unix_ms);
            w.put_opt_u64(*atime_unix_ms);
        }
        VolumeRequest::Create {
            parent,
            name,
            mode,
            uid,
            gid,
            exclusive,
        } => {
            w.put_u16(8);
            w.put_u64(*parent);
            w.put_str(name)?;
            w.put_u32(*mode);
            w.put_u32(*uid);
            w.put_u32(*gid);
            w.put_bool(*exclusive);
        }
        VolumeRequest::Mkdir {
            parent,
            name,
            mode,
            uid,
            gid,
        } => {
            w.put_u16(9);
            w.put_u64(*parent);
            w.put_str(name)?;
            w.put_u32(*mode);
            w.put_u32(*uid);
            w.put_u32(*gid);
        }
        VolumeRequest::Symlink {
            parent,
            name,
            target,
            mode,
            uid,
            gid,
        } => {
            w.put_u16(31);
            w.put_u64(*parent);
            w.put_str(name)?;
            w.put_len(target.len())?;
            w.put_raw_bytes(target);
            w.put_u32(*mode);
            w.put_u32(*uid);
            w.put_u32(*gid);
        }
        VolumeRequest::Unlink {
            parent,
            name,
            is_dir,
        } => {
            w.put_u16(10);
            w.put_u64(*parent);
            w.put_str(name)?;
            w.put_bool(*is_dir);
        }
        VolumeRequest::Rename {
            old_parent,
            old_name,
            new_parent,
            new_name,
        } => {
            w.put_u16(11);
            w.put_u64(*old_parent);
            w.put_str(old_name)?;
            w.put_u64(*new_parent);
            w.put_str(new_name)?;
        }
        VolumeRequest::Truncate {
            inode,
            new_size,
            lease_epoch,
            mtime_unix_ms,
        } => {
            w.put_u16(12);
            w.put_u64(*inode);
            w.put_u64(*new_size);
            w.put_opt_u64(*lease_epoch);
            w.put_u64(*mtime_unix_ms);
        }
        VolumeRequest::AcquireLease { inode, mode } => {
            w.put_u16(13);
            w.put_u64(*inode);
            w.put_u8(*mode as u8);
        }
        VolumeRequest::ReleaseLease { inode, epoch } => {
            w.put_u16(14);
            w.put_u64(*inode);
            w.put_u64(*epoch);
        }
        VolumeRequest::Publish {
            inode,
            lease_epoch,
            deltas,
            mtime_unix_ms,
            expected_base_versions,
        } => {
            w.put_u16(15);
            w.put_u64(*inode);
            w.put_u64(*lease_epoch);
            w.put_len(deltas.len())?;
            for d in deltas {
                encode_extent_delta(w, d)?;
            }
            w.put_u64(*mtime_unix_ms);
            match expected_base_versions {
                None => w.put_u8(0),
                Some(pairs) => {
                    w.put_u8(1);
                    w.put_u64_pairs(pairs)?;
                }
            }
        }
        VolumeRequest::Lock {
            inode,
            owner,
            kind,
            start,
            len,
        } => {
            w.put_u16(16);
            w.put_u64(*inode);
            w.put_u64(*owner);
            w.put_u8(*kind as u8);
            w.put_u64(*start);
            w.put_u64(*len);
        }
        VolumeRequest::HandoverLocks {
            inode,
            lease_epoch,
            locks,
        } => {
            w.put_u16(17);
            w.put_u64(*inode);
            w.put_u64(*lease_epoch);
            w.put_len(locks.len())?;
            for l in locks {
                encode_byte_range_lock(w, l);
            }
        }
        VolumeRequest::AcquireDirLease {
            dir_inode,
            reserved_ino_count,
        } => {
            w.put_u16(18);
            w.put_u64(*dir_inode);
            w.put_u32(*reserved_ino_count);
        }
        VolumeRequest::ReleaseDirLease { dir_inode, epoch } => {
            w.put_u16(19);
            w.put_u64(*dir_inode);
            w.put_u64(*epoch);
        }
        VolumeRequest::PublishDirBatch {
            dir_inode,
            epoch,
            ops,
        } => {
            w.put_u16(20);
            w.put_u64(*dir_inode);
            w.put_u64(*epoch);
            w.put_len(ops.len())?;
            for op in ops {
                encode_dir_batch_op(w, op)?;
            }
        }
        VolumeRequest::ReportRecallProgress {
            inode,
            epoch,
            bytes_remaining,
        } => {
            w.put_u16(21);
            w.put_u64(*inode);
            w.put_u64(*epoch);
            w.put_u64(*bytes_remaining);
        }
        VolumeRequest::AnnouncePause {
            job_id,
            until_unix_ms,
        } => {
            w.put_u16(22);
            w.put_job_id(*job_id);
            w.put_u64(*until_unix_ms);
        }
        VolumeRequest::SnapshotVolume { volume_id, quiesce } => {
            w.put_u16(23);
            w.put_u64(*volume_id);
            w.put_bool(*quiesce);
        }
        VolumeRequest::CompactInode {
            inode,
            replacements,
        } => {
            w.put_u16(24);
            w.put_u64(*inode);
            w.put_len(replacements.len())?;
            for swap in replacements {
                encode_compact_swap(w, swap)?;
            }
        }
        VolumeRequest::ImportBucketPrefix {
            volume_id,
            grant_id,
            bucket,
            prefix,
            target_dir,
            objects,
            eager,
        } => {
            w.put_u16(25);
            w.put_u64(*volume_id);
            w.put_u64(*grant_id);
            w.put_str(bucket)?;
            w.put_str(prefix)?;
            w.put_u64(*target_dir);
            w.put_len(objects.len())?;
            for obj in objects {
                encode_imported_object(w, obj)?;
            }
            w.put_bool(*eager);
        }
        VolumeRequest::ExportBucketPrefix {
            volume_id,
            bucket,
            prefix,
            source_dir,
        } => {
            w.put_u16(26);
            w.put_u64(*volume_id);
            w.put_str(bucket)?;
            w.put_str(prefix)?;
            w.put_u64(*source_dir);
        }
        VolumeRequest::QueryGcRoots { volume_id } => {
            w.put_u16(27);
            w.put_u64(*volume_id);
        }
        VolumeRequest::PollRecalls { volume_id, job_id } => {
            w.put_u16(28);
            w.put_u64(*volume_id);
            w.put_job_id(*job_id);
        }
        VolumeRequest::CheckWritableSharedMmap { inode } => {
            w.put_u16(29);
            w.put_u64(*inode);
        }
        VolumeRequest::QueryAllGcRoots { cursor, limit } => {
            w.put_u16(30);
            w.put_bool(cursor.is_some());
            if let Some(id) = cursor {
                w.put_blob_id(id);
            }
            w.put_u32(*limit);
        }
        VolumeRequest::GetExtents {
            inode,
            after_offset,
            max_bytes,
        } => {
            w.put_u16(32);
            w.put_u64(*inode);
            w.put_opt_u64(*after_offset);
            w.put_u32(*max_bytes);
        }
        VolumeRequest::OpenSnapshotSession {
            volume_id,
            tenant_id,
            job_id,
            placement_epoch,
            client_instance,
            snapshot_root,
        } => {
            w.put_u16(33);
            w.put_u64(*volume_id);
            w.put_u64(*tenant_id);
            w.put_job_id(*job_id);
            w.put_u64(placement_epoch.0);
            w.put_u64(*client_instance);
            w.put_blob_id(snapshot_root);
        }
        VolumeRequest::WaitRecalls {
            volume_id,
            job_id,
            timeout_ms,
        } => {
            w.put_u16(34);
            w.put_u64(*volume_id);
            w.put_job_id(*job_id);
            w.put_u32(*timeout_ms);
        }
        VolumeRequest::QueryLock {
            inode,
            owner,
            kind,
            start,
            len,
        } => {
            w.put_u16(35);
            w.put_u64(*inode);
            w.put_u64(*owner);
            w.put_u8(*kind as u8);
            w.put_u64(*start);
            w.put_u64(*len);
        }
    }
    Ok(())
}

pub(crate) fn decode_request(r: &mut BinReader<'_>) -> Result<VolumeRequest, WireError> {
    match r.get_u16()? {
        1 => Ok(VolumeRequest::CreateVolume {
            volume_id: r.get_u64()?,
            config: decode_volume_config(r)?,
        }),
        2 => Ok(VolumeRequest::GetVolumeInfo {
            volume_id: r.get_u64()?,
        }),
        3 => {
            let volume_id = r.get_u64()?;
            let tenant_id = r.get_u64()?;
            let job_id = r.get_job_id()?;
            let placement_epoch = PlacementEpoch(r.get_u64()?);
            let client_instance = r.get_u64()?;
            let n = r.get_len(17)?;
            let mut held_leases = Vec::with_capacity(n);
            for _ in 0..n {
                held_leases.push(decode_held_lease(r)?);
            }
            Ok(VolumeRequest::OpenSession {
                volume_id,
                tenant_id,
                job_id,
                placement_epoch,
                client_instance,
                held_leases,
            })
        }
        4 => Ok(VolumeRequest::Lookup {
            parent: r.get_u64()?,
            name: r.get_string()?,
        }),
        5 => Ok(VolumeRequest::Readdir { dir: r.get_u64()? }),
        6 => Ok(VolumeRequest::Getattr {
            inode: r.get_u64()?,
        }),
        7 => Ok(VolumeRequest::Setattr {
            inode: r.get_u64()?,
            mode: r.get_opt_u32()?,
            uid: r.get_opt_u32()?,
            gid: r.get_opt_u32()?,
            size: r.get_opt_u64()?,
            mtime_unix_ms: r.get_opt_u64()?,
            atime_unix_ms: r.get_opt_u64()?,
        }),
        8 => Ok(VolumeRequest::Create {
            parent: r.get_u64()?,
            name: r.get_string()?,
            mode: r.get_u32()?,
            uid: r.get_u32()?,
            gid: r.get_u32()?,
            exclusive: r.get_bool()?,
        }),
        9 => Ok(VolumeRequest::Mkdir {
            parent: r.get_u64()?,
            name: r.get_string()?,
            mode: r.get_u32()?,
            uid: r.get_u32()?,
            gid: r.get_u32()?,
        }),
        31 => Ok(VolumeRequest::Symlink {
            parent: r.get_u64()?,
            name: r.get_string()?,
            target: {
                let len = r.get_len(1)?;
                r.take(len)?.to_vec()
            },
            mode: r.get_u32()?,
            uid: r.get_u32()?,
            gid: r.get_u32()?,
        }),
        10 => Ok(VolumeRequest::Unlink {
            parent: r.get_u64()?,
            name: r.get_string()?,
            is_dir: r.get_bool()?,
        }),
        11 => Ok(VolumeRequest::Rename {
            old_parent: r.get_u64()?,
            old_name: r.get_string()?,
            new_parent: r.get_u64()?,
            new_name: r.get_string()?,
        }),
        12 => Ok(VolumeRequest::Truncate {
            inode: r.get_u64()?,
            new_size: r.get_u64()?,
            lease_epoch: r.get_opt_u64()?,
            mtime_unix_ms: r.get_u64()?,
        }),
        13 => Ok(VolumeRequest::AcquireLease {
            inode: r.get_u64()?,
            mode: LeaseMode::from_u8(r.get_u8()?)?,
        }),
        14 => Ok(VolumeRequest::ReleaseLease {
            inode: r.get_u64()?,
            epoch: r.get_u64()?,
        }),
        15 => {
            let inode = r.get_u64()?;
            let lease_epoch = r.get_u64()?;
            let n = r.get_len(17)?;
            let mut deltas = Vec::with_capacity(n);
            for _ in 0..n {
                deltas.push(decode_extent_delta(r)?);
            }
            let mtime_unix_ms = r.get_u64()?;
            let expected_base_versions = match r.get_u8()? {
                0 => None,
                1 => Some(r.get_u64_pairs()?),
                v => {
                    return Err(WireError::InvalidDiscriminant {
                        field: "expected_base_versions",
                        value: u64::from(v),
                    });
                }
            };
            Ok(VolumeRequest::Publish {
                inode,
                lease_epoch,
                deltas,
                mtime_unix_ms,
                expected_base_versions,
            })
        }
        16 => Ok(VolumeRequest::Lock {
            inode: r.get_u64()?,
            owner: r.get_u64()?,
            kind: LockKind::from_u8(r.get_u8()?)?,
            start: r.get_u64()?,
            len: r.get_u64()?,
        }),
        17 => {
            let inode = r.get_u64()?;
            let lease_epoch = r.get_u64()?;
            let n = r.get_len(25)?;
            let mut locks = Vec::with_capacity(n);
            for _ in 0..n {
                locks.push(decode_byte_range_lock(r)?);
            }
            Ok(VolumeRequest::HandoverLocks {
                inode,
                lease_epoch,
                locks,
            })
        }
        18 => Ok(VolumeRequest::AcquireDirLease {
            dir_inode: r.get_u64()?,
            reserved_ino_count: r.get_u32()?,
        }),
        19 => Ok(VolumeRequest::ReleaseDirLease {
            dir_inode: r.get_u64()?,
            epoch: r.get_u64()?,
        }),
        20 => {
            let dir_inode = r.get_u64()?;
            let epoch = r.get_u64()?;
            let n = r.get_len(9)?;
            let mut ops = Vec::with_capacity(n);
            for _ in 0..n {
                ops.push(decode_dir_batch_op(r)?);
            }
            Ok(VolumeRequest::PublishDirBatch {
                dir_inode,
                epoch,
                ops,
            })
        }
        21 => Ok(VolumeRequest::ReportRecallProgress {
            inode: r.get_u64()?,
            epoch: r.get_u64()?,
            bytes_remaining: r.get_u64()?,
        }),
        22 => Ok(VolumeRequest::AnnouncePause {
            job_id: r.get_job_id()?,
            until_unix_ms: r.get_u64()?,
        }),
        23 => Ok(VolumeRequest::SnapshotVolume {
            volume_id: r.get_u64()?,
            quiesce: r.get_bool()?,
        }),
        24 => {
            let inode = r.get_u64()?;
            let n = r.get_len(21)?;
            let mut replacements = Vec::with_capacity(n);
            for _ in 0..n {
                replacements.push(decode_compact_swap(r)?);
            }
            Ok(VolumeRequest::CompactInode {
                inode,
                replacements,
            })
        }
        25 => {
            let volume_id = r.get_u64()?;
            let grant_id = r.get_u64()?;
            let bucket = r.get_string()?;
            let prefix = r.get_string()?;
            let target_dir = r.get_u64()?;
            let n = r.get_len(25)?;
            let mut objects = Vec::with_capacity(n);
            for _ in 0..n {
                objects.push(decode_imported_object(r)?);
            }
            let eager = r.get_bool()?;
            Ok(VolumeRequest::ImportBucketPrefix {
                volume_id,
                grant_id,
                bucket,
                prefix,
                target_dir,
                objects,
                eager,
            })
        }
        26 => Ok(VolumeRequest::ExportBucketPrefix {
            volume_id: r.get_u64()?,
            bucket: r.get_string()?,
            prefix: r.get_string()?,
            source_dir: r.get_u64()?,
        }),
        27 => Ok(VolumeRequest::QueryGcRoots {
            volume_id: r.get_u64()?,
        }),
        28 => Ok(VolumeRequest::PollRecalls {
            volume_id: r.get_u64()?,
            job_id: r.get_job_id()?,
        }),
        29 => Ok(VolumeRequest::CheckWritableSharedMmap {
            inode: r.get_u64()?,
        }),
        30 => {
            let has_cursor = r.get_bool()?;
            let cursor = if has_cursor {
                Some(r.get_blob_id()?)
            } else {
                None
            };
            let limit = r.get_u32()?;
            Ok(VolumeRequest::QueryAllGcRoots { cursor, limit })
        }
        32 => Ok(VolumeRequest::GetExtents {
            inode: r.get_u64()?,
            after_offset: r.get_opt_u64()?,
            max_bytes: r.get_u32()?,
        }),
        33 => Ok(VolumeRequest::OpenSnapshotSession {
            volume_id: r.get_u64()?,
            tenant_id: r.get_u64()?,
            job_id: r.get_job_id()?,
            placement_epoch: PlacementEpoch(r.get_u64()?),
            client_instance: r.get_u64()?,
            snapshot_root: r.get_blob_id()?,
        }),
        34 => Ok(VolumeRequest::WaitRecalls {
            volume_id: r.get_u64()?,
            job_id: r.get_job_id()?,
            timeout_ms: r.get_u32()?,
        }),
        35 => Ok(VolumeRequest::QueryLock {
            inode: r.get_u64()?,
            owner: r.get_u64()?,
            kind: LockKind::from_u8(r.get_u8()?)?,
            start: r.get_u64()?,
            len: r.get_u64()?,
        }),
        other => Err(WireError::InvalidDiscriminant {
            field: "volume_request",
            value: u64::from(other),
        }),
    }
}
