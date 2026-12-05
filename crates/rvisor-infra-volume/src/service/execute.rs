//! Request dispatch, session handling, lease/lock preflighting, and read-only queries.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::time::{Duration, Instant};

use rvisor_protocol::{BlobId, JobId, LeaderTerm, PlacementEpoch, ProjectId};

use super::apply::apply_volume_mutation;
use super::command::{LogCommand, has_lock_conflict, lock_range_inclusive, validate_name};
use super::state::ServiceState;
use super::{VolumeService, VolumeServiceConfig};
use crate::error::VolumeError;
use crate::proto::{
    DEFAULT_EXTENT_PAGE_BYTES, DirEntry, FileKind, HeldLease, InodeId, LeaseMode, LockKind,
    LockResult, MAX_EXTENT_PAGE_BYTES, MAX_GC_ROOTS_PAGE, MAX_LOCK_EXTENT_VERSIONS,
    MAX_WAIT_RECALLS_TIMEOUT_MS, RecallReason, SessionId, VolumeGcRoots, VolumeId, VolumeRequest,
    VolumeRequestEnvelope, VolumeResponse, pack_extent_page,
};
use crate::tree::TreeInode;

impl VolumeService {
    pub fn open_session(
        &self,
        volume_id: VolumeId,
        tenant_id: ProjectId,
        job_id: JobId,
        placement_epoch: PlacementEpoch,
        held_leases: Vec<HeldLease>,
    ) -> Result<(SessionId, LeaderTerm, Vec<HeldLease>), VolumeError> {
        self.open_session_with_instance(
            volume_id,
            tenant_id,
            job_id,
            placement_epoch,
            0,
            held_leases,
        )
    }

    /// Open a fenced, deduplicated metadata session carrying an explicit `client_instance`.
    /// Reopening with the same non-zero `client_instance` and `placement_epoch` retains the
    /// session's applied-sequence deduplication table.
    pub fn open_session_with_instance(
        &self,
        volume_id: VolumeId,
        tenant_id: ProjectId,
        job_id: JobId,
        placement_epoch: PlacementEpoch,
        client_instance: u64,
        held_leases: Vec<HeldLease>,
    ) -> Result<(SessionId, LeaderTerm, Vec<HeldLease>), VolumeError> {
        match self.execute(VolumeRequestEnvelope {
            session_id: 0,
            seq: 0,
            request: VolumeRequest::OpenSession {
                volume_id,
                tenant_id,
                job_id,
                placement_epoch,
                client_instance,
                held_leases,
            },
        })? {
            VolumeResponse::SessionOpened {
                session_id,
                leader_term,
                revoked_leases,
            } => Ok((session_id, leader_term, revoked_leases)),
            other => Err(VolumeError::InvalidArgument(format!(
                "unexpected response to OpenSession: {other:?}"
            ))),
        }
    }

    /// Execute a single wire-protocol [`VolumeRequestEnvelope`] against the replicated state machine.
    pub fn execute(&self, env: VolumeRequestEnvelope) -> Result<VolumeResponse, VolumeError> {
        // Long-poll recall wait MUST NOT hold `self.state` across `Condvar::wait_timeout`.
        if let VolumeRequest::WaitRecalls {
            volume_id,
            job_id,
            timeout_ms,
        } = env.request
        {
            return self.handle_wait_recalls(env.session_id, volume_id, job_id, timeout_ms);
        }

        self.ensure_leader_synced()?;
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.check_not_fatal()?;
        let _ = self.tick_timeouts_locked(&mut guard)?;

        let result = match env.request {
            VolumeRequest::CreateVolume { volume_id, config } => {
                self.handle_create_volume(&mut guard, volume_id, config)
            }
            VolumeRequest::GetVolumeInfo { volume_id } => {
                let vol = guard
                    .volumes
                    .get(&volume_id)
                    .ok_or(VolumeError::NoSuchVolume(volume_id))?;
                Ok(VolumeResponse::VolumeInfo {
                    volume_id,
                    config: vol.config.clone(),
                    committed_root: vol.cow_tree.committed_root,
                    log_index: guard.last_applied_index,
                    used_bytes: vol.used_bytes,
                    used_inodes: vol.used_inodes,
                    snapshot_count: vol.snapshots.len() as u64,
                })
            }
            VolumeRequest::OpenSession {
                volume_id,
                tenant_id,
                job_id,
                placement_epoch,
                client_instance,
                held_leases,
            } => self.handle_open_session(
                &mut guard,
                volume_id,
                tenant_id,
                job_id,
                placement_epoch,
                client_instance,
                held_leases,
            ),
            VolumeRequest::OpenSnapshotSession {
                volume_id,
                tenant_id,
                job_id,
                placement_epoch,
                client_instance,
                snapshot_root,
            } => self.handle_open_snapshot_session(
                &mut guard,
                volume_id,
                tenant_id,
                job_id,
                placement_epoch,
                client_instance,
                snapshot_root,
            ),
            VolumeRequest::AnnouncePause {
                job_id,
                until_unix_ms,
            } => {
                let announced_epoch = if env.session_id != 0 {
                    let (sess_vol, sess_job) = guard.resolve_session(env.session_id)?;
                    if sess_job != job_id {
                        return Err(VolumeError::PermissionDenied(format!(
                            "session {} belongs to job {sess_job:?}, not {job_id:?}",
                            env.session_id
                        )));
                    }
                    guard
                        .active_sessions
                        .get(&(sess_vol, sess_job))
                        .map(|s| s.placement_epoch)
                        .unwrap_or(PlacementEpoch(0))
                } else {
                    guard
                        .active_sessions
                        .iter()
                        .filter(|&(&(_, j), _)| j == job_id)
                        .map(|(_, s)| s.placement_epoch)
                        .max()
                        .unwrap_or(PlacementEpoch(0))
                };
                self.append_and_apply_locked(
                    &mut guard,
                    LogCommand::AnnouncePause {
                        job_id,
                        until_unix_ms,
                        announced_epoch,
                    },
                )?;
                Ok(VolumeResponse::Unit)
            }
            VolumeRequest::SnapshotVolume { volume_id, quiesce } => {
                if env.session_id != 0 {
                    let (sess_vol, sess_job) = guard.resolve_session(env.session_id)?;
                    if sess_vol != volume_id {
                        return Err(VolumeError::PermissionDenied(format!(
                            "session {} belongs to volume {sess_vol}, not {volume_id}",
                            env.session_id
                        )));
                    }
                    if guard
                        .active_sessions
                        .get(&(sess_vol, sess_job))
                        .is_some_and(|s| s.snapshot_root.is_some())
                    {
                        return Err(VolumeError::PermissionDenied(
                            "read-only snapshot session".into(),
                        ));
                    }
                }
                self.handle_snapshot_volume(&mut guard, volume_id, quiesce)
            }
            VolumeRequest::QueryGcRoots { volume_id } => {
                let vol = guard
                    .volumes
                    .get(&volume_id)
                    .ok_or(VolumeError::NoSuchVolume(volume_id))?;
                let mut roots = BTreeSet::new();
                if !vol.cow_tree.committed_root.is_zero() {
                    roots.insert(vol.cow_tree.committed_root);
                }
                for snap in &vol.snapshots {
                    if !snap.root_blob.is_zero() {
                        roots.insert(snap.root_blob);
                    }
                }
                Ok(VolumeResponse::GcRoots(VolumeGcRoots {
                    root_index_blobs: roots.into_iter().collect(),
                    unflushed_tail_blobs: vol.unflushed_tail_blobs.iter().copied().collect(),
                }))
            }
            VolumeRequest::QueryAllGcRoots { cursor, limit } => {
                if limit == 0 || limit > MAX_GC_ROOTS_PAGE {
                    return Err(VolumeError::InvalidArgument(format!(
                        "QueryAllGcRoots limit {limit} out of range 1..={MAX_GC_ROOTS_PAGE}"
                    )));
                }
                let mut all = BTreeSet::new();
                let mut insert_if_after = |id: BlobId| {
                    if id.is_zero() {
                        return;
                    }
                    if let Some(c) = cursor
                        && id <= c
                    {
                        return;
                    }
                    all.insert(id);
                };
                for vol in guard.volumes.values() {
                    insert_if_after(vol.cow_tree.committed_root);
                    for snap in &vol.snapshots {
                        insert_if_after(snap.root_blob);
                    }
                    for &tail_id in &vol.unflushed_tail_blobs {
                        insert_if_after(tail_id);
                    }
                }
                let limit_usize = limit as usize;
                let has_more = all.len() > limit_usize;
                let roots = all.into_iter().take(limit_usize).collect();
                Ok(VolumeResponse::AllGcRoots {
                    roots,
                    has_more,
                    root_set_epoch: guard.root_set_epoch,
                })
            }
            VolumeRequest::PollRecalls { volume_id, job_id } => {
                if env.session_id != 0 {
                    let (sess_vol, sess_job) = guard.resolve_session(env.session_id)?;
                    if sess_vol != volume_id || sess_job != job_id {
                        return Err(VolumeError::PermissionDenied(format!(
                            "session {} belongs to (vol={sess_vol}, job={sess_job:?}), not (vol={volume_id}, job={job_id:?})",
                            env.session_id
                        )));
                    }
                }
                let notices = guard.pending_recalls(volume_id, job_id);
                Ok(VolumeResponse::Recalls { notices })
            }
            VolumeRequest::WaitRecalls { .. } => {
                unreachable!("WaitRecalls handled before acquiring self.state")
            }
            VolumeRequest::ImportBucketPrefix {
                volume_id,
                grant_id,
                bucket,
                prefix,
                target_dir,
                objects,
                eager,
            } => self.handle_import_bucket_prefix(
                &mut guard, volume_id, grant_id, bucket, prefix, target_dir, objects, eager,
            ),
            VolumeRequest::ExportBucketPrefix {
                volume_id,
                bucket,
                prefix,
                source_dir,
            } => {
                self.handle_export_bucket_prefix(&mut guard, volume_id, bucket, prefix, source_dir)
            }
            session_req => {
                self.handle_session_request(&mut guard, env.session_id, env.seq, session_req)
            }
        };

        self.check_not_fatal()?;
        if result.is_ok() {
            self.condvar.notify_all();
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_open_session(
        &self,
        state: &mut ServiceState,
        volume_id: VolumeId,
        tenant_id: ProjectId,
        job_id: JobId,
        placement_epoch: PlacementEpoch,
        client_instance: u64,
        held_leases: Vec<HeldLease>,
    ) -> Result<VolumeResponse, VolumeError> {
        match state.volumes.get(&volume_id) {
            Some(vol) if vol.config.tenant_id == tenant_id => {}
            Some(_) => {
                eprintln!(
                    "rvisor-infra-volume: OpenSession rejected: volume={volume_id} caller_tenant={tenant_id} job=({},{})",
                    job_id.shard, job_id.sequence
                );
                return Err(VolumeError::NoSuchVolume(volume_id));
            }
            None => return Err(VolumeError::NoSuchVolume(volume_id)),
        }
        if let Some(existing) = state.active_sessions.get(&(volume_id, job_id))
            && placement_epoch < existing.placement_epoch
        {
            return Err(VolumeError::StalePlacementEpoch {
                current: existing.placement_epoch,
                offered: placement_epoch,
            });
        }

        let now_unix_ms = self.clock.now_unix_ms();
        let resumed_recall_deadline_ms = now_unix_ms.saturating_add(self.config.recall_silence_ms);
        let (_, mut resp) = self.append_and_apply_locked(
            state,
            LogCommand::OpenSession {
                volume_id,
                tenant_id,
                job_id,
                placement_epoch,
                client_instance,
                now_unix_ms,
                resumed_recall_deadline_ms,
                held_leases,
            },
        )?;
        if let VolumeResponse::SessionOpened { leader_term, .. } = &mut resp {
            *leader_term = self.log.leader_term();
        }
        Ok(resp)
    }

    fn handle_wait_recalls(
        &self,
        session_id: SessionId,
        volume_id: VolumeId,
        job_id: JobId,
        timeout_ms: u32,
    ) -> Result<VolumeResponse, VolumeError> {
        self.ensure_leader_synced()?;
        let capped_ms = u64::from(timeout_ms.min(MAX_WAIT_RECALLS_TIMEOUT_MS));
        let deadline = Instant::now() + Duration::from_millis(capped_ms);
        loop {
            // Sample recall generation BEFORE locking `self.state` so no concurrent recall
            // issued between checking `pending_recalls` and waiting on `recall_notify` is lost.
            let observed_gen = *self
                .recall_notify
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let notices = {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                self.check_not_fatal()?;
                let _ = self.tick_timeouts_locked(&mut guard)?;
                if session_id != 0 {
                    let (sess_vol, sess_job) = guard.resolve_session(session_id)?;
                    if sess_vol != volume_id || sess_job != job_id {
                        return Err(VolumeError::PermissionDenied(format!(
                            "session {session_id} belongs to (vol={sess_vol}, job={sess_job:?}), not (vol={volume_id}, job={job_id:?})"
                        )));
                    }
                }
                guard.pending_recalls(volume_id, job_id)
            };
            if !notices.is_empty() {
                return Ok(VolumeResponse::Recalls { notices });
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(VolumeResponse::Recalls {
                    notices: Vec::new(),
                });
            }
            let remaining = deadline.saturating_duration_since(now);
            let (lock, cv) = &self.recall_notify;
            let gen_guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if *gen_guard == observed_gen {
                let (_guard, _) = cv
                    .wait_timeout(gen_guard, remaining)
                    .unwrap_or_else(|e| e.into_inner());
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_open_snapshot_session(
        &self,
        state: &mut ServiceState,
        volume_id: VolumeId,
        tenant_id: ProjectId,
        job_id: JobId,
        placement_epoch: PlacementEpoch,
        client_instance: u64,
        snapshot_root: BlobId,
    ) -> Result<VolumeResponse, VolumeError> {
        let vol = match state.volumes.get(&volume_id) {
            Some(vol) if vol.config.tenant_id == tenant_id => vol,
            Some(_) => {
                eprintln!(
                    "rvisor-infra-volume: OpenSnapshotSession rejected: volume={volume_id} caller_tenant={tenant_id} job=({},{})",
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
        // Verify the immutable VolumeTree blob is readable and belongs to `volume_id`.
        let _ = self.load_snapshot_inodes(volume_id, snapshot_root)?;

        if let Some(existing) = state.active_sessions.get(&(volume_id, job_id))
            && placement_epoch < existing.placement_epoch
        {
            return Err(VolumeError::StalePlacementEpoch {
                current: existing.placement_epoch,
                offered: placement_epoch,
            });
        }

        let (_, mut resp) = self.append_and_apply_locked(
            state,
            LogCommand::OpenSnapshotSession {
                volume_id,
                tenant_id,
                job_id,
                placement_epoch,
                client_instance,
                snapshot_root,
            },
        )?;
        if let VolumeResponse::SessionOpened { leader_term, .. } = &mut resp {
            *leader_term = self.log.leader_term();
        }
        Ok(resp)
    }

    pub(super) fn handle_session_request(
        &self,
        state: &mut ServiceState,
        session_id: SessionId,
        seq: u64,
        req: VolumeRequest,
    ) -> Result<VolumeResponse, VolumeError> {
        let (volume_id, job_id) = state.resolve_session(session_id)?;

        // Read-only snapshot sessions serve exclusively from their pinned immutable VolumeTree
        // and refuse every mutating or lease-acquiring RPC with PermissionDenied.
        if let Some(snapshot_root) = state
            .active_sessions
            .get(&(volume_id, job_id))
            .and_then(|s| s.snapshot_root)
        {
            return match &req {
                VolumeRequest::Lookup { .. }
                | VolumeRequest::Readdir { .. }
                | VolumeRequest::Getattr { .. }
                | VolumeRequest::GetExtents { .. } => {
                    let inodes = self.load_snapshot_inodes(volume_id, snapshot_root)?;
                    apply_read_only_on_inodes(&inodes, &req)
                }
                VolumeRequest::QueryLock { inode, .. } => {
                    let inodes = self.load_snapshot_inodes(volume_id, snapshot_root)?;
                    let node = inodes
                        .get(inode)
                        .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}")))?;
                    if node.attr.kind != FileKind::Regular {
                        return Err(VolumeError::IsDir(*inode));
                    }
                    Ok(VolumeResponse::Lock {
                        result: LockResult::Acquired,
                        revalidated_size: node.attr.size,
                        extent_versions: Vec::new(),
                        extent_versions_truncated: false,
                    })
                }
                _ => Err(VolumeError::PermissionDenied(
                    "read-only snapshot session".into(),
                )),
            };
        }

        // Idempotent retry check for committed replies.
        if seq > 0
            && let Some(session) = state.active_sessions.get(&(volume_id, job_id))
            && let Some(cached) = session.applied_seqs.get(&seq)
        {
            return Ok(cached.clone());
        }

        let now = self.clock.now_unix_ms();

        // Check read-only ops and pre-flight recall triggers before appending to WAL.
        match &req {
            VolumeRequest::Lookup { parent, .. } => {
                if let Some((root_dir, holder)) = state
                    .volumes
                    .get(&volume_id)
                    .ok_or(VolumeError::NoSuchVolume(volume_id))?
                    .conflicting_dir_lease(*parent, job_id)
                {
                    self.issue_dir_recall_locked(
                        state,
                        volume_id,
                        root_dir,
                        RecallReason::DirLookup,
                        now,
                    )?;
                    return Err(VolumeError::DirLeasePendingRecall {
                        dir_inode: root_dir,
                        holder_job_id: holder,
                    });
                }
                return apply_read_only_request(state, volume_id, job_id, &req);
            }
            VolumeRequest::Readdir { dir } => {
                if let Some((root_dir, holder)) = state
                    .volumes
                    .get(&volume_id)
                    .ok_or(VolumeError::NoSuchVolume(volume_id))?
                    .conflicting_dir_lease(*dir, job_id)
                {
                    self.issue_dir_recall_locked(
                        state,
                        volume_id,
                        root_dir,
                        RecallReason::DirLookup,
                        now,
                    )?;
                    return Err(VolumeError::DirLeasePendingRecall {
                        dir_inode: root_dir,
                        holder_job_id: holder,
                    });
                }
                return apply_read_only_request(state, volume_id, job_id, &req);
            }
            VolumeRequest::Getattr { inode } => {
                let conflict = {
                    let vol = state
                        .volumes
                        .get(&volume_id)
                        .ok_or(VolumeError::NoSuchVolume(volume_id))?;
                    vol.conflicting_dir_lease(*inode, job_id).or_else(|| {
                        vol.inodes
                            .get(inode)
                            .and_then(|n| vol.conflicting_dir_lease(n.attr.parent, job_id))
                    })
                };
                if let Some((root_dir, holder)) = conflict {
                    self.issue_dir_recall_locked(
                        state,
                        volume_id,
                        root_dir,
                        RecallReason::DirLookup,
                        now,
                    )?;
                    return Err(VolumeError::DirLeasePendingRecall {
                        dir_inode: root_dir,
                        holder_job_id: holder,
                    });
                }
                return apply_read_only_request(state, volume_id, job_id, &req);
            }
            VolumeRequest::CheckWritableSharedMmap { .. }
            | VolumeRequest::GetExtents { .. }
            | VolumeRequest::QueryLock { .. } => {
                return apply_read_only_request(state, volume_id, job_id, &req);
            }
            _ => {}
        }

        // Pre-flight conflict & recall checks for mutating/lease operations so recalls are
        // logged cleanly without polluting applied_seqs or mutating state on transient conflicts.
        if let Some(early) =
            self.preflight_conflicts_and_recalls(state, volume_id, job_id, now, &req)?
        {
            return early;
        }

        // Dry-run validation before writing to WAL so invalid requests never clutter the log.
        validate_mutating_request(state, &self.config, volume_id, job_id, &req)?;

        let recall_deadline_ms = now.saturating_add(self.config.recall_silence_ms);
        let max_session_dedup_entries =
            u32::try_from(self.config.max_session_dedup_entries).unwrap_or(u32::MAX);
        let (_, resp) = self.append_and_apply_locked(
            state,
            LogCommand::SessionOp {
                session_id,
                seq,
                now_unix_ms: now,
                recall_deadline_ms,
                max_session_dedup_entries,
                request: req,
            },
        )?;

        self.maybe_auto_flush_locked(state, volume_id)?;
        Ok(resp)
    }

    pub(super) fn issue_dir_recall_locked(
        &self,
        state: &mut ServiceState,
        volume_id: VolumeId,
        dir_inode: InodeId,
        reason: RecallReason,
        now_ms: u64,
    ) -> Result<(), VolumeError> {
        let needs_log = {
            let vol = state
                .volumes
                .get(&volume_id)
                .ok_or(VolumeError::NoSuchVolume(volume_id))?;
            vol.dir_leases
                .get(&dir_inode)
                .is_some_and(|dl| dl.recall.is_none())
        };
        if needs_log {
            let deadline = now_ms.saturating_add(self.config.recall_silence_ms);
            self.append_and_apply_locked(
                state,
                LogCommand::IssueDirRecall {
                    volume_id,
                    dir_inode,
                    reason,
                    issued_at_ms: now_ms,
                    silence_deadline_ms: deadline,
                },
            )?;
            self.notify_recalls();
        }
        Ok(())
    }

    pub(super) fn issue_file_recall_locked(
        &self,
        state: &mut ServiceState,
        volume_id: VolumeId,
        inode: InodeId,
        targets: Vec<JobId>,
        reason: RecallReason,
        now_ms: u64,
    ) -> Result<(), VolumeError> {
        let fresh_targets: Vec<JobId> = {
            let vol = state
                .volumes
                .get(&volume_id)
                .ok_or(VolumeError::NoSuchVolume(volume_id))?;
            let Some(leases) = vol.file_leases.get(&inode) else {
                return Ok(());
            };
            targets
                .into_iter()
                .filter(|j| leases.get(j).is_some_and(|l| l.recall.is_none()))
                .collect()
        };
        if !fresh_targets.is_empty() {
            let deadline = now_ms.saturating_add(self.config.recall_silence_ms);
            self.append_and_apply_locked(
                state,
                LogCommand::IssueFileRecall {
                    volume_id,
                    inode,
                    targets: fresh_targets,
                    reason,
                    issued_at_ms: now_ms,
                    silence_deadline_ms: deadline,
                },
            )?;
            self.notify_recalls();
        }
        Ok(())
    }

    pub(super) fn preflight_conflicts_and_recalls(
        &self,
        state: &mut ServiceState,
        volume_id: VolumeId,
        job_id: JobId,
        now_ms: u64,
        req: &VolumeRequest,
    ) -> Result<Option<Result<VolumeResponse, VolumeError>>, VolumeError> {
        match req {
            VolumeRequest::Create { parent, .. }
            | VolumeRequest::Mkdir { parent, .. }
            | VolumeRequest::Symlink { parent, .. } => {
                if let Some((root_dir, holder)) = state
                    .volumes
                    .get(&volume_id)
                    .ok_or(VolumeError::NoSuchVolume(volume_id))?
                    .conflicting_dir_lease(*parent, job_id)
                {
                    self.issue_dir_recall_locked(
                        state,
                        volume_id,
                        root_dir,
                        RecallReason::DirMutation,
                        now_ms,
                    )?;
                    return Ok(Some(Err(VolumeError::DirLeasePendingRecall {
                        dir_inode: root_dir,
                        holder_job_id: holder,
                    })));
                }
            }
            VolumeRequest::Unlink { parent, name, .. } => {
                let conflict = {
                    let vol = state
                        .volumes
                        .get(&volume_id)
                        .ok_or(VolumeError::NoSuchVolume(volume_id))?;
                    vol.conflicting_dir_lease(*parent, job_id).or_else(|| {
                        vol.inodes
                            .get(parent)
                            .and_then(|p| p.entries.get(name))
                            .and_then(|&child| vol.conflicting_dir_lease(child, job_id))
                    })
                };
                if let Some((root_dir, holder)) = conflict {
                    self.issue_dir_recall_locked(
                        state,
                        volume_id,
                        root_dir,
                        RecallReason::DirMutation,
                        now_ms,
                    )?;
                    return Ok(Some(Err(VolumeError::DirLeasePendingRecall {
                        dir_inode: root_dir,
                        holder_job_id: holder,
                    })));
                }
            }
            VolumeRequest::Rename {
                old_parent,
                old_name,
                new_parent,
                new_name,
            } => {
                let mut conflicts = Vec::new();
                {
                    let vol = state
                        .volumes
                        .get(&volume_id)
                        .ok_or(VolumeError::NoSuchVolume(volume_id))?;
                    for cand in [*old_parent, *new_parent] {
                        if let Some(c) = vol.conflicting_dir_lease(cand, job_id)
                            && !conflicts.contains(&c)
                        {
                            conflicts.push(c);
                        }
                    }
                    if let Some(&src_ino) = vol
                        .inodes
                        .get(old_parent)
                        .and_then(|p| p.entries.get(old_name))
                        && let Some(c) = vol.conflicting_dir_lease(src_ino, job_id)
                        && !conflicts.contains(&c)
                    {
                        conflicts.push(c);
                    }
                    if let Some(&dst_ino) = vol
                        .inodes
                        .get(new_parent)
                        .and_then(|p| p.entries.get(new_name))
                        && let Some(c) = vol.conflicting_dir_lease(dst_ino, job_id)
                        && !conflicts.contains(&c)
                    {
                        conflicts.push(c);
                    }
                }
                if !conflicts.is_empty() {
                    let first = conflicts[0];
                    for (root_dir, _) in conflicts {
                        self.issue_dir_recall_locked(
                            state,
                            volume_id,
                            root_dir,
                            RecallReason::RenameConflict,
                            now_ms,
                        )?;
                    }
                    return Ok(Some(Err(VolumeError::DirLeasePendingRecall {
                        dir_inode: first.0,
                        holder_job_id: first.1,
                    })));
                }
            }
            VolumeRequest::AcquireLease { inode, mode } => {
                let (quiescing, dir_conflict, file_conflicts, reason) = {
                    let vol = state
                        .volumes
                        .get(&volume_id)
                        .ok_or(VolumeError::NoSuchVolume(volume_id))?;
                    if vol.quiescing {
                        (true, None, Vec::new(), RecallReason::WriteConflict)
                    } else {
                        let node = vol
                            .inodes
                            .get(inode)
                            .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}")))?;
                        if node.attr.kind != FileKind::Regular {
                            return Ok(Some(Err(VolumeError::IsDir(*inode))));
                        }
                        let dc = vol.conflicting_dir_lease(node.attr.parent, job_id);
                        let mut fc = Vec::new();
                        let reason = match mode {
                            LeaseMode::Exclusive => RecallReason::ExclusiveConflict,
                            LeaseMode::SharedWrite => RecallReason::WriteConflict,
                        };
                        if let Some(leases) = vol.file_leases.get(inode) {
                            for (&other_job, lease) in leases {
                                if other_job == job_id {
                                    continue;
                                }
                                let conflicts = match (mode, lease.mode) {
                                    (LeaseMode::Exclusive, _) => true,
                                    (LeaseMode::SharedWrite, LeaseMode::Exclusive) => true,
                                    (LeaseMode::SharedWrite, LeaseMode::SharedWrite) => false,
                                };
                                if conflicts {
                                    fc.push(other_job);
                                }
                            }
                        }
                        (false, dc, fc, reason)
                    }
                };
                if quiescing {
                    return Ok(Some(Err(VolumeError::QuiesceInProgress(volume_id))));
                }
                if let Some((root_dir, holder)) = dir_conflict {
                    self.issue_dir_recall_locked(
                        state,
                        volume_id,
                        root_dir,
                        RecallReason::DirLookup,
                        now_ms,
                    )?;
                    return Ok(Some(Err(VolumeError::DirLeasePendingRecall {
                        dir_inode: root_dir,
                        holder_job_id: holder,
                    })));
                }
                if !file_conflicts.is_empty() {
                    let first_holder = file_conflicts[0];
                    self.issue_file_recall_locked(
                        state,
                        volume_id,
                        *inode,
                        file_conflicts,
                        reason,
                        now_ms,
                    )?;
                    return Ok(Some(Ok(VolumeResponse::LeasePendingRecall {
                        holder_job_id: first_holder,
                    })));
                }
            }
            VolumeRequest::AcquireDirLease { dir_inode, .. } => {
                let (quiescing, conflict) = {
                    let vol = state
                        .volumes
                        .get(&volume_id)
                        .ok_or(VolumeError::NoSuchVolume(volume_id))?;
                    if vol.quiescing {
                        (true, None)
                    } else {
                        let node = vol
                            .inodes
                            .get(dir_inode)
                            .ok_or_else(|| VolumeError::NotFound(format!("inode {dir_inode}")))?;
                        if node.attr.kind != FileKind::Directory {
                            return Ok(Some(Err(VolumeError::NotDir(*dir_inode))));
                        }
                        (false, vol.conflicting_dir_lease(*dir_inode, job_id))
                    }
                };
                if quiescing {
                    return Ok(Some(Err(VolumeError::QuiesceInProgress(volume_id))));
                }
                if let Some((root_dir, holder)) = conflict {
                    self.issue_dir_recall_locked(
                        state,
                        volume_id,
                        root_dir,
                        RecallReason::ExclusiveConflict,
                        now_ms,
                    )?;
                    return Ok(Some(Ok(VolumeResponse::DirLeasePendingRecall {
                        holder_job_id: holder,
                    })));
                }
            }
            VolumeRequest::Truncate { inode, .. } | VolumeRequest::Setattr { inode, .. } => {
                let is_size_change = matches!(
                    req,
                    VolumeRequest::Truncate { .. } | VolumeRequest::Setattr { size: Some(_), .. }
                );
                let (dir_conflict, file_holder) = {
                    let vol = state
                        .volumes
                        .get(&volume_id)
                        .ok_or(VolumeError::NoSuchVolume(volume_id))?;
                    let dc = vol.conflicting_dir_lease(*inode, job_id).or_else(|| {
                        vol.inodes
                            .get(inode)
                            .and_then(|n| vol.conflicting_dir_lease(n.attr.parent, job_id))
                    });
                    let fh = if is_size_change {
                        vol.exclusive_file_holder(*inode)
                            .filter(|&holder| holder != job_id)
                    } else {
                        None
                    };
                    (dc, fh)
                };
                if let Some((root_dir, holder_job_id)) = dir_conflict {
                    self.issue_dir_recall_locked(
                        state,
                        volume_id,
                        root_dir,
                        RecallReason::DirMutation,
                        now_ms,
                    )?;
                    return Ok(Some(Err(VolumeError::DirLeasePendingRecall {
                        dir_inode: root_dir,
                        holder_job_id,
                    })));
                }
                if let Some(holder_job_id) = file_holder {
                    self.issue_file_recall_locked(
                        state,
                        volume_id,
                        *inode,
                        vec![holder_job_id],
                        RecallReason::TruncateConflict,
                        now_ms,
                    )?;
                    return Ok(Some(Err(VolumeError::LeasePendingRecall {
                        inode: *inode,
                        holder_job_id,
                    })));
                }
            }
            VolumeRequest::Lock {
                inode,
                owner,
                kind,
                start,
                len,
            } if *kind != LockKind::Unlock => {
                // Another job holding an Exclusive lease may have local locks not yet handed over;
                // recall it first so it calls HandoverLocks + Publish + ReleaseLease (`B:F14.5`).
                let (holder, contended_reply) = {
                    let vol = state
                        .volumes
                        .get(&volume_id)
                        .ok_or(VolumeError::NoSuchVolume(volume_id))?;
                    let holder = vol.file_leases.get(inode).and_then(|leases| {
                        leases.iter().find_map(|(&other_job, l)| {
                            if other_job != job_id && l.mode == LeaseMode::Exclusive {
                                Some(other_job)
                            } else {
                                None
                            }
                        })
                    });
                    let contended = if holder.is_none()
                        && let Some(node) = vol.inodes.get(inode)
                        && node.attr.kind == FileKind::Regular
                        && let Some(inode_locks) = vol.locks.get(inode)
                    {
                        let (lo, hi) = lock_range_inclusive(*start, *len);
                        if has_lock_conflict(inode_locks, (job_id, *owner), *kind, lo, hi) {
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
                            Some(VolumeResponse::Lock {
                                result: LockResult::Contended,
                                revalidated_size: node.attr.size,
                                extent_versions,
                                extent_versions_truncated,
                            })
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    (holder, contended)
                };
                if let Some(holder_job_id) = holder {
                    self.issue_file_recall_locked(
                        state,
                        volume_id,
                        *inode,
                        vec![holder_job_id],
                        RecallReason::ExclusiveConflict,
                        now_ms,
                    )?;
                    return Ok(Some(Err(VolumeError::LeasePendingRecall {
                        inode: *inode,
                        holder_job_id,
                    })));
                }
                // Contended lock attempts mutate no state; reply without appending a WAL/Raft
                // entry or cloning VolumeState (`#1465` item 3).
                if let Some(reply) = contended_reply {
                    return Ok(Some(Ok(reply)));
                }
            }
            _ => {}
        }
        Ok(None)
    }
}

fn apply_read_only_request(
    state: &ServiceState,
    volume_id: VolumeId,
    job_id: JobId,
    req: &VolumeRequest,
) -> Result<VolumeResponse, VolumeError> {
    let vol = state
        .volumes
        .get(&volume_id)
        .ok_or(VolumeError::NoSuchVolume(volume_id))?;
    match req {
        VolumeRequest::CheckWritableSharedMmap { inode } => {
            let node = vol
                .inodes
                .get(inode)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}")))?;
            if node.attr.kind != FileKind::Regular {
                return Err(VolumeError::IsDir(*inode));
            }
            let holder_epoch = vol
                .file_leases
                .get(inode)
                .and_then(|m| m.get(&job_id))
                .and_then(|l| (l.mode == LeaseMode::Exclusive).then_some(l.epoch));
            Ok(VolumeResponse::WritableSharedMmapAllowed {
                allowed: holder_epoch.is_some(),
                holder_epoch,
            })
        }
        VolumeRequest::QueryLock {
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
            let (lo, hi) = lock_range_inclusive(*start, *len);
            let contended = vol.locks.get(inode).is_some_and(|inode_locks| {
                has_lock_conflict(inode_locks, (job_id, *owner), *kind, lo, hi)
            });
            Ok(VolumeResponse::Lock {
                result: if contended {
                    LockResult::Contended
                } else {
                    LockResult::Acquired
                },
                revalidated_size: node.attr.size,
                extent_versions: Vec::new(),
                extent_versions_truncated: false,
            })
        }
        _ => apply_read_only_on_inodes(&vol.inodes, req),
    }
}

fn apply_read_only_on_inodes(
    inodes: &BTreeMap<InodeId, TreeInode>,
    req: &VolumeRequest,
) -> Result<VolumeResponse, VolumeError> {
    match req {
        VolumeRequest::Lookup { parent, name } => {
            validate_name(name)?;
            let dir = inodes
                .get(parent)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {parent}")))?;
            if dir.attr.kind != FileKind::Directory {
                return Err(VolumeError::NotDir(*parent));
            }
            let &child_ino = dir
                .entries
                .get(name)
                .ok_or_else(|| VolumeError::NotFound(format!("{parent}/{name}")))?;
            let child = inodes
                .get(&child_ino)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {child_ino}")))?;
            Ok(VolumeResponse::Attr {
                attr: child.attr.clone(),
            })
        }
        VolumeRequest::Readdir { dir } => {
            let dir_node = inodes
                .get(dir)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {dir}")))?;
            if dir_node.attr.kind != FileKind::Directory {
                return Err(VolumeError::NotDir(*dir));
            }
            let mut entries = Vec::with_capacity(dir_node.entries.len());
            for (name, &child_ino) in &dir_node.entries {
                if let Some(child) = inodes.get(&child_ino) {
                    entries.push(DirEntry {
                        name: name.clone(),
                        inode: child_ino,
                        kind: child.attr.kind,
                    });
                }
            }
            Ok(VolumeResponse::Readdir { entries })
        }
        VolumeRequest::Getattr { inode } => {
            let node = inodes
                .get(inode)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}")))?;
            let (extents, has_more_extents) =
                pack_extent_page(node.extents.values(), DEFAULT_EXTENT_PAGE_BYTES);
            Ok(VolumeResponse::Getattr {
                attr: node.attr.clone(),
                extents,
                has_more_extents,
            })
        }
        VolumeRequest::GetExtents {
            inode,
            after_offset,
            max_bytes,
        } => {
            let node = inodes
                .get(inode)
                .ok_or_else(|| VolumeError::NotFound(format!("inode {inode}")))?;
            let budget = if *max_bytes == 0 {
                DEFAULT_EXTENT_PAGE_BYTES
            } else {
                (*max_bytes as usize).min(MAX_EXTENT_PAGE_BYTES)
            };
            let (extents, has_more) = match after_offset {
                None => pack_extent_page(node.extents.values(), budget),
                Some(off) => pack_extent_page(
                    node.extents
                        .range((Bound::Excluded(*off), Bound::Unbounded))
                        .map(|(_, e)| e),
                    budget,
                ),
            };
            Ok(VolumeResponse::Extents {
                size: node.attr.size,
                extents,
                has_more,
            })
        }
        _ => Err(VolumeError::InvalidArgument(
            "non-read-only request dispatched to read-only handler".into(),
        )),
    }
}

fn validate_mutating_request(
    state: &ServiceState,
    config: &VolumeServiceConfig,
    volume_id: VolumeId,
    job_id: JobId,
    req: &VolumeRequest,
) -> Result<(), VolumeError> {
    if let VolumeRequest::AcquireDirLease {
        reserved_ino_count, ..
    } = req
        && *reserved_ino_count > config.max_dir_lease_inodes
    {
        return Err(VolumeError::InvalidArgument(format!(
            "reserved_ino_count {reserved_ino_count} exceeds {}",
            config.max_dir_lease_inodes
        )));
    }
    if let VolumeRequest::PublishDirBatch { ops, .. } = req
        && ops.len() > config.max_dir_batch_ops
    {
        return Err(VolumeError::InvalidArgument(format!(
            "dir batch has {} ops, max is {}",
            ops.len(),
            config.max_dir_batch_ops
        )));
    }
    // Dry-run against a clone of the single volume state (fast, guarantees 100% identical checks).
    let mut vol_clone = state
        .volumes
        .get(&volume_id)
        .ok_or(VolumeError::NoSuchVolume(volume_id))?
        .clone();
    let _ = apply_volume_mutation(&mut vol_clone, job_id, 0, 0, req)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Deterministic state-machine application (live + WAL replay)
// ---------------------------------------------------------------------------
