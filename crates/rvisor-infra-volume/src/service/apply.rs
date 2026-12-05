//! Deterministic replicated log application and core namespace/file mutations.

use std::collections::BTreeMap;

use rvisor_blob::BlobStore;
use rvisor_protocol::{JobId, LeaderTerm};

use super::SnapshotRecord;
use super::apply_ops::apply_import;
use super::command::{
    LogCommand, apply_extent_delta, extent_version_at, truncate_extents, validate_extent_delta,
    validate_name,
};
use super::snapshot::load_recovery_tree;
use super::state::{
    PauseState, RecallExpiryTarget, RecallState, ServiceState, SessionState, VolumeState,
    effective_recall_deadline,
};
use crate::error::VolumeError;
use crate::proto::{
    FileKind, HeldLease, InodeAttr, InodeId, ROOT_INODE, RecallReason, VolumeRequest,
    VolumeResponse,
};
use crate::tree::{CowVolumeTree, TreeInode};

pub(super) fn take_inode(next: &mut InodeId) -> Result<InodeId, VolumeError> {
    let inode = *next;
    *next = inode
        .checked_add(1)
        .ok_or_else(|| VolumeError::InvalidArgument("inode space exhausted".into()))?;
    Ok(inode)
}

pub(super) fn apply_log_command(
    state: &mut ServiceState,
    store: &dyn BlobStore,
    _log_index: u64,
    cmd: LogCommand,
    is_replay: bool,
) -> Result<VolumeResponse, VolumeError> {
    match cmd {
        LogCommand::CreateVolume {
            volume_id,
            config: vol_cfg,
            initial_root_blob,
            created_unix_ms,
        } => {
            let cow_tree = if !initial_root_blob.is_zero() {
                load_recovery_tree(store, initial_root_blob)?.unwrap_or(CowVolumeTree {
                    shard_blobs: BTreeMap::new(),
                    committed_root: initial_root_blob,
                    committed_log_index: 0,
                })
            } else {
                CowVolumeTree::default()
            };
            let vol = VolumeState::new(vol_cfg, created_unix_ms, cow_tree);
            state.volumes.insert(volume_id, vol);
            state.bump_root_set_epoch();
            Ok(VolumeResponse::VolumeCreated {
                volume_id,
                root_inode: ROOT_INODE,
                root_blob: initial_root_blob,
            })
        }
        LogCommand::OpenSession {
            volume_id,
            tenant_id,
            job_id,
            placement_epoch,
            client_instance,
            now_unix_ms: _,
            resumed_recall_deadline_ms,
            held_leases,
        } => {
            let vol = match state.volumes.get(&volume_id) {
                Some(vol) if vol.config.tenant_id == tenant_id => vol,
                Some(_) => {
                    eprintln!(
                        "rvisor-infra-volume: OpenSession rejected on apply: volume={volume_id} caller_tenant={tenant_id} job=({},{})",
                        job_id.shard, job_id.sequence
                    );
                    return Err(VolumeError::NoSuchVolume(volume_id));
                }
                None => return Err(VolumeError::NoSuchVolume(volume_id)),
            };

            let mut revoked_leases = Vec::new();
            for held in &held_leases {
                let valid = match *held {
                    HeldLease::File { inode, mode, epoch } => vol
                        .file_leases
                        .get(&inode)
                        .and_then(|m| m.get(&job_id))
                        .is_some_and(|l| l.mode == mode && l.epoch == epoch),
                    HeldLease::Dir { dir_inode, epoch } => vol
                        .dir_leases
                        .get(&dir_inode)
                        .is_some_and(|dl| dl.job_id == job_id && dl.epoch == epoch),
                };
                if !valid {
                    revoked_leases.push(*held);
                }
            }

            let applied_seqs = if let Some(old) = state.active_sessions.remove(&(volume_id, job_id))
            {
                state.session_to_key.remove(&old.session_id);
                state.fenced_sessions.insert(old.session_id);
                if client_instance != 0
                    && old.client_instance == client_instance
                    && old.placement_epoch == placement_epoch
                {
                    old.applied_seqs
                } else {
                    BTreeMap::new()
                }
            } else {
                BTreeMap::new()
            };

            let session_id = state.next_session_id;
            state.next_session_id = state.next_session_id.saturating_add(1);
            state.active_sessions.insert(
                (volume_id, job_id),
                SessionState {
                    session_id,
                    tenant_id,
                    placement_epoch,
                    client_instance,
                    snapshot_root: None,
                    applied_seqs,
                },
            );
            state.session_to_key.insert(session_id, (volume_id, job_id));

            // A job resuming at a placement epoch strictly newer than the one its pause was
            // announced under ends that pause; reopen at the same epoch keeps the pause.
            // Opening a session is hearing from the job, so every pending recall on a lease
            // it still holds gets one normal recall interval from the resume time.
            if state
                .pauses
                .get(&job_id)
                .is_some_and(|p| placement_epoch > p.announced_epoch)
            {
                state.pauses.remove(&job_id);
                state.reschedule_job_recalls(job_id, Some(resumed_recall_deadline_ms));
            }

            Ok(VolumeResponse::SessionOpened {
                session_id,
                leader_term: LeaderTerm(1),
                revoked_leases,
            })
        }
        LogCommand::OpenSnapshotSession {
            volume_id,
            tenant_id,
            job_id,
            placement_epoch,
            client_instance,
            snapshot_root,
        } => {
            let vol = match state.volumes.get(&volume_id) {
                Some(vol) if vol.config.tenant_id == tenant_id => vol,
                Some(_) => {
                    eprintln!(
                        "rvisor-infra-volume: OpenSnapshotSession rejected on apply: volume={volume_id} caller_tenant={tenant_id} job=({},{})",
                        job_id.shard, job_id.sequence
                    );
                    return Err(VolumeError::NoSuchVolume(volume_id));
                }
                None => return Err(VolumeError::NoSuchVolume(volume_id)),
            };
            let known_snapshot = vol.cow_tree.committed_root == snapshot_root
                || vol.snapshots.iter().any(|s| s.root_blob == snapshot_root);
            if !known_snapshot {
                return Err(VolumeError::NotFound(format!(
                    "snapshot {snapshot_root:?} for volume {volume_id}"
                )));
            }

            if let Some(old) = state.active_sessions.remove(&(volume_id, job_id)) {
                state.session_to_key.remove(&old.session_id);
                state.fenced_sessions.insert(old.session_id);
            }

            let session_id = state.next_session_id;
            state.next_session_id = state.next_session_id.saturating_add(1);
            state.active_sessions.insert(
                (volume_id, job_id),
                SessionState {
                    session_id,
                    tenant_id,
                    placement_epoch,
                    client_instance,
                    snapshot_root: Some(snapshot_root),
                    applied_seqs: BTreeMap::new(),
                },
            );
            state.session_to_key.insert(session_id, (volume_id, job_id));

            Ok(VolumeResponse::SessionOpened {
                session_id,
                leader_term: LeaderTerm(1),
                revoked_leases: Vec::new(),
            })
        }
        LogCommand::SessionOp {
            session_id,
            seq,
            now_unix_ms,
            recall_deadline_ms,
            max_session_dedup_entries,
            request,
        } => {
            let (volume_id, job_id) = state.resolve_session(session_id)?;
            if seq > 0
                && let Some(session) = state.active_sessions.get(&(volume_id, job_id))
                && let Some(cached) = session.applied_seqs.get(&seq)
            {
                return Ok(cached.clone());
            }

            let vol = state
                .volumes
                .get_mut(&volume_id)
                .ok_or(VolumeError::NoSuchVolume(volume_id))?;
            let tail_len_before = vol.unflushed_tail_blobs.len();
            let resp =
                apply_volume_mutation(vol, job_id, now_unix_ms, recall_deadline_ms, &request)?;
            if vol.unflushed_tail_blobs.len() != tail_len_before {
                state.bump_root_set_epoch();
            }

            if seq > 0
                && !matches!(
                    resp,
                    VolumeResponse::LeasePendingRecall { .. }
                        | VolumeResponse::DirLeasePendingRecall { .. }
                )
                && let Some(session) = state.active_sessions.get_mut(&(volume_id, job_id))
            {
                session.applied_seqs.insert(seq, resp.clone());
                let dedup_cap = max_session_dedup_entries as usize;
                while session.applied_seqs.len() > dedup_cap {
                    if let Some(&oldest) = session.applied_seqs.keys().next() {
                        session.applied_seqs.remove(&oldest);
                    } else {
                        break;
                    }
                }
            }

            Ok(resp)
        }
        LogCommand::AnnouncePause {
            job_id,
            until_unix_ms,
            announced_epoch,
        } => {
            let mut pause_lowered = false;
            match state.pauses.get_mut(&job_id) {
                Some(existing) if announced_epoch > existing.announced_epoch => {
                    pause_lowered = until_unix_ms < existing.until_unix_ms;
                    *existing = PauseState {
                        until_unix_ms,
                        announced_epoch,
                    };
                }
                Some(existing) if announced_epoch == existing.announced_epoch => {
                    existing.until_unix_ms = existing.until_unix_ms.max(until_unix_ms);
                }
                Some(_) => {
                    // Ignore stale pause announcement from an older placement epoch.
                }
                None => {
                    state.pauses.insert(
                        job_id,
                        PauseState {
                            until_unix_ms,
                            announced_epoch,
                        },
                    );
                }
            }
            if pause_lowered {
                state.reschedule_job_recalls(job_id, None);
            }
            Ok(VolumeResponse::Unit)
        }
        LogCommand::IssueFileRecall {
            volume_id,
            inode,
            targets,
            reason,
            issued_at_ms,
            silence_deadline_ms,
        } => {
            let mut scheduled = Vec::new();
            if let Some(vol) = state.volumes.get_mut(&volume_id)
                && let Some(leases) = vol.file_leases.get_mut(&inode)
            {
                for target_job in targets {
                    if let Some(lease) = leases.get_mut(&target_job)
                        && lease.recall.is_none()
                    {
                        let recall = RecallState {
                            issued_at_ms,
                            silence_deadline_ms,
                            last_bytes_remaining: None,
                            reason,
                        };
                        let eff_deadline = effective_recall_deadline(
                            &recall,
                            target_job,
                            &state.pauses,
                            state.leader_grace_until_ms,
                        );
                        lease.recall = Some(recall);
                        scheduled.push((
                            eff_deadline,
                            RecallExpiryTarget::File {
                                inode,
                                job_id: target_job,
                                epoch: lease.epoch,
                            },
                        ));
                    }
                }
            }
            for (deadline_ms, target) in scheduled {
                state.schedule_recall_expiry(deadline_ms, volume_id, target);
            }
            Ok(VolumeResponse::Unit)
        }
        LogCommand::IssueDirRecall {
            volume_id,
            dir_inode,
            reason,
            issued_at_ms,
            silence_deadline_ms,
        } => {
            let issued = if let Some(vol) = state.volumes.get_mut(&volume_id)
                && let Some(dl) = vol.dir_leases.get_mut(&dir_inode)
                && dl.recall.is_none()
            {
                let recall = RecallState {
                    issued_at_ms,
                    silence_deadline_ms,
                    last_bytes_remaining: None,
                    reason,
                };
                let eff_deadline = effective_recall_deadline(
                    &recall,
                    dl.job_id,
                    &state.pauses,
                    state.leader_grace_until_ms,
                );
                dl.recall = Some(recall);
                Some((eff_deadline, dl.epoch))
            } else {
                None
            };
            if let Some((eff_deadline, epoch)) = issued {
                state.schedule_recall_expiry(
                    eff_deadline,
                    volume_id,
                    RecallExpiryTarget::Dir { dir_inode, epoch },
                );
            }
            Ok(VolumeResponse::Unit)
        }
        LogCommand::StartQuiesce {
            volume_id,
            issued_at_ms,
            silence_deadline_ms,
        } => {
            let mut scheduled = Vec::new();
            if let Some(vol) = state.volumes.get_mut(&volume_id) {
                vol.quiescing = true;
                for (&inode, leases) in &mut vol.file_leases {
                    for (&job_id, lease) in leases.iter_mut() {
                        if lease.recall.is_none() {
                            let recall = RecallState {
                                issued_at_ms,
                                silence_deadline_ms,
                                last_bytes_remaining: None,
                                reason: RecallReason::SnapshotQuiesce,
                            };
                            let eff_deadline = effective_recall_deadline(
                                &recall,
                                job_id,
                                &state.pauses,
                                state.leader_grace_until_ms,
                            );
                            lease.recall = Some(recall);
                            scheduled.push((
                                eff_deadline,
                                RecallExpiryTarget::File {
                                    inode,
                                    job_id,
                                    epoch: lease.epoch,
                                },
                            ));
                        }
                    }
                }
                for (&dir_inode, dl) in &mut vol.dir_leases {
                    if dl.recall.is_none() {
                        let recall = RecallState {
                            issued_at_ms,
                            silence_deadline_ms,
                            last_bytes_remaining: None,
                            reason: RecallReason::SnapshotQuiesce,
                        };
                        let eff_deadline = effective_recall_deadline(
                            &recall,
                            dl.job_id,
                            &state.pauses,
                            state.leader_grace_until_ms,
                        );
                        dl.recall = Some(recall);
                        scheduled.push((
                            eff_deadline,
                            RecallExpiryTarget::Dir {
                                dir_inode,
                                epoch: dl.epoch,
                            },
                        ));
                    }
                }
            }
            for (deadline_ms, target) in scheduled {
                state.schedule_recall_expiry(deadline_ms, volume_id, target);
            }
            Ok(VolumeResponse::Unit)
        }
        LogCommand::CommitSnapshot {
            volume_id,
            snapshot_id,
            root_blob,
            log_index: snap_log_index,
            created_unix_ms,
        } => {
            let vol = state
                .volumes
                .get_mut(&volume_id)
                .ok_or(VolumeError::NoSuchVolume(volume_id))?;
            if is_replay {
                vol.recover_tree_root(store, root_blob, snap_log_index)?;
            }
            vol.quiescing = false;
            vol.next_snapshot_id = vol.next_snapshot_id.max(snapshot_id.saturating_add(1));
            vol.snapshots.push(SnapshotRecord {
                snapshot_id,
                root_blob,
                log_index: snap_log_index,
                created_unix_ms,
            });
            vol.dirty_shards.clear();
            vol.dirty_ops = 0;
            vol.unflushed_tail_blobs.clear();
            state.bump_root_set_epoch();
            Ok(VolumeResponse::Snapshot {
                snapshot_id,
                root_blob,
                log_index: snap_log_index,
            })
        }
        LogCommand::RootFlushed {
            volume_id,
            root_blob,
            log_index: flushed_idx,
        } => {
            let vol = state
                .volumes
                .get_mut(&volume_id)
                .ok_or(VolumeError::NoSuchVolume(volume_id))?;
            if is_replay {
                vol.recover_tree_root(store, root_blob, flushed_idx)?;
            }
            vol.dirty_shards.clear();
            vol.dirty_ops = 0;
            vol.unflushed_tail_blobs.clear();
            state.bump_root_set_epoch();
            Ok(VolumeResponse::Unit)
        }
        LogCommand::RevokeFileLease {
            volume_id,
            inode,
            job_id,
            epoch,
        } => {
            if let Some(vol) = state.volumes.get_mut(&volume_id)
                && let Some(leases) = vol.file_leases.get_mut(&inode)
                && leases.get(&job_id).is_some_and(|l| l.epoch == epoch)
            {
                leases.remove(&job_id);
                if leases.is_empty() {
                    vol.file_leases.remove(&inode);
                }
            }
            Ok(VolumeResponse::Unit)
        }
        LogCommand::RevokeDirLease {
            volume_id,
            dir_inode,
            epoch,
        } => {
            if let Some(vol) = state.volumes.get_mut(&volume_id)
                && vol
                    .dir_leases
                    .get(&dir_inode)
                    .is_some_and(|dl| dl.epoch == epoch)
            {
                vol.remove_dir_lease(dir_inode);
            }
            Ok(VolumeResponse::Unit)
        }
        LogCommand::LeaderChange {
            new_term: _,
            grace_until_ms,
        } => {
            state.leader_grace_until_ms = state.leader_grace_until_ms.max(grace_until_ms);
            Ok(VolumeResponse::Unit)
        }
        LogCommand::ApplyImport {
            volume_id,
            target_dir,
            now_unix_ms,
            files,
        } => {
            let vol = state
                .volumes
                .get_mut(&volume_id)
                .ok_or(VolumeError::NoSuchVolume(volume_id))?;
            let tail_len_before = vol.unflushed_tail_blobs.len();
            let response = apply_import(vol, target_dir, now_unix_ms, &files)?;
            if vol.unflushed_tail_blobs.len() != tail_len_before {
                state.bump_root_set_epoch();
            }
            Ok(response)
        }
        LogCommand::ExportMaterialized {
            rewritten_snapshots,
            materialized_extents,
        } => {
            let mut roots_changed = false;
            for (vid, sid, new_root) in rewritten_snapshots {
                if let Some(vol) = state.volumes.get_mut(&vid)
                    && let Some(snap) = vol.snapshots.iter_mut().find(|s| s.snapshot_id == sid)
                    && snap.root_blob != new_root
                {
                    snap.root_blob = new_root;
                    roots_changed = true;
                }
            }
            for m in materialized_extents {
                if let Some(vol) = state.volumes.get_mut(&m.volume_id) {
                    let tail_len_before = vol.unflushed_tail_blobs.len();
                    vol.record_backing_blobs(&m.new_backing);
                    if vol.unflushed_tail_blobs.len() != tail_len_before {
                        roots_changed = true;
                    }
                    if let Some(node) = vol.inodes.get_mut(&m.inode)
                        && let Some(ext) = node.extents.get_mut(&m.file_offset)
                    {
                        ext.backing = m.new_backing;
                        ext.version = ext.version.saturating_add(1);
                    }
                    vol.mark_dirty_inode(m.inode);
                }
            }
            if roots_changed {
                state.bump_root_set_epoch();
            }
            Ok(VolumeResponse::Unit)
        }
        LogCommand::PruneExpiredPauses { now_unix_ms } => {
            state.pauses.retain(|_, p| p.until_unix_ms > now_unix_ms);
            Ok(VolumeResponse::Unit)
        }
    }
}

pub(super) fn apply_volume_mutation(
    vol: &mut VolumeState,
    job_id: JobId,
    now_ms: u64,
    recall_deadline_ms: u64,
    req: &VolumeRequest,
) -> Result<VolumeResponse, VolumeError> {
    match req {
        VolumeRequest::Create {
            parent,
            name,
            mode,
            uid,
            gid,
            exclusive,
        } => {
            validate_name(name)?;
            let parent_node = vol
                .inodes
                .get(parent)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {parent}")))?;
            if parent_node.attr.kind != FileKind::Directory {
                return Err(VolumeError::NotDir(*parent));
            }
            if let Some(&existing_ino) = parent_node.entries.get(name) {
                if *exclusive {
                    return Err(VolumeError::AlreadyExists(format!("{parent}/{name}")));
                }
                let existing = vol
                    .inodes
                    .get(&existing_ino)
                    .ok_or_else(|| VolumeError::NotFound(format!("inode {existing_ino}")))?;
                if existing.attr.kind == FileKind::Directory {
                    return Err(VolumeError::IsDir(existing_ino));
                }
                return Ok(VolumeResponse::Attr {
                    attr: existing.attr.clone(),
                });
            }

            vol.check_inode_quota(1)?;
            let (mapped_uid, mapped_gid) = vol.config.ownership.map_to_canonical(*uid, *gid)?;
            let ino = take_inode(&mut vol.next_inode)?;
            let attr = InodeAttr {
                symlink_target: None,
                inode: ino,
                parent: *parent,
                kind: FileKind::Regular,
                mode: *mode,
                uid: mapped_uid,
                gid: mapped_gid,
                size: 0,
                mtime_unix_ms: now_ms,
                atime_unix_ms: now_ms,
                nlink: 1,
            };
            vol.inodes.insert(
                ino,
                TreeInode {
                    attr: attr.clone(),
                    entries: BTreeMap::new(),
                    extents: BTreeMap::new(),
                },
            );
            let p = vol.inodes.get_mut(parent).expect("parent exists");
            p.entries.insert(name.clone(), ino);
            p.attr.mtime_unix_ms = now_ms;
            vol.used_inodes += 1;
            vol.mark_dirty_inode(*parent);
            vol.mark_dirty_inode(ino);
            Ok(VolumeResponse::Attr { attr })
        }
        VolumeRequest::Mkdir {
            parent,
            name,
            mode,
            uid,
            gid,
        }
        | VolumeRequest::Symlink {
            parent,
            name,
            mode,
            uid,
            gid,
            ..
        } => {
            let target = match req {
                VolumeRequest::Symlink { target, .. } => Some(target.as_slice()),
                _ => None,
            };
            let attr = vol.create_directory_or_symlink(
                *parent, name, *mode, *uid, *gid, now_ms, None, target,
            )?;
            Ok(VolumeResponse::Attr { attr })
        }
        VolumeRequest::Unlink {
            parent,
            name,
            is_dir,
        } => {
            validate_name(name)?;
            let child_ino = {
                let p = vol
                    .inodes
                    .get(parent)
                    .ok_or_else(|| VolumeError::NotFound(format!("inode {parent}")))?;
                if p.attr.kind != FileKind::Directory {
                    return Err(VolumeError::NotDir(*parent));
                }
                *p.entries
                    .get(name)
                    .ok_or_else(|| VolumeError::NotFound(format!("{parent}/{name}")))?
            };
            if child_ino == ROOT_INODE {
                return Err(VolumeError::InvalidArgument(
                    "cannot unlink root directory".into(),
                ));
            }
            let (kind, child_size, empty) = {
                let child = vol
                    .inodes
                    .get(&child_ino)
                    .ok_or_else(|| VolumeError::NotFound(format!("inode {child_ino}")))?;
                (child.attr.kind, child.attr.size, child.entries.is_empty())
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

            vol.return_inode_quota(child_size)?;
            if let Some(p) = vol.inodes.get_mut(parent) {
                p.entries.remove(name);
                if *is_dir {
                    p.attr.nlink = p.attr.nlink.saturating_sub(1);
                }
                p.attr.mtime_unix_ms = now_ms;
            }
            vol.inodes.remove(&child_ino);
            vol.file_leases.remove(&child_ino);
            vol.locks.remove(&child_ino);
            vol.remove_deleted_dir_lease(child_ino);
            vol.mark_dirty_inode(*parent);
            vol.mark_dirty_inode(child_ino);
            Ok(VolumeResponse::Unlinked {
                deleted_inode: child_ino,
            })
        }
        VolumeRequest::Rename {
            old_parent,
            old_name,
            new_parent,
            new_name,
        } => {
            validate_name(old_name)?;
            validate_name(new_name)?;
            let src_ino = {
                let op = vol
                    .inodes
                    .get(old_parent)
                    .ok_or_else(|| VolumeError::NotFound(format!("inode {old_parent}")))?;
                if op.attr.kind != FileKind::Directory {
                    return Err(VolumeError::NotDir(*old_parent));
                }
                *op.entries
                    .get(old_name)
                    .ok_or_else(|| VolumeError::NotFound(format!("{old_parent}/{old_name}")))?
            };
            let dst_existing = {
                let np = vol
                    .inodes
                    .get(new_parent)
                    .ok_or_else(|| VolumeError::NotFound(format!("inode {new_parent}")))?;
                if np.attr.kind != FileKind::Directory {
                    return Err(VolumeError::NotDir(*new_parent));
                }
                np.entries.get(new_name).copied()
            };

            if (old_parent == new_parent && old_name == new_name) || dst_existing == Some(src_ino) {
                let attr = vol
                    .inodes
                    .get(&src_ino)
                    .ok_or_else(|| VolumeError::NotFound(format!("inode {src_ino}")))?
                    .attr
                    .clone();
                return Ok(VolumeResponse::Renamed {
                    attr,
                    replaced_inode: None,
                });
            }

            let src_kind = vol
                .inodes
                .get(&src_ino)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {src_ino}")))?
                .attr
                .kind;

            // Ancestor loop check when moving a directory: walk up from `new_parent` to `ROOT_INODE`.
            if src_kind == FileKind::Directory {
                let mut cur = *new_parent;
                loop {
                    if cur == src_ino {
                        return Err(VolumeError::LoopDetected {
                            src: src_ino,
                            dst_parent: *new_parent,
                        });
                    }
                    if cur == ROOT_INODE {
                        break;
                    }
                    cur = vol
                        .inodes
                        .get(&cur)
                        .ok_or_else(|| VolumeError::NotFound(format!("inode {cur}")))?
                        .attr
                        .parent;
                }
            }

            // Validate replacement compatibility if destination already exists.
            if let Some(dst_ino) = dst_existing {
                let dst_node = vol
                    .inodes
                    .get(&dst_ino)
                    .ok_or_else(|| VolumeError::NotFound(format!("inode {dst_ino}")))?;
                if src_kind == FileKind::Directory {
                    if dst_node.attr.kind != FileKind::Directory {
                        return Err(VolumeError::NotDir(dst_ino));
                    }
                    if !dst_node.entries.is_empty() {
                        return Err(VolumeError::NotEmpty(dst_ino));
                    }
                } else if dst_node.attr.kind == FileKind::Directory {
                    return Err(VolumeError::IsDir(dst_ino));
                }
            }

            // Apply atomic cross-directory rename.
            if let Some(dst_ino) = dst_existing {
                let removed_size = vol.inodes.get(&dst_ino).map_or(0, |n| n.attr.size);
                vol.return_inode_quota(removed_size)?;
                vol.inodes.remove(&dst_ino);
                vol.file_leases.remove(&dst_ino);
                vol.locks.remove(&dst_ino);
                vol.remove_deleted_dir_lease(dst_ino);
                vol.mark_dirty_inode(dst_ino);
            }

            if src_kind == FileKind::Directory {
                let old_owner = vol.dir_lease_owner_by_inode.get(old_parent).copied();
                let new_owner = vol.dir_lease_owner_by_inode.get(new_parent).copied();
                if old_owner != new_owner
                    && let Some(old_root) = old_owner
                {
                    vol.detach_dir_subtree_from_lease(src_ino, old_root);
                }
            }

            if let Some(op) = vol.inodes.get_mut(old_parent) {
                op.entries.remove(old_name);
                if src_kind == FileKind::Directory
                    && (old_parent != new_parent || dst_existing.is_some())
                {
                    op.attr.nlink = op.attr.nlink.saturating_sub(1);
                }
                op.attr.mtime_unix_ms = now_ms;
            }
            if let Some(np) = vol.inodes.get_mut(new_parent) {
                np.entries.insert(new_name.clone(), src_ino);
                if src_kind == FileKind::Directory
                    && old_parent != new_parent
                    && dst_existing.is_none()
                {
                    np.attr.nlink = np.attr.nlink.saturating_add(1);
                }
                np.attr.mtime_unix_ms = now_ms;
            }
            let attr = {
                let src = vol
                    .inodes
                    .get_mut(&src_ino)
                    .ok_or_else(|| VolumeError::NotFound(format!("inode {src_ino}")))?;
                src.attr.parent = *new_parent;
                src.attr.clone()
            };

            vol.mark_dirty_inode(*old_parent);
            vol.mark_dirty_inode(*new_parent);
            vol.mark_dirty_inode(src_ino);
            Ok(VolumeResponse::Renamed {
                attr,
                replaced_inode: dst_existing,
            })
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
            let ownership = vol.config.ownership;
            let (old_size, kind) = {
                let node = vol
                    .inodes
                    .get(inode)
                    .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}")))?;
                (node.attr.size, node.attr.kind)
            };

            if kind == FileKind::Symlink && (mode.is_some() || size.is_some()) {
                return Err(VolumeError::InvalidArgument(
                    "cannot set symlink mode or size".into(),
                ));
            }
            if let Some(new_size) = *size {
                if kind != FileKind::Regular {
                    return Err(VolumeError::IsDir(*inode));
                }
                if new_size > old_size {
                    vol.check_byte_quota(new_size - old_size)?;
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

            let node = vol.inodes.get_mut(inode).expect("inode exists");
            if let Some(m) = *mode {
                node.attr.mode = m;
            }
            if let Some(mu) = new_uid {
                node.attr.uid = mu;
            }
            if let Some(mg) = new_gid {
                node.attr.gid = mg;
            }
            if let Some(mt) = *mtime_unix_ms {
                node.attr.mtime_unix_ms = mt;
            }
            if let Some(at) = *atime_unix_ms {
                node.attr.atime_unix_ms = at;
            }
            if let Some(new_size) = *size {
                if new_size < old_size {
                    truncate_extents(&mut node.extents, new_size)?;
                    node.attr.size = new_size;
                    vol.used_bytes = vol.used_bytes.saturating_sub(old_size - new_size);
                } else if new_size > old_size {
                    node.attr.size = new_size;
                    vol.used_bytes = vol.used_bytes.saturating_add(new_size - old_size);
                }
            }
            let attr = vol.inodes[inode].attr.clone();
            vol.mark_dirty_inode(*inode);
            Ok(VolumeResponse::Attr { attr })
        }
        VolumeRequest::Truncate {
            inode,
            new_size,
            lease_epoch,
            mtime_unix_ms,
        } => {
            if let Some(ep) = *lease_epoch {
                let expected = vol
                    .file_leases
                    .get(inode)
                    .and_then(|m| m.get(&job_id))
                    .map(|l| l.epoch);
                if expected != Some(ep) {
                    return Err(VolumeError::StaleLeaseEpoch {
                        inode: *inode,
                        expected,
                        provided: ep,
                    });
                }
            }
            let old_size = {
                let node = vol
                    .inodes
                    .get(inode)
                    .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}")))?;
                if node.attr.kind != FileKind::Regular {
                    return Err(VolumeError::IsDir(*inode));
                }
                node.attr.size
            };
            if *new_size > old_size {
                vol.check_byte_quota(*new_size - old_size)?;
            }
            let node = vol.inodes.get_mut(inode).expect("inode exists");
            if *new_size < old_size {
                truncate_extents(&mut node.extents, *new_size)?;
                node.attr.size = *new_size;
                node.attr.mtime_unix_ms = *mtime_unix_ms;
                vol.used_bytes = vol.used_bytes.saturating_sub(old_size - *new_size);
            } else {
                node.attr.size = *new_size;
                node.attr.mtime_unix_ms = *mtime_unix_ms;
                vol.used_bytes = vol.used_bytes.saturating_add(*new_size - old_size);
            }
            let attr = vol.inodes[inode].attr.clone();
            vol.mark_dirty_inode(*inode);
            Ok(VolumeResponse::Attr { attr })
        }
        VolumeRequest::Publish {
            inode,
            lease_epoch,
            deltas,
            mtime_unix_ms,
            expected_base_versions,
        } => {
            // Strictly fence stale or revoked lease epochs.
            let expected_epoch = vol
                .file_leases
                .get(inode)
                .and_then(|m| m.get(&job_id))
                .map(|l| l.epoch);
            if expected_epoch != Some(*lease_epoch) {
                return Err(VolumeError::StaleLeaseEpoch {
                    inode: *inode,
                    expected: expected_epoch,
                    provided: *lease_epoch,
                });
            }

            let node = vol
                .inodes
                .get(inode)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}")))?;
            if node.attr.kind != FileKind::Regular {
                return Err(VolumeError::IsDir(*inode));
            }

            // Validate optional optimistic base extent versions (`B:F14.4`).
            if let Some(expected_vers) = expected_base_versions {
                for &(offset, expected_ver) in expected_vers {
                    let actual_ver = extent_version_at(&node.extents, offset);
                    if actual_ver != expected_ver {
                        return Err(VolumeError::ExtentVersionConflict {
                            inode: *inode,
                            file_offset: offset,
                            expected: expected_ver,
                            actual: actual_ver,
                        });
                    }
                }
            }

            // Validate all deltas and compute monotonic new size before mutating.
            let old_size = node.attr.size;
            let mut max_end = old_size;
            for delta in deltas {
                validate_extent_delta(delta)?;
                max_end = max_end.max(delta.file_offset + delta.len);
            }
            if max_end > old_size {
                vol.check_byte_quota(max_end - old_size)?;
            }

            // Apply atomically onto a clone of the extent map first so any alignment conflict
            // leaves the inode untouched.
            let mut next_extents = vol.inodes[inode].extents.clone();
            let mut committed_versions = Vec::with_capacity(deltas.len());
            for delta in deltas {
                let (off, ver) = apply_extent_delta(&mut next_extents, delta.clone())?;
                committed_versions.push((off, ver));
            }

            for delta in deltas {
                vol.record_backing_blobs(&delta.backing);
            }

            let node_mut = vol.inodes.get_mut(inode).expect("inode exists");
            node_mut.extents = next_extents;
            // Monotonic size raise: Publish NEVER shrinks file size (`B:F14.4`).
            node_mut.attr.size = node_mut.attr.size.max(max_end);
            node_mut.attr.mtime_unix_ms = (*mtime_unix_ms).max(node_mut.attr.mtime_unix_ms);
            let new_size = node_mut.attr.size;
            if new_size > old_size {
                vol.used_bytes = vol.used_bytes.saturating_add(new_size - old_size);
            }
            vol.mark_dirty_inode(*inode);

            Ok(VolumeResponse::Publish {
                new_size,
                committed_versions,
            })
        }
        other => super::apply_ops::apply_lease_and_batch_mutation(
            vol,
            job_id,
            now_ms,
            recall_deadline_ms,
            other,
        ),
    }
}
