//! Deterministic state-machine application for leases, locks, directory batches,
//! recall progress, and bucket imports.

use std::collections::{BTreeMap, BTreeSet};

use rvisor_protocol::JobId;

use super::apply::take_inode;
use super::command::{
    ResolvedImportFile, apply_extent_delta, apply_owner_lock, has_lock_conflict,
    lock_range_inclusive, validate_extent_delta, validate_name,
};
use super::state::{DirLeaseState, FileLeaseState, VolumeState, checked_quota_usage};
use crate::error::{QuotaKind, VolumeError};
use crate::proto::{
    DEFAULT_EXTENT_PAGE_BYTES, DirBatchOp, EXTENT_ALIGN, Extent, ExtentBacking, FileKind,
    InodeAttr, InodeId, LeaseMode, LockKind, LockResult, MAX_LOCK_EXTENT_VERSIONS, VolumeRequest,
    VolumeResponse, pack_extent_page,
};
use crate::tree::TreeInode;

pub(super) fn validate_import<'a>(
    vol: &VolumeState,
    target_dir: InodeId,
    paths: impl Iterator<Item = (&'a [String], u64)>,
) -> Result<(), VolumeError> {
    vol.config.ownership.map_to_canonical(0, 0)?;
    let mut created_names = BTreeMap::new();
    let mut changed_inodes = BTreeMap::new();
    let mut inodes = vol.used_inodes;
    let mut bytes = vol.used_bytes;
    let mut next_inode = vol.next_inode;
    let mut imported = 0u64;
    for (path, size) in paths {
        let mut parent = target_dir;
        for (i, name) in path.iter().enumerate() {
            let key = (parent, name.as_str());
            let existing = created_names
                .get(&key)
                .or_else(|| vol.inodes.get(&parent)?.entries.get(name))
                .map(|&inode| match changed_inodes.get(&inode) {
                    Some(&(kind, size)) => Ok((inode, kind, size)),
                    None => vol
                        .inodes
                        .get(&inode)
                        .map(|node| (inode, node.attr.kind, node.attr.size))
                        .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}"))),
                })
                .transpose()?;
            let last = i + 1 == path.len();
            let (inode, old_size) = match existing {
                Some((inode, FileKind::Directory, _)) if !last => {
                    parent = inode;
                    continue;
                }
                Some((inode, _, _)) if !last => return Err(VolumeError::NotDir(inode)),
                Some((inode, FileKind::Directory, _)) => return Err(VolumeError::IsDir(inode)),
                Some((_, FileKind::Symlink, _)) => {
                    return Err(VolumeError::AlreadyExists(format!("{parent}/{name}")));
                }
                Some((inode, FileKind::Regular, old)) => (inode, old),
                None => {
                    let id = take_inode(&mut next_inode)?;
                    created_names.insert(key, id);
                    inodes =
                        checked_quota_usage(QuotaKind::Inodes, inodes, 1, vol.config.max_inodes)?;
                    (id, 0)
                }
            };
            let (kind, new_size) = if last {
                (FileKind::Regular, size)
            } else {
                (FileKind::Directory, 0)
            };
            bytes = if new_size >= old_size {
                checked_quota_usage(
                    QuotaKind::Bytes,
                    bytes,
                    new_size - old_size,
                    vol.config.max_bytes,
                )?
            } else {
                bytes
                    .checked_sub(old_size - new_size)
                    .ok_or_else(|| VolumeError::CorruptLog("byte quota underflow".into()))?
            };
            changed_inodes.insert(inode, (kind, new_size));
            parent = inode;
        }
        imported = imported.checked_add(size).ok_or_else(|| {
            VolumeError::InvalidArgument("import byte count overflows u64".into())
        })?;
    }
    Ok(())
}

pub(super) fn apply_import(
    vol: &mut VolumeState,
    target_dir: InodeId,
    now_unix_ms: u64,
    files: &[ResolvedImportFile],
) -> Result<VolumeResponse, VolumeError> {
    let (uid, gid) = vol.config.ownership.map_to_canonical(0, 0)?;
    let mut files_imported = 0u64;
    let mut dirs_created = 0u64;
    let mut bytes_imported = 0u64;

    for file in files {
        let mut cur_dir = target_dir;
        let depth = file.rel_path.len();
        for dir_name in &file.rel_path[..depth - 1] {
            let existing = vol
                .inodes
                .get(&cur_dir)
                .and_then(|d| d.entries.get(dir_name).copied());
            if let Some(child_ino) = existing {
                let child = vol
                    .inodes
                    .get(&child_ino)
                    .ok_or_else(|| VolumeError::NotFound(format!("inode {child_ino}")))?;
                if child.attr.kind != FileKind::Directory {
                    return Err(VolumeError::NotDir(child_ino));
                }
                cur_dir = child_ino;
            } else {
                let inode = take_inode(&mut vol.next_inode)?;
                cur_dir = vol
                    .create_directory_or_symlink(
                        cur_dir,
                        dir_name,
                        0o755,
                        0,
                        0,
                        now_unix_ms,
                        Some(inode),
                        None,
                    )?
                    .inode;
                dirs_created += 1;
            }
        }

        let file_name = &file.rel_path[depth - 1];
        let existing = vol
            .inodes
            .get(&cur_dir)
            .and_then(|d| d.entries.get(file_name).copied());

        if let Some(old_ino) = existing {
            let existing = vol
                .inodes
                .get(&old_ino)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {old_ino}")))?;
            if existing.attr.kind == FileKind::Symlink {
                return Err(VolumeError::AlreadyExists(format!("{cur_dir}/{file_name}")));
            }
            if existing.attr.kind == FileKind::Directory {
                return Err(VolumeError::IsDir(old_ino));
            }
            let old_size = existing.attr.size;
            if file.size > old_size {
                vol.check_byte_quota(file.size - old_size)?;
                vol.used_bytes += file.size - old_size;
            } else {
                vol.used_bytes = vol.used_bytes.saturating_sub(old_size - file.size);
            }
            let mut extents = BTreeMap::new();
            for delta in &file.extents {
                vol.record_backing_blobs(&delta.backing);
                apply_extent_delta(&mut extents, delta.clone())?;
            }
            if let Some(node) = vol.inodes.get_mut(&old_ino) {
                node.extents = extents;
                node.attr.size = file.size;
                node.attr.mtime_unix_ms = file.mtime_unix_ms;
            }
            vol.mark_dirty_inode(old_ino);
        } else {
            let new_ino = take_inode(&mut vol.next_inode)?;
            vol.check_inode_quota(1)?;
            vol.check_byte_quota(file.size)?;
            let mut extents = BTreeMap::new();
            for delta in &file.extents {
                vol.record_backing_blobs(&delta.backing);
                apply_extent_delta(&mut extents, delta.clone())?;
            }
            vol.inodes.insert(
                new_ino,
                TreeInode {
                    attr: InodeAttr {
                        symlink_target: None,
                        inode: new_ino,
                        parent: cur_dir,
                        kind: FileKind::Regular,
                        mode: 0o644,
                        uid,
                        gid,
                        size: file.size,
                        mtime_unix_ms: file.mtime_unix_ms,
                        atime_unix_ms: now_unix_ms,
                        nlink: 1,
                    },
                    entries: BTreeMap::new(),
                    extents,
                },
            );
            if let Some(parent_node) = vol.inodes.get_mut(&cur_dir) {
                parent_node.entries.insert(file_name.clone(), new_ino);
                parent_node.attr.mtime_unix_ms = now_unix_ms;
            }
            vol.used_inodes += 1;
            vol.used_bytes += file.size;
            vol.mark_dirty_inode(cur_dir);
            vol.mark_dirty_inode(new_ino);
        }

        files_imported += 1;
        bytes_imported = bytes_imported.checked_add(file.size).ok_or_else(|| {
            VolumeError::InvalidArgument("import byte count overflows u64".into())
        })?;
    }

    Ok(VolumeResponse::ImportBucket {
        files_imported,
        dirs_created,
        bytes_imported,
    })
}

pub(super) fn apply_lease_and_batch_mutation(
    vol: &mut VolumeState,
    job_id: JobId,
    now_ms: u64,
    recall_deadline_ms: u64,
    req: &VolumeRequest,
) -> Result<VolumeResponse, VolumeError> {
    match req {
        VolumeRequest::AcquireLease { inode, mode } => {
            let node = vol
                .inodes
                .get(inode)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}")))?;
            if node.attr.kind != FileKind::Regular {
                return Err(VolumeError::IsDir(*inode));
            }
            let size = node.attr.size;
            let (extents, has_more_extents) =
                pack_extent_page(node.extents.values(), DEFAULT_EXTENT_PAGE_BYTES);

            // Check if caller already holds a compatible lease.
            if let Some(existing) = vol.file_leases.get(inode).and_then(|m| m.get(&job_id))
                && existing.mode == *mode
            {
                return Ok(VolumeResponse::LeaseGranted {
                    epoch: existing.epoch,
                    size,
                    extents,
                    has_more_extents,
                });
            }

            let epoch = vol.alloc_lease_epoch();
            vol.file_leases.entry(*inode).or_default().insert(
                job_id,
                FileLeaseState {
                    job_id,
                    mode: *mode,
                    epoch,
                    recall: None,
                },
            );
            Ok(VolumeResponse::LeaseGranted {
                epoch,
                size,
                extents,
                has_more_extents,
            })
        }
        VolumeRequest::ReleaseLease { inode, epoch } => {
            let expected = vol
                .file_leases
                .get(inode)
                .and_then(|m| m.get(&job_id))
                .map(|l| l.epoch);
            if expected != Some(*epoch) {
                return Err(VolumeError::StaleLeaseEpoch {
                    inode: *inode,
                    expected,
                    provided: *epoch,
                });
            }
            if let Some(leases) = vol.file_leases.get_mut(inode) {
                leases.remove(&job_id);
                if leases.is_empty() {
                    vol.file_leases.remove(inode);
                }
            }
            Ok(VolumeResponse::Unit)
        }
        VolumeRequest::Lock {
            inode,
            owner,
            kind,
            start,
            len,
        } => {
            let node = vol
                .inodes
                .get(inode)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}")))?;
            if node.attr.kind != FileKind::Regular {
                return Err(VolumeError::IsDir(*inode));
            }
            let revalidated_size = node.attr.size;
            let (extent_versions, extent_versions_truncated) =
                if node.extents.len() <= MAX_LOCK_EXTENT_VERSIONS {
                    (
                        node.extents
                            .values()
                            .map(|e| (e.file_offset, e.version))
                            .collect(),
                        false,
                    )
                } else {
                    (Vec::new(), true)
                };

            let (lo, hi) = lock_range_inclusive(*start, *len);
            let key = (job_id, *owner);
            let inode_locks = vol.locks.entry(*inode).or_default();

            if has_lock_conflict(inode_locks, key, *kind, lo, hi) {
                return Ok(VolumeResponse::Lock {
                    result: LockResult::Contended,
                    revalidated_size,
                    extent_versions,
                    extent_versions_truncated,
                });
            }

            let owner_intervals = inode_locks.entry(key).or_default();
            apply_owner_lock(owner_intervals, *kind, lo, hi);
            if owner_intervals.is_empty() {
                inode_locks.remove(&key);
            }
            if inode_locks.is_empty() {
                vol.locks.remove(inode);
            }

            Ok(VolumeResponse::Lock {
                result: LockResult::Acquired,
                revalidated_size,
                extent_versions,
                extent_versions_truncated,
            })
        }
        VolumeRequest::HandoverLocks {
            inode,
            lease_epoch,
            locks,
        } => {
            let lease_ok = vol
                .file_leases
                .get(inode)
                .and_then(|m| m.get(&job_id))
                .is_some_and(|l| l.mode == LeaseMode::Exclusive && l.epoch == *lease_epoch);
            if !lease_ok {
                let expected = vol
                    .file_leases
                    .get(inode)
                    .and_then(|m| m.get(&job_id))
                    .map(|l| l.epoch);
                return Err(VolumeError::StaleLeaseEpoch {
                    inode: *inode,
                    expected,
                    provided: *lease_epoch,
                });
            }

            // Replace any prior locks held by `job_id` on `inode` with the handed-over set.
            let inode_locks = vol.locks.entry(*inode).or_default();
            inode_locks.retain(|&(j, _), _| j != job_id);
            for l in locks {
                if l.kind == LockKind::Unlock {
                    continue;
                }
                let (lo, hi) = lock_range_inclusive(l.start, l.len);
                let intervals = inode_locks.entry((job_id, l.owner)).or_default();
                apply_owner_lock(intervals, l.kind, lo, hi);
            }
            if inode_locks.is_empty() {
                vol.locks.remove(inode);
            }
            Ok(VolumeResponse::Unit)
        }
        VolumeRequest::AcquireDirLease {
            dir_inode,
            reserved_ino_count,
        } => {
            let node = vol
                .inodes
                .get(dir_inode)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {dir_inode}")))?;
            if node.attr.kind != FileKind::Directory {
                return Err(VolumeError::NotDir(*dir_inode));
            }
            if *reserved_ino_count == 0 {
                return Err(VolumeError::InvalidArgument(
                    "reserved_ino_count must be > 0".into(),
                ));
            }

            // If caller already holds a dir lease on `dir_inode`, return it idempotently.
            if let Some(existing) = vol.dir_leases.get(dir_inode)
                && existing.job_id == job_id
            {
                return Ok(VolumeResponse::DirLeaseGranted {
                    ownership: vol.config.ownership,
                    epoch: existing.epoch,
                    ino_start: existing.ino_start,
                    ino_count: existing.ino_count,
                });
            }

            let epoch = vol.alloc_lease_epoch();
            let ino_start = vol.next_inode;
            vol.next_inode = vol
                .next_inode
                .checked_add(u64::from(*reserved_ino_count))
                .ok_or_else(|| VolumeError::InvalidArgument("inode space exhausted".into()))?;

            vol.dir_leases.insert(
                *dir_inode,
                DirLeaseState {
                    dir_inode: *dir_inode,
                    job_id,
                    epoch,
                    ino_start,
                    ino_count: *reserved_ino_count,
                    used_inodes: BTreeSet::new(),
                    nested_dirs: BTreeSet::new(),
                    granted_at_ms: now_ms,
                    recall: None,
                },
            );
            vol.dir_lease_owner_by_inode.insert(*dir_inode, *dir_inode);

            Ok(VolumeResponse::DirLeaseGranted {
                ownership: vol.config.ownership,
                epoch,
                ino_start,
                ino_count: *reserved_ino_count,
            })
        }
        VolumeRequest::ReleaseDirLease { dir_inode, epoch } => {
            let expected = vol
                .dir_leases
                .get(dir_inode)
                .filter(|dl| dl.job_id == job_id)
                .map(|dl| dl.epoch);
            if expected != Some(*epoch) {
                return Err(VolumeError::StaleLeaseEpoch {
                    inode: *dir_inode,
                    expected,
                    provided: *epoch,
                });
            }
            vol.remove_dir_lease(*dir_inode);
            Ok(VolumeResponse::Unit)
        }
        VolumeRequest::PublishDirBatch {
            dir_inode,
            epoch,
            ops,
        } => {
            let expected = vol
                .dir_leases
                .get(dir_inode)
                .filter(|dl| dl.job_id == job_id)
                .map(|dl| dl.epoch);
            if expected != Some(*epoch) {
                return Err(VolumeError::StaleLeaseEpoch {
                    inode: *dir_inode,
                    expected,
                    provided: *epoch,
                });
            }

            let ownership = vol.config.ownership;
            let mut applied = 0u32;

            for op in ops {
                match op {
                    DirBatchOp::CreateFile {
                        parent,
                        inode,
                        name,
                        mode,
                        uid,
                        gid,
                        extents,
                        size,
                        mtime_unix_ms,
                    } => {
                        validate_name(name)?;
                        {
                            let dl = vol.dir_leases.get(dir_inode).expect("lease validated");
                            let parent_allowed =
                                *parent == *dir_inode || dl.nested_dirs.contains(parent);
                            if !parent_allowed {
                                return Err(VolumeError::PermissionDenied(format!(
                                    "parent inode {parent} is not covered by dir lease {dir_inode}"
                                )));
                            }
                            let range_end = dl.ino_start + u64::from(dl.ino_count);
                            if *inode < dl.ino_start || *inode >= range_end {
                                return Err(VolumeError::PermissionDenied(format!(
                                    "inode {inode} outside reserved dir lease range [{}..{range_end})",
                                    dl.ino_start
                                )));
                            }
                            if dl.used_inodes.contains(inode) || vol.inodes.contains_key(inode) {
                                return Err(VolumeError::AlreadyExists(format!(
                                    "reserved inode {inode} already in use"
                                )));
                            }
                        }

                        let p = vol
                            .inodes
                            .get(parent)
                            .ok_or_else(|| VolumeError::NotFound(format!("inode {parent}")))?;
                        if p.attr.kind != FileKind::Directory {
                            return Err(VolumeError::NotDir(*parent));
                        }
                        if p.entries.contains_key(name) {
                            return Err(VolumeError::AlreadyExists(format!("{parent}/{name}")));
                        }

                        let mut max_end = *size;
                        for d in extents {
                            validate_extent_delta(d)?;
                            max_end = max_end.max(d.file_offset + d.len);
                        }
                        vol.check_inode_quota(1)?;
                        vol.check_byte_quota(max_end)?;

                        let (mapped_uid, mapped_gid) = ownership.map_to_canonical(*uid, *gid)?;
                        let mut ext_map = BTreeMap::new();
                        for d in extents {
                            vol.record_backing_blobs(&d.backing);
                            apply_extent_delta(&mut ext_map, d.clone())?;
                        }

                        vol.inodes.insert(
                            *inode,
                            TreeInode {
                                attr: InodeAttr {
                                    symlink_target: None,
                                    inode: *inode,
                                    parent: *parent,
                                    kind: FileKind::Regular,
                                    mode: *mode,
                                    uid: mapped_uid,
                                    gid: mapped_gid,
                                    size: max_end,
                                    mtime_unix_ms: *mtime_unix_ms,
                                    atime_unix_ms: *mtime_unix_ms,
                                    nlink: 1,
                                },
                                entries: BTreeMap::new(),
                                extents: ext_map,
                            },
                        );
                        if let Some(p_mut) = vol.inodes.get_mut(parent) {
                            p_mut.entries.insert(name.clone(), *inode);
                            p_mut.attr.mtime_unix_ms = *mtime_unix_ms;
                        }
                        if let Some(dl) = vol.dir_leases.get_mut(dir_inode) {
                            dl.used_inodes.insert(*inode);
                        }
                        vol.used_inodes += 1;
                        vol.used_bytes = vol.used_bytes.saturating_add(max_end);
                        vol.mark_dirty_inode(*parent);
                        vol.mark_dirty_inode(*inode);
                        applied += 1;
                    }
                    DirBatchOp::Mkdir {
                        parent,
                        inode,
                        name,
                        mode,
                        uid,
                        gid,
                        mtime_unix_ms,
                    }
                    | DirBatchOp::Symlink {
                        parent,
                        inode,
                        name,
                        mode,
                        uid,
                        gid,
                        mtime_unix_ms,
                        ..
                    } => {
                        {
                            let dl = vol.dir_leases.get(dir_inode).expect("lease validated");
                            let parent_allowed =
                                *parent == *dir_inode || dl.nested_dirs.contains(parent);
                            if !parent_allowed {
                                return Err(VolumeError::PermissionDenied(format!(
                                    "parent inode {parent} is not covered by dir lease {dir_inode}"
                                )));
                            }
                            let range_end = dl.ino_start + u64::from(dl.ino_count);
                            if *inode < dl.ino_start || *inode >= range_end {
                                return Err(VolumeError::PermissionDenied(format!(
                                    "inode {inode} outside reserved dir lease range [{}..{range_end})",
                                    dl.ino_start
                                )));
                            }
                            if dl.used_inodes.contains(inode) || vol.inodes.contains_key(inode) {
                                return Err(VolumeError::AlreadyExists(format!(
                                    "reserved inode {inode} already in use"
                                )));
                            }
                        }

                        let target = match op {
                            DirBatchOp::Symlink { target, .. } => Some(target.as_slice()),
                            _ => None,
                        };
                        vol.create_directory_or_symlink(
                            *parent,
                            name,
                            *mode,
                            *uid,
                            *gid,
                            *mtime_unix_ms,
                            Some(*inode),
                            target,
                        )?;
                        let dl = vol.dir_leases.get_mut(dir_inode).expect("lease validated");
                        dl.used_inodes.insert(*inode);
                        if target.is_none() {
                            dl.nested_dirs.insert(*inode);
                            vol.dir_lease_owner_by_inode.insert(*inode, *dir_inode);
                        }
                        applied += 1;
                    }
                    DirBatchOp::Unlink {
                        parent,
                        name,
                        is_dir,
                    } => {
                        validate_name(name)?;
                        {
                            let dl = vol.dir_leases.get(dir_inode).expect("lease validated");
                            let parent_allowed =
                                *parent == *dir_inode || dl.nested_dirs.contains(parent);
                            if !parent_allowed {
                                return Err(VolumeError::PermissionDenied(format!(
                                    "parent inode {parent} is not covered by dir lease {dir_inode}"
                                )));
                            }
                        }
                        let child_ino = {
                            let p = vol
                                .inodes
                                .get(parent)
                                .ok_or_else(|| VolumeError::NotFound(format!("inode {parent}")))?;
                            *p.entries
                                .get(name)
                                .ok_or_else(|| VolumeError::NotFound(format!("{parent}/{name}")))?
                        };
                        let (kind, size, empty) = {
                            let c = vol.inodes.get(&child_ino).ok_or_else(|| {
                                VolumeError::NotFound(format!("inode {child_ino}"))
                            })?;
                            (c.attr.kind, c.attr.size, c.entries.is_empty())
                        };
                        if *is_dir {
                            if kind != FileKind::Directory {
                                return Err(VolumeError::NotDir(child_ino));
                            }
                            if !empty {
                                return Err(VolumeError::NotEmpty(child_ino));
                            }
                        } else if kind == FileKind::Directory {
                            return Err(VolumeError::IsDir(child_ino));
                        }
                        vol.return_inode_quota(size)?;
                        if let Some(p_mut) = vol.inodes.get_mut(parent) {
                            p_mut.entries.remove(name);
                            if *is_dir {
                                p_mut.attr.nlink = p_mut.attr.nlink.saturating_sub(1);
                            }
                            p_mut.attr.mtime_unix_ms = now_ms;
                        }
                        vol.inodes.remove(&child_ino);
                        vol.file_leases.remove(&child_ino);
                        vol.locks.remove(&child_ino);
                        vol.remove_deleted_dir_lease(child_ino);
                        vol.mark_dirty_inode(*parent);
                        vol.mark_dirty_inode(child_ino);
                        applied += 1;
                    }
                    DirBatchOp::Setattr {
                        inode,
                        mode,
                        uid,
                        gid,
                        mtime_unix_ms,
                    } => {
                        let parent = {
                            let n = vol
                                .inodes
                                .get(inode)
                                .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}")))?;
                            n.attr.parent
                        };
                        {
                            let dl = vol.dir_leases.get(dir_inode).expect("lease validated");
                            let covered = *inode == *dir_inode
                                || dl.nested_dirs.contains(inode)
                                || parent == *dir_inode
                                || dl.nested_dirs.contains(&parent);
                            if !covered {
                                return Err(VolumeError::PermissionDenied(format!(
                                    "inode {inode} is not covered by dir lease {dir_inode}"
                                )));
                            }
                        }
                        let new_uid = match *uid {
                            Some(u) => Some(ownership.map_to_canonical(u, 0)?.0),
                            None => None,
                        };
                        let new_gid = match *gid {
                            Some(g) => Some(ownership.map_to_canonical(0, g)?.1),
                            None => None,
                        };
                        let n = vol.inodes.get_mut(inode).expect("inode exists");
                        if mode.is_some() && n.attr.kind == FileKind::Symlink {
                            return Err(VolumeError::InvalidArgument(
                                "cannot set symlink mode".into(),
                            ));
                        }
                        if let Some(m) = *mode {
                            n.attr.mode = m;
                        }
                        if let Some(mu) = new_uid {
                            n.attr.uid = mu;
                        }
                        if let Some(mg) = new_gid {
                            n.attr.gid = mg;
                        }
                        if let Some(mt) = *mtime_unix_ms {
                            n.attr.mtime_unix_ms = mt;
                        }
                        vol.mark_dirty_inode(*inode);
                        applied += 1;
                    }
                }
            }

            Ok(VolumeResponse::PublishDirBatch { applied })
        }
        VolumeRequest::ReportRecallProgress {
            inode,
            epoch,
            bytes_remaining,
        } => {
            let new_deadline = recall_deadline_ms;

            // Check file lease recall first.
            if let Some(lease) = vol
                .file_leases
                .get_mut(inode)
                .and_then(|m| m.get_mut(&job_id))
                && lease.epoch == *epoch
            {
                if let Some(recall) = &mut lease.recall
                    && recall
                        .last_bytes_remaining
                        .is_none_or(|prev| *bytes_remaining < prev || *bytes_remaining == 0)
                {
                    recall.silence_deadline_ms = recall.silence_deadline_ms.max(new_deadline);
                    recall.last_bytes_remaining = Some(*bytes_remaining);
                }
                return Ok(VolumeResponse::Unit);
            }

            // Otherwise check directory lease recall.
            if let Some(dl) = vol.dir_leases.get_mut(inode)
                && dl.job_id == job_id
                && dl.epoch == *epoch
            {
                if let Some(recall) = &mut dl.recall
                    && recall
                        .last_bytes_remaining
                        .is_none_or(|prev| *bytes_remaining < prev || *bytes_remaining == 0)
                {
                    recall.silence_deadline_ms = recall.silence_deadline_ms.max(new_deadline);
                    recall.last_bytes_remaining = Some(*bytes_remaining);
                }
                return Ok(VolumeResponse::Unit);
            }

            Err(VolumeError::StaleLeaseEpoch {
                inode: *inode,
                expected: None,
                provided: *epoch,
            })
        }
        VolumeRequest::CompactInode {
            inode,
            replacements,
        } => {
            let node_kind = vol
                .inodes
                .get(inode)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}")))?
                .attr
                .kind;
            if node_kind != FileKind::Regular {
                return Err(VolumeError::IsDir(*inode));
            }

            let mut swapped_offsets = Vec::new();
            let mut skipped_offsets = Vec::new();
            let mut new_blobs = Vec::new();

            {
                let node = vol.inodes.get_mut(inode).expect("inode exists");
                for swap in replacements {
                    if !swap.file_offset.is_multiple_of(EXTENT_ALIGN)
                        || swap.len == 0
                        || swap.new_backing.byte_len() != swap.len
                        || swap.expected_versions.is_empty()
                    {
                        return Err(VolumeError::InvalidArgument(format!(
                            "invalid CompactSwap at offset {}",
                            swap.file_offset
                        )));
                    }
                    let Some(s_end) = swap.file_offset.checked_add(swap.len) else {
                        return Err(VolumeError::InvalidArgument(
                            "CompactSwap range overflow".into(),
                        ));
                    };

                    if s_end > node.attr.size {
                        skipped_offsets.push(swap.file_offset);
                        continue;
                    }

                    // Collect all existing extents overlapping `[swap.file_offset, s_end)`.
                    let overlapping: Vec<&Extent> = node
                        .extents
                        .values()
                        .filter(|e| {
                            e.file_offset < s_end && e.file_offset + e.len > swap.file_offset
                        })
                        .collect();

                    let matches = overlapping.len() == swap.expected_versions.len()
                        && overlapping.iter().all(|e| {
                            e.file_offset >= swap.file_offset && e.file_offset + e.len <= s_end
                        })
                        && swap.expected_versions.iter().all(|&(exp_off, exp_ver)| {
                            node.extents
                                .get(&exp_off)
                                .is_some_and(|e| e.version == exp_ver)
                        });

                    if !matches {
                        skipped_offsets.push(swap.file_offset);
                        continue;
                    }

                    let mut max_ver = 0u64;
                    let keys: Vec<u64> = overlapping.iter().map(|e| e.file_offset).collect();
                    for k in keys {
                        if let Some(old) = node.extents.remove(&k) {
                            max_ver = max_ver.max(old.version);
                        }
                    }

                    if let ExtentBacking::Blob(slice) = &swap.new_backing {
                        new_blobs.push(slice.blob_id);
                    }
                    node.extents.insert(
                        swap.file_offset,
                        Extent {
                            file_offset: swap.file_offset,
                            len: swap.len,
                            backing: swap.new_backing.clone(),
                            version: max_ver.saturating_add(1),
                        },
                    );
                    swapped_offsets.push(swap.file_offset);
                }
            }

            for b in new_blobs {
                vol.unflushed_tail_blobs.insert(b);
            }
            if !swapped_offsets.is_empty() {
                vol.mark_dirty_inode(*inode);
            }

            Ok(VolumeResponse::Compact {
                swapped_offsets,
                skipped_offsets,
            })
        }
        other => Err(VolumeError::InvalidArgument(format!(
            "unsupported session mutation request: {other:?}"
        ))),
    }
}
