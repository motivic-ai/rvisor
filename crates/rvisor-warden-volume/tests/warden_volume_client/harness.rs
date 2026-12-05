#![allow(dead_code)]

pub(crate) use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
pub(crate) use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
pub(crate) use std::sync::{Arc, Mutex};
pub(crate) use std::thread;
pub(crate) use std::time::{Duration, Instant};

pub(crate) use rvisor_protocol::{
    BlobClass, BlobId, BlobTag, HashAlgorithm, JobId, LeaderTerm, PlacementEpoch,
};
pub(crate) use rvisor_ring::{RingConfig, RingPair, RingPairConfig};
pub(crate) use rvisor_warden_volume::{
    BlobReader, BlobSlice, BlobUploader, ByteRangeLock, DirBatchOp, DirEntry, DirLeaseConfig,
    DirLeaseEpoch, DirRecallOutcome, EXTENT_ALIGN, Extent, ExtentBacking, ExtentConflictPolicy,
    ExtentDelta, ExternalExtentRef, FileKind, FileRecallOutcome, HeldLease, InodeAttr, InodeId,
    LeaseEpoch, LeaseMode, LocalLockTable, LockKind, LockResult, MountConfig, OpenFlags,
    ROOT_INODE, RecallNotice, RecallOutcome, RecallReason, RingVolumePeer, RingVolumeTransport,
    SessionId, SharedMmapRecallPolicy, SharedVolumeMount, VolumeClientError, VolumeFsyncMode,
    VolumeId, VolumeMessage, VolumeMountSnapshot, VolumeRequest, VolumeRequestEnvelope,
    VolumeResponse, VolumeSession, VolumeTransport, wire_code,
};

// ---------------------------------------------------------------------------
// In-process mock blob store implementing BlobUploader + BlobReader
// ---------------------------------------------------------------------------

#[derive(Default)]
pub(crate) struct MockBlobStore {
    pub(crate) blobs: Mutex<HashMap<BlobId, Vec<u8>>>,
    pub(crate) next_id: AtomicUsize,
    pub(crate) upload_calls: AtomicUsize,
    pub(crate) read_calls: AtomicUsize,
    pub(crate) sync_durable_calls: AtomicUsize,
}

impl MockBlobStore {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn upload_count(&self) -> usize {
        self.upload_calls.load(Ordering::Acquire)
    }

    pub(crate) fn read_count(&self) -> usize {
        self.read_calls.load(Ordering::Acquire)
    }

    pub(crate) fn sync_durable_count(&self) -> usize {
        self.sync_durable_calls.load(Ordering::Acquire)
    }
}

impl BlobUploader for MockBlobStore {
    fn upload_extent_data(&self, bytes: &[u8]) -> Result<(BlobId, u32, u32), VolumeClientError> {
        self.upload_calls.fetch_add(1, Ordering::AcqRel);
        let id_num = self.next_id.fetch_add(1, Ordering::AcqRel) as u64 + 1;
        let mut digest = [0u8; 32];
        digest[0..8].copy_from_slice(&id_num.to_le_bytes());
        digest[8..16].copy_from_slice(&(bytes.len() as u64).to_le_bytes());
        let blob_id = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
            digest,
        );
        self.blobs.lock().unwrap().insert(blob_id, bytes.to_vec());
        Ok((blob_id, 0, bytes.len() as u32))
    }

    fn sync_durable(&self) -> Result<(), VolumeClientError> {
        self.sync_durable_calls.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

impl BlobReader for MockBlobStore {
    fn read_extent(
        &self,
        blob: &BlobId,
        offset: u32,
        len: u32,
    ) -> Result<Vec<u8>, VolumeClientError> {
        self.read_calls.fetch_add(1, Ordering::AcqRel);
        let guard = self.blobs.lock().unwrap();
        let data = guard
            .get(blob)
            .ok_or_else(|| VolumeClientError::BlobIo(format!("missing blob {blob:?}")))?;
        let start = offset as usize;
        let end = start + len as usize;
        if end > data.len() {
            return Err(VolumeClientError::BlobIo(format!(
                "blob slice out of range: {start}..{end} > {}",
                data.len()
            )));
        }
        Ok(data[start..end].to_vec())
    }
}

// ---------------------------------------------------------------------------
// In-process mock volume metadata service implementing VolumeTransport
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(crate) struct RecordedRpc {
    pub(crate) _session_id: SessionId,
    pub(crate) seq: u64,
    pub(crate) request: VolumeRequest,
}

#[derive(Clone, Debug)]
pub(crate) struct ServerInode {
    pub(crate) attr: InodeAttr,
    pub(crate) extents: BTreeMap<u64, Extent>,
    pub(crate) children: BTreeMap<String, InodeId>,
    pub(crate) locks: LocalLockTable,
}

#[derive(Clone, Debug)]
pub(crate) struct ServerFileLease {
    pub(crate) mode: LeaseMode,
    pub(crate) epoch: LeaseEpoch,
    pub(crate) recall_pending: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct ServerDirLease {
    pub(crate) job_id: JobId,
    pub(crate) epoch: DirLeaseEpoch,
    pub(crate) ino_start: InodeId,
    pub(crate) ino_end: InodeId,
    pub(crate) nested_dirs: BTreeSet<InodeId>,
    pub(crate) recall_pending: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct ServerSession {
    pub(crate) job_id: JobId,
    pub(crate) placement_epoch: PlacementEpoch,
    pub(crate) client_instance: u64,
    /// Per-session idempotency cache `seq -> VolumeResponse`, preserved across
    /// same-instance, same-epoch `OpenSession` reopens and bounded by
    /// `max_session_dedup_entries` (matching `rvisor-infra-volume/src/service.rs`).
    pub(crate) applied_seqs: BTreeMap<u64, VolumeResponse>,
}

pub(crate) struct MockVolumeState {
    pub(crate) volume_id: VolumeId,
    pub(crate) leader_term: LeaderTerm,
    pub(crate) next_session_id: SessionId,
    pub(crate) next_inode: InodeId,
    pub(crate) next_lease_epoch: LeaseEpoch,
    pub(crate) max_session_dedup_entries: usize,
    pub(crate) sessions: HashMap<SessionId, ServerSession>,
    pub(crate) active_job_epoch: HashMap<JobId, (PlacementEpoch, SessionId)>,
    pub(crate) inodes: HashMap<InodeId, ServerInode>,
    pub(crate) file_leases: HashMap<InodeId, HashMap<JobId, ServerFileLease>>,
    pub(crate) dir_leases: HashMap<InodeId, ServerDirLease>,
    pub(crate) dir_lease_owner_by_inode: HashMap<InodeId, InodeId>,
    pub(crate) recalls: HashMap<JobId, VecDeque<RecallNotice>>,
    pub(crate) rpc_log: Vec<RecordedRpc>,
    /// Fault injection: return `Disconnected` BEFORE applying the next `n` non-OpenSession RPCs.
    pub(crate) disconnect_before_apply: usize,
    /// Fault injection: apply the next non-OpenSession RPC, cache its seq reply, THEN return
    /// `Disconnected` (simulates relay crash right after commit before client receives ack!).
    pub(crate) disconnect_after_apply: usize,
    /// Optional delay inside `Rename` and `PublishDirBatch` to stress concurrent interleaving.
    pub(crate) rename_delay: Option<Duration>,
    /// Optional cap on extents returned per `Getattr` / `LeaseGranted` / `GetExtents` page.
    pub(crate) max_extents_per_page: Option<usize>,
    /// Optional queued fault/override responses for `GetExtents`.
    pub(crate) get_extents_overrides: VecDeque<Result<VolumeResponse, VolumeClientError>>,
    /// When true, `Lock` replies set `extent_versions_truncated = true` with empty `extent_versions`.
    pub(crate) force_lock_extent_versions_truncated: bool,
}

impl MockVolumeState {
    pub(crate) fn new(volume_id: VolumeId) -> Self {
        let mut inodes = HashMap::new();
        inodes.insert(
            ROOT_INODE,
            ServerInode {
                attr: InodeAttr {
                    symlink_target: None,
                    inode: ROOT_INODE,
                    parent: ROOT_INODE,
                    kind: FileKind::Directory,
                    mode: 0o755,
                    uid: 0,
                    gid: 0,
                    size: 0,
                    mtime_unix_ms: 1,
                    atime_unix_ms: 1,
                    nlink: 2,
                },
                extents: BTreeMap::new(),
                children: BTreeMap::new(),
                locks: LocalLockTable::new(),
            },
        );
        Self {
            volume_id,
            leader_term: LeaderTerm(1),
            next_session_id: 1,
            next_inode: 10,
            next_lease_epoch: 1,
            max_session_dedup_entries: 1024,
            sessions: HashMap::new(),
            active_job_epoch: HashMap::new(),
            inodes,
            file_leases: HashMap::new(),
            dir_leases: HashMap::new(),
            dir_lease_owner_by_inode: HashMap::new(),
            recalls: HashMap::new(),
            rpc_log: Vec::new(),
            disconnect_before_apply: 0,
            disconnect_after_apply: 0,
            rename_delay: None,
            max_extents_per_page: None,
            get_extents_overrides: VecDeque::new(),
            force_lock_extent_versions_truncated: false,
        }
    }

    pub(crate) fn slice_extent_page(
        extents: &BTreeMap<u64, Extent>,
        after_offset: Option<u64>,
        max_per_page: Option<usize>,
    ) -> (Vec<Extent>, bool) {
        let mut iter = extents
            .values()
            .filter(|e| after_offset.is_none_or(|off| e.file_offset > off));
        match max_per_page {
            Some(cap) if cap > 0 => {
                let page: Vec<Extent> = iter.by_ref().take(cap).cloned().collect();
                let has_more = iter.next().is_some();
                (page, has_more)
            }
            _ => (iter.cloned().collect(), false),
        }
    }

    pub(crate) fn extent_version_at(extents: &BTreeMap<u64, Extent>, offset: u64) -> u64 {
        extents
            .range(..=offset)
            .next_back()
            .filter(|(_, e)| offset < e.file_offset + e.len)
            .map(|(_, e)| e.version)
            .unwrap_or(0)
    }

    pub(crate) fn extent_versions_list(extents: &BTreeMap<u64, Extent>) -> Vec<(u64, u64)> {
        extents
            .values()
            .map(|e| (e.file_offset, e.version))
            .collect()
    }

    pub(crate) fn slice_backing(
        backing: &ExtentBacking,
        rel_offset: u64,
        new_len: u64,
    ) -> Option<ExtentBacking> {
        if new_len == 0 {
            return None;
        }
        match backing {
            ExtentBacking::Blob(slice) => {
                let rel_u32 = u32::try_from(rel_offset).ok()?;
                let len_u32 = u32::try_from(new_len).ok()?;
                let new_off = slice.offset.checked_add(rel_u32)?;
                if rel_u32.checked_add(len_u32)? > slice.len {
                    return None;
                }
                Some(ExtentBacking::Blob(BlobSlice {
                    blob_id: slice.blob_id,
                    offset: new_off,
                    len: len_u32,
                }))
            }
            ExtentBacking::External(ext) => {
                let new_off = ext.offset.checked_add(rel_offset)?;
                if rel_offset.checked_add(new_len)? > ext.len {
                    return None;
                }
                Some(ExtentBacking::External(ExternalExtentRef {
                    grant_id: ext.grant_id,
                    bucket: ext.bucket.clone(),
                    key: ext.key.clone(),
                    offset: new_off,
                    len: new_len,
                    pin: ext.pin.clone(),
                }))
            }
        }
    }

    pub(crate) fn apply_extent_delta(
        extents: &mut BTreeMap<u64, Extent>,
        delta: ExtentDelta,
    ) -> (u64, u64) {
        let d_start = delta.file_offset;
        let d_end = d_start.saturating_add(delta.len);
        let overlapping: Vec<u64> = extents
            .iter()
            .filter(|(_, e)| e.file_offset < d_end && e.file_offset + e.len > d_start)
            .map(|(&k, _)| k)
            .collect();

        let mut max_prev_ver = 0u64;
        let mut reinserts = Vec::new();
        for k in overlapping {
            let e = extents.remove(&k).expect("key collected from map");
            max_prev_ver = max_prev_ver.max(e.version);
            let e_start = e.file_offset;
            let e_end = e_start.saturating_add(e.len);
            if e_start < d_start
                && let Some(left_backing) = Self::slice_backing(&e.backing, 0, d_start - e_start)
            {
                reinserts.push(Extent {
                    file_offset: e_start,
                    len: d_start - e_start,
                    backing: left_backing,
                    version: e.version,
                });
            }
            if e_end > d_end
                && let Some(right_backing) =
                    Self::slice_backing(&e.backing, d_end - e_start, e_end - d_end)
            {
                reinserts.push(Extent {
                    file_offset: d_end,
                    len: e_end - d_end,
                    backing: right_backing,
                    version: e.version,
                });
            }
        }
        for r in reinserts {
            extents.insert(r.file_offset, r);
        }
        let new_ver = max_prev_ver.saturating_add(1);
        extents.insert(
            d_start,
            Extent {
                file_offset: d_start,
                len: delta.len,
                backing: delta.backing,
                version: new_ver,
            },
        );
        (d_start, new_ver)
    }

    pub(crate) fn remove_dir_lease(&mut self, dir_inode: InodeId) {
        if let Some(dl) = self.dir_leases.remove(&dir_inode) {
            self.dir_lease_owner_by_inode.remove(&dir_inode);
            for nested in dl.nested_dirs {
                self.dir_lease_owner_by_inode.remove(&nested);
            }
        }
    }

    pub(crate) fn conflicting_dir_lease(
        &self,
        dir_inode: InodeId,
        caller: JobId,
    ) -> Option<(InodeId, JobId)> {
        let &root_dir = self.dir_lease_owner_by_inode.get(&dir_inode)?;
        let dl = self.dir_leases.get(&root_dir)?;
        if dl.job_id != caller {
            Some((root_dir, dl.job_id))
        } else {
            None
        }
    }

    pub(crate) fn issue_dir_recall(&mut self, root_dir: InodeId, reason: RecallReason) {
        if let Some(dl) = self.dir_leases.get_mut(&root_dir)
            && !dl.recall_pending
        {
            dl.recall_pending = true;
            let holder = dl.job_id;
            let epoch = dl.epoch;
            self.recalls
                .entry(holder)
                .or_default()
                .push_back(RecallNotice::DirRecall {
                    volume_id: self.volume_id,
                    dir_inode: root_dir,
                    epoch,
                    reason,
                });
        }
    }
}

pub(crate) struct MockVolumeServer {
    pub(crate) state: Mutex<MockVolumeState>,
    pub(crate) rpc_count: AtomicUsize,
    pub(crate) max_frame_len: AtomicUsize,
}

impl MockVolumeServer {
    pub(crate) fn new(volume_id: VolumeId) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(MockVolumeState::new(volume_id)),
            rpc_count: AtomicUsize::new(0),
            max_frame_len: AtomicUsize::new(rvisor_warden_volume::transport::MAX_RELAY_FRAME_LEN),
        })
    }

    pub(crate) fn set_max_frame_len(&self, limit: usize) {
        self.max_frame_len.store(limit, Ordering::Release);
    }

    pub(crate) fn rpc_count(&self) -> usize {
        self.rpc_count.load(Ordering::Acquire)
    }

    pub(crate) fn rpc_log(&self) -> Vec<RecordedRpc> {
        self.state.lock().unwrap().rpc_log.clone()
    }

    pub(crate) fn set_disconnect_before_apply(&self, n: usize) {
        self.state.lock().unwrap().disconnect_before_apply = n;
    }

    pub(crate) fn set_disconnect_after_apply(&self, n: usize) {
        self.state.lock().unwrap().disconnect_after_apply = n;
    }

    pub(crate) fn set_max_session_dedup_entries(&self, max_entries: usize) {
        let mut st = self.state.lock().unwrap();
        st.max_session_dedup_entries = max_entries;
        for sess in st.sessions.values_mut() {
            while sess.applied_seqs.len() > max_entries {
                sess.applied_seqs.pop_first();
            }
        }
    }

    pub(crate) fn set_rename_delay(&self, delay: Option<Duration>) {
        self.state.lock().unwrap().rename_delay = delay;
    }

    pub(crate) fn bump_leader_term(&self) {
        let mut st = self.state.lock().unwrap();
        st.leader_term = LeaderTerm(st.leader_term.0 + 1);
    }

    pub(crate) fn active_session_id(&self, job_id: JobId) -> Option<SessionId> {
        self.state
            .lock()
            .unwrap()
            .active_job_epoch
            .get(&job_id)
            .map(|&(_, sid)| sid)
    }

    pub(crate) fn force_revoke_file_lease(&self, inode: InodeId, job_id: JobId) {
        let mut st = self.state.lock().unwrap();
        if let Some(m) = st.file_leases.get_mut(&inode) {
            m.remove(&job_id);
        }
    }

    pub(crate) fn force_revoke_dir_lease(&self, dir_inode: InodeId) {
        self.state.lock().unwrap().remove_dir_lease(dir_inode);
    }

    pub(crate) fn dir_lease_owner(&self, dir_inode: InodeId) -> Option<InodeId> {
        self.state
            .lock()
            .unwrap()
            .dir_lease_owner_by_inode
            .get(&dir_inode)
            .copied()
    }

    pub(crate) fn file_lease_epoch(&self, inode: InodeId, job_id: JobId) -> Option<LeaseEpoch> {
        self.state
            .lock()
            .unwrap()
            .file_leases
            .get(&inode)
            .and_then(|m| m.get(&job_id))
            .map(|l| l.epoch)
    }

    pub(crate) fn dir_lease_epoch(
        &self,
        dir_inode: InodeId,
        job_id: JobId,
    ) -> Option<DirLeaseEpoch> {
        self.state
            .lock()
            .unwrap()
            .dir_leases
            .get(&dir_inode)
            .filter(|dl| dl.job_id == job_id)
            .map(|dl| dl.epoch)
    }

    pub(crate) fn lookup_child(&self, parent: InodeId, name: &str) -> Option<InodeId> {
        self.state
            .lock()
            .unwrap()
            .inodes
            .get(&parent)
            .and_then(|p| p.children.get(name).copied())
    }

    pub(crate) fn has_file_lease(&self, inode: InodeId, job_id: JobId) -> bool {
        self.state
            .lock()
            .unwrap()
            .file_leases
            .get(&inode)
            .is_some_and(|m| m.contains_key(&job_id))
    }

    pub(crate) fn has_dir_lease(&self, dir_inode: InodeId, job_id: JobId) -> bool {
        self.state
            .lock()
            .unwrap()
            .dir_leases
            .get(&dir_inode)
            .is_some_and(|dl| dl.job_id == job_id)
    }

    pub(crate) fn all_file_leases_for_job(
        &self,
        job_id: JobId,
    ) -> BTreeMap<InodeId, (LeaseMode, LeaseEpoch)> {
        let st = self.state.lock().unwrap();
        let mut out = BTreeMap::new();
        for (&inode, holders) in &st.file_leases {
            if let Some(l) = holders.get(&job_id) {
                out.insert(inode, (l.mode, l.epoch));
            }
        }
        out
    }

    pub(crate) fn all_dir_leases_for_job(&self, job_id: JobId) -> BTreeMap<InodeId, DirLeaseEpoch> {
        let st = self.state.lock().unwrap();
        let mut out = BTreeMap::new();
        for (&dir_inode, dl) in &st.dir_leases {
            if dl.job_id == job_id {
                out.insert(dir_inode, dl.epoch);
            }
        }
        out
    }

    pub(crate) fn count_poll_recalls_for_job(&self, job_id: JobId) -> usize {
        self.state
            .lock()
            .unwrap()
            .rpc_log
            .iter()
            .filter(|r| matches!(r.request, VolumeRequest::PollRecalls { job_id: j, .. } if j == job_id))
            .count()
    }

    pub(crate) fn queue_recall(&self, job_id: JobId, notice: RecallNotice) {
        let mut st = self.state.lock().unwrap();
        match notice {
            RecallNotice::FileRecall { inode, epoch, .. } => {
                if let Some(l) = st
                    .file_leases
                    .get_mut(&inode)
                    .and_then(|m| m.get_mut(&job_id))
                    && l.epoch == epoch
                {
                    l.recall_pending = true;
                }
            }
            RecallNotice::DirRecall {
                dir_inode, epoch, ..
            } => {
                if let Some(dl) = st.dir_leases.get_mut(&dir_inode)
                    && dl.job_id == job_id
                    && dl.epoch == epoch
                {
                    dl.recall_pending = true;
                }
            }
        }
        st.recalls.entry(job_id).or_default().push_back(notice);
    }

    pub(crate) fn server_locks(&self, inode: InodeId) -> Vec<ByteRangeLock> {
        self.state
            .lock()
            .unwrap()
            .inodes
            .get(&inode)
            .map(|n| n.locks.export_locks())
            .unwrap_or_default()
    }

    pub(crate) fn handle_envelope(
        &self,
        env: VolumeRequestEnvelope,
    ) -> Result<VolumeResponse, VolumeClientError> {
        self.rpc_count.fetch_add(1, Ordering::AcqRel);

        let delay = {
            let st = self.state.lock().unwrap();
            match env.request {
                VolumeRequest::Rename { .. } | VolumeRequest::PublishDirBatch { .. } => {
                    st.rename_delay
                }
                _ => None,
            }
        };
        if let Some(d) = delay {
            thread::sleep(d);
        }

        let mut st = self.state.lock().unwrap();
        st.rpc_log.push(RecordedRpc {
            _session_id: env.session_id,
            seq: env.seq,
            request: env.request.clone(),
        });

        // OpenSession does not require an existing session_id.
        if let VolumeRequest::OpenSession {
            volume_id,
            tenant_id: _,
            job_id,
            placement_epoch,
            client_instance,
            held_leases,
        } = env.request
        {
            if volume_id != st.volume_id {
                return Err(VolumeClientError::NoSuchVolume(volume_id));
            }
            let mut preserved_applied_seqs = BTreeMap::new();
            if let Some(&(cur_epoch, old_sid)) = st.active_job_epoch.get(&job_id) {
                if placement_epoch < cur_epoch {
                    return Err(VolumeClientError::StalePlacementEpoch {
                        current: cur_epoch,
                        offered: placement_epoch,
                    });
                }
                if let Some(old_sess) = st.sessions.remove(&old_sid)
                    && client_instance != 0
                    && old_sess.client_instance == client_instance
                    && old_sess.placement_epoch == placement_epoch
                {
                    preserved_applied_seqs = old_sess.applied_seqs;
                }
            }

            let sid = st.next_session_id;
            st.next_session_id += 1;
            st.sessions.insert(
                sid,
                ServerSession {
                    job_id,
                    placement_epoch,
                    client_instance,
                    applied_seqs: preserved_applied_seqs,
                },
            );
            st.active_job_epoch.insert(job_id, (placement_epoch, sid));

            let mut revoked_leases = Vec::new();
            for lease in held_leases {
                match lease {
                    HeldLease::File { inode, mode, epoch } => {
                        let valid = st
                            .file_leases
                            .get(&inode)
                            .and_then(|m| m.get(&job_id))
                            .is_some_and(|l| l.mode == mode && l.epoch == epoch);
                        if !valid {
                            revoked_leases.push(lease);
                        }
                    }
                    HeldLease::Dir { dir_inode, epoch } => {
                        let valid = st
                            .dir_leases
                            .get(&dir_inode)
                            .is_some_and(|dl| dl.job_id == job_id && dl.epoch == epoch);
                        if !valid {
                            revoked_leases.push(lease);
                        }
                    }
                }
            }

            return Ok(VolumeResponse::SessionOpened {
                session_id: sid,
                leader_term: st.leader_term,
                revoked_leases,
            });
        }

        // Fault injection before applying request.
        if st.disconnect_before_apply > 0 {
            st.disconnect_before_apply -= 1;
            return Err(VolumeClientError::Disconnected(
                "injected transient disconnect before apply".into(),
            ));
        }

        let session = st
            .sessions
            .get(&env.session_id)
            .ok_or(VolumeClientError::StaleSession(env.session_id))?;
        let job_id = session.job_id;

        // Per-session idempotent sequence replay deduplication (preserved across same-instance,
        // same-epoch OpenSession reopens, matching service.rs).
        if env.seq > 0
            && let Some(cached) = session.applied_seqs.get(&env.seq).cloned()
        {
            return Ok(cached);
        }

        let res = Self::dispatch_locked(&mut st, job_id, env.request);
        let max_dedup = st.max_session_dedup_entries;
        if let Ok(ref resp) = res
            && env.seq > 0
            && !matches!(
                resp,
                VolumeResponse::LeasePendingRecall { .. }
                    | VolumeResponse::DirLeasePendingRecall { .. }
            )
            && let Some(sess) = st.sessions.get_mut(&env.session_id)
            && max_dedup > 0
        {
            sess.applied_seqs.insert(env.seq, resp.clone());
            while sess.applied_seqs.len() > max_dedup {
                sess.applied_seqs.pop_first();
            }
        }

        // Fault injection AFTER applying request (proves exactly-once replay!).
        if res.is_ok() && st.disconnect_after_apply > 0 {
            st.disconnect_after_apply -= 1;
            return Err(VolumeClientError::Disconnected(
                "injected disconnect after apply".into(),
            ));
        }

        res
    }

    pub(crate) fn dispatch_locked(
        st: &mut MockVolumeState,
        job_id: JobId,
        req: VolumeRequest,
    ) -> Result<VolumeResponse, VolumeClientError> {
        let target = match &req {
            VolumeRequest::Symlink { target, .. } => Some(target.clone()),
            _ => None,
        };
        match req {
            VolumeRequest::OpenSession { .. } => unreachable!(),
            VolumeRequest::Lookup { parent, name } => {
                if let Some((root_dir, holder)) = st.conflicting_dir_lease(parent, job_id) {
                    st.issue_dir_recall(root_dir, RecallReason::DirLookup);
                    return Err(VolumeClientError::DirLeasePendingRecall {
                        dir_inode: root_dir,
                        holder_job_id: holder,
                    });
                }
                let p = st
                    .inodes
                    .get(&parent)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {parent}")))?;
                let child_ino = *p
                    .children
                    .get(&name)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("{parent}/{name}")))?;
                let attr = st.inodes[&child_ino].attr.clone();
                Ok(VolumeResponse::Attr { attr })
            }
            VolumeRequest::Readdir { dir } => {
                if let Some((root_dir, holder)) = st.conflicting_dir_lease(dir, job_id) {
                    st.issue_dir_recall(root_dir, RecallReason::DirLookup);
                    return Err(VolumeClientError::DirLeasePendingRecall {
                        dir_inode: root_dir,
                        holder_job_id: holder,
                    });
                }
                let d = st
                    .inodes
                    .get(&dir)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {dir}")))?;
                let entries = d
                    .children
                    .iter()
                    .map(|(name, &ino)| DirEntry {
                        name: name.clone(),
                        inode: ino,
                        kind: st.inodes[&ino].attr.kind,
                    })
                    .collect();
                Ok(VolumeResponse::Readdir { entries })
            }
            VolumeRequest::Getattr { inode } => {
                let n = st
                    .inodes
                    .get(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {inode}")))?;
                let (extents, has_more_extents) =
                    MockVolumeState::slice_extent_page(&n.extents, None, st.max_extents_per_page);
                Ok(VolumeResponse::Getattr {
                    attr: n.attr.clone(),
                    extents,
                    has_more_extents,
                })
            }
            VolumeRequest::GetExtents {
                inode,
                after_offset,
                ..
            } => {
                if let Some(ov) = st.get_extents_overrides.pop_front() {
                    return ov;
                }
                let n = st
                    .inodes
                    .get(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {inode}")))?;
                let (extents, has_more) = MockVolumeState::slice_extent_page(
                    &n.extents,
                    after_offset,
                    st.max_extents_per_page,
                );
                Ok(VolumeResponse::Extents {
                    size: n.attr.size,
                    extents,
                    has_more,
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
                let n = st
                    .inodes
                    .get_mut(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {inode}")))?;
                if let Some(m) = mode {
                    n.attr.mode = m;
                }
                if let Some(u) = uid {
                    n.attr.uid = u;
                }
                if let Some(g) = gid {
                    n.attr.gid = g;
                }
                if let Some(s) = size {
                    n.attr.size = s;
                    n.extents.retain(|&off, ext| {
                        if off >= s {
                            return false;
                        }
                        if off + ext.len > s {
                            let keep = s - off;
                            ext.len = keep;
                            ext.version = ext.version.saturating_add(1);
                            if let ExtentBacking::Blob(ref mut slice) = ext.backing {
                                slice.len = keep as u32;
                            }
                        }
                        true
                    });
                }
                if let Some(t) = mtime_unix_ms {
                    n.attr.mtime_unix_ms = t;
                }
                if let Some(t) = atime_unix_ms {
                    n.attr.atime_unix_ms = t;
                }
                Ok(VolumeResponse::Attr {
                    attr: n.attr.clone(),
                })
            }
            VolumeRequest::Create {
                parent,
                name,
                mode,
                uid,
                gid,
                ..
            } => {
                let p = st
                    .inodes
                    .get(&parent)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {parent}")))?;
                if p.children.contains_key(&name) {
                    return Err(VolumeClientError::AlreadyExists(format!("{parent}/{name}")));
                }
                let ino = st.next_inode;
                st.next_inode += 1;
                let attr = InodeAttr {
                    symlink_target: None,
                    inode: ino,
                    parent,
                    kind: FileKind::Regular,
                    mode,
                    uid,
                    gid,
                    size: 0,
                    mtime_unix_ms: 1,
                    atime_unix_ms: 1,
                    nlink: 1,
                };
                st.inodes.insert(
                    ino,
                    ServerInode {
                        attr: attr.clone(),
                        extents: BTreeMap::new(),
                        children: BTreeMap::new(),
                        locks: LocalLockTable::new(),
                    },
                );
                st.inodes
                    .get_mut(&parent)
                    .unwrap()
                    .children
                    .insert(name, ino);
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
                if let Some((root_dir, holder)) = st.conflicting_dir_lease(parent, job_id) {
                    st.issue_dir_recall(root_dir, RecallReason::DirMutation);
                    return Err(VolumeClientError::DirLeasePendingRecall {
                        dir_inode: root_dir,
                        holder_job_id: holder,
                    });
                }
                let p = st
                    .inodes
                    .get(&parent)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {parent}")))?;
                if p.children.contains_key(&name) {
                    return Err(VolumeClientError::AlreadyExists(format!("{parent}/{name}")));
                }
                let ino = st.next_inode;
                st.next_inode += 1;
                let attr = InodeAttr {
                    symlink_target: target.clone(),
                    inode: ino,
                    parent,
                    kind: if target.is_some() {
                        FileKind::Symlink
                    } else {
                        FileKind::Directory
                    },
                    mode,
                    uid,
                    gid,
                    size: target.as_ref().map_or(0, |t| t.len() as u64),
                    mtime_unix_ms: 1,
                    atime_unix_ms: 1,
                    nlink: if target.is_some() { 1 } else { 2 },
                };
                st.inodes.insert(
                    ino,
                    ServerInode {
                        attr: attr.clone(),
                        extents: BTreeMap::new(),
                        children: BTreeMap::new(),
                        locks: LocalLockTable::new(),
                    },
                );
                st.inodes
                    .get_mut(&parent)
                    .unwrap()
                    .children
                    .insert(name, ino);
                Ok(VolumeResponse::Attr { attr })
            }
            VolumeRequest::Unlink {
                parent,
                name,
                is_dir,
            } => {
                let child_ino = *st
                    .inodes
                    .get(&parent)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {parent}")))?
                    .children
                    .get(&name)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("{parent}/{name}")))?;
                let child = &st.inodes[&child_ino];
                if is_dir && child.attr.kind != FileKind::Directory {
                    return Err(VolumeClientError::NotDir(child_ino));
                }
                if !is_dir && child.attr.kind == FileKind::Directory {
                    return Err(VolumeClientError::IsDir(child_ino));
                }
                if is_dir && !child.children.is_empty() {
                    return Err(VolumeClientError::NotEmpty(child_ino));
                }
                st.inodes.get_mut(&parent).unwrap().children.remove(&name);
                st.inodes.remove(&child_ino);
                st.file_leases.remove(&child_ino);
                st.dir_leases.remove(&child_ino);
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
                let mut conflicts = Vec::new();
                for cand in [old_parent, new_parent] {
                    if let Some(c) = st.conflicting_dir_lease(cand, job_id)
                        && !conflicts.contains(&c)
                    {
                        conflicts.push(c);
                    }
                }
                if let Some(&src_ino) = st
                    .inodes
                    .get(&old_parent)
                    .and_then(|p| p.children.get(&old_name))
                    && let Some(c) = st.conflicting_dir_lease(src_ino, job_id)
                    && !conflicts.contains(&c)
                {
                    conflicts.push(c);
                }
                if let Some(&dst_ino) = st
                    .inodes
                    .get(&new_parent)
                    .and_then(|p| p.children.get(&new_name))
                    && let Some(c) = st.conflicting_dir_lease(dst_ino, job_id)
                    && !conflicts.contains(&c)
                {
                    conflicts.push(c);
                }
                if !conflicts.is_empty() {
                    let first = conflicts[0];
                    for (root_dir, _) in conflicts {
                        st.issue_dir_recall(root_dir, RecallReason::RenameConflict);
                    }
                    return Err(VolumeClientError::DirLeasePendingRecall {
                        dir_inode: first.0,
                        holder_job_id: first.1,
                    });
                }
                let moved_ino = *st
                    .inodes
                    .get(&old_parent)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {old_parent}")))?
                    .children
                    .get(&old_name)
                    .ok_or_else(|| {
                        VolumeClientError::NotFound(format!("{old_parent}/{old_name}"))
                    })?;
                if !st.inodes.contains_key(&new_parent) {
                    return Err(VolumeClientError::NotFound(format!("inode {new_parent}")));
                }
                st.inodes
                    .get_mut(&old_parent)
                    .unwrap()
                    .children
                    .remove(&old_name);
                let replaced = st
                    .inodes
                    .get_mut(&new_parent)
                    .unwrap()
                    .children
                    .insert(new_name, moved_ino)
                    .filter(|&r| r != moved_ino);
                if let Some(replaced_ino) = replaced {
                    st.inodes.remove(&replaced_ino);
                    st.file_leases.remove(&replaced_ino);
                    st.dir_leases.remove(&replaced_ino);
                }
                let node = st.inodes.get_mut(&moved_ino).unwrap();
                node.attr.parent = new_parent;
                Ok(VolumeResponse::Renamed {
                    attr: node.attr.clone(),
                    replaced_inode: replaced,
                })
            }
            VolumeRequest::Truncate {
                inode,
                new_size,
                lease_epoch,
                mtime_unix_ms,
            } => {
                if let Some(ep) = lease_epoch {
                    let expected_epoch = st
                        .file_leases
                        .get(&inode)
                        .and_then(|m| m.get(&job_id))
                        .map(|l| l.epoch);
                    if expected_epoch != Some(ep) {
                        return Err(VolumeClientError::StaleLeaseEpoch {
                            inode,
                            expected: expected_epoch,
                            provided: ep,
                        });
                    }
                }
                let n = st
                    .inodes
                    .get_mut(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {inode}")))?;
                n.attr.size = new_size;
                n.attr.mtime_unix_ms = mtime_unix_ms.max(n.attr.mtime_unix_ms);
                n.extents.retain(|&off, ext| {
                    if off >= new_size {
                        return false;
                    }
                    if off + ext.len > new_size {
                        let keep = new_size - off;
                        ext.len = keep;
                        ext.version = ext.version.saturating_add(1);
                        if let ExtentBacking::Blob(ref mut slice) = ext.backing {
                            slice.len = keep as u32;
                        }
                    }
                    true
                });
                Ok(VolumeResponse::Attr {
                    attr: n.attr.clone(),
                })
            }
            VolumeRequest::AcquireLease { inode, mode } => {
                if !st.inodes.contains_key(&inode) {
                    return Err(VolumeClientError::NotFound(format!("inode {inode}")));
                }
                let mut conflict: Option<(JobId, LeaseEpoch, bool)> = None;
                if let Some(holders) = st.file_leases.get_mut(&inode) {
                    for (&other_job, other_lease) in holders.iter_mut() {
                        if other_job != job_id
                            && (mode == LeaseMode::Exclusive
                                || other_lease.mode == LeaseMode::Exclusive)
                        {
                            let should_issue = !other_lease.recall_pending;
                            other_lease.recall_pending = true;
                            conflict = Some((other_job, other_lease.epoch, should_issue));
                            break;
                        }
                    }
                }
                if let Some((other_job, other_epoch, should_issue)) = conflict {
                    if should_issue {
                        let reason = match mode {
                            LeaseMode::Exclusive => RecallReason::ExclusiveConflict,
                            LeaseMode::SharedWrite => RecallReason::WriteConflict,
                        };
                        st.recalls.entry(other_job).or_default().push_back(
                            RecallNotice::FileRecall {
                                volume_id: st.volume_id,
                                inode,
                                epoch: other_epoch,
                                reason,
                            },
                        );
                    }
                    return Ok(VolumeResponse::LeasePendingRecall {
                        holder_job_id: other_job,
                    });
                }
                // Match service.rs:4219-4228: same-mode re-acquire by the same job returns
                // the existing epoch without clearing any pending recall.
                if let Some(existing) = st.file_leases.get(&inode).and_then(|m| m.get(&job_id))
                    && existing.mode == mode
                {
                    let node = &st.inodes[&inode];
                    let (extents, has_more_extents) = MockVolumeState::slice_extent_page(
                        &node.extents,
                        None,
                        st.max_extents_per_page,
                    );
                    return Ok(VolumeResponse::LeaseGranted {
                        epoch: existing.epoch,
                        size: node.attr.size,
                        extents,
                        has_more_extents,
                    });
                }
                let epoch = st.next_lease_epoch;
                st.next_lease_epoch += 1;
                st.file_leases.entry(inode).or_default().insert(
                    job_id,
                    ServerFileLease {
                        mode,
                        epoch,
                        recall_pending: false,
                    },
                );
                let node = &st.inodes[&inode];
                let (extents, has_more_extents) = MockVolumeState::slice_extent_page(
                    &node.extents,
                    None,
                    st.max_extents_per_page,
                );
                Ok(VolumeResponse::LeaseGranted {
                    epoch,
                    size: node.attr.size,
                    extents,
                    has_more_extents,
                })
            }
            VolumeRequest::ReleaseLease { inode, epoch } => {
                // Match service.rs:4247-4266: reject with StaleLeaseEpoch when not held or
                // when epoch differs.
                let expected = st
                    .file_leases
                    .get(&inode)
                    .and_then(|m| m.get(&job_id))
                    .map(|l| l.epoch);
                if expected != Some(epoch) {
                    return Err(VolumeClientError::StaleLeaseEpoch {
                        inode,
                        expected,
                        provided: epoch,
                    });
                }
                if let Some(holders) = st.file_leases.get_mut(&inode) {
                    holders.remove(&job_id);
                    if holders.is_empty() {
                        st.file_leases.remove(&inode);
                    }
                }
                Ok(VolumeResponse::Unit)
            }
            VolumeRequest::Publish {
                inode,
                lease_epoch,
                deltas,
                mtime_unix_ms,
                expected_base_versions,
            } => {
                let expected_epoch = st
                    .file_leases
                    .get(&inode)
                    .and_then(|m| m.get(&job_id))
                    .map(|l| l.epoch);
                if expected_epoch != Some(lease_epoch) {
                    return Err(VolumeClientError::StaleLeaseEpoch {
                        inode,
                        expected: expected_epoch,
                        provided: lease_epoch,
                    });
                }
                let node = st
                    .inodes
                    .get_mut(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {inode}")))?;
                if let Some(expected_vers) = expected_base_versions {
                    for (off, expected_ver) in expected_vers {
                        let actual_ver = MockVolumeState::extent_version_at(&node.extents, off);
                        if actual_ver != expected_ver {
                            return Err(VolumeClientError::ExtentVersionConflict {
                                inode,
                                file_offset: off,
                                expected: expected_ver,
                                actual: actual_ver,
                            });
                        }
                    }
                }
                let mut committed_versions = Vec::with_capacity(deltas.len());
                let mut max_end = node.attr.size;
                for delta in deltas {
                    assert_eq!(delta.file_offset % EXTENT_ALIGN, 0);
                    max_end = max_end.max(delta.file_offset + delta.len);
                    committed_versions.push(MockVolumeState::apply_extent_delta(
                        &mut node.extents,
                        delta,
                    ));
                }
                node.attr.size = node.attr.size.max(max_end);
                node.attr.mtime_unix_ms = mtime_unix_ms.max(node.attr.mtime_unix_ms);
                Ok(VolumeResponse::Publish {
                    new_size: node.attr.size,
                    committed_versions,
                })
            }
            VolumeRequest::Lock {
                inode,
                owner,
                kind,
                start,
                len,
            } => {
                let node = st
                    .inodes
                    .get_mut(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {inode}")))?;
                let result = node.locks.lock(owner, kind, start, len);
                let (extent_versions, extent_versions_truncated) =
                    if st.force_lock_extent_versions_truncated {
                        (Vec::new(), true)
                    } else {
                        (MockVolumeState::extent_versions_list(&node.extents), false)
                    };
                Ok(VolumeResponse::Lock {
                    result,
                    revalidated_size: node.attr.size,
                    extent_versions,
                    extent_versions_truncated,
                })
            }
            VolumeRequest::QueryLock {
                inode,
                owner,
                kind,
                start,
                len,
            } => {
                let node = st
                    .inodes
                    .get(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {inode}")))?;
                let result = if node.locks.query_conflict(owner, kind, start, len).is_some() {
                    LockResult::Contended
                } else {
                    LockResult::Acquired
                };
                Ok(VolumeResponse::Lock {
                    result,
                    revalidated_size: node.attr.size,
                    extent_versions: Vec::new(),
                    extent_versions_truncated: false,
                })
            }
            VolumeRequest::HandoverLocks {
                inode,
                lease_epoch,
                locks,
            } => {
                let expected = st
                    .file_leases
                    .get(&inode)
                    .and_then(|m| m.get(&job_id))
                    .map(|l| l.epoch);
                if expected != Some(lease_epoch) {
                    return Err(VolumeClientError::StaleLeaseEpoch {
                        inode,
                        expected,
                        provided: lease_epoch,
                    });
                }
                let node = st
                    .inodes
                    .get_mut(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {inode}")))?;
                for l in locks {
                    let _ = node.locks.lock(l.owner, l.kind, l.start, l.len);
                }
                Ok(VolumeResponse::Unit)
            }
            VolumeRequest::AcquireDirLease {
                dir_inode,
                reserved_ino_count,
            } => {
                let mut dir_conflict: Option<(JobId, DirLeaseEpoch, bool)> = None;
                if let Some(existing) = st.dir_leases.get_mut(&dir_inode) {
                    if existing.job_id != job_id {
                        let should_issue = !existing.recall_pending;
                        existing.recall_pending = true;
                        dir_conflict = Some((existing.job_id, existing.epoch, should_issue));
                    } else {
                        // Match service.rs:4457-4465: same-job re-acquire returns the same
                        // epoch and range without clearing any pending recall.
                        return Ok(VolumeResponse::DirLeaseGranted {
                            ownership: Default::default(),
                            epoch: existing.epoch,
                            ino_start: existing.ino_start,
                            ino_count: (existing.ino_end - existing.ino_start) as u32,
                        });
                    }
                }
                if let Some((holder_job_id, holder_epoch, should_issue)) = dir_conflict {
                    if should_issue {
                        st.recalls.entry(holder_job_id).or_default().push_back(
                            RecallNotice::DirRecall {
                                volume_id: st.volume_id,
                                dir_inode,
                                epoch: holder_epoch,
                                reason: RecallReason::ExclusiveConflict,
                            },
                        );
                    }
                    return Ok(VolumeResponse::DirLeasePendingRecall { holder_job_id });
                }
                let epoch = st.next_lease_epoch;
                st.next_lease_epoch += 1;
                let ino_start = st.next_inode;
                st.next_inode += u64::from(reserved_ino_count);
                st.dir_leases.insert(
                    dir_inode,
                    ServerDirLease {
                        job_id,
                        epoch,
                        ino_start,
                        ino_end: ino_start + u64::from(reserved_ino_count),
                        nested_dirs: BTreeSet::new(),
                        recall_pending: false,
                    },
                );
                st.dir_lease_owner_by_inode.insert(dir_inode, dir_inode);
                Ok(VolumeResponse::DirLeaseGranted {
                    ownership: Default::default(),
                    epoch,
                    ino_start,
                    ino_count: reserved_ino_count,
                })
            }
            VolumeRequest::ReleaseDirLease { dir_inode, epoch } => {
                // Match service.rs:4496-4510: reject with StaleLeaseEpoch when not held by
                // this job or when epoch differs.
                let expected = st
                    .dir_leases
                    .get(&dir_inode)
                    .filter(|dl| dl.job_id == job_id)
                    .map(|dl| dl.epoch);
                if expected != Some(epoch) {
                    return Err(VolumeClientError::StaleLeaseEpoch {
                        inode: dir_inode,
                        expected,
                        provided: epoch,
                    });
                }
                st.remove_dir_lease(dir_inode);
                Ok(VolumeResponse::Unit)
            }
            VolumeRequest::PublishDirBatch {
                dir_inode,
                epoch,
                ops,
            } => {
                let (ino_start, ino_end) = {
                    let dl = st.dir_leases.get(&dir_inode).filter(|d| d.job_id == job_id);
                    match dl {
                        Some(d) if d.epoch == epoch => (d.ino_start, d.ino_end),
                        Some(d) => {
                            return Err(VolumeClientError::StaleLeaseEpoch {
                                inode: dir_inode,
                                expected: Some(d.epoch),
                                provided: epoch,
                            });
                        }
                        None => {
                            return Err(VolumeClientError::StaleLeaseEpoch {
                                inode: dir_inode,
                                expected: None,
                                provided: epoch,
                            });
                        }
                    }
                };
                let mut applied = 0u32;
                for op in ops {
                    let target = match &op {
                        DirBatchOp::Symlink { target, .. } => Some(target.clone()),
                        _ => None,
                    };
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
                            assert!(inode >= ino_start && inode < ino_end);
                            let mut max_end = size;
                            let mut ext_map = BTreeMap::new();
                            for d in extents {
                                assert_eq!(d.file_offset % EXTENT_ALIGN, 0);
                                max_end = max_end.max(d.file_offset + d.len);
                                MockVolumeState::apply_extent_delta(&mut ext_map, d);
                            }
                            let attr = InodeAttr {
                                symlink_target: None,
                                inode,
                                parent,
                                kind: FileKind::Regular,
                                mode,
                                uid,
                                gid,
                                size: max_end,
                                mtime_unix_ms,
                                atime_unix_ms: mtime_unix_ms,
                                nlink: 1,
                            };
                            st.inodes.insert(
                                inode,
                                ServerInode {
                                    attr,
                                    extents: ext_map,
                                    children: BTreeMap::new(),
                                    locks: LocalLockTable::new(),
                                },
                            );
                            st.inodes
                                .get_mut(&parent)
                                .unwrap()
                                .children
                                .insert(name, inode);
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
                            assert!(inode >= ino_start && inode < ino_end);
                            let attr = InodeAttr {
                                symlink_target: target.clone(),
                                inode,
                                parent,
                                kind: if target.is_some() {
                                    FileKind::Symlink
                                } else {
                                    FileKind::Directory
                                },
                                mode,
                                uid,
                                gid,
                                size: target.as_ref().map_or(0, |t| t.len() as u64),
                                mtime_unix_ms,
                                atime_unix_ms: mtime_unix_ms,
                                nlink: if target.is_some() { 1 } else { 2 },
                            };
                            st.inodes.insert(
                                inode,
                                ServerInode {
                                    attr,
                                    extents: BTreeMap::new(),
                                    children: BTreeMap::new(),
                                    locks: LocalLockTable::new(),
                                },
                            );
                            st.inodes
                                .get_mut(&parent)
                                .unwrap()
                                .children
                                .insert(name, inode);
                            if target.is_none() {
                                st.dir_leases
                                    .get_mut(&dir_inode)
                                    .unwrap()
                                    .nested_dirs
                                    .insert(inode);
                                st.dir_lease_owner_by_inode.insert(inode, dir_inode);
                            }
                            applied += 1;
                        }
                        DirBatchOp::Unlink { parent, name, .. } => {
                            if let Some(child_ino) = st
                                .inodes
                                .get_mut(&parent)
                                .and_then(|p| p.children.remove(&name))
                            {
                                st.inodes.remove(&child_ino);
                                if let Some(dl) = st.dir_leases.get_mut(&dir_inode) {
                                    dl.nested_dirs.remove(&child_ino);
                                }
                                st.dir_lease_owner_by_inode.remove(&child_ino);
                            }
                            applied += 1;
                        }
                        DirBatchOp::Setattr { inode, mode, .. } => {
                            if let Some(n) = st.inodes.get_mut(&inode)
                                && let Some(m) = mode
                            {
                                n.attr.mode = m;
                            }
                            applied += 1;
                        }
                    }
                }
                Ok(VolumeResponse::PublishDirBatch { applied })
            }
            VolumeRequest::ReportRecallProgress { inode, epoch, .. } => {
                let expected = st
                    .file_leases
                    .get(&inode)
                    .and_then(|m| m.get(&job_id))
                    .map(|l| l.epoch);
                if expected != Some(epoch) {
                    return Err(VolumeClientError::StaleLeaseEpoch {
                        inode,
                        expected,
                        provided: epoch,
                    });
                }
                Ok(VolumeResponse::Unit)
            }
            VolumeRequest::AnnouncePause { .. } => Ok(VolumeResponse::Unit),
            VolumeRequest::PollRecalls { job_id: qjob, .. } => {
                let notices = st
                    .recalls
                    .entry(qjob)
                    .or_default()
                    .drain(..)
                    .collect::<Vec<_>>();
                Ok(VolumeResponse::Recalls { notices })
            }
            VolumeRequest::CheckWritableSharedMmap { inode } => {
                let holder_epoch = st
                    .file_leases
                    .get(&inode)
                    .and_then(|m| m.get(&job_id))
                    .filter(|l| l.mode == LeaseMode::Exclusive)
                    .map(|l| l.epoch);
                Ok(VolumeResponse::WritableSharedMmapAllowed {
                    allowed: holder_epoch.is_some(),
                    holder_epoch,
                })
            }
            VolumeRequest::SnapshotVolume { .. }
            | VolumeRequest::OpenSnapshotSession { .. }
            | VolumeRequest::WaitRecalls { .. } => {
                Err(VolumeClientError::Unsupported("mock server".to_string()))
            }
        }
    }
}

impl VolumeTransport for MockVolumeServer {
    fn max_frame_len(&self) -> usize {
        self.max_frame_len.load(Ordering::Acquire)
    }

    fn send_request(
        &self,
        envelope: VolumeRequestEnvelope,
    ) -> Result<VolumeResponse, VolumeClientError> {
        self.handle_envelope(envelope)
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum FaultMode {
    BeforeApply,
    AfterApply,
}

pub(crate) type FaultDecider =
    Box<dyn FnMut(&VolumeRequest) -> Option<(FaultMode, VolumeClientError)> + Send>;

#[derive(Default)]
pub(crate) struct FaultHookState {
    pub(crate) acquire_file_faults: VecDeque<(FaultMode, VolumeClientError)>,
    pub(crate) acquire_dir_faults: VecDeque<(FaultMode, VolumeClientError)>,
    pub(crate) acquire_file_override_responses: VecDeque<VolumeResponse>,
    pub(crate) acquire_dir_override_responses: VecDeque<VolumeResponse>,
    pub(crate) release_file_faults: VecDeque<(FaultMode, VolumeClientError)>,
    pub(crate) release_dir_faults: VecDeque<(FaultMode, VolumeClientError)>,
    pub(crate) getattr_faults: VecDeque<(FaultMode, VolumeClientError)>,
    pub(crate) handover_locks_faults: VecDeque<(FaultMode, VolumeClientError)>,
    pub(crate) publish_dir_batch_faults: VecDeque<(FaultMode, VolumeClientError)>,
    pub(crate) fault_decider: Option<FaultDecider>,
    pub(crate) extra_open_session_revoked: Vec<HeldLease>,
    pub(crate) on_before_acquire_file: Option<Box<dyn FnOnce() + Send>>,
    pub(crate) on_after_acquire_file: Option<Box<dyn FnOnce(LeaseEpoch) + Send>>,
    pub(crate) on_after_acquire_dir: Option<Box<dyn FnOnce(DirLeaseEpoch) + Send>>,
    pub(crate) on_before_getattr: Option<Box<dyn FnOnce() + Send>>,
    pub(crate) on_after_getattr: Option<Box<dyn FnOnce() + Send>>,
    pub(crate) on_before_publish: Option<Box<dyn FnOnce() + Send>>,
    pub(crate) on_before_publish_dir_batch: Option<Box<dyn FnOnce() + Send>>,
    pub(crate) on_before_truncate: Option<Box<dyn FnOnce() + Send>>,
    pub(crate) on_before_release_file: Option<Box<dyn FnOnce() + Send>>,
    pub(crate) on_before_release_dir: Option<Box<dyn FnOnce() + Send>>,
    pub(crate) on_before_handover_locks: Option<Box<dyn FnOnce() + Send>>,
    pub(crate) pushed_recalls: Vec<RecallNotice>,
}

pub(crate) struct FailingBlobUploader {
    pub(crate) inner: Arc<MockBlobStore>,
    pub(crate) fail_uploads: AtomicBool,
}

impl FailingBlobUploader {
    pub(crate) fn new(inner: Arc<MockBlobStore>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            fail_uploads: AtomicBool::new(false),
        })
    }

    pub(crate) fn set_fail_uploads(&self, fail: bool) {
        self.fail_uploads.store(fail, Ordering::Release);
    }
}

impl BlobUploader for FailingBlobUploader {
    fn upload_extent_data(&self, bytes: &[u8]) -> Result<(BlobId, u32, u32), VolumeClientError> {
        if self.fail_uploads.load(Ordering::Acquire) {
            return Err(VolumeClientError::BlobIo(
                "injected persistent upload failure".into(),
            ));
        }
        self.inner.upload_extent_data(bytes)
    }

    fn sync_durable(&self) -> Result<(), VolumeClientError> {
        self.inner.sync_durable()
    }
}

pub(crate) struct FaultHookTransport {
    pub(crate) inner: Arc<MockVolumeServer>,
    pub(crate) state: Mutex<FaultHookState>,
}

impl FaultHookTransport {
    pub(crate) fn new(inner: Arc<MockVolumeServer>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            state: Mutex::new(FaultHookState::default()),
        })
    }
}

impl VolumeTransport for FaultHookTransport {
    fn max_frame_len(&self) -> usize {
        self.inner.max_frame_len()
    }

    fn send_request(
        &self,
        envelope: VolumeRequestEnvelope,
    ) -> Result<VolumeResponse, VolumeClientError> {
        let mut before_publish_hook: Option<Box<dyn FnOnce() + Send>> = None;
        let mut before_publish_dir_batch_hook: Option<Box<dyn FnOnce() + Send>> = None;
        let mut before_truncate_hook: Option<Box<dyn FnOnce() + Send>> = None;
        let mut before_acquire_file_hook: Option<Box<dyn FnOnce() + Send>> = None;
        let mut before_release_file_hook: Option<Box<dyn FnOnce() + Send>> = None;
        let mut before_release_dir_hook: Option<Box<dyn FnOnce() + Send>> = None;
        let mut before_getattr_hook: Option<Box<dyn FnOnce() + Send>> = None;
        let mut before_handover_locks_hook: Option<Box<dyn FnOnce() + Send>> = None;

        {
            let mut st = self.state.lock().unwrap();
            match envelope.request {
                VolumeRequest::AcquireLease { .. } => {
                    before_acquire_file_hook = st.on_before_acquire_file.take();
                }
                VolumeRequest::ReleaseLease { .. } => {
                    before_release_file_hook = st.on_before_release_file.take();
                }
                VolumeRequest::ReleaseDirLease { .. } => {
                    before_release_dir_hook = st.on_before_release_dir.take();
                }
                VolumeRequest::Publish { .. } => {
                    before_publish_hook = st.on_before_publish.take();
                }
                VolumeRequest::PublishDirBatch { .. } => {
                    before_publish_dir_batch_hook = st.on_before_publish_dir_batch.take();
                }
                VolumeRequest::Truncate { .. } => {
                    before_truncate_hook = st.on_before_truncate.take();
                }
                VolumeRequest::Getattr { .. } => {
                    before_getattr_hook = st.on_before_getattr.take();
                }
                VolumeRequest::HandoverLocks { .. } => {
                    before_handover_locks_hook = st.on_before_handover_locks.take();
                }
                _ => {}
            }
        }

        if let Some(hook) = before_acquire_file_hook {
            hook();
        }
        if let Some(hook) = before_publish_hook {
            hook();
        }
        if let Some(hook) = before_publish_dir_batch_hook {
            hook();
        }
        if let Some(hook) = before_truncate_hook {
            hook();
        }
        if let Some(hook) = before_release_file_hook {
            hook();
        }
        if let Some(hook) = before_release_dir_hook {
            hook();
        }
        if let Some(hook) = before_getattr_hook {
            hook();
        }
        if let Some(hook) = before_handover_locks_hook {
            hook();
        }

        let mut after_fault: Option<VolumeClientError> = None;
        let mut is_acquire_file = false;
        let mut is_acquire_dir = false;
        let mut is_getattr = false;
        let mut is_open_session = false;

        {
            let mut st = self.state.lock().unwrap();
            let mut injected: Option<(FaultMode, VolumeClientError)> = None;
            match envelope.request {
                VolumeRequest::ReleaseLease { .. } => {
                    injected = st.release_file_faults.pop_front();
                }
                VolumeRequest::ReleaseDirLease { .. } => {
                    injected = st.release_dir_faults.pop_front();
                }
                VolumeRequest::Getattr { .. } => {
                    is_getattr = true;
                    injected = st.getattr_faults.pop_front();
                }
                VolumeRequest::HandoverLocks { .. } => {
                    injected = st.handover_locks_faults.pop_front();
                }
                VolumeRequest::PublishDirBatch { .. } => {
                    injected = st.publish_dir_batch_faults.pop_front();
                }
                VolumeRequest::AcquireLease { .. } => {
                    is_acquire_file = true;
                    injected = st.acquire_file_faults.pop_front();
                    if injected.is_none()
                        && let Some(resp) = st.acquire_file_override_responses.pop_front()
                    {
                        return Ok(resp);
                    }
                }
                VolumeRequest::AcquireDirLease { .. } => {
                    is_acquire_dir = true;
                    injected = st.acquire_dir_faults.pop_front();
                    if injected.is_none()
                        && let Some(resp) = st.acquire_dir_override_responses.pop_front()
                    {
                        return Ok(resp);
                    }
                }
                VolumeRequest::OpenSession { .. } => {
                    is_open_session = true;
                }
                _ => {}
            }
            if injected.is_none()
                && let Some(ref mut decider) = st.fault_decider
            {
                injected = decider(&envelope.request);
            }
            if let Some((mode, err)) = injected {
                match mode {
                    FaultMode::BeforeApply => return Err(err),
                    FaultMode::AfterApply => after_fault = Some(err),
                }
            }
        }

        let mut res = self.inner.send_request(envelope);

        if is_open_session
            && let Ok(VolumeResponse::SessionOpened {
                ref mut revoked_leases,
                ..
            }) = res
        {
            let extra = std::mem::take(&mut self.state.lock().unwrap().extra_open_session_revoked);
            revoked_leases.extend(extra);
        }

        if is_acquire_file && let Ok(VolumeResponse::LeaseGranted { epoch, .. }) = res {
            let hook = self.state.lock().unwrap().on_after_acquire_file.take();
            if let Some(hook) = hook {
                hook(epoch);
            }
        }

        if is_acquire_dir && let Ok(VolumeResponse::DirLeaseGranted { epoch, .. }) = res {
            let hook = self.state.lock().unwrap().on_after_acquire_dir.take();
            if let Some(hook) = hook {
                hook(epoch);
            }
        }

        if is_getattr && res.is_ok() {
            let hook = self.state.lock().unwrap().on_after_getattr.take();
            if let Some(hook) = hook {
                hook();
            }
        }

        if let Some(err) = after_fault {
            return Err(err);
        }

        res
    }

    fn drain_recalls(&self) -> Result<Vec<RecallNotice>, VolumeClientError> {
        Ok(std::mem::take(
            &mut self.state.lock().unwrap().pushed_recalls,
        ))
    }
}

pub(crate) fn count_poll_recalls_on(srv: &MockVolumeServer) -> usize {
    srv.rpc_log()
        .iter()
        .filter(|r| matches!(r.request, VolumeRequest::PollRecalls { .. }))
        .count()
}

pub(crate) struct SeededRng(pub(crate) u64);

impl SeededRng {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed ^ 0x9E37_79B9_7F4A_7C15)
    }

    pub(crate) fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub(crate) fn next_usize(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }
}

pub(crate) fn is_expected_concurrent_error(err: &VolumeClientError) -> bool {
    matches!(
        err,
        VolumeClientError::LeasePendingRecall { .. }
            | VolumeClientError::DirLeasePendingRecall { .. }
            | VolumeClientError::StaleLeaseEpoch { .. }
            | VolumeClientError::LeaseRevoked { .. }
            | VolumeClientError::ExtentVersionConflict { .. }
            | VolumeClientError::Timeout
            | VolumeClientError::Disconnected(_)
            | VolumeClientError::StaleSession(_)
    )
}

pub(crate) fn make_seeded_fault_decider(seed: u64, fault_pct: u64) -> FaultDecider {
    let mut rng = SeededRng::new(seed);
    Box::new(move |req: &VolumeRequest| {
        let eligible = matches!(
            req,
            VolumeRequest::AcquireLease { .. }
                | VolumeRequest::AcquireDirLease { .. }
                | VolumeRequest::ReleaseLease { .. }
                | VolumeRequest::ReleaseDirLease { .. }
                | VolumeRequest::Publish { .. }
                | VolumeRequest::PublishDirBatch { .. }
                | VolumeRequest::HandoverLocks { .. }
        );
        if !eligible {
            return None;
        }
        let roll = rng.next_u64() % 100;
        if roll < fault_pct {
            let bits = rng.next_u64();
            let mode = if (bits & 1) == 0 {
                FaultMode::BeforeApply
            } else {
                FaultMode::AfterApply
            };
            let err = if (bits & 2) == 0 {
                VolumeClientError::Timeout
            } else {
                VolumeClientError::Disconnected("injected seeded disconnect".into())
            };
            Some((mode, err))
        } else {
            None
        }
    })
}

pub(crate) fn run_multithreaded_invariant_seed(seed_idx: usize, seed: u64) {
    let vol_id = 300 + seed_idx as u64;
    let srv = MockVolumeServer::new(vol_id);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let transport_b = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let dir_cfg = DirLeaseConfig {
        reserved_ino_count: 16,
        max_batch_ops: 8,
        max_batch_age: Duration::from_secs(60),
    };
    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(vol_id, job_a, PlacementEpoch(1)).with_dir_lease_config(dir_cfg),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(vol_id, job_b, PlacementEpoch(1)).with_dir_lease_config(dir_cfg),
            Arc::clone(&transport_b),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    // Pre-create a handful of shared files and directories before switching faults on.
    let mut files = Vec::new();
    for i in 0..4 {
        let attr = mount_a
            .create(ROOT_INODE, &format!("f{i}.bin"), 0o644, 0, 0)
            .unwrap();
        files.push(attr.inode);
    }
    let mut dirs = Vec::new();
    for i in 0..3 {
        let attr = mount_a
            .mkdir(ROOT_INODE, &format!("d{i}"), 0o755, 0, 0)
            .unwrap();
        dirs.push(attr.inode);
    }

    // Switch on seeded transport faults on both mounts (release, acquire, publish, handover).
    transport_a.state.lock().unwrap().fault_decider =
        Some(make_seeded_fault_decider(seed ^ 0xA11CE, 12));
    transport_b.state.lock().unwrap().fault_decider =
        Some(make_seeded_fault_decider(seed ^ 0xB0B0, 12));

    let done = Arc::new(AtomicBool::new(false));
    let expected_errors = Arc::new(AtomicUsize::new(0));
    let created_a: Arc<Mutex<Vec<(InodeId, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let created_b: Arc<Mutex<Vec<(InodeId, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let pending_unlocks_a: Arc<Mutex<Vec<(InodeId, u64)>>> = Arc::new(Mutex::new(Vec::new()));
    let pending_unlocks_b: Arc<Mutex<Vec<(InodeId, u64)>>> = Arc::new(Mutex::new(Vec::new()));
    let revoked_dirs_a: Arc<Mutex<BTreeSet<InodeId>>> = Arc::new(Mutex::new(BTreeSet::new()));
    let revoked_dirs_b: Arc<Mutex<BTreeSet<InodeId>>> = Arc::new(Mutex::new(BTreeSet::new()));

    let spawn_poller = |mount: Arc<
        SharedVolumeMount<Arc<FaultHookTransport>, Arc<MockBlobStore>, Arc<MockBlobStore>>,
    >,
                        done_flag: Arc<AtomicBool>,
                        revoked_dirs: Arc<Mutex<BTreeSet<InodeId>>>,
                        err_counter: Arc<AtomicUsize>| {
        thread::spawn(move || {
            while !done_flag.load(Ordering::Acquire) {
                match mount.poll_and_handle_recalls(true) {
                    Ok(outcomes) => {
                        for outcome in outcomes {
                            if let RecallOutcome::Dir(DirRecallOutcome::Revoked {
                                dir_inode, ..
                            }) = outcome
                            {
                                revoked_dirs.lock().unwrap().insert(dir_inode);
                            }
                        }
                    }
                    Err(err) => {
                        assert!(
                            is_expected_concurrent_error(&err),
                            "seed {seed:#x}: unexpected poller error: {err:?}"
                        );
                        if let VolumeClientError::StaleLeaseEpoch { inode, .. } = err {
                            revoked_dirs.lock().unwrap().insert(inode);
                        }
                        err_counter.fetch_add(1, Ordering::Relaxed);
                    }
                }
                thread::yield_now();
            }
        })
    };

    let poller_a = spawn_poller(
        Arc::clone(&mount_a),
        Arc::clone(&done),
        Arc::clone(&revoked_dirs_a),
        Arc::clone(&expected_errors),
    );
    let poller_b = spawn_poller(
        Arc::clone(&mount_b),
        Arc::clone(&done),
        Arc::clone(&revoked_dirs_b),
        Arc::clone(&expected_errors),
    );

    let mut workers = Vec::new();
    let ops_per_thread = 60usize;

    // 3 worker threads on Mount A + 2 contending worker threads on Mount B.
    for (mount_idx, tid_count) in [(0usize, 3usize), (1usize, 2usize)] {
        for tid in 0..tid_count {
            let mount = if mount_idx == 0 {
                Arc::clone(&mount_a)
            } else {
                Arc::clone(&mount_b)
            };
            let files_c = files.clone();
            let dirs_c = dirs.clone();
            let created = if mount_idx == 0 {
                Arc::clone(&created_a)
            } else {
                Arc::clone(&created_b)
            };
            let pending_unlocks = if mount_idx == 0 {
                Arc::clone(&pending_unlocks_a)
            } else {
                Arc::clone(&pending_unlocks_b)
            };
            let revoked_dirs = if mount_idx == 0 {
                Arc::clone(&revoked_dirs_a)
            } else {
                Arc::clone(&revoked_dirs_b)
            };
            let err_counter = Arc::clone(&expected_errors);

            workers.push(thread::spawn(move || {
                let mut rng = SeededRng::new(
                    seed ^ ((mount_idx as u64 + 1) << 40) ^ ((tid as u64 + 1) << 16),
                );
                let owner_base = ((mount_idx as u64 + 1) << 32) | ((tid as u64 + 1) << 16);

                for op_idx in 0..ops_per_thread {
                    let choice = rng.next_usize(10);
                    if choice < 4 {
                        // File cycle: open for write, optional lock, write, close (+ unlock).
                        let ino = files_c[rng.next_usize(files_c.len())];
                        let flags = match rng.next_usize(2) {
                            0 => OpenFlags::EXCLUSIVE_WRITE,
                            _ => OpenFlags::READ_WRITE,
                        };
                        match mount.open(ino, flags) {
                            Ok(h) => {
                                let took_lock = (rng.next_u64() & 3) == 0;
                                let lock_owner = owner_base + op_idx as u64;
                                let mut locked = false;
                                if took_lock {
                                    match mount.lock(ino, lock_owner, LockKind::Exclusive, 0, 4096)
                                    {
                                        Ok(LockResult::Acquired) => locked = true,
                                        Ok(LockResult::Contended) => {}
                                        Err(err) => {
                                            assert!(
                                                is_expected_concurrent_error(&err),
                                                "seed {seed:#x}: unexpected lock error: {err:?}"
                                            );
                                            err_counter.fetch_add(1, Ordering::Relaxed);
                                        }
                                    }
                                }

                                let off = (rng.next_usize(2) as u64) * EXTENT_ALIGN;
                                let payload = format!("m{mount_idx}t{tid}o{op_idx}");
                                if let Err(err) = mount.write(h, off, payload.as_bytes()) {
                                    assert!(
                                        is_expected_concurrent_error(&err),
                                        "seed {seed:#x}: unexpected write error: {err:?}"
                                    );
                                    err_counter.fetch_add(1, Ordering::Relaxed);
                                }

                                if locked && let Err(err) = mount.unlock(ino, lock_owner, 0, 4096) {
                                    assert!(
                                        is_expected_concurrent_error(&err),
                                        "seed {seed:#x}: unexpected unlock error: {err:?}"
                                    );
                                    pending_unlocks.lock().unwrap().push((ino, lock_owner));
                                    err_counter.fetch_add(1, Ordering::Relaxed);
                                }

                                if let Err(err) = mount.close(h) {
                                    assert!(
                                        is_expected_concurrent_error(&err),
                                        "seed {seed:#x}: unexpected close error: {err:?}"
                                    );
                                    err_counter.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                            Err(err) => {
                                assert!(
                                    is_expected_concurrent_error(&err),
                                    "seed {seed:#x}: unexpected open error: {err:?}"
                                );
                                err_counter.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    } else if choice < 6 {
                        // Acquire directory lease.
                        let d = dirs_c[rng.next_usize(dirs_c.len())];
                        if let Err(err) = mount.acquire_dir_lease(d) {
                            assert!(
                                is_expected_concurrent_error(&err),
                                "seed {seed:#x}: unexpected acquire_dir_lease error: {err:?}"
                            );
                            err_counter.fetch_add(1, Ordering::Relaxed);
                        }
                    } else if choice < 8 {
                        // Create file or mkdir under a directory (batched if leased, direct otherwise).
                        let d = dirs_c[rng.next_usize(dirs_c.len())];
                        let name = format!("m{mount_idx}_t{tid}_o{op_idx}");
                        let res = if (rng.next_u64() & 1) == 0 {
                            mount.create(d, &name, 0o644, 0, 0)
                        } else {
                            mount.mkdir(d, &name, 0o755, 0, 0)
                        };
                        match res {
                            Ok(_) => {
                                created.lock().unwrap().push((d, name));
                            }
                            Err(err) => {
                                assert!(
                                    is_expected_concurrent_error(&err),
                                    "seed {seed:#x}: unexpected create/mkdir error: {err:?}"
                                );
                                if let VolumeClientError::StaleLeaseEpoch { inode, .. } = err {
                                    revoked_dirs.lock().unwrap().insert(inode);
                                }
                                err_counter.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    } else {
                        // Contending lookup / readdir to drive DirRecalls across mounts.
                        let d = dirs_c[rng.next_usize(dirs_c.len())];
                        if (rng.next_u64() & 1) == 0 {
                            match mount.lookup(d, "probe") {
                                Ok(_) | Err(VolumeClientError::NotFound(_)) => {}
                                Err(err) => {
                                    assert!(
                                        is_expected_concurrent_error(&err),
                                        "seed {seed:#x}: unexpected lookup error: {err:?}"
                                    );
                                    err_counter.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        } else if let Err(err) = mount.readdir(d) {
                            assert!(
                                is_expected_concurrent_error(&err),
                                "seed {seed:#x}: unexpected readdir error: {err:?}"
                            );
                            err_counter.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }));
        }
    }

    for w in workers {
        w.join().unwrap();
    }
    done.store(true, Ordering::Release);
    poller_a.join().unwrap();
    poller_b.join().unwrap();

    // Ensure faults and disconnect-driven session reopens actually occurred during the run so
    // the test exercises both error paths and call_with_seq reopen-and-replay under concurrency.
    assert!(
        expected_errors.load(Ordering::Relaxed) > 0,
        "seed {seed:#x}: expected at least one contended/fault error during concurrent run"
    );
    let open_session_count = srv
        .rpc_log()
        .iter()
        .filter(|r| matches!(r.request, VolumeRequest::OpenSession { .. }))
        .count();
    assert!(
        open_session_count > 2,
        "seed {seed:#x}: expected disconnect faults to trigger session reopens (saw only {open_session_count} OpenSession RPCs)"
    );

    // Switch off all transport faults before settling.
    transport_a.state.lock().unwrap().fault_decider = None;
    transport_b.state.lock().unwrap().fault_decider = None;

    // If any request exhausted automatic reconnect retries while disconnected, replay it via
    // an explicit reconnect before settling (matching live recovery after transport loss).
    for mount in [&mount_a, &mount_b] {
        if !mount.session().pending_unacked_seqs().is_empty() {
            let next_epoch = PlacementEpoch(mount.session_info().placement_epoch.0 + 1);
            mount.reconnect(next_epoch).unwrap();
        }
    }

    // Release any advisory locks whose unlock failed during fault injection so idle file leases
    // are not held purely by a caller-owned lock.
    for (mount, unlocks) in [
        (&mount_a, &pending_unlocks_a),
        (&mount_b, &pending_unlocks_b),
    ] {
        for &(ino, owner) in unlocks.lock().unwrap().iter() {
            let _ = mount.unlock(ino, owner, 0, 4096);
        }
    }

    // Settle loop: poll both mounts until all pending releases, recalls, and deferred notices drain.
    let drain_settle = || {
        for _ in 0..500 {
            let mut progressed = false;
            for (mount, revoked_dirs) in [(&mount_a, &revoked_dirs_a), (&mount_b, &revoked_dirs_b)]
            {
                match mount.poll_and_handle_recalls(true) {
                    Ok(outcomes) => {
                        if !outcomes.is_empty() {
                            progressed = true;
                        }
                        for outcome in outcomes {
                            if let RecallOutcome::Dir(DirRecallOutcome::Revoked {
                                dir_inode, ..
                            }) = outcome
                            {
                                revoked_dirs.lock().unwrap().insert(dir_inode);
                            }
                        }
                    }
                    Err(VolumeClientError::ExtentVersionConflict { .. }) => {
                        // Preserved strict dirty page conflicting on recall retries until
                        // recall_retry_limit gives up the lease cleanly.
                        progressed = true;
                    }
                    Err(err) => panic!("seed {seed:#x}: unexpected settle poll error: {err:?}"),
                }
            }
            let counts_a = mount_a.debug_recall_state_counts();
            let counts_b = mount_b.debug_recall_state_counts();
            if !progressed && counts_a == (0, 0, 0, 0, 0) && counts_b == (0, 0, 0, 0, 0) {
                break;
            }
        }
    };

    drain_settle();

    // Resolve any remaining orphaned leases the way a real system does: the other mount contends
    // on each shared target, triggering recalls that the holder polls and answers, without peeking.
    for contender in [&mount_b, &mount_a] {
        for &ino in &files {
            match contender.open(ino, OpenFlags::EXCLUSIVE_WRITE) {
                Ok(h) => {
                    let _ = contender.close(h);
                }
                Err(VolumeClientError::LeasePendingRecall { .. }) => {}
                Err(err) => {
                    panic!("seed {seed:#x}: unexpected settle file contend error: {err:?}")
                }
            }
        }
        for &d in &dirs {
            match contender.lookup(d, "settle_probe") {
                Ok(_)
                | Err(VolumeClientError::NotFound(_))
                | Err(VolumeClientError::DirLeasePendingRecall { .. }) => {}
                Err(err) => {
                    panic!("seed {seed:#x}: unexpected settle dir contend error: {err:?}")
                }
            }
        }
        drain_settle();
    }

    // Check invariants on both mounts.
    for (label, mount, job, created, revoked_dirs) in [
        ("mount_a", &mount_a, job_a, &created_a, &revoked_dirs_a),
        ("mount_b", &mount_b, job_b, &created_b, &revoked_dirs_b),
    ] {
        // Invariant 3: no guard or deferred notice left.
        assert_eq!(
            mount.debug_recall_state_counts(),
            (0, 0, 0, 0, 0),
            "seed {seed:#x} {label}: non-empty recall state counts (in_flight, active, waiting, deferred, pending_releases)"
        );
        assert!(
            !mount.debug_any_file_lease_recalling(),
            "seed {seed:#x} {label}: file lease still marked recalling after settle"
        );

        let snap = mount.export_mount_state();
        let mock_files = srv.all_file_leases_for_job(job);
        let mock_dirs = srv.all_dir_leases_for_job(job);

        // Invariant 1: every file or dir lease held locally is held by that job at the mock with
        // the SAME epoch.
        for fl in &snap.held_file_leases {
            let mock_ep = mock_files.get(&fl.inode).map(|&(_, ep)| ep);
            assert_eq!(
                mock_ep,
                Some(fl.epoch),
                "seed {seed:#x} {label}: local file lease {:?} disagrees with mock {:?} (dirty_count={})",
                fl,
                mock_files,
                snap.dirty_inodes.len(),
            );
        }
        for dl in &snap.held_dir_leases {
            assert_eq!(
                mock_dirs.get(&dl.root_dir).copied(),
                Some(dl.epoch),
                "seed {seed:#x} {label}: local dir lease ({}, {}) disagrees with mock {:?}",
                dl.root_dir,
                dl.epoch,
                mock_dirs
            );
        }

        // Invariant 2: every lease the mock holds for this job is held locally at that epoch;
        // and a mount with no open handles, no mappings, and no batched ops holds no file lease.
        let local_files: BTreeMap<InodeId, LeaseEpoch> = snap
            .held_file_leases
            .iter()
            .map(|fl| (fl.inode, fl.epoch))
            .collect();
        let local_dirs: BTreeMap<InodeId, DirLeaseEpoch> = snap
            .held_dir_leases
            .iter()
            .map(|dl| (dl.root_dir, dl.epoch))
            .collect();
        for (&ino, &(_, mock_ep)) in &mock_files {
            assert_eq!(
                local_files.get(&ino).copied(),
                Some(mock_ep),
                "seed {seed:#x} {label}: mock holds file lease ({ino}, {mock_ep}) not held locally (local={local_files:?}, session_held={:?})",
                mount.session().held_leases(),
            );
        }
        for (&dir_ino, &mock_ep) in &mock_dirs {
            assert_eq!(
                local_dirs.get(&dir_ino).copied(),
                Some(mock_ep),
                "seed {seed:#x} {label}: mock holds dir lease ({dir_ino}, {mock_ep}) not held locally (local={local_dirs:?})"
            );
        }

        assert!(
            snap.open_handles.is_empty(),
            "seed {seed:#x} {label}: expected no open handles after workers joined"
        );
        let has_batched_ops = snap
            .held_dir_leases
            .iter()
            .any(|dl| !dl.pending_ops.is_empty());
        if !has_batched_ops && snap.dirty_inodes.is_empty() {
            assert!(
                snap.held_file_leases.is_empty(),
                "seed {seed:#x} {label}: idle mount with no handles/dirty/batches still holds file leases {:?} (local_locks={:?}, session_held={:?})",
                snap.held_file_leases,
                snap.local_locks,
                mount.session().held_leases()
            );
        }

        // Invariant 4: flush directory batches and check every Ok create/mkdir is present at the mock
        // unless this mount observed a revoked outcome or stale-epoch error for that dir.
        for &d in &dirs {
            match mount.flush_dir_batch(d) {
                Ok(_) => {}
                Err(VolumeClientError::StaleLeaseEpoch { inode, .. }) => {
                    revoked_dirs.lock().unwrap().insert(inode);
                }
                Err(err) => {
                    panic!("seed {seed:#x} {label}: unexpected flush_dir_batch({d}) error: {err:?}")
                }
            }
        }
        let rev = revoked_dirs.lock().unwrap();
        for (parent, name) in created.lock().unwrap().iter() {
            if !rev.contains(parent) {
                assert!(
                    srv.lookup_child(*parent, name).is_some(),
                    "seed {seed:#x} {label}: acknowledged create/mkdir ({parent}, {name}) missing at mock (revoked_dirs={rev:?})"
                );
            }
        }
    }

    assert!(
        expected_errors.load(Ordering::Relaxed) > 0,
        "seed {seed:#x}: expected concurrent contention and injected faults to produce documented errors"
    );

    // Invariant 5: a second settle pass sends no PollRecalls from a mount that holds nothing.
    // Check immediately for any mount that already holds nothing, and also recall any remaining
    // idle directory leases on a mount with no file leases so Invariant 5 is exercised on every
    // seed (not vacuously skipped).
    for (label, mount, other, job) in [
        ("mount_a", &mount_a, &mount_b, job_a),
        ("mount_b", &mount_b, &mount_a, job_b),
    ] {
        let mut snap = mount.export_mount_state();
        if snap.held_file_leases.is_empty() && !snap.held_dir_leases.is_empty() {
            for dl in &snap.held_dir_leases {
                let _ = other.lookup(dl.root_dir, "settle_probe");
            }
            for _ in 0..16 {
                let outcomes = mount.poll_and_handle_recalls(true).unwrap();
                if outcomes.is_empty() && mount.debug_recall_state_counts() == (0, 0, 0, 0, 0) {
                    break;
                }
            }
            snap = mount.export_mount_state();
        }
        let holds_nothing = snap.held_file_leases.is_empty()
            && snap.held_dir_leases.is_empty()
            && mount.session().held_leases().is_empty()
            && mount.session().pending_unacked_seqs().is_empty()
            && mount.debug_recall_state_counts() == (0, 0, 0, 0, 0)
            && mount.debug_possible_orphan_count() == 0;
        if holds_nothing {
            assert!(
                !mount.may_hold_any_lease(),
                "seed {seed:#x} {label}: may_hold_any_lease() true despite holding nothing"
            );
            let polls_before = srv.count_poll_recalls_for_job(job);
            assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
            assert_eq!(
                srv.count_poll_recalls_for_job(job),
                polls_before,
                "seed {seed:#x} {label}: mount holding nothing sent PollRecalls on second settle pass"
            );
        }
    }
}

pub(crate) struct ReopenGateState {
    /// Number of non-OpenSession requests to hold until `fail_gate_target` arrive, then fail all.
    pub(crate) fail_gate_target: usize,
    pub(crate) fail_gate_arrived: usize,
    /// If true, pause the next `OpenSession` AFTER server execution until `release_open` is set.
    pub(crate) pause_next_open: bool,
    pub(crate) open_paused_count: usize,
    pub(crate) release_open: bool,
    pub(crate) open_calls: usize,
    pub(crate) open_in_flight: usize,
    pub(crate) open_max_concurrent: usize,
}

pub(crate) struct ReopenGateTransport {
    pub(crate) srv: Arc<MockVolumeServer>,
    pub(crate) state: Mutex<ReopenGateState>,
    pub(crate) cv: std::sync::Condvar,
}

impl ReopenGateTransport {
    pub(crate) fn new(srv: Arc<MockVolumeServer>) -> Arc<Self> {
        Arc::new(Self {
            srv,
            state: Mutex::new(ReopenGateState {
                fail_gate_target: 0,
                fail_gate_arrived: 0,
                pause_next_open: false,
                open_paused_count: 0,
                release_open: false,
                open_calls: 0,
                open_in_flight: 0,
                open_max_concurrent: 0,
            }),
            cv: std::sync::Condvar::new(),
        })
    }

    pub(crate) fn wait_cond(
        &self,
        timeout: Duration,
        label: &str,
        mut pred: impl FnMut(&ReopenGateState) -> bool,
    ) {
        let deadline = Instant::now() + timeout;
        let mut st = self.state.lock().unwrap();
        while !pred(&st) {
            let now = Instant::now();
            assert!(now < deadline, "timed out waiting for {label}");
            let (guard, _) = self.cv.wait_timeout(st, deadline - now).unwrap();
            st = guard;
        }
    }
}

impl VolumeTransport for ReopenGateTransport {
    fn send_request(
        &self,
        env: VolumeRequestEnvelope,
    ) -> Result<VolumeResponse, VolumeClientError> {
        if matches!(env.request, VolumeRequest::OpenSession { .. }) {
            let should_pause = {
                let mut st = self.state.lock().unwrap();
                st.open_calls += 1;
                st.open_in_flight += 1;
                if st.open_in_flight > st.open_max_concurrent {
                    st.open_max_concurrent = st.open_in_flight;
                }
                let p = st.pause_next_open;
                if p {
                    st.pause_next_open = false;
                }
                self.cv.notify_all();
                p
            };

            let res = self.srv.handle_envelope(env);

            if should_pause {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut st = self.state.lock().unwrap();
                st.open_paused_count += 1;
                self.cv.notify_all();
                while !st.release_open {
                    let now = Instant::now();
                    if now >= deadline {
                        st.open_in_flight -= 1;
                        self.cv.notify_all();
                        panic!("timed out waiting for test to release paused OpenSession");
                    }
                    let (guard, _) = self.cv.wait_timeout(st, deadline - now).unwrap();
                    st = guard;
                }
                st.open_in_flight -= 1;
                self.cv.notify_all();
            } else {
                let mut st = self.state.lock().unwrap();
                st.open_in_flight -= 1;
                self.cv.notify_all();
            }
            return res;
        }

        // Non-OpenSession request: coordinate simultaneous disconnect failure if armed.
        let fail_now = {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut st = self.state.lock().unwrap();
            if st.fail_gate_target > 0 && st.fail_gate_arrived < st.fail_gate_target {
                st.fail_gate_arrived += 1;
                self.cv.notify_all();
                while st.fail_gate_arrived < st.fail_gate_target {
                    let now = Instant::now();
                    assert!(
                        now < deadline,
                        "timed out waiting for peer thread at fail_gate"
                    );
                    let (guard, _) = self.cv.wait_timeout(st, deadline - now).unwrap();
                    st = guard;
                }
                true
            } else {
                false
            }
        };
        if fail_now {
            return Err(VolumeClientError::Disconnected(
                "synchronized disconnect on old session".into(),
            ));
        }

        self.srv.handle_envelope(env)
    }
}

pub(crate) fn join_with_timeout<T: Send + 'static>(
    handle: thread::JoinHandle<T>,
    timeout: Duration,
    label: &str,
) -> T {
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() {
        assert!(Instant::now() < deadline, "timed out joining {label}");
        thread::sleep(Duration::from_millis(2));
    }
    handle.join().unwrap_or_else(|_| panic!("{label} panicked"))
}

// ---------------------------------------------------------------------------
// Exit sync_mount() with deferred / waiting / transport-pushed recalls (#1723)
// ---------------------------------------------------------------------------

pub(crate) const SYNC_RECALL_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) struct SyncTestLatch {
    pub(crate) ready: Mutex<bool>,
    pub(crate) cv: std::sync::Condvar,
}

impl SyncTestLatch {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            ready: Mutex::new(false),
            cv: std::sync::Condvar::new(),
        })
    }

    pub(crate) fn signal(&self) {
        let mut ready = self.ready.lock().unwrap_or_else(|e| e.into_inner());
        *ready = true;
        self.cv.notify_all();
    }

    pub(crate) fn wait(&self, what: &str) {
        let deadline = std::time::Instant::now() + SYNC_RECALL_WAIT_TIMEOUT;
        let mut ready = self.ready.lock().unwrap_or_else(|e| e.into_inner());
        while !*ready {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                panic!("timed out after {SYNC_RECALL_WAIT_TIMEOUT:?} waiting for {what}");
            }
            let (guard, res) = self
                .cv
                .wait_timeout(ready, remaining)
                .unwrap_or_else(|e| e.into_inner());
            ready = guard;
            if res.timed_out() && !*ready {
                panic!("timed out after {SYNC_RECALL_WAIT_TIMEOUT:?} waiting for {what}");
            }
        }
    }
}

pub(crate) struct SignalOnDrop(pub(crate) Arc<SyncTestLatch>);

impl Drop for SignalOnDrop {
    fn drop(&mut self) {
        self.0.signal();
    }
}

/// Helper: open `inode` for `EXCLUSIVE_WRITE` on `mount_a` while a hook pauses after the server
/// grants the lease, contends from `mount_b` to queue `FileRecall`, and runs one
/// `poll_and_handle_recalls(true)` on another thread so the recall is deferred behind the
/// in-flight acquire and `File(inode)` stays in `waiting_recalls` once `open` returns.
pub(crate) fn open_with_deferred_file_recall(
    srv: &Arc<MockVolumeServer>,
    transport_a: &Arc<FaultHookTransport>,
    mount_a: &Arc<
        SharedVolumeMount<Arc<FaultHookTransport>, Arc<MockBlobStore>, Arc<MockBlobStore>>,
    >,
    mount_b: &Arc<SharedVolumeMount<Arc<MockVolumeServer>, Arc<MockBlobStore>, Arc<MockBlobStore>>>,
    job_a: JobId,
    inode: InodeId,
) -> (rvisor_warden_volume::OpenHandle, LeaseEpoch) {
    let entered = SyncTestLatch::new();
    let release = SyncTestLatch::new();
    let entered_hook = Arc::clone(&entered);
    let release_hook = Arc::clone(&release);
    let mount_b_hook = Arc::clone(mount_b);

    transport_a.state.lock().unwrap().on_after_acquire_file = Some(Box::new(move |_epoch| {
        assert_eq!(
            mount_b_hook.open(inode, OpenFlags::EXCLUSIVE_WRITE),
            Err(VolumeClientError::LeasePendingRecall {
                inode,
                holder_job_id: job_a,
            })
        );
        entered_hook.signal();
        release_hook.wait("poll thread to defer FileRecall behind in-flight acquire");
    }));

    let _release_guard = SignalOnDrop(Arc::clone(&release));
    let (res_tx, res_rx) = std::sync::mpsc::channel();
    let mount_a_open = Arc::clone(mount_a);
    let entered_abort = Arc::clone(&entered);
    let open_thread = thread::spawn(move || {
        let _entered_guard = SignalOnDrop(entered_abort);
        let res = mount_a_open.open(inode, OpenFlags::EXCLUSIVE_WRITE);
        let _ = res_tx.send(res);
    });

    entered.wait("mount_a.open to enter on_after_acquire_file hook");
    let poll_outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert!(
        poll_outcomes.is_empty(),
        "FileRecall during in-flight acquire must be deferred, got: {poll_outcomes:?}"
    );
    assert!(
        mount_a.debug_recall_state_counts().2 >= 1 && mount_a.debug_recall_state_counts().3 >= 1,
        "deferred FileRecall must populate waiting_recalls and deferred_recalls: {:?}",
        mount_a.debug_recall_state_counts()
    );

    release.signal();
    let open_res = res_rx
        .recv_timeout(SYNC_RECALL_WAIT_TIMEOUT)
        .expect("timed out waiting for mount_a.open thread result");
    open_thread.join().expect("mount_a.open thread panicked");
    let handle = open_res.expect("mount_a.open must succeed");
    let (mode, epoch) = mount_a
        .file_lease(inode)
        .expect("mount_a must hold newly acquired file lease");
    assert_eq!(mode, LeaseMode::Exclusive);
    assert_eq!(srv.file_lease_epoch(inode, job_a), Some(epoch));
    (handle, epoch)
}

// ---------------------------------------------------------------------------
// Issue #1790: truncate-only and write+truncate sequences under dir lease vs non-dir-lease
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug)]
pub(crate) enum DirFlushMode {
    FsyncDir,
    FsyncFile,
    SyncMount,
    DirRecall,
}

pub(crate) fn verify_second_mount_file(
    mount_b: &SharedVolumeMount<Arc<MockVolumeServer>, Arc<MockBlobStore>, Arc<MockBlobStore>>,
    inode: InodeId,
    expected: &[u8],
    context: &str,
) {
    let attr_b = mount_b
        .getattr(inode)
        .unwrap_or_else(|e| panic!("{context}: mount_b getattr failed: {e}"));
    assert_eq!(
        attr_b.size,
        expected.len() as u64,
        "{context}: mount_b saw wrong file size"
    );
    let hb = mount_b
        .open(inode, OpenFlags::READ_ONLY)
        .unwrap_or_else(|e| panic!("{context}: mount_b open failed: {e}"));
    let data = mount_b
        .read(hb, 0, expected.len().saturating_add(64))
        .unwrap_or_else(|e| panic!("{context}: mount_b read failed: {e}"));
    mount_b.close(hb).unwrap();
    assert_eq!(
        data,
        expected,
        "{context}: mount_b read unexpected bytes (len {} vs expected {})",
        data.len(),
        expected.len()
    );
}

// ---------------------------------------------------------------------------
// PR #1865 review regression tests (findings 1-5 and failed-batch retry coverage)
// ---------------------------------------------------------------------------

pub(crate) fn count_truncates_on(srv: &MockVolumeServer, target_inode: InodeId) -> usize {
    srv.rpc_log()
        .iter()
        .filter(
            |r| matches!(r.request, VolumeRequest::Truncate { inode, .. } if inode == target_inode),
        )
        .count()
}

#[derive(Copy, Clone, Debug)]
pub(crate) enum CleanupTrigger {
    SyncMount,
    FlushAllAndReleaseIdle,
    CloseWriteHandle,
    Unlock,
}

#[derive(Copy, Clone, Debug)]
pub(crate) enum RevalidatePath {
    Getattr,
    Lock,
    Open,
    Lookup,
}

#[derive(Copy, Clone, Debug)]
pub(crate) enum ConcurrentBatchOp {
    Truncate(u64),
    ExtendingWrite,
}

// ---------------------------------------------------------------------------
// PR #1865 second-review regression tests
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Review2RevokeSeq {
    /// Sequence A: directory lease is revoked while suspended / during `restore_resume`.
    WhileSuspended,
    /// Sequence B: directory lease is already revoked before `export_mount_state`.
    BeforeSnapshot,
}

pub(crate) fn assert_restore_resume_revoked_dir_lease_size_only(
    seq: Review2RevokeSeq,
    base_vol_id: u64,
) {
    let mut next_vol_id = base_vol_id;

    for keep_open in [false, true] {
        // 1. Single-file comparison: dirty-pages file vs size-only file through the exact
        //    same revoked-batch resume sequence.
        for size_only in [false, true] {
            let vol_id = next_vol_id;
            next_vol_id += 1;
            let srv = MockVolumeServer::new(vol_id);
            let blobs = MockBlobStore::new();
            let mount_a = SharedVolumeMount::mount(
                MountConfig::new(vol_id, JobId::new(1, 1), PlacementEpoch(1)),
                Arc::clone(&srv),
                Arc::clone(&blobs),
                Arc::clone(&blobs),
            )
            .unwrap();

            mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
            let name = if size_only {
                "lost_size_only.bin"
            } else {
                "lost_dirty_pages.bin"
            };
            let f = mount_a.create(ROOT_INODE, name, 0o644, 0, 0).unwrap();
            let ha = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
            if size_only {
                mount_a.truncate(f.inode, 4096).unwrap();
            } else {
                mount_a.write(ha, 0, &[0xABu8; 4096]).unwrap();
            }
            if !keep_open {
                mount_a.close(ha).unwrap();
            }

            if seq == Review2RevokeSeq::BeforeSnapshot {
                srv.force_revoke_dir_lease(ROOT_INODE);
                let pre_err = mount_a
                    .sync_mount()
                    .expect_err("sync_mount before snapshot must fail after dir lease loss");
                let pre_msg = pre_err.to_string();
                assert!(
                    pre_msg.contains("1 dirty inode(s) still unpublished")
                        && pre_msg.contains("1 batched dir op(s) discarded"),
                    "seq={seq:?} open={keep_open} size_only={size_only}: unexpected pre-snapshot sync error: {pre_msg}"
                );
                assert!(mount_a.has_unpublished_state(f.inode));
            }

            let snap = mount_a.export_mount_state();
            if seq == Review2RevokeSeq::BeforeSnapshot {
                assert!(snap.held_dir_leases.is_empty());
            } else {
                assert_eq!(snap.held_dir_leases.len(), 1);
            }
            assert!(
                snap.dirty_inodes
                    .iter()
                    .any(|d| d.inode == f.inode && d.dirty_extents.is_empty() == size_only),
                "seq={seq:?} open={keep_open} size_only={size_only}: unexpected snapshot dirty_inodes"
            );

            let encoded = snap.encode().unwrap();
            let decoded = VolumeMountSnapshot::decode(&encoded).unwrap();
            assert_eq!(decoded, snap);

            if seq == Review2RevokeSeq::WhileSuspended {
                srv.force_revoke_dir_lease(ROOT_INODE);
            }

            let (resumed, revoked) = SharedVolumeMount::restore_resume(
                &decoded,
                PlacementEpoch(2),
                Arc::clone(&srv),
                Arc::clone(&blobs),
                Arc::clone(&blobs),
            )
            .unwrap();
            if seq == Review2RevokeSeq::WhileSuspended {
                assert!(
                    revoked.iter().any(|r| matches!(
                        r,
                        HeldLease::Dir { dir_inode, .. } if *dir_inode == ROOT_INODE
                    )),
                    "seq={seq:?} open={keep_open} size_only={size_only}: expected revoked dir lease"
                );
            } else {
                assert!(revoked.is_empty());
                assert!(resumed.discarded_data_error().is_none());
            }

            let truncates_before = count_truncates_on(&srv, f.inode);

            assert!(
                resumed.has_unpublished_state(f.inode),
                "seq={seq:?} open={keep_open} size_only={size_only}: resumed mount must keep unpublished state"
            );

            let sync_err = resumed.sync_mount().expect_err(&format!(
                "seq={seq:?} open={keep_open} size_only={size_only}: sync_mount must fail"
            ));
            let sync_msg = sync_err.to_string();
            assert!(
                sync_msg.contains("1 dirty inode(s) still unpublished"),
                "seq={seq:?} open={keep_open} size_only={size_only}: expected 1 unpublished inode, got: {sync_msg}"
            );

            assert!(
                resumed.flush_all_and_release_idle().is_err(),
                "seq={seq:?} open={keep_open} size_only={size_only}: flush_all_and_release_idle must fail"
            );

            assert!(
                resumed.fsync_file(f.inode).is_err(),
                "seq={seq:?} open={keep_open} size_only={size_only}: fsync_file must fail"
            );

            if keep_open {
                assert!(
                    resumed.close(ha).is_err(),
                    "seq={seq:?} open={keep_open} size_only={size_only}: close must fail"
                );
            }

            assert!(
                resumed.has_unpublished_state(f.inode),
                "seq={seq:?} open={keep_open} size_only={size_only}: unpublished state must remain recorded"
            );
            if size_only {
                assert_eq!(
                    count_truncates_on(&srv, f.inode),
                    truncates_before,
                    "seq={seq:?} open={keep_open}: must never send Truncate for lost size-only file"
                );
            }
        }

        // 2. Both a size-only file and a dirty-pages file in the SAME revoked batch:
        //    after resume, both are reported as lost unpublished inodes.
        let vol_id = next_vol_id;
        next_vol_id += 1;
        let srv = MockVolumeServer::new(vol_id);
        let blobs = MockBlobStore::new();
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(vol_id, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let f_size = mount_a
            .create(ROOT_INODE, "same_batch_size_only.bin", 0o644, 0, 0)
            .unwrap();
        let h_size = mount_a
            .open(f_size.inode, OpenFlags::EXCLUSIVE_WRITE)
            .unwrap();
        mount_a.truncate(f_size.inode, 4096).unwrap();

        let f_dirty = mount_a
            .create(ROOT_INODE, "same_batch_dirty_pages.bin", 0o644, 0, 0)
            .unwrap();
        let h_dirty = mount_a
            .open(f_dirty.inode, OpenFlags::EXCLUSIVE_WRITE)
            .unwrap();
        mount_a.write(h_dirty, 0, &[0xCDu8; 4096]).unwrap();

        if !keep_open {
            mount_a.close(h_size).unwrap();
            mount_a.close(h_dirty).unwrap();
        }

        if seq == Review2RevokeSeq::BeforeSnapshot {
            srv.force_revoke_dir_lease(ROOT_INODE);
            let pre_err = mount_a
                .sync_mount()
                .expect_err("pre-snapshot sync_mount must fail for revoked 2-file batch");
            let pre_msg = pre_err.to_string();
            assert!(
                pre_msg.contains("2 dirty inode(s) still unpublished")
                    && pre_msg.contains("2 batched dir op(s) discarded"),
                "same-batch seq={seq:?} open={keep_open}: unexpected pre-snapshot error: {pre_msg}"
            );
        }

        let snap = mount_a.export_mount_state();
        let decoded = VolumeMountSnapshot::decode(&snap.encode().unwrap()).unwrap();
        if seq == Review2RevokeSeq::WhileSuspended {
            srv.force_revoke_dir_lease(ROOT_INODE);
        }

        let (resumed, _revoked) = SharedVolumeMount::restore_resume(
            &decoded,
            PlacementEpoch(2),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let truncates_before = count_truncates_on(&srv, f_size.inode);
        assert!(
            resumed.has_unpublished_state(f_size.inode),
            "same-batch seq={seq:?} open={keep_open}: size-only file must remain unpublished"
        );
        assert!(
            resumed.has_unpublished_state(f_dirty.inode),
            "same-batch seq={seq:?} open={keep_open}: dirty-pages file must remain unpublished"
        );

        let sync_err = resumed.sync_mount().expect_err(&format!(
            "same-batch seq={seq:?} open={keep_open}: sync_mount must fail"
        ));
        let sync_msg = sync_err.to_string();
        assert!(
            sync_msg.contains("2 dirty inode(s) still unpublished"),
            "same-batch seq={seq:?} open={keep_open}: expected 2 unpublished inodes, got: {sync_msg}"
        );
        assert!(resumed.flush_all_and_release_idle().is_err());
        assert!(
            resumed.fsync_file(f_size.inode).is_err(),
            "same-batch seq={seq:?} open={keep_open}: fsync_file(f_size) must fail"
        );
        assert!(
            resumed.fsync_file(f_dirty.inode).is_err(),
            "same-batch seq={seq:?} open={keep_open}: fsync_file(f_dirty) must fail"
        );
        if keep_open {
            assert!(
                resumed.close(h_size).is_err(),
                "same-batch seq={seq:?} open={keep_open}: close(h_size) must fail"
            );
            assert!(
                resumed.close(h_dirty).is_err(),
                "same-batch seq={seq:?} open={keep_open}: close(h_dirty) must fail"
            );
        }
        assert_eq!(count_truncates_on(&srv, f_size.inode), truncates_before);
    }
}
