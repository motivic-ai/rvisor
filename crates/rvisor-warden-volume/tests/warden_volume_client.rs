//! Comprehensive integration test suite for `rvisor-warden-volume` (M9 V2 + V3).

#![forbid(unsafe_code)]
//!
//! Covers:
//! - Uncontended exclusive-lease writes & local POSIX byte-range locks with ZERO service RPCs
//! - Strict publish-on-unlock without fsync under `VolumeFsyncMode::LocalOnly` (`B:F14.1`)
//! - Writable shared mapping gating for SQLite WAL safety (`B:F14.3`)
//! - Chunked recall with strictly decreasing `ReportRecallProgress` + `HandoverLocks` (`B:F16.3`)
//! - Stale-epoch rejection after partition & revocation preserving dirty data + base versions
//! - Directory lease batching (1,000 creates + nested subdirs, batch caps, age, fsync, recall)
//! - Deadlock-free concurrent opposed cross-directory renames (`B:F15.2`)
//! - `RingVolumeTransport` end-to-end over real `rvisor-ring::RingPair` (including recalls + demux)
//! - Session reconnect on relay restart / live-move epoch bump with exactly-once `seq` replay
//! - Clone vs Resume manifest snapshot restore (`A:F9.4`)
//! - Sparse holes, partial-extent read-modify-write, and truncation

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    BlobClass, BlobId, BlobTag, HashAlgorithm, JobId, LeaderTerm, PlacementEpoch,
};
use rvisor_ring::{RingConfig, RingPair, RingPairConfig};
use rvisor_warden_volume::{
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
struct MockBlobStore {
    blobs: Mutex<HashMap<BlobId, Vec<u8>>>,
    next_id: AtomicUsize,
    upload_calls: AtomicUsize,
    read_calls: AtomicUsize,
    sync_durable_calls: AtomicUsize,
}

impl MockBlobStore {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn upload_count(&self) -> usize {
        self.upload_calls.load(Ordering::Acquire)
    }

    fn read_count(&self) -> usize {
        self.read_calls.load(Ordering::Acquire)
    }

    fn sync_durable_count(&self) -> usize {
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
struct RecordedRpc {
    _session_id: SessionId,
    seq: u64,
    request: VolumeRequest,
}

#[derive(Clone, Debug)]
struct ServerInode {
    attr: InodeAttr,
    extents: BTreeMap<u64, Extent>,
    children: BTreeMap<String, InodeId>,
    locks: LocalLockTable,
}

#[derive(Clone, Debug)]
struct ServerFileLease {
    mode: LeaseMode,
    epoch: LeaseEpoch,
    recall_pending: bool,
}

#[derive(Clone, Debug)]
struct ServerDirLease {
    job_id: JobId,
    epoch: DirLeaseEpoch,
    ino_start: InodeId,
    ino_end: InodeId,
    nested_dirs: BTreeSet<InodeId>,
    recall_pending: bool,
}

#[derive(Clone, Debug)]
struct ServerSession {
    job_id: JobId,
    placement_epoch: PlacementEpoch,
    client_instance: u64,
    /// Per-session idempotency cache `seq -> VolumeResponse`, preserved across
    /// same-instance, same-epoch `OpenSession` reopens and bounded by
    /// `max_session_dedup_entries` (matching `rvisor-infra-volume/src/service.rs`).
    applied_seqs: BTreeMap<u64, VolumeResponse>,
}

struct MockVolumeState {
    volume_id: VolumeId,
    leader_term: LeaderTerm,
    next_session_id: SessionId,
    next_inode: InodeId,
    next_lease_epoch: LeaseEpoch,
    max_session_dedup_entries: usize,
    sessions: HashMap<SessionId, ServerSession>,
    active_job_epoch: HashMap<JobId, (PlacementEpoch, SessionId)>,
    inodes: HashMap<InodeId, ServerInode>,
    file_leases: HashMap<InodeId, HashMap<JobId, ServerFileLease>>,
    dir_leases: HashMap<InodeId, ServerDirLease>,
    dir_lease_owner_by_inode: HashMap<InodeId, InodeId>,
    recalls: HashMap<JobId, VecDeque<RecallNotice>>,
    rpc_log: Vec<RecordedRpc>,
    /// Fault injection: return `Disconnected` BEFORE applying the next `n` non-OpenSession RPCs.
    disconnect_before_apply: usize,
    /// Fault injection: apply the next non-OpenSession RPC, cache its seq reply, THEN return
    /// `Disconnected` (simulates relay crash right after commit before client receives ack!).
    disconnect_after_apply: usize,
    /// Optional delay inside `Rename` and `PublishDirBatch` to stress concurrent interleaving.
    rename_delay: Option<Duration>,
    /// Optional cap on extents returned per `Getattr` / `LeaseGranted` / `GetExtents` page.
    max_extents_per_page: Option<usize>,
    /// Optional queued fault/override responses for `GetExtents`.
    get_extents_overrides: VecDeque<Result<VolumeResponse, VolumeClientError>>,
    /// When true, `Lock` replies set `extent_versions_truncated = true` with empty `extent_versions`.
    force_lock_extent_versions_truncated: bool,
}

impl MockVolumeState {
    fn new(volume_id: VolumeId) -> Self {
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

    fn slice_extent_page(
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

    fn extent_version_at(extents: &BTreeMap<u64, Extent>, offset: u64) -> u64 {
        extents
            .range(..=offset)
            .next_back()
            .filter(|(_, e)| offset < e.file_offset + e.len)
            .map(|(_, e)| e.version)
            .unwrap_or(0)
    }

    fn extent_versions_list(extents: &BTreeMap<u64, Extent>) -> Vec<(u64, u64)> {
        extents
            .values()
            .map(|e| (e.file_offset, e.version))
            .collect()
    }

    fn slice_backing(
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

    fn apply_extent_delta(extents: &mut BTreeMap<u64, Extent>, delta: ExtentDelta) -> (u64, u64) {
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

    fn remove_dir_lease(&mut self, dir_inode: InodeId) {
        if let Some(dl) = self.dir_leases.remove(&dir_inode) {
            self.dir_lease_owner_by_inode.remove(&dir_inode);
            for nested in dl.nested_dirs {
                self.dir_lease_owner_by_inode.remove(&nested);
            }
        }
    }

    fn conflicting_dir_lease(&self, dir_inode: InodeId, caller: JobId) -> Option<(InodeId, JobId)> {
        let &root_dir = self.dir_lease_owner_by_inode.get(&dir_inode)?;
        let dl = self.dir_leases.get(&root_dir)?;
        if dl.job_id != caller {
            Some((root_dir, dl.job_id))
        } else {
            None
        }
    }

    fn issue_dir_recall(&mut self, root_dir: InodeId, reason: RecallReason) {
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

struct MockVolumeServer {
    state: Mutex<MockVolumeState>,
    rpc_count: AtomicUsize,
    max_frame_len: AtomicUsize,
}

impl MockVolumeServer {
    fn new(volume_id: VolumeId) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(MockVolumeState::new(volume_id)),
            rpc_count: AtomicUsize::new(0),
            max_frame_len: AtomicUsize::new(rvisor_warden_volume::transport::MAX_RELAY_FRAME_LEN),
        })
    }

    fn set_max_frame_len(&self, limit: usize) {
        self.max_frame_len.store(limit, Ordering::Release);
    }

    fn rpc_count(&self) -> usize {
        self.rpc_count.load(Ordering::Acquire)
    }

    fn rpc_log(&self) -> Vec<RecordedRpc> {
        self.state.lock().unwrap().rpc_log.clone()
    }

    fn set_disconnect_before_apply(&self, n: usize) {
        self.state.lock().unwrap().disconnect_before_apply = n;
    }

    fn set_disconnect_after_apply(&self, n: usize) {
        self.state.lock().unwrap().disconnect_after_apply = n;
    }

    fn set_max_session_dedup_entries(&self, max_entries: usize) {
        let mut st = self.state.lock().unwrap();
        st.max_session_dedup_entries = max_entries;
        for sess in st.sessions.values_mut() {
            while sess.applied_seqs.len() > max_entries {
                sess.applied_seqs.pop_first();
            }
        }
    }

    fn set_rename_delay(&self, delay: Option<Duration>) {
        self.state.lock().unwrap().rename_delay = delay;
    }

    fn bump_leader_term(&self) {
        let mut st = self.state.lock().unwrap();
        st.leader_term = LeaderTerm(st.leader_term.0 + 1);
    }

    fn active_session_id(&self, job_id: JobId) -> Option<SessionId> {
        self.state
            .lock()
            .unwrap()
            .active_job_epoch
            .get(&job_id)
            .map(|&(_, sid)| sid)
    }

    fn force_revoke_file_lease(&self, inode: InodeId, job_id: JobId) {
        let mut st = self.state.lock().unwrap();
        if let Some(m) = st.file_leases.get_mut(&inode) {
            m.remove(&job_id);
        }
    }

    fn force_revoke_dir_lease(&self, dir_inode: InodeId) {
        self.state.lock().unwrap().remove_dir_lease(dir_inode);
    }

    fn dir_lease_owner(&self, dir_inode: InodeId) -> Option<InodeId> {
        self.state
            .lock()
            .unwrap()
            .dir_lease_owner_by_inode
            .get(&dir_inode)
            .copied()
    }

    fn file_lease_epoch(&self, inode: InodeId, job_id: JobId) -> Option<LeaseEpoch> {
        self.state
            .lock()
            .unwrap()
            .file_leases
            .get(&inode)
            .and_then(|m| m.get(&job_id))
            .map(|l| l.epoch)
    }

    fn dir_lease_epoch(&self, dir_inode: InodeId, job_id: JobId) -> Option<DirLeaseEpoch> {
        self.state
            .lock()
            .unwrap()
            .dir_leases
            .get(&dir_inode)
            .filter(|dl| dl.job_id == job_id)
            .map(|dl| dl.epoch)
    }

    fn lookup_child(&self, parent: InodeId, name: &str) -> Option<InodeId> {
        self.state
            .lock()
            .unwrap()
            .inodes
            .get(&parent)
            .and_then(|p| p.children.get(name).copied())
    }

    fn has_file_lease(&self, inode: InodeId, job_id: JobId) -> bool {
        self.state
            .lock()
            .unwrap()
            .file_leases
            .get(&inode)
            .is_some_and(|m| m.contains_key(&job_id))
    }

    fn has_dir_lease(&self, dir_inode: InodeId, job_id: JobId) -> bool {
        self.state
            .lock()
            .unwrap()
            .dir_leases
            .get(&dir_inode)
            .is_some_and(|dl| dl.job_id == job_id)
    }

    fn all_file_leases_for_job(&self, job_id: JobId) -> BTreeMap<InodeId, (LeaseMode, LeaseEpoch)> {
        let st = self.state.lock().unwrap();
        let mut out = BTreeMap::new();
        for (&inode, holders) in &st.file_leases {
            if let Some(l) = holders.get(&job_id) {
                out.insert(inode, (l.mode, l.epoch));
            }
        }
        out
    }

    fn all_dir_leases_for_job(&self, job_id: JobId) -> BTreeMap<InodeId, DirLeaseEpoch> {
        let st = self.state.lock().unwrap();
        let mut out = BTreeMap::new();
        for (&dir_inode, dl) in &st.dir_leases {
            if dl.job_id == job_id {
                out.insert(dir_inode, dl.epoch);
            }
        }
        out
    }

    fn count_poll_recalls_for_job(&self, job_id: JobId) -> usize {
        self.state
            .lock()
            .unwrap()
            .rpc_log
            .iter()
            .filter(|r| matches!(r.request, VolumeRequest::PollRecalls { job_id: j, .. } if j == job_id))
            .count()
    }

    fn queue_recall(&self, job_id: JobId, notice: RecallNotice) {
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

    fn server_locks(&self, inode: InodeId) -> Vec<ByteRangeLock> {
        self.state
            .lock()
            .unwrap()
            .inodes
            .get(&inode)
            .map(|n| n.locks.export_locks())
            .unwrap_or_default()
    }

    fn handle_envelope(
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

    fn dispatch_locked(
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

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn exclusive_lease_writes_and_local_locks_zero_rpcs() {
    let srv = MockVolumeServer::new(1);
    let blobs = MockBlobStore::new();

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(1, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(1, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let attr = mount_a
        .create(ROOT_INODE, "sqlite.db", 0o644, 0, 0)
        .unwrap();
    let h_a = mount_a.open(attr.inode, OpenFlags::READ_WRITE).unwrap();
    assert_eq!(
        mount_a.file_lease(attr.inode).map(|(m, _)| m),
        Some(LeaseMode::Exclusive)
    );

    // Baseline RPC count right after acquiring the Exclusive lease.
    let rpcs_before = srv.rpc_count();

    // Perform multiple writes + local POSIX byte-range lock/conflict/unlock transactions:
    // MUST execute with ZERO service RPCs!
    assert_eq!(
        mount_a
            .lock(attr.inode, 101, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );
    assert_eq!(
        mount_a
            .lock(attr.inode, 202, LockKind::Shared, 0, 4096)
            .unwrap(),
        LockResult::Contended
    );
    let payload_a = vec![0xABu8; 6000];
    assert_eq!(mount_a.write(h_a, 0, &payload_a).unwrap(), 6000);
    assert_eq!(mount_a.read(h_a, 0, 6000).unwrap(), payload_a);

    // Unlock locally, re-lock with a second local process owner, overwrite a sub-range.
    mount_a.unlock(attr.inode, 101, 0, 4096).unwrap();
    assert_eq!(
        mount_a
            .lock(attr.inode, 202, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );
    assert_eq!(mount_a.write(h_a, 100, b"patched").unwrap(), 7);
    mount_a.unlock(attr.inode, 202, 0, 4096).unwrap();

    // ASSERT ZERO SERVICE RPCs DURING ALL WRITES, READS, LOCKS, AND UNLOCKS!
    assert_eq!(
        srv.rpc_count(),
        rpcs_before,
        "expected ZERO service RPCs while holding Exclusive lease"
    );

    // Close publishes dirty extents and releases the lease cleanly.
    mount_a.close(h_a).unwrap();
    assert!(mount_a.file_lease(attr.inode).is_none());
    assert_eq!(mount_a.dirty_bytes(attr.inode), 0);

    // Mount B opens and reads exact published bytes.
    let h_b = mount_b.open(attr.inode, OpenFlags::READ_ONLY).unwrap();
    let read_b = mount_b.read(h_b, 0, 6000).unwrap();
    let mut expected = payload_a;
    expected[100..107].copy_from_slice(b"patched");
    assert_eq!(read_b, expected);
    mount_b.close(h_b).unwrap();
}

#[test]
fn unlock_publishes_without_fsync_under_local_only_f14_1() {
    let srv = MockVolumeServer::new(2);
    let blobs = MockBlobStore::new();

    // Both sandboxes use LocalOnly fsync mode (simulating PRAGMA synchronous = OFF).
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(2, JobId::new(0, 10), PlacementEpoch(1))
            .with_fsync_mode(VolumeFsyncMode::LocalOnly),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(2, JobId::new(0, 20), PlacementEpoch(1))
            .with_fsync_mode(VolumeFsyncMode::LocalOnly),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let attr = mount_a
        .create(ROOT_INODE, "shared.db", 0o644, 0, 0)
        .unwrap();
    let h_a = mount_a.open(attr.inode, OpenFlags::SHARED_WRITE).unwrap();
    let h_b = mount_b.open(attr.inode, OpenFlags::SHARED_WRITE).unwrap();
    assert_eq!(
        mount_a.file_lease(attr.inode).map(|(m, _)| m),
        Some(LeaseMode::SharedWrite)
    );

    // Sandbox A acquires exclusive byte-range lock, writes dirty bytes, calls fsync (LocalOnly:
    // does NOT publish remotely!), then calls unlock.
    assert_eq!(
        mount_a
            .lock(attr.inode, 1, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );
    mount_a.write(h_a, 0, b"sqlite-commit-v1").unwrap();
    mount_a.fsync(h_a).unwrap();
    assert_eq!(
        blobs.upload_count(),
        0,
        "LocalOnly fsync must not force remote upload"
    );
    assert_eq!(
        blobs.sync_durable_count(),
        0,
        "LocalOnly fsync must not force remote sync_durable"
    );
    assert!(mount_a.dirty_bytes(attr.inode) > 0);

    let log_len_before_unlock = srv.rpc_log().len();
    mount_a.unlock(attr.inode, 1, 0, 4096).unwrap();

    // Verify Publish RPC arrived STRICTLY BEFORE Lock(Unlock) on the service!
    let log = srv.rpc_log();
    let unlock_slice = &log[log_len_before_unlock..];
    let publish_idx = unlock_slice
        .iter()
        .position(
            |r| matches!(r.request, VolumeRequest::Publish { inode, .. } if inode == attr.inode),
        )
        .expect("Publish RPC must occur on unlock even under LocalOnly");
    let unlock_idx = unlock_slice
        .iter()
        .position(|r| {
            matches!(
                r.request,
                VolumeRequest::Lock {
                    inode,
                    kind: LockKind::Unlock,
                    ..
                } if inode == attr.inode
            )
        })
        .expect("Lock(Unlock) RPC must follow Publish");
    assert!(
        publish_idx < unlock_idx,
        "Publish (idx {publish_idx}) must precede Unlock (idx {unlock_idx})"
    );
    assert_eq!(mount_a.dirty_bytes(attr.inode), 0);

    // Sandbox B acquires lock (revalidates!) and reads exact bytes committed by Sandbox A.
    assert_eq!(
        mount_b
            .lock(attr.inode, 2, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );
    assert_eq!(mount_b.read(h_b, 0, 64).unwrap(), b"sqlite-commit-v1");

    // Sandbox B writes transaction v2 WITHOUT calling fsync at all, then unlocks.
    mount_b.write(h_b, 0, b"sqlite-commit-v2-extended").unwrap();
    mount_b.unlock(attr.inode, 2, 0, 4096).unwrap();

    // Sandbox A re-locks and immediately reads v2!
    assert_eq!(
        mount_a
            .lock(attr.inode, 1, LockKind::Shared, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );
    assert_eq!(
        mount_a.read(h_a, 0, 64).unwrap(),
        b"sqlite-commit-v2-extended"
    );
    mount_a.unlock(attr.inode, 1, 0, 4096).unwrap();
    mount_a.close(h_a).unwrap();
    mount_b.close(h_b).unwrap();
}

#[test]
fn writable_shared_mmap_gate_sqlite_wal_safety_f14_3() {
    let srv = MockVolumeServer::new(3);
    let blobs = MockBlobStore::new();

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(3, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(3, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let attr = mount_a.create(ROOT_INODE, "wal.shm", 0o644, 0, 0).unwrap();

    // 1. No lease -> refused loudly!
    assert_eq!(
        mount_a.mmap_shared_writable(attr.inode),
        Err(VolumeClientError::SharedMmapRefused)
    );

    // 2. SharedWrite lease -> refused loudly!
    let h_sw = mount_a.open(attr.inode, OpenFlags::SHARED_WRITE).unwrap();
    assert_eq!(
        mount_a.mmap_shared_writable(attr.inode),
        Err(VolumeClientError::SharedMmapRefused)
    );
    mount_a.close(h_sw).unwrap();

    // 3. Exclusive lease -> allowed!
    let h_ex = mount_a
        .open(attr.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, ex_epoch) = mount_a.file_lease(attr.inode).unwrap();
    assert_eq!(mount_a.mmap_shared_writable(attr.inode), Ok(()));
    assert!(mount_a.has_writable_shared_mmap(attr.inode));

    // msync publishes immediately while mapping remains open.
    mount_a.write(h_ex, 0, b"wal-frame-1").unwrap();
    mount_a.msync(attr.inode).unwrap();
    assert_eq!(mount_a.dirty_bytes(attr.inode), 0);

    // Write more dirty data, then recall Exclusive lease under default RevokeAfterPublish:
    // publishes dirty data, revokes shared mapping cleanly, releases lease.
    mount_a.write(h_ex, 0, b"wal-frame-2").unwrap();
    let outcome = mount_a.handle_file_recall(attr.inode, ex_epoch).unwrap();
    assert!(matches!(
        outcome,
        FileRecallOutcome::Released {
            shared_mmap_revoked: true,
            ..
        }
    ));
    assert!(!mount_a.has_writable_shared_mmap(attr.inode));
    assert!(mount_a.was_shared_mmap_revoked(attr.inode));
    assert_eq!(
        mount_a.mmap_shared_writable(attr.inode),
        Err(VolumeClientError::SharedMmapRefused)
    );

    // Mount B reads published wal-frame-2.
    let h_b = mount_b.open(attr.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(h_b, 0, 64).unwrap(), b"wal-frame-2");
    mount_b.close(h_b).unwrap();
    mount_a.close(h_ex).unwrap();

    // 4. RefuseDowngrade policy: refuses recall while writable shared mapping is active.
    let mount_strict = SharedVolumeMount::mount(
        MountConfig::new(3, JobId::new(0, 3), PlacementEpoch(1))
            .with_shared_mmap_recall_policy(SharedMmapRecallPolicy::RefuseDowngrade),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let h_s = mount_strict
        .open(attr.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, s_epoch) = mount_strict.file_lease(attr.inode).unwrap();
    mount_strict.mmap_shared_writable(attr.inode).unwrap();
    mount_strict.write(h_s, 0, b"wal-frame-3").unwrap();
    assert_eq!(
        mount_strict.handle_file_recall(attr.inode, s_epoch),
        Err(VolumeClientError::SharedMmapRefused)
    );
    // Dirty data was still published before refusing downgrade, and munmap_shared cleans up.
    assert_eq!(mount_strict.dirty_bytes(attr.inode), 0);
    mount_strict.munmap_shared(attr.inode).unwrap();
    assert!(!mount_strict.has_writable_shared_mmap(attr.inode));
    mount_strict.close(h_s).unwrap();
}

#[test]
fn recall_large_dirty_set_progress_heartbeats_and_lock_handover_f16_3() {
    let srv = MockVolumeServer::new(4);
    let blobs = MockBlobStore::new();

    let chunk_bytes = 16 * 1024; // 16 KiB chunks
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(4, JobId::new(0, 1), PlacementEpoch(1))
            .with_recall_chunk_bytes(chunk_bytes),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(4, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let attr = mount_a.create(ROOT_INODE, "big.bin", 0o644, 0, 0).unwrap();
    let h_a = mount_a
        .open(attr.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, epoch) = mount_a.file_lease(attr.inode).unwrap();

    let rpcs_before = srv.rpc_count();

    // Write 128 KiB (32 pages -> 8 chunks of 16 KiB) + acquire 2 local locks: ZERO RPCs!
    let total_len = 128 * 1024usize;
    let payload: Vec<u8> = (0..total_len).map(|i| ((i * 31) & 0xFF) as u8).collect();
    mount_a.write(h_a, 0, &payload).unwrap();
    assert_eq!(
        mount_a
            .lock(attr.inode, 11, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );
    assert_eq!(
        mount_a
            .lock(attr.inode, 22, LockKind::Shared, 8192, 0)
            .unwrap(),
        LockResult::Acquired
    );
    assert_eq!(srv.rpc_count(), rpcs_before);

    // Queue recall from server and process via `poll_and_handle_recalls(true)`.
    srv.queue_recall(
        JobId::new(0, 1),
        RecallNotice::FileRecall {
            volume_id: 4,
            inode: attr.inode,
            epoch,
            reason: RecallReason::ExclusiveConflict,
        },
    );
    let log_start = srv.rpc_log().len();
    let outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes,
        vec![RecallOutcome::File(FileRecallOutcome::Released {
            inode: attr.inode,
            epoch,
            chunks_published: 8,
            bytes_published: total_len as u64,
            progress_reports_sent: 8,
            locks_handed_over: 2,
            shared_mmap_revoked: false,
        })]
    );

    // Verify ReportRecallProgress heartbeats had strictly decreasing `bytes_remaining` -> 0.
    let log = srv.rpc_log();
    let slice = &log[log_start..];
    let progress_values: Vec<u64> = slice
        .iter()
        .filter_map(|r| match r.request {
            VolumeRequest::ReportRecallProgress {
                inode,
                epoch: ep,
                bytes_remaining,
            } if inode == attr.inode && ep == epoch => Some(bytes_remaining),
            _ => None,
        })
        .collect();
    assert_eq!(
        progress_values,
        vec![
            112 * 1024,
            96 * 1024,
            80 * 1024,
            64 * 1024,
            48 * 1024,
            32 * 1024,
            16 * 1024,
            0,
        ]
    );
    for pair in progress_values.windows(2) {
        assert!(
            pair[0] > pair[1],
            "bytes_remaining must strictly decrease: {progress_values:?}"
        );
    }

    // Verify HandoverLocks occurred strictly before ReleaseLease.
    let handover_idx = slice
        .iter()
        .position(|r| matches!(r.request, VolumeRequest::HandoverLocks { .. }))
        .expect("HandoverLocks must be sent on recall");
    let release_idx = slice
        .iter()
        .position(|r| matches!(r.request, VolumeRequest::ReleaseLease { .. }))
        .expect("ReleaseLease must follow HandoverLocks");
    assert!(handover_idx < release_idx);

    // Verify handed-over locks are live on the service and Mount A seamlessly uses service RPCs now!
    assert!(mount_a.local_locks(attr.inode).is_empty());
    assert_eq!(srv.server_locks(attr.inode).len(), 2);
    assert_eq!(
        mount_b
            .lock(attr.inode, 99, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Contended
    );
    mount_a.unlock(attr.inode, 11, 0, 4096).unwrap();
    assert_eq!(
        mount_b
            .lock(attr.inode, 99, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );

    // Mount B reads all 128 KiB intact!
    let h_b = mount_b.open(attr.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(h_b, 0, total_len).unwrap(), payload);
    mount_b.unlock(attr.inode, 99, 0, 4096).unwrap();
    mount_b.close(h_b).unwrap();
    mount_a.close(h_a).unwrap();
}

#[test]
fn stale_lease_epoch_on_recall_preserves_dirty_data_and_base_versions() {
    let srv = MockVolumeServer::new(5);
    let blobs = MockBlobStore::new();

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(5, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(5, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Seed file at version 1.
    let attr = mount_a.create(ROOT_INODE, "doc.txt", 0o644, 0, 0).unwrap();
    let h0 = mount_a
        .open(attr.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(h0, 0, b"initial-v1").unwrap();
    mount_a.close(h0).unwrap();

    // Mount A opens exclusively and writes dirty data based on version 1.
    let h_a = mount_a
        .open(attr.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, epoch_a) = mount_a.file_lease(attr.inode).unwrap();
    mount_a.write(h_a, 0, b"partitioned-write-from-a").unwrap();

    // Simulate partition: server revokes Mount A's lease and lets Mount B write version 2!
    srv.force_revoke_file_lease(attr.inode, JobId::new(0, 1));
    let h_b = mount_b
        .open(attr.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_b.write(h_b, 0, b"authoritative-v2-from-b").unwrap();
    mount_b.close(h_b).unwrap();

    // Mount A tries to handle recall -> server rejects Publish with StaleLeaseEpoch!
    let outcome = mount_a.handle_file_recall(attr.inode, epoch_a).unwrap();
    assert!(outcome.is_revoked());
    assert_eq!(
        outcome,
        FileRecallOutcome::RevokedPreservedDirty {
            inode: attr.inode,
            epoch: epoch_a,
            preserved_dirty_bytes: 24,
            preserved_dirty_pages: 1,
        }
    );
    assert!(mount_a.is_lease_revoked(attr.inode));
    assert!(mount_a.file_lease(attr.inode).is_none());
    assert_eq!(mount_a.dirty_bytes(attr.inode), 24);
    assert_eq!(
        mount_a.read(h_a, 0, 64).unwrap(),
        b"partitioned-write-from-a"
    );

    // Subsequent publish attempt MUST NOT clobber Mount B's v2 — fails with ExtentVersionConflict!
    let err = mount_a.publish_dirty(attr.inode).unwrap_err();
    assert!(
        matches!(
            err,
            VolumeClientError::ExtentVersionConflict {
                inode,
                file_offset: 0,
                expected: 1,
                actual: 2,
            } if inode == attr.inode
        ),
        "expected ExtentVersionConflict(1 vs 2), got {err:?}"
    );

    // Mount B's data on the service remains completely intact!
    let h_b2 = mount_b.open(attr.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(
        mount_b.read(h_b2, 0, 64).unwrap(),
        b"authoritative-v2-from-b"
    );
    mount_b.close(h_b2).unwrap();
}

#[test]
fn dir_lease_1000_creates_nested_subdirs_batch_cap_fsync_and_recall_v3() {
    let srv = MockVolumeServer::new(6);
    let blobs = MockBlobStore::new();

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(6, JobId::new(0, 1), PlacementEpoch(1)).with_dir_lease_config(
            DirLeaseConfig {
                reserved_ino_count: 2048,
                max_batch_ops: 256,
                max_batch_age: Duration::from_secs(10),
            },
        ),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(6, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount_b.create(ROOT_INODE, "existing", 0o644, 0, 0).unwrap();

    // Acquire directory lease on ROOT_INODE.
    let dir_epoch = mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    assert_eq!(mount_a.dir_lease(ROOT_INODE), Some(dir_epoch));

    assert!(matches!(
        mount_a.symlink(ROOT_INODE, "existing", b"elsewhere", 0o777, 0, 0),
        Err(VolumeClientError::AlreadyExists(_))
    ));
    assert_eq!(mount_a.pending_dir_ops(ROOT_INODE), 0);

    let log_start = srv.rpc_log().len();

    // Create 10 nested subdirectories + 1,000 files across them (1,010 namespace creates total),
    // writing data into the first 50 files locally before closing!
    let mut subdirs = Vec::new();
    for d in 0..10 {
        let sub = mount_a
            .mkdir(ROOT_INODE, &format!("pkg_{d}"), 0o755, 0, 0)
            .unwrap();
        subdirs.push(sub.inode);
        // Nested dir automatically inherits the root dir lease (`B:F15.2`).
        assert_eq!(mount_a.dir_lease(sub.inode), Some(dir_epoch));
    }

    let mut created_files = Vec::new();
    for i in 0..1000usize {
        let parent = subdirs[i % subdirs.len()];
        let f = mount_a
            .create(parent, &format!("mod_{i}.rs"), 0o644, 0, 0)
            .unwrap();
        if i < 50 {
            let h = mount_a.open(f.inode, OpenFlags::READ_WRITE).unwrap();
            let text = format!("// file {i}");
            mount_a.write(h, 0, text.as_bytes()).unwrap();
            mount_a.close(h).unwrap();
        }
        created_files.push((parent, f.inode, format!("mod_{i}.rs")));
    }

    // Verify ZERO per-file Create / Mkdir / AcquireLease / Publish RPCs!
    // Only bounded PublishDirBatch RPCs (1010 / 256 = 3 full batches flushed, 242 pending).
    let log = srv.rpc_log();
    let delta_log = &log[log_start..];
    for r in delta_log {
        assert!(
            matches!(r.request, VolumeRequest::PublishDirBatch { .. }),
            "unexpected non-batch RPC under directory lease: {:?}",
            r.request
        );
    }
    assert_eq!(
        delta_log.len(),
        3,
        "expected exactly 3 bounded PublishDirBatch RPCs for 1,010 creates with max_batch_ops=256"
    );
    assert_eq!(mount_a.pending_dir_ops(ROOT_INODE), 1010 - 3 * 256);

    // Local lookup and readdir see unpublished nested files immediately with ZERO RPCs.
    let rpcs_before_local_lookup = srv.rpc_count();
    let (last_parent, last_ino, ref last_name) = created_files[999];
    assert_eq!(
        mount_a.lookup(last_parent, last_name).unwrap().inode,
        last_ino
    );
    assert_eq!(srv.rpc_count(), rpcs_before_local_lookup);

    // SQLite journal requirement (`B:F15.2`): fsync on a newly created unpublished file MUST
    // flush its creation batch immediately so Mount B can see and read it!
    let journal = mount_a
        .create(subdirs[0], "sqlite-journal", 0o644, 0, 0)
        .unwrap();
    let hj = mount_a.open(journal.inode, OpenFlags::READ_WRITE).unwrap();
    mount_a.write(hj, 0, b"rollback-journal-page").unwrap();
    mount_a.fsync(hj).unwrap();
    mount_a.close(hj).unwrap();

    // `sqlite-journal` is immediately committed on the service (while Mount A still holds the dir
    // lease, Mount B's Lookup sees DirLeasePendingRecall, and Mount B can read the flushed inode).
    assert_eq!(
        srv.lookup_child(subdirs[0], "sqlite-journal"),
        Some(journal.inode)
    );
    assert!(matches!(
        mount_b.lookup(subdirs[0], "sqlite-journal"),
        Err(VolumeClientError::DirLeasePendingRecall {
            dir_inode: ROOT_INODE,
            ..
        })
    ));
    let hjb = mount_b.open(journal.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(hjb, 0, 64).unwrap(), b"rollback-journal-page");
    mount_b.close(hjb).unwrap();

    // Create one more file, unlink locally, then trigger handle_dir_recall!
    let temp = mount_a
        .create(subdirs[1], "ephemeral.tmp", 0o644, 0, 0)
        .unwrap();
    mount_a.unlink(subdirs[1], "ephemeral.tmp", false).unwrap();
    let extra = mount_a
        .create(subdirs[2], "final.txt", 0o644, 0, 0)
        .unwrap();
    let _ = temp;

    let before = srv.rpc_count();
    for (name, target) in [
        ("launcher", b"mod_0.rs".as_slice()),
        ("dangling", b"../../x"),
    ] {
        mount_a
            .symlink(subdirs[0], name, target, 0o777, 0, 0)
            .unwrap();
        assert_eq!(
            mount_a
                .lookup(subdirs[0], name)
                .unwrap()
                .symlink_target
                .as_deref(),
            Some(target)
        );
    }
    assert_eq!(srv.rpc_count(), before);

    let recall_out = mount_a.handle_dir_recall(ROOT_INODE, dir_epoch).unwrap();
    assert_eq!(
        recall_out,
        DirRecallOutcome::Released {
            dir_inode: ROOT_INODE,
            epoch: dir_epoch,
            ops_flushed: 5,
        }
    );
    assert!(mount_a.dir_lease(ROOT_INODE).is_none());
    assert!(mount_a.dir_lease(subdirs[0]).is_none());

    for (name, target) in [
        ("launcher", b"mod_0.rs".as_slice()),
        ("dangling", b"../../x"),
    ] {
        let attr = mount_b.lookup(subdirs[0], name).unwrap();
        assert_eq!(attr.kind, FileKind::Symlink);
        assert_eq!(attr.symlink_target.as_deref(), Some(target));
    }

    // Mount B sees `sqlite-journal`, `final.txt`, sees `ephemeral.tmp` gone, and reads file #0!
    assert_eq!(
        mount_b.lookup(subdirs[0], "sqlite-journal").unwrap().inode,
        journal.inode
    );
    assert_eq!(
        mount_b.lookup(subdirs[2], "final.txt").unwrap().inode,
        extra.inode
    );
    assert!(matches!(
        mount_b.lookup(subdirs[1], "ephemeral.tmp"),
        Err(VolumeClientError::NotFound(_))
    ));
    let f0 = mount_b.lookup(subdirs[0], "mod_0.rs").unwrap();
    let hf0 = mount_b.open(f0.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(hf0, 0, 32).unwrap(), b"// file 0");
    mount_b.close(hf0).unwrap();
}

#[test]
fn long_symlink_batches_fit_pager_frames_and_survive_recall() {
    let server = MockVolumeServer::new(61);
    let blobs = MockBlobStore::new();
    let mount = SharedVolumeMount::mount(
        MountConfig::new(61, JobId::new(0, 1), PlacementEpoch(1)),
        server.clone(),
        blobs.clone(),
        blobs,
    )
    .unwrap();
    let epoch = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let dir = mount.mkdir(ROOT_INODE, "links", 0o755, 0, 0).unwrap().inode;
    let target = vec![0xfe; 4095];
    for n in 0..60 {
        mount
            .symlink(dir, &n.to_string(), &target, 0o777, 0, 0)
            .unwrap();
    }
    mount.handle_dir_recall(ROOT_INODE, epoch).unwrap();
    let mut links = 0;
    for envelope in server.rpc_log() {
        if let VolumeRequest::PublishDirBatch { ops, .. } = &envelope.request {
            links += ops
                .iter()
                .filter(|op| matches!(op, DirBatchOp::Symlink { .. }))
                .count();
            assert!(
                rvisor_warden_volume::VolumeMessage::Request(VolumeRequestEnvelope {
                    session_id: envelope._session_id,
                    seq: envelope.seq,
                    request: envelope.request
                })
                .encode_frame(1)
                .unwrap()
                .len()
                    <= 120 * 1024
            );
        }
    }
    assert_eq!(links, 60);
    assert_eq!(
        mount.lookup(dir, "59").unwrap().symlink_target,
        Some(target)
    );
}

#[test]
fn dir_lease_max_batch_age_triggers_flush() {
    let srv = MockVolumeServer::new(61);
    let blobs = MockBlobStore::new();

    let mount = SharedVolumeMount::mount(
        MountConfig::new(61, JobId::new(0, 1), PlacementEpoch(1)).with_dir_lease_config(
            DirLeaseConfig {
                reserved_ino_count: 128,
                max_batch_ops: 100,
                max_batch_age: Duration::from_millis(20),
            },
        ),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount.acquire_dir_lease(ROOT_INODE).unwrap();
    mount.create(ROOT_INODE, "old.txt", 0o644, 0, 0).unwrap();
    assert_eq!(mount.pending_dir_ops(ROOT_INODE), 1);

    thread::sleep(Duration::from_millis(30));

    // Next create observes batch age >= max_batch_age and flushes `old.txt` first!
    mount.create(ROOT_INODE, "new.txt", 0o644, 0, 0).unwrap();
    assert_eq!(mount.pending_dir_ops(ROOT_INODE), 1);

    // `old.txt` is now committed on the service while `new.txt` is still in the new batch.
    assert!(srv.lookup_child(ROOT_INODE, "old.txt").is_some());
    assert!(srv.lookup_child(ROOT_INODE, "new.txt").is_none());
    let reader_mount = SharedVolumeMount::mount(
        MountConfig::new(61, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    assert!(matches!(
        reader_mount.lookup(ROOT_INODE, "old.txt"),
        Err(VolumeClientError::DirLeasePendingRecall {
            dir_inode: ROOT_INODE,
            ..
        })
    ));
    let _ = mount.poll_and_handle_recalls(true).unwrap();
    assert!(reader_mount.lookup(ROOT_INODE, "old.txt").is_ok());
    assert!(reader_mount.lookup(ROOT_INODE, "new.txt").is_ok());
}

#[test]
fn opposed_cross_directory_renames_no_deadlock_f15_2() {
    let srv = MockVolumeServer::new(7);
    srv.set_rename_delay(Some(Duration::from_millis(2)));
    let blobs = MockBlobStore::new();

    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(7, JobId::new(0, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    let dir_a = mount.mkdir(ROOT_INODE, "dir_a", 0o755, 0, 0).unwrap().inode;
    let dir_b = mount.mkdir(ROOT_INODE, "dir_b", 0o755, 0, 0).unwrap().inode;

    mount.acquire_dir_lease(dir_a).unwrap();
    mount.acquire_dir_lease(dir_b).unwrap();

    let count = 16usize;
    for i in 0..count {
        mount.create(dir_a, &format!("a_{i}"), 0o644, 0, 0).unwrap();
        mount.create(dir_b, &format!("b_{i}"), 0o644, 0, 0).unwrap();
    }

    // Launch two threads concurrently issuing opposed cross-directory renames
    // (dir_a -> dir_b and dir_b -> dir_a) plus a third thread creating/flushing concurrently.
    let m1 = Arc::clone(&mount);
    let t1 = thread::spawn(move || {
        for i in 0..count {
            m1.rename(dir_a, &format!("a_{i}"), dir_b, &format!("from_a_{i}"))
                .unwrap();
        }
    });

    let m2 = Arc::clone(&mount);
    let t2 = thread::spawn(move || {
        for i in 0..count {
            m2.rename(dir_b, &format!("b_{i}"), dir_a, &format!("from_b_{i}"))
                .unwrap();
        }
    });

    let m3 = Arc::clone(&mount);
    let t3 = thread::spawn(move || {
        for i in 0..count {
            m3.create(dir_a, &format!("extra_a_{i}"), 0o644, 0, 0)
                .unwrap();
            m3.create(dir_b, &format!("extra_b_{i}"), 0o644, 0, 0)
                .unwrap();
            let _ = m3.flush_dir_batch(dir_a).unwrap();
            let _ = m3.flush_dir_batch(dir_b).unwrap();
        }
    });

    t1.join().expect("rename A->B thread panicked");
    t2.join().expect("rename B->A thread panicked");
    t3.join()
        .expect("concurrent creator/flusher thread panicked");

    mount.flush_dir_batch(dir_a).unwrap();
    mount.flush_dir_batch(dir_b).unwrap();

    let entries_a = mount.readdir(dir_a).unwrap();
    let entries_b = mount.readdir(dir_b).unwrap();
    assert_eq!(entries_a.len(), count * 2);
    assert_eq!(entries_b.len(), count * 2);
    for i in 0..count {
        assert!(entries_a.iter().any(|e| e.name == format!("from_b_{i}")));
        assert!(entries_b.iter().any(|e| e.name == format!("from_a_{i}")));
    }
}

#[test]
fn ring_volume_transport_end_to_end_over_real_ring_pair() {
    let srv = MockVolumeServer::new(8);
    let blobs = MockBlobStore::new();

    let ring_cfg = RingPairConfig::symmetric(RingConfig::new(256 * 1024, 64 * 1024).unwrap());
    let (client_ep, peer_ep) = RingPair::create(ring_cfg).unwrap();

    let transport = Arc::new(RingVolumeTransport::with_timeout(
        client_ep,
        Some(Duration::from_secs(5)),
    ));

    // Spawn a real relay thread running `RingVolumePeer` over the paired shared-memory ring.
    let srv_relay = Arc::clone(&srv);
    let (push_recall_tx, push_recall_rx) = std::sync::mpsc::channel::<RecallNotice>();
    let relay_thread = thread::spawn(move || {
        let mut peer = RingVolumePeer::new(peer_ep);
        loop {
            while let Ok(notice) = push_recall_rx.try_recv() {
                if peer
                    .push_recall(notice, Some(Duration::from_secs(2)))
                    .is_err()
                {
                    return;
                }
            }
            match peer.serve_one(Some(Duration::from_millis(50)), |env| {
                srv_relay.handle_envelope(env)
            }) {
                Ok(true) => continue,
                Ok(false) => break,
                Err(VolumeClientError::Timeout) => continue,
                Err(_) => break,
            }
        }
    });

    // 1. Version negotiation handshake over RingPair.
    let negotiated = transport.handshake().unwrap();
    assert_eq!(negotiated, rvisor_warden_volume::VOLUME_PROTO_VERSION);
    assert_eq!(transport.protocol_version(), negotiated);

    // 2. Mount SharedVolumeMount directly over RingVolumeTransport!
    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(8, JobId::new(0, 77), PlacementEpoch(1)),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    // 3. Exercise multi-threaded concurrent RPC correlation_id demuxing over the single RingPair!
    let mut handles = Vec::new();
    for t in 0..4usize {
        let m = Arc::clone(&mount);
        handles.push(thread::spawn(move || {
            for j in 0..8usize {
                let name = format!("ring_t{t}_f{j}.txt");
                let attr = m.create(ROOT_INODE, &name, 0o644, 0, 0).unwrap();
                let h = m.open(attr.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
                let msg = format!("hello-from-ring-t{t}-f{j}");
                m.write(h, 0, msg.as_bytes()).unwrap();
                m.close(h).unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    // 4. Open one file exclusively, push an unsolicited RecallNotice out-of-band on the ring,
    //    and handle it cleanly via `poll_and_handle_recalls(false)`!
    let f = mount.lookup(ROOT_INODE, "ring_t0_f0.txt").unwrap();
    let hf = mount.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, ep) = mount.file_lease(f.inode).unwrap();
    mount.write(hf, 0, b"updated-over-ring").unwrap();

    push_recall_tx
        .send(RecallNotice::FileRecall {
            volume_id: 8,
            inode: f.inode,
            epoch: ep,
            reason: RecallReason::WriteConflict,
        })
        .unwrap();

    // Wait briefly for relay thread to push the recall frame into the response ring.
    let mut handled = Vec::new();
    for _ in 0..50 {
        let out = mount.poll_and_handle_recalls(false).unwrap();
        if !out.is_empty() {
            handled = out;
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(handled.len(), 1);
    assert!(matches!(
        handled[0],
        RecallOutcome::File(FileRecallOutcome::Released { .. })
    ));
    assert!(mount.file_lease(f.inode).is_none());
    mount.close(hf).unwrap();

    // Verify a second mount sees the exact bytes published over the ring!
    let mount_verify = SharedVolumeMount::mount(
        MountConfig::new(8, JobId::new(0, 78), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let hv = mount_verify.open(f.inode, OpenFlags::READ_ONLY).unwrap();
    // Overwriting 17 bytes of the 21-byte "hello-from-ring-t0-f0" preserves trailing "0-f0".
    assert_eq!(
        mount_verify.read(hv, 0, 64).unwrap(),
        b"updated-over-ring0-f0"
    );
    mount_verify.close(hv).unwrap();

    // Clean shutdown of ring and relay thread.
    transport.close();
    drop(push_recall_tx);
    relay_thread.join().unwrap();
}

#[test]
fn session_reconnect_relay_restart_move_epoch_and_exactly_once_seq_replay() {
    let srv = MockVolumeServer::new(9);
    let blobs = MockBlobStore::new();

    // Part A: Automatic reconnect on relay crash BEFORE apply, lease re-presentation, and
    // same-session `(session_id, seq)` deduplication.
    let mount = SharedVolumeMount::mount(
        MountConfig::new(9, JobId::new(0, 42), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Hold a file lease so we verify held leases are re-presented across reconnect!
    let seed = mount.create(ROOT_INODE, "leased.txt", 0o644, 0, 0).unwrap();
    let h_leased = mount.open(seed.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, leased_epoch) = mount.file_lease(seed.inode).unwrap();
    let old_sid = mount.session_info().session_id;

    // Simulate leader failover + relay crash AFTER the server applied `Create("once.txt")`.
    // Reopening with the same client_instance and placement_epoch preserves `applied_seqs`,
    // so replaying `Create("once.txt")` with the original seq returns the original `Attr`
    // without `AlreadyExists`.
    srv.bump_leader_term();
    srv.set_disconnect_after_apply(1);
    let created = mount.create(ROOT_INODE, "once.txt", 0o644, 0, 0).unwrap();
    assert_eq!(created.parent, ROOT_INODE);

    // Session must have opened a fresh session_id at the new leader term, re-presented the
    // held file lease, AND replayed `Create("once.txt")` with the EXACT SAME `seq`!
    let new_info = mount.session_info();
    assert_ne!(new_info.session_id, old_sid);
    assert_eq!(new_info.leader_term, LeaderTerm(2));
    assert_eq!(
        mount.file_lease(seed.inode),
        Some((LeaseMode::Exclusive, leased_epoch))
    );

    // Same-session sequence deduplication: replaying the same `(session_id, seq)` on the same
    // session returns the cached `Attr` without `AlreadyExists`, and same-instance same-epoch
    // reopen preserves the table as well.
    let dedupe_seq = new_info.next_seq + 100;
    let first_resp = srv
        .send_request(VolumeRequestEnvelope {
            session_id: new_info.session_id,
            seq: dedupe_seq,
            request: VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "dedupe.txt".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        })
        .unwrap();
    let replay_resp = srv
        .send_request(VolumeRequestEnvelope {
            session_id: new_info.session_id,
            seq: dedupe_seq,
            request: VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "dedupe.txt".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        })
        .unwrap();
    assert_eq!(first_resp, replay_resp);

    let log = srv.rpc_log();
    let create_seqs: Vec<u64> = log
        .iter()
        .filter_map(|r| match &r.request {
            VolumeRequest::Create { name, .. } if name == "once.txt" => Some(r.seq),
            _ => None,
        })
        .collect();
    assert_eq!(
        create_seqs.len(),
        2,
        "expected initial call + 1 retry for once.txt"
    );
    assert_eq!(
        create_seqs[0], create_seqs[1],
        "retry MUST reuse exact original seq for exactly-once application"
    );

    // Verify OpenSession during reconnect re-presented `leased.txt`'s Exclusive lease.
    let saw_represented_lease = log.iter().any(|r| match &r.request {
        VolumeRequest::OpenSession { held_leases, .. } => held_leases.contains(&HeldLease::File {
            inode: seed.inode,
            mode: LeaseMode::Exclusive,
            epoch: leased_epoch,
        }),
        _ => false,
    });
    assert!(saw_represented_lease);

    // Part B: Explicit `reconnect(new_epoch)` after live move with unacknowledged call replay.
    let mount_manual = SharedVolumeMount::mount(
        MountConfig::new(9, JobId::new(0, 43), PlacementEpoch(2)).with_max_reconnect_retries(0),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Inject disconnect before apply -> call fails and remains in `pending_unacked`.
    srv.set_disconnect_before_apply(1);
    let err = mount_manual
        .create(ROOT_INODE, "replayed_on_move.txt", 0o644, 0, 0)
        .unwrap_err();
    assert!(err.is_transient_disconnect());
    let pending = mount_manual.session().pending_unacked_seqs();
    assert_eq!(pending.len(), 1);
    let expected_replay_seq = pending[0];

    // Stale placement epoch (< 2) is rejected.
    assert!(matches!(
        mount_manual.reconnect(PlacementEpoch(1)),
        Err(VolumeClientError::StalePlacementEpoch { .. })
    ));

    // Live move bumps placement epoch to 5 -> opens fresh session and replays unacked call with same seq!
    let outcome = mount_manual.reconnect(PlacementEpoch(5)).unwrap();
    assert_eq!(outcome.placement_epoch, PlacementEpoch(5));
    assert_eq!(outcome.replayed.len(), 1);
    assert_eq!(outcome.replayed[0].0, expected_replay_seq);
    assert!(outcome.replayed[0].1.is_ok());
    assert!(mount_manual.session().pending_unacked_seqs().is_empty());
    assert!(
        mount_manual
            .lookup(ROOT_INODE, "replayed_on_move.txt")
            .is_ok()
    );

    mount.close(h_leased).unwrap();
}

#[test]
fn snapshot_resume_vs_clone_state_restore_a_f9_4() {
    let srv = MockVolumeServer::new(10);
    let blobs = MockBlobStore::new();

    let parent = SharedVolumeMount::mount(
        MountConfig::new(10, JobId::new(0, 100), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Create two files seeded at version 1 on the service.
    let f_changed = parent
        .create(ROOT_INODE, "changed.bin", 0o644, 0, 0)
        .unwrap();
    let f_stable = parent
        .create(ROOT_INODE, "stable.bin", 0o644, 0, 0)
        .unwrap();
    for ino in [f_changed.inode, f_stable.inode] {
        let h = parent.open(ino, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        parent.write(h, 0, b"base-v1-content").unwrap();
        parent.close(h).unwrap();
    }

    // Parent acquires Exclusive leases on both files, writes unpublished dirty bytes, acquires
    // a local lock, and holds an active dir lease with a pending file create.
    let h_chg = parent
        .open(f_changed.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let h_stb = parent
        .open(f_stable.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, chg_epoch) = parent.file_lease(f_changed.inode).unwrap();
    parent
        .write(h_chg, 0, b"unpublished-delta-changed")
        .unwrap();
    parent.write(h_stb, 0, b"unpublished-delta-stable").unwrap();
    assert_eq!(
        parent
            .lock(f_changed.inode, 7, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );
    let dir_ep = parent.acquire_dir_lease(ROOT_INODE).unwrap();
    parent
        .create(ROOT_INODE, "pending_dir_file.txt", 0o644, 0, 0)
        .unwrap();

    parent
        .symlink(
            ROOT_INODE,
            "pending-link",
            b"pending_dir_file.txt",
            0o777,
            0,
            0,
        )
        .unwrap();

    // Export mount state & verify deterministic binary manifest round-trip.
    let orig_instance = parent.session_info().client_instance;
    assert_ne!(orig_instance, 0);
    let snap = parent.export_mount_state();
    assert_eq!(snap.version, 2);
    let encoded = snap.encode().unwrap();
    let decoded = VolumeMountSnapshot::decode(&encoded).unwrap();
    assert_eq!(decoded, snap);

    let mut legacy = encoded;
    legacy[4..6].copy_from_slice(&1u16.to_le_bytes());
    assert!(matches!(
        VolumeMountSnapshot::decode(&legacy),
        Err(rvisor_protocol::WireError::UnsupportedVersion(1))
    ));

    // 1. RESUME: keeps job_id, next_seq, held leases, local locks, dir lease, and dirty data at epoch 2,
    //    and opens a fresh client_instance!
    let (resumed, revoked) = SharedVolumeMount::restore_resume(
        &decoded,
        PlacementEpoch(2),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    assert!(revoked.is_empty());
    assert_eq!(resumed.session_info().job_id, JobId::new(0, 100));
    assert_eq!(resumed.session_info().placement_epoch, PlacementEpoch(2));
    let resumed_instance = resumed.session_info().client_instance;
    assert_ne!(resumed_instance, 0);
    assert_ne!(
        resumed_instance, orig_instance,
        "restore_resume must allocate a fresh client_instance"
    );
    assert_eq!(resumed.session_info().next_seq, snap.next_seq);
    assert_eq!(
        resumed.file_lease(f_changed.inode),
        Some((LeaseMode::Exclusive, chg_epoch))
    );
    assert_eq!(resumed.dir_lease(ROOT_INODE), Some(dir_ep));
    assert_eq!(resumed.local_locks(f_changed.inode).len(), 1);
    assert_eq!(
        resumed.read(h_chg, 0, 64).unwrap(),
        b"unpublished-delta-changed"
    );

    assert_eq!(
        resumed
            .lookup(ROOT_INODE, "pending-link")
            .unwrap()
            .symlink_target
            .as_deref(),
        Some(b"pending_dir_file.txt".as_slice())
    );
    let pending = resumed.lookup(ROOT_INODE, "pending-link").unwrap();
    assert_eq!(resumed.getattr(pending.inode).unwrap(), pending);
    // Resumed parent unlocks & closes `f_changed` (publishing version 2 on the service!),
    // releases `f_stable` without publishing (leaving `f_stable` at version 1 on the service!).
    resumed.unlock(f_changed.inode, 7, 0, 4096).unwrap();
    resumed.close(h_chg).unwrap();
    let (_, stb_epoch) = resumed.file_lease(f_stable.inode).unwrap();
    // Simulate parent releasing f_stable without publishing dirty data so f_stable stays at v1.
    srv.force_revoke_file_lease(f_stable.inode, JobId::new(0, 100));
    let _ = stb_epoch;
    resumed.handle_dir_recall(ROOT_INODE, dir_ep).unwrap();

    // 2. CLONE: strips ALL leases & locks, preserves base_extent_version with strict check!
    let clone = SharedVolumeMount::restore_clone(
        &decoded,
        JobId::new(0, 200),
        PlacementEpoch(1),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    assert_eq!(clone.session_info().job_id, JobId::new(0, 200));
    let clone_instance = clone.session_info().client_instance;
    assert_ne!(clone_instance, 0);
    assert_ne!(
        clone_instance, orig_instance,
        "restore_clone must allocate a fresh client_instance distinct from the original"
    );
    assert_ne!(
        clone_instance, resumed_instance,
        "restore_clone must allocate a fresh client_instance distinct from the resumed mount"
    );
    assert_eq!(clone.session_info().next_seq, 1);
    assert_eq!(
        clone
            .lookup(ROOT_INODE, "pending-link")
            .unwrap()
            .symlink_target
            .as_deref(),
        Some(b"pending_dir_file.txt".as_slice())
    );

    assert!(clone.file_lease(f_changed.inode).is_none());
    assert!(clone.file_lease(f_stable.inode).is_none());
    assert!(clone.dir_lease(ROOT_INODE).is_none());
    assert!(clone.local_locks(f_changed.inode).is_empty());
    assert_eq!(
        clone.mmap_shared_writable(f_changed.inode),
        Err(VolumeClientError::SharedMmapRefused)
    );

    // Clone still sees its inherited dirty data locally.
    assert_eq!(
        clone.read(h_chg, 0, 64).unwrap(),
        b"unpublished-delta-changed"
    );

    // Clone tries to publish `f_changed` (whose underlying extent advanced to version 2!):
    // MUST acquire a fresh lease and FAIL CLEANLY with ExtentVersionConflict (never clobbers!).
    let err = clone.publish_dirty(f_changed.inode).unwrap_err();
    assert_eq!(
        err,
        VolumeClientError::ExtentVersionConflict {
            inode: f_changed.inode,
            file_offset: 0,
            expected: 1,
            actual: 2,
        }
    );

    // Clone publishes `f_stable` (whose underlying extent is STILL at version 1!): SUCCEEDS!
    let published = clone.publish_dirty(f_stable.inode).unwrap();
    assert_eq!(published, b"unpublished-delta-stable".len() as u64);
    assert_eq!(clone.dirty_bytes(f_stable.inode), 0);

    // Verify `f_changed` on the service still holds the parent's v2 data untouched, while
    // `f_stable` now holds the clone's published bytes!
    let reader = SharedVolumeMount::mount(
        MountConfig::new(10, JobId::new(0, 300), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let r_chg = reader.open(f_changed.inode, OpenFlags::READ_ONLY).unwrap();
    let r_stb = reader.open(f_stable.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(
        reader.read(r_chg, 0, 64).unwrap(),
        b"unpublished-delta-changed"
    );
    assert_eq!(
        reader.read(r_stb, 0, 64).unwrap(),
        b"unpublished-delta-stable"
    );
    reader.close(r_chg).unwrap();
    reader.close(r_stb).unwrap();
}

#[test]
fn sparse_holes_partial_extent_rmw_and_truncate() {
    let srv = MockVolumeServer::new(11);
    let blobs = MockBlobStore::new();

    let mount = SharedVolumeMount::mount(
        MountConfig::new(11, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let attr = mount.create(ROOT_INODE, "sparse.dat", 0o644, 0, 0).unwrap();
    let h = mount.open(attr.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();

    // Write at offset 8192 leaving [0..8192) as a sparse hole.
    mount.write(h, 8192, b"0123456789abcdef").unwrap();
    let full = mount.read(h, 0, 8208).unwrap();
    assert_eq!(full.len(), 8208);
    assert!(full[..8192].iter().all(|&b| b == 0));
    assert_eq!(&full[8192..8208], b"0123456789abcdef");
    mount.close(h).unwrap();

    // Re-open on a fresh mount, perform partial-page RMW at [8196..8200], then close.
    let mount2 = SharedVolumeMount::mount(
        MountConfig::new(11, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let h2 = mount2.open(attr.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount2.write(h2, 8196, b"WXYZ").unwrap();
    assert_eq!(mount2.read(h2, 8192, 16).unwrap(), b"0123WXYZ89abcdef");
    mount2.close(h2).unwrap();

    // Verify published RMW + truncate shrinking cleanly.
    let h3 = mount.open(attr.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    assert_eq!(mount.read(h3, 8192, 16).unwrap(), b"0123WXYZ89abcdef");
    mount.truncate(attr.inode, 8200).unwrap();
    assert_eq!(mount.read(h3, 8192, 16).unwrap(), b"0123WXYZ");

    // Publish write at offset 0 (size 4) must NOT lower file size below 8200 (`B:F14.4`).
    mount.write(h3, 0, b"HEAD").unwrap();
    mount.close(h3).unwrap();

    let h4 = mount2.open(attr.inode, OpenFlags::READ_ONLY).unwrap();
    let final_bytes = mount2.read(h4, 0, 9000).unwrap();
    assert_eq!(final_bytes.len(), 8200);
    assert_eq!(&final_bytes[0..4], b"HEAD");
    assert!(final_bytes[4..8192].iter().all(|&b| b == 0));
    assert_eq!(&final_bytes[8192..8200], b"0123WXYZ");
    mount2.close(h4).unwrap();
}

#[test]
fn wire_protocol_roundtrip_and_malformed_frame_rejection() {
    use rvisor_protocol::WireError;
    use rvisor_warden_volume::{
        BlobSlice, ExternalExtentRef, ExternalPin, MIN_VOLUME_PROTO_VERSION, VOLUME_PROTO_VERSION,
        VolumeFrameHeader, VolumeMessage, WireVolumeError, negotiate_volume_version,
    };

    assert_eq!(MIN_VOLUME_PROTO_VERSION, 6);
    assert_eq!(VOLUME_PROTO_VERSION, 6);
    assert_eq!(
        negotiate_volume_version(MIN_VOLUME_PROTO_VERSION, VOLUME_PROTO_VERSION),
        Some(VOLUME_PROTO_VERSION)
    );
    assert_eq!(negotiate_volume_version(1, 1), None);
    assert_eq!(negotiate_volume_version(2, 2), None);
    assert_eq!(negotiate_volume_version(3, 3), None);
    assert_eq!(negotiate_volume_version(4, 4), None);
    assert_eq!(negotiate_volume_version(5, 5), None);
    assert_eq!(negotiate_volume_version(7, 2), None);
    assert_eq!(negotiate_volume_version(99, 100), None);

    let blob_id = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
        [0x42u8; 32],
    );

    let messages = vec![
        VolumeMessage::Hello {
            min_version: MIN_VOLUME_PROTO_VERSION,
            max_version: VOLUME_PROTO_VERSION,
        },
        VolumeMessage::HelloAck {
            negotiated_version: VOLUME_PROTO_VERSION,
        },
        VolumeMessage::Recall(RecallNotice::FileRecall {
            volume_id: 7,
            inode: 42,
            epoch: 9,
            reason: RecallReason::WriteConflict,
        }),
        VolumeMessage::Recall(RecallNotice::DirRecall {
            volume_id: 7,
            dir_inode: 1,
            epoch: 3,
            reason: RecallReason::DirLookup,
        }),
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 0,
            seq: 1,
            request: VolumeRequest::OpenSession {
                volume_id: 7,
                tenant_id: 42,
                job_id: JobId::new(1, 9),
                placement_epoch: PlacementEpoch(3),
                client_instance: 0x0123_4567_89AB_CDEF,
                held_leases: vec![HeldLease::File {
                    inode: 42,
                    mode: LeaseMode::Exclusive,
                    epoch: 9,
                }],
            },
        }),
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 11,
            seq: 22,
            request: VolumeRequest::Publish {
                inode: 42,
                lease_epoch: 9,
                deltas: vec![
                    ExtentDelta {
                        file_offset: 0,
                        len: 4096,
                        backing: ExtentBacking::Blob(BlobSlice {
                            blob_id,
                            offset: 0,
                            len: 4096,
                        }),
                    },
                    ExtentDelta {
                        file_offset: 4096,
                        len: 1024,
                        backing: ExtentBacking::External(ExternalExtentRef {
                            grant_id: 5,
                            bucket: "my-bucket".into(),
                            key: "prefix/obj".into(),
                            pin: ExternalPin::ETag("\"abc\"".into()),
                            offset: 0,
                            len: 1024,
                        }),
                    },
                ],
                mtime_unix_ms: 123_456,
                expected_base_versions: Some(vec![(0, 1), (4096, 0)]),
            },
        }),
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 11,
            seq: 23,
            request: VolumeRequest::HandoverLocks {
                inode: 42,
                lease_epoch: 9,
                locks: vec![ByteRangeLock {
                    owner: 100,
                    kind: LockKind::Exclusive,
                    start: 0,
                    len: 0,
                }],
            },
        }),
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 11,
            seq: 24,
            request: VolumeRequest::PublishDirBatch {
                dir_inode: 1,
                epoch: 3,
                ops: vec![
                    DirBatchOp::Mkdir {
                        parent: 1,
                        inode: 100,
                        name: "sub".into(),
                        mode: 0o755,
                        uid: 0,
                        gid: 0,
                        mtime_unix_ms: 10,
                    },
                    DirBatchOp::CreateFile {
                        parent: 100,
                        inode: 101,
                        name: "a.txt".into(),
                        mode: 0o644,
                        uid: 0,
                        gid: 0,
                        extents: vec![],
                        size: 0,
                        mtime_unix_ms: 10,
                    },
                    DirBatchOp::Unlink {
                        parent: 1,
                        name: "old".into(),
                        is_dir: false,
                    },
                    DirBatchOp::Setattr {
                        inode: 101,
                        mode: Some(0o600),
                        uid: None,
                        gid: None,
                        mtime_unix_ms: Some(20),
                    },
                ],
            },
        }),
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 11,
            seq: 25,
            request: VolumeRequest::ReportRecallProgress {
                inode: 42,
                epoch: 9,
                bytes_remaining: 65536,
            },
        }),
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 11,
            seq: 26,
            request: VolumeRequest::AnnouncePause {
                job_id: JobId::new(1, 99),
                until_unix_ms: 999_999,
            },
        }),
        VolumeMessage::Response(Ok(VolumeResponse::SessionOpened {
            session_id: 77,
            leader_term: LeaderTerm(3),
            revoked_leases: vec![HeldLease::File {
                inode: 42,
                mode: LeaseMode::Exclusive,
                epoch: 9,
            }],
        })),
        VolumeMessage::Response(Ok(VolumeResponse::Unlinked { deleted_inode: 42 })),
        VolumeMessage::Response(Ok(VolumeResponse::Renamed {
            attr: InodeAttr {
                inode: 10,
                parent: ROOT_INODE,
                kind: FileKind::Regular,
                mode: 0o644,
                uid: 0,
                gid: 0,
                size: 16,
                nlink: 1,
                mtime_unix_ms: 1000,
                atime_unix_ms: 1000,
                symlink_target: None,
            },
            replaced_inode: Some(20),
        })),
        VolumeMessage::Response(Err(WireVolumeError {
            code: rvisor_warden_volume::wire_code::STALE_LEASE_EPOCH,
            message: "stale epoch".into(),
        })),
    ];

    for (idx, msg) in messages.into_iter().enumerate() {
        let corr = (idx as u64) + 1;
        let frame = msg.encode_frame(corr).unwrap();
        let (hdr, decoded) = VolumeMessage::decode_frame(&frame).unwrap();
        assert_eq!(hdr.correlation_id, corr);
        assert_eq!(hdr.version, VOLUME_PROTO_VERSION);
        assert_eq!(decoded, msg);
    }

    // Malformed frame checks.
    assert!(matches!(
        VolumeMessage::decode_frame(&[0u8; 4]),
        Err(WireError::BufferTooShort { .. })
    ));
    let mut bad_magic = [0u8; VolumeFrameHeader::WIRE_LEN];
    bad_magic[0..4].copy_from_slice(b"NOPE");
    assert!(matches!(
        VolumeMessage::decode_frame(&bad_magic),
        Err(WireError::InvalidMagic(_))
    ));
    let mut bad_ver = VolumeFrameHeader {
        version: 99,
        msg_type: 1,
        payload_len: 0,
        correlation_id: 1,
    }
    .encode();
    assert!(matches!(
        VolumeMessage::decode_frame(&bad_ver),
        Err(WireError::UnsupportedVersion(99))
    ));
    bad_ver[4..6].copy_from_slice(&2u16.to_le_bytes());
    assert!(matches!(
        VolumeMessage::decode_frame(&bad_ver),
        Err(WireError::UnsupportedVersion(2))
    ));
    bad_ver[4..6].copy_from_slice(&VOLUME_PROTO_VERSION.to_le_bytes());
    let mut with_trailing = VolumeMessage::Hello {
        min_version: 1,
        max_version: 1,
    }
    .encode_frame(1)
    .unwrap();
    with_trailing.push(0xFF);
    assert!(matches!(
        VolumeMessage::decode_frame(&with_trailing),
        Err(WireError::TrailingBytes(1))
    ));
}

#[test]
fn ring_volume_transport_hot_swap_after_relay_restart() {
    let srv = MockVolumeServer::new(12);
    let blobs = MockBlobStore::new();

    let ring_cfg = RingPairConfig::symmetric(RingConfig::new(256 * 1024, 64 * 1024).unwrap());
    let (client_ep_1, peer_ep_1) = RingPair::create(ring_cfg).unwrap();
    let transport = Arc::new(RingVolumeTransport::with_timeout(
        client_ep_1,
        Some(Duration::from_secs(5)),
    ));

    let srv1 = Arc::clone(&srv);
    let relay1 = thread::spawn(move || {
        let mut peer = RingVolumePeer::new(peer_ep_1);
        while let Ok(true) = peer.serve_one(Some(Duration::from_secs(2)), |env| {
            srv1.handle_envelope(env)
        }) {}
    });

    assert_eq!(
        transport.handshake().unwrap(),
        rvisor_warden_volume::VOLUME_PROTO_VERSION
    );
    let mount = SharedVolumeMount::mount(
        MountConfig::new(12, JobId::new(0, 500), PlacementEpoch(1)),
        Arc::clone(&transport),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let attr = mount
        .create(ROOT_INODE, "survives_relay.txt", 0o644, 0, 0)
        .unwrap();
    let h = mount.open(attr.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount.write(h, 0, b"before-relay-restart").unwrap();

    // Simulate relay crash: close old ring pair and spin up a fresh relay on RingPair #2!
    transport.close();
    relay1.join().unwrap();

    let (client_ep_2, peer_ep_2) = RingPair::create(ring_cfg).unwrap();
    let srv2 = Arc::clone(&srv);
    let relay2 = thread::spawn(move || {
        let mut peer = RingVolumePeer::new(peer_ep_2);
        while let Ok(true) = peer.serve_one(Some(Duration::from_secs(2)), |env| {
            srv2.handle_envelope(env)
        }) {}
    });

    transport.replace_endpoint(client_ep_2);
    assert_eq!(
        transport.handshake().unwrap(),
        rvisor_warden_volume::VOLUME_PROTO_VERSION
    );
    let rec = mount.reconnect(PlacementEpoch(2)).unwrap();
    assert!(rec.revoked_leases.is_empty());

    // Continue writing & close cleanly over the new relay!
    mount.write(h, 20, b"+after-relay-restart").unwrap();
    mount.close(h).unwrap();

    let h_r = mount.open(attr.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(
        mount.read(h_r, 0, 64).unwrap(),
        b"before-relay-restart+after-relay-restart"
    );
    mount.close(h_r).unwrap();

    transport.close();
    relay2.join().unwrap();
}

#[test]
fn dir_lease_inode_range_replenishment_on_nested_subdir() {
    let srv = MockVolumeServer::new(13);
    let blobs = MockBlobStore::new();

    // Small reserved_ino_count=16 forces multiple replenishments while creating 40 files in a nested subdir!
    let mount = SharedVolumeMount::mount(
        MountConfig::new(13, JobId::new(0, 1), PlacementEpoch(1)).with_dir_lease_config(
            DirLeaseConfig {
                reserved_ino_count: 16,
                max_batch_ops: 32,
                max_batch_age: Duration::from_secs(10),
            },
        ),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let sub = mount.mkdir(ROOT_INODE, "nested", 0o755, 0, 0).unwrap();

    let log_start = srv.rpc_log().len();
    for i in 0..40usize {
        mount
            .create(sub.inode, &format!("f_{i}.txt"), 0o644, 0, 0)
            .unwrap();
    }
    mount.flush_dir_batch(sub.inode).unwrap();

    // Ensure ZERO individual unbatched `VolumeRequest::Create` RPCs were emitted!
    let log = srv.rpc_log();
    for r in &log[log_start..] {
        assert!(
            !matches!(r.request, VolumeRequest::Create { .. }),
            "replenished nested subdir must keep using batched dir leases, got {:?}",
            r.request
        );
    }
    assert_eq!(mount.readdir(sub.inode).unwrap().len(), 40);
}

#[test]
fn write_open_auto_falls_back_to_shared_write_and_resume_reconciles_revoked_leases() {
    let srv = MockVolumeServer::new(14);
    let blobs = MockBlobStore::new();

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(14, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(14, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let attr = mount_a
        .create(ROOT_INODE, "contended.dat", 0o644, 0, 0)
        .unwrap();

    // Mount A opens with SharedWrite; Mount B opens with READ_WRITE (auto: tries Exclusive,
    // gets LeasePendingRecall, automatically falls back to SharedWrite!).
    let ha = mount_a.open(attr.inode, OpenFlags::SHARED_WRITE).unwrap();
    let hb = mount_b.open(attr.inode, OpenFlags::READ_WRITE).unwrap();
    assert_eq!(
        mount_b.file_lease(attr.inode).map(|(m, _)| m),
        Some(LeaseMode::SharedWrite)
    );
    mount_a.close(ha).unwrap();
    mount_b.close(hb).unwrap();

    // Test restore_resume when a held lease was revoked while the sandbox was paused/stopped!
    let ha2 = mount_a
        .open(attr.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(ha2, 0, b"dirty-before-stop").unwrap();
    let snap = mount_a.export_mount_state();

    // Server revokes Mount A's lease while stopped.
    srv.force_revoke_file_lease(attr.inode, JobId::new(0, 1));

    let (resumed, revoked) = SharedVolumeMount::restore_resume(
        &snap,
        PlacementEpoch(3),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    assert_eq!(revoked.len(), 1);
    assert!(resumed.is_lease_revoked(attr.inode));
    assert!(resumed.file_lease(attr.inode).is_none());
    // Dirty bytes were safely preserved rather than silently dropped!
    assert_eq!(
        resumed.dirty_bytes(attr.inode),
        b"dirty-before-stop".len() as u64
    );
    assert_eq!(resumed.read(ha2, 0, 32).unwrap(), b"dirty-before-stop");
}

#[test]
fn review_fixes_dir_lease_lookup_fresh_size_and_unlock_releases_idle_lease() {
    let srv = MockVolumeServer::new(15);
    let blobs = MockBlobStore::new();

    let mount = SharedVolumeMount::mount(
        MountConfig::new(15, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // 1. File created under an active directory lease and written locally MUST report its
    //    up-to-date size via `lookup()` (not stale `size: 0` from creation time).
    mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let f = mount.create(ROOT_INODE, "sized.bin", 0o644, 0, 0).unwrap();
    let h = mount.open(f.inode, OpenFlags::READ_WRITE).unwrap();
    mount.write(h, 0, &[0x5Au8; 1234]).unwrap();
    let looked_up = mount.lookup(ROOT_INODE, "sized.bin").unwrap();
    assert_eq!(
        looked_up.size, 1234,
        "lookup under dir lease must reflect latest written local_size"
    );
    mount.close(h).unwrap();
    mount.flush_dir_batch(ROOT_INODE).unwrap();
    let looked_up_after_flush = mount.lookup(ROOT_INODE, "sized.bin").unwrap();
    assert_eq!(looked_up_after_flush.size, 1234);

    // 2. When a write handle is closed while holding a local exclusive byte-range lock, the
    //    Exclusive lease stays held until `unlock()`, and `unlock()` releases the now-idle lease!
    let h2 = mount.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    assert_eq!(
        mount.lock(f.inode, 77, LockKind::Exclusive, 0, 0).unwrap(),
        LockResult::Acquired
    );
    mount.write(h2, 0, b"locked-payload").unwrap();
    mount.close(h2).unwrap();
    assert!(
        mount.file_lease(f.inode).is_some(),
        "lease must remain held while local lock is still active"
    );
    mount.unlock(f.inode, 77, 0, 0).unwrap();
    assert!(
        mount.file_lease(f.inode).is_none(),
        "releasing the final local lock after close must release the idle Exclusive lease"
    );
}

#[test]
fn cross_lease_dir_rename_detaches_nested_subtree_from_old_root() {
    let srv = MockVolumeServer::new(16);
    let blobs = MockBlobStore::new();

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(16, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(16, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Create sibling directories: `/leased`, `/outside`, and `/leased2`.
    let leased = mount_a.mkdir(ROOT_INODE, "leased", 0o755, 0, 0).unwrap();
    let outside = mount_a.mkdir(ROOT_INODE, "outside", 0o755, 0, 0).unwrap();
    let leased2 = mount_a.mkdir(ROOT_INODE, "leased2", 0o755, 0, 0).unwrap();

    // Mount A acquires a dir lease on `/leased` only (not `/outside`).
    mount_a.acquire_dir_lease(leased.inode).unwrap();

    // Create nested subtree `/leased/a/b/c.txt` and `/leased/a/root_file.txt`.
    let dir_a = mount_a.mkdir(leased.inode, "a", 0o755, 0, 0).unwrap();
    let dir_b = mount_a.mkdir(dir_a.inode, "b", 0o755, 0, 0).unwrap();
    let file_c = mount_a.create(dir_b.inode, "c.txt", 0o644, 0, 0).unwrap();
    let hc = mount_a.open(file_c.inode, OpenFlags::READ_WRITE).unwrap();
    mount_a.write(hc, 0, b"v1").unwrap();
    mount_a.close(hc).unwrap();
    let _root_file = mount_a
        .create(dir_a.inode, "root_file.txt", 0o644, 0, 0)
        .unwrap();

    // Flush `/leased` so `a` and `b` transition from unpublished to `complete_dirs`.
    mount_a.flush_dir_batch(leased.inode).unwrap();

    // Rename `/leased/a` out of `/leased` into unleased `/outside/a`.
    mount_a
        .rename(leased.inode, "a", outside.inode, "a")
        .unwrap();
    assert!(matches!(
        mount_a.lookup(leased.inode, "a"),
        Err(VolumeClientError::NotFound(_))
    ));

    // Mount B modifies the now-unleased subtree `/outside/a/b` without recalling `/leased`.
    let file_d = mount_b.create(dir_b.inode, "d.txt", 0o644, 0, 0).unwrap();
    let hd = mount_b.open(file_d.inode, OpenFlags::READ_WRITE).unwrap();
    mount_b.write(hd, 0, b"from-b").unwrap();
    mount_b.close(hd).unwrap();

    let hc_b = mount_b.open(file_c.inode, OpenFlags::READ_WRITE).unwrap();
    mount_b.write(hc_b, 0, b"v2-from-b").unwrap();
    mount_b.close(hc_b).unwrap();

    mount_b.unlink(dir_a.inode, "root_file.txt", false).unwrap();

    // Mount A (still holding `/leased`'s dir lease!) MUST see Mount B's changes in `a` and `b`:
    // zero stale `complete_dirs`, zero misrouted `dir_to_root`, zero stale `local_entries`.
    let looked_d = mount_a.lookup(dir_b.inode, "d.txt").unwrap();
    assert_eq!(looked_d.inode, file_d.inode);

    let b_entries: Vec<String> = mount_a
        .readdir(dir_b.inode)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(b_entries, vec!["c.txt".to_owned(), "d.txt".to_owned()]);

    let hc_a = mount_a.open(file_c.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_a.read(hc_a, 0, 32).unwrap(), b"v2-from-b");
    mount_a.close(hc_a).unwrap();

    assert!(matches!(
        mount_a.lookup(dir_a.inode, "root_file.txt"),
        Err(VolumeClientError::NotFound(_))
    ));
    let a_entries: Vec<String> = mount_a
        .readdir(dir_a.inode)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(a_entries, vec!["b".to_owned()]);

    // Also verify cross-lease rename between TWO distinct dir leases (`/leased` -> `/leased2`)
    // detaches the moved subtree from `/leased` and does NOT mark it `complete_dirs` under `/leased2`.
    mount_a.acquire_dir_lease(leased2.inode).unwrap();
    let dir_x = mount_a.mkdir(leased.inode, "x", 0o755, 0, 0).unwrap();
    let dir_y = mount_a.mkdir(dir_x.inode, "y", 0o755, 0, 0).unwrap();
    mount_a.flush_dir_batch(leased.inode).unwrap();
    mount_a
        .rename(leased.inode, "x", leased2.inode, "x")
        .unwrap();

    // Mount B creates `/leased2/x/y/z.txt` (server recalls `/leased2` or updates directly);
    // Mount A must see `z.txt` when looking up `dir_y`.
    let file_z = mount_b.create(dir_y.inode, "z.txt", 0o644, 0, 0).unwrap();
    assert_eq!(
        mount_a.lookup(dir_y.inode, "z.txt").unwrap().inode,
        file_z.inode
    );

    // Same-lease rename (`/leased/m1/sub` -> `/leased/m2/sub`) keeps `complete_dirs` consistent.
    let m1 = mount_a.mkdir(leased.inode, "m1", 0o755, 0, 0).unwrap();
    let m2 = mount_a.mkdir(leased.inode, "m2", 0o755, 0, 0).unwrap();
    let sub = mount_a.mkdir(m1.inode, "sub", 0o755, 0, 0).unwrap();
    let leaf = mount_a.create(sub.inode, "leaf.txt", 0o644, 0, 0).unwrap();
    mount_a.rename(m1.inode, "sub", m2.inode, "sub").unwrap();
    assert!(matches!(
        mount_a.lookup(m1.inode, "sub"),
        Err(VolumeClientError::NotFound(_))
    ));
    assert_eq!(mount_a.lookup(m2.inode, "sub").unwrap().inode, sub.inode);
    assert_eq!(
        mount_a.lookup(sub.inode, "leaf.txt").unwrap().inode,
        leaf.inode
    );
}

#[test]
fn post_flush_unlink_and_rmdir_in_complete_dir_rejects_missing_without_poisoning_batch() {
    let srv = MockVolumeServer::new(17);
    let blobs = MockBlobStore::new();

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(17, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(17, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();

    // Create nested subdir `sub`, empty subdir `sub/empty_sub`, and two files inside `sub`.
    let sub = mount_a.mkdir(ROOT_INODE, "sub", 0o755, 0, 0).unwrap();
    let _empty_sub = mount_a.mkdir(sub.inode, "empty_sub", 0o755, 0, 0).unwrap();
    let _keep = mount_a.create(sub.inode, "keep.txt", 0o644, 0, 0).unwrap();
    let _remove_me = mount_a
        .create(sub.inode, "remove_me.txt", 0o644, 0, 0)
        .unwrap();

    // Intermediate flush: `sub` and `empty_sub` are now published (`complete_dirs`, no longer
    // in `unpublished_dirs`).
    mount_a.flush_dir_batch(ROOT_INODE).unwrap();

    // Nonexistent unlink & rmdir inside `complete_dirs` parent MUST fail locally with NotFound
    // and MUST NOT queue a failing `DirBatchOp::Unlink` that poisons the next batch.
    assert!(matches!(
        mount_a.unlink(sub.inode, "does-not-exist", false),
        Err(VolumeClientError::NotFound(_))
    ));
    assert!(matches!(
        mount_a.unlink(sub.inode, "does-not-exist-dir", true),
        Err(VolumeClientError::NotFound(_))
    ));
    // Kind & non-empty validation on `complete_dirs` entries.
    assert!(matches!(
        mount_a.unlink(sub.inode, "keep.txt", true),
        Err(VolumeClientError::NotDir(_))
    ));
    assert!(matches!(
        mount_a.unlink(sub.inode, "empty_sub", false),
        Err(VolumeClientError::IsDir(_))
    ));
    assert!(matches!(
        mount_a.unlink(ROOT_INODE, "sub", true),
        Err(VolumeClientError::NotEmpty(_))
    ));

    // Deleting an existing entry in a `complete_dirs` directory succeeds locally and is
    // immediately reflected in `lookup` and `readdir`.
    mount_a.unlink(sub.inode, "remove_me.txt", false).unwrap();
    assert!(matches!(
        mount_a.lookup(sub.inode, "remove_me.txt"),
        Err(VolumeClientError::NotFound(_))
    ));
    mount_a.unlink(sub.inode, "empty_sub", true).unwrap();
    assert!(matches!(
        mount_a.lookup(sub.inode, "empty_sub"),
        Err(VolumeClientError::NotFound(_))
    ));

    let local_names: Vec<String> = mount_a
        .readdir(sub.inode)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(local_names, vec!["keep.txt".to_owned()]);

    // Subsequent create + flush MUST commit cleanly with zero error.
    let after = mount_a.create(sub.inode, "after.txt", 0o644, 0, 0).unwrap();
    mount_a.flush_dir_batch(ROOT_INODE).unwrap();
    let dir_ep = mount_a.dir_lease(ROOT_INODE).unwrap();
    assert_eq!(
        mount_a.handle_dir_recall(ROOT_INODE, dir_ep).unwrap(),
        DirRecallOutcome::Released {
            dir_inode: ROOT_INODE,
            epoch: dir_ep,
            ops_flushed: 0,
        }
    );

    // Verify server state via second mount: `keep.txt` and `after.txt` exist; deleted entries gone.
    let server_names: Vec<String> = mount_b
        .readdir(sub.inode)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(
        server_names,
        vec!["after.txt".to_owned(), "keep.txt".to_owned()]
    );
    assert_eq!(
        mount_b.lookup(sub.inode, "after.txt").unwrap().inode,
        after.inode
    );
}

#[test]
fn concurrent_same_extent_writers_policy_comparison_and_disjoint_rebase() {
    // Helper: two live SharedWrite mounts each lock and write a disjoint 256-byte slot inside
    // page 0 (`[0..256)` vs `[256..512)`), then A unlocks first (v1 -> v2) and B unlocks second.
    let run_two_writer_case =
        |policy: ExtentConflictPolicy| -> (Result<(), VolumeClientError>, Vec<u8>) {
            let srv = MockVolumeServer::new(101);
            let blobs = MockBlobStore::new();

            let mount_a = SharedVolumeMount::mount(
                MountConfig::new(101, JobId::new(0, 1), PlacementEpoch(1))
                    .with_extent_conflict_policy(policy),
                Arc::clone(&srv),
                Arc::clone(&blobs),
                Arc::clone(&blobs),
            )
            .unwrap();
            let mount_b = SharedVolumeMount::mount(
                MountConfig::new(101, JobId::new(0, 2), PlacementEpoch(1))
                    .with_extent_conflict_policy(policy),
                Arc::clone(&srv),
                Arc::clone(&blobs),
                Arc::clone(&blobs),
            )
            .unwrap();

            // Seed 512-byte file at extent version 1.
            let attr = mount_a
                .create(ROOT_INODE, "slots.bin", 0o644, 0, 0)
                .unwrap();
            let h_init = mount_a
                .open(attr.inode, OpenFlags::EXCLUSIVE_WRITE)
                .unwrap();
            mount_a.write(h_init, 0, &vec![b'0'; 512]).unwrap();
            mount_a.close(h_init).unwrap();

            // Both mounts open concurrently under SharedWrite and take disjoint POSIX byte-range locks.
            let h_a = mount_a.open(attr.inode, OpenFlags::SHARED_WRITE).unwrap();
            let h_b = mount_b.open(attr.inode, OpenFlags::SHARED_WRITE).unwrap();
            assert_eq!(
                mount_a
                    .lock(attr.inode, 1, LockKind::Exclusive, 0, 256)
                    .unwrap(),
                LockResult::Acquired
            );
            assert_eq!(
                mount_b
                    .lock(attr.inode, 2, LockKind::Exclusive, 256, 256)
                    .unwrap(),
                LockResult::Acquired
            );

            // Both buffer disjoint sub-page writes based on extent version 1.
            mount_a.write(h_a, 0, &vec![b'A'; 256]).unwrap();
            mount_b.write(h_b, 256, &vec![b'B'; 256]).unwrap();

            // A publishes first (v1 -> v2), then B unlocks/publishes against stale base v1.
            mount_a.unlock(attr.inode, 1, 0, 256).unwrap();
            let b_res = mount_b.unlock(attr.inode, 2, 256, 256);

            let reader = SharedVolumeMount::mount(
                MountConfig::new(101, JobId::new(0, 3), PlacementEpoch(1)),
                Arc::clone(&srv),
                Arc::clone(&blobs),
                Arc::clone(&blobs),
            )
            .unwrap();
            let h_r = reader.open(attr.inode, OpenFlags::READ_ONLY).unwrap();
            let final_bytes = reader.read(h_r, 0, 512).unwrap();
            reader.close(h_r).unwrap();
            (b_res, final_bytes)
        };

    // 1. FailClosed: B fails with ExtentVersionConflict(1 vs 2); A's bytes stay intact.
    let (res_fail, bytes_fail) = run_two_writer_case(ExtentConflictPolicy::FailClosed);
    assert!(
        matches!(
            res_fail,
            Err(VolumeClientError::ExtentVersionConflict {
                file_offset: 0,
                expected: 1,
                actual: 2,
                ..
            })
        ),
        "FailClosed must reject stale base version, got {res_fail:?}"
    );
    assert_eq!(&bytes_fail[0..256], &vec![b'A'; 256][..]);
    assert_eq!(&bytes_fail[256..512], &vec![b'0'; 256][..]);

    // 2. LastPublishWins: B succeeds but SILENTLY CLOBBERS A's [0..256) back to stale '0's!
    let (res_lpw, bytes_lpw) = run_two_writer_case(ExtentConflictPolicy::LastPublishWins);
    assert!(res_lpw.is_ok());
    assert_eq!(&bytes_lpw[0..256], &vec![b'0'; 256][..]);
    assert_eq!(&bytes_lpw[256..512], &vec![b'B'; 256][..]);

    // 3. RebaseSubPage (default): B rebases ONLY [256..512) onto v2; BOTH slots survive intact!
    let (res_rebase, bytes_rebase) = run_two_writer_case(ExtentConflictPolicy::RebaseSubPage);
    assert!(
        res_rebase.is_ok(),
        "RebaseSubPage must succeed: {res_rebase:?}"
    );
    assert_eq!(&bytes_rebase[0..256], &vec![b'A'; 256][..]);
    assert_eq!(&bytes_rebase[256..512], &vec![b'B'; 256][..]);

    // 4. Multi-threaded 4-sandbox stress test on 4 disjoint 256-byte slots inside page 0.
    let srv = MockVolumeServer::new(102);
    let blobs = MockBlobStore::new();
    let seed = SharedVolumeMount::mount(
        MountConfig::new(102, JobId::new(0, 10), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let attr = seed
        .create(ROOT_INODE, "four-slots.bin", 0o644, 0, 0)
        .unwrap();
    let h_seed = seed.open(attr.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    seed.write(h_seed, 0, &vec![0u8; 1024]).unwrap();
    seed.close(h_seed).unwrap();

    let barrier = Arc::new(std::sync::Barrier::new(4));
    let mut handles = Vec::new();
    for slot in 0u64..4 {
        let srv_t = Arc::clone(&srv);
        let blobs_t = Arc::clone(&blobs);
        let barrier_t = Arc::clone(&barrier);
        let inode = attr.inode;
        handles.push(thread::spawn(move || {
            let mount = SharedVolumeMount::mount(
                MountConfig::new(102, JobId::new(0, 20 + slot), PlacementEpoch(1))
                    .with_extent_conflict_policy(ExtentConflictPolicy::RebaseSubPage),
                srv_t,
                Arc::clone(&blobs_t),
                blobs_t,
            )
            .unwrap();
            let h = mount.open(inode, OpenFlags::SHARED_WRITE).unwrap();
            for round in 1u8..=8 {
                let off = slot * 256;
                assert_eq!(
                    mount
                        .lock(inode, 100 + slot, LockKind::Exclusive, off, 256)
                        .unwrap(),
                    LockResult::Acquired
                );
                let fill = (slot as u8) * 16 + round;
                mount.write(h, off, &vec![fill; 256]).unwrap();
                barrier_t.wait();
                mount.unlock(inode, 100 + slot, off, 256).unwrap();
                barrier_t.wait();
            }
            mount.close(h).unwrap();
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let hr = seed.open(attr.inode, OpenFlags::READ_ONLY).unwrap();
    let final_page = seed.read(hr, 0, 1024).unwrap();
    seed.close(hr).unwrap();
    for slot in 0usize..4 {
        let expected_fill = (slot as u8) * 16 + 8;
        assert_eq!(
            &final_page[slot * 256..(slot + 1) * 256],
            &vec![expected_fill; 256][..],
            "slot {slot} lost its final write"
        );
    }
}

#[test]
fn rebase_subpage_handles_server_truncate_full_page_fast_path_retry_cap_and_resume_safety() {
    let srv = MockVolumeServer::new(103);
    let blobs = MockBlobStore::new();

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(103, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(103, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // (a) Server truncates file from 1024 -> 0 between B's write to [256..512) and publish.
    // Rebase must NOT resurrect pre-truncate bytes [0..256) or [512..1024).
    let f_trunc = mount_a
        .create(ROOT_INODE, "trunc.bin", 0o644, 0, 0)
        .unwrap();
    let h_init = mount_a
        .open(f_trunc.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(h_init, 0, &vec![b'Z'; 1024]).unwrap();
    mount_a.close(h_init).unwrap();

    let h_b = mount_b
        .open(f_trunc.inode, OpenFlags::SHARED_WRITE)
        .unwrap();
    mount_b.write(h_b, 256, &vec![b'B'; 256]).unwrap();

    // Mount A truncates file on the server to 0 (extent dropped -> version 0).
    mount_a.truncate(f_trunc.inode, 0).unwrap();

    // Mount B publishes: rebases onto empty server extent (v0), leaving [0..256)=0, [256..512)=B, size=512.
    mount_b.close(h_b).unwrap();
    let h_r = mount_a.open(f_trunc.inode, OpenFlags::READ_ONLY).unwrap();
    let after_trunc = mount_a.read(h_r, 0, 1024).unwrap();
    mount_a.close(h_r).unwrap();
    assert_eq!(after_trunc.len(), 512);
    assert_eq!(&after_trunc[0..256], &vec![0u8; 256][..]);
    assert_eq!(&after_trunc[256..512], &vec![b'B'; 256][..]);

    // (b) Full-page overwrite fast path: when B overwrites all 4096 bytes of page 0,
    // rebasing onto A's newer version performs ZERO BlobReader::read_extent calls!
    let f_full = mount_a.create(ROOT_INODE, "full.bin", 0o644, 0, 0).unwrap();
    let h_init = mount_a
        .open(f_full.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(h_init, 0, &vec![b'0'; 4096]).unwrap();
    mount_a.close(h_init).unwrap();

    let h_a = mount_a.open(f_full.inode, OpenFlags::SHARED_WRITE).unwrap();
    let h_b = mount_b.open(f_full.inode, OpenFlags::SHARED_WRITE).unwrap();
    mount_a.write(h_a, 0, &vec![b'A'; 4096]).unwrap();
    mount_b.write(h_b, 0, &vec![b'F'; 4096]).unwrap();
    mount_a.close(h_a).unwrap(); // v1 -> v2

    let reads_before = blobs.read_count();
    mount_b.close(h_b).unwrap(); // conflicts (v1 vs v2), rebases full-page with 0 blob reads -> v3!
    assert_eq!(
        blobs.read_count(),
        reads_before,
        "full-page overwrite rebase must not issue any BlobReader::read_extent calls"
    );
    let h_r = mount_a.open(f_full.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_a.read(h_r, 0, 4096).unwrap(), vec![b'F'; 4096]);
    mount_a.close(h_r).unwrap();

    // (c) Retry budget exhaustion (`max_conflict_rebase_retries = 0`) returns ExtentVersionConflict.
    let mount_cap = SharedVolumeMount::mount(
        MountConfig::new(103, JobId::new(0, 3), PlacementEpoch(1))
            .with_extent_conflict_policy(ExtentConflictPolicy::RebaseSubPage)
            .with_max_conflict_rebase_retries(0),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let h_a = mount_a.open(f_full.inode, OpenFlags::SHARED_WRITE).unwrap();
    let h_c = mount_cap
        .open(f_full.inode, OpenFlags::SHARED_WRITE)
        .unwrap();
    mount_a.write(h_a, 0, b"aaaa").unwrap();
    mount_cap.write(h_c, 64, b"cccc").unwrap();
    mount_a.close(h_a).unwrap();
    let err = mount_cap.publish_dirty(f_full.inode).unwrap_err();
    assert!(
        matches!(err, VolumeClientError::ExtentVersionConflict { .. }),
        "expected ExtentVersionConflict when retry cap is 0, got {err:?}"
    );
    let _ = mount_cap.close(h_c);

    // (d) Resumed SharedWrite dirty page (RVVS v1, subpage_ranges_exact == false) MUST fail
    // closed on conflict rather than overwriting the whole 4 KiB page!
    let f_res = mount_a
        .create(ROOT_INODE, "resumed.bin", 0o644, 0, 0)
        .unwrap();
    let h_init = mount_a
        .open(f_res.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(h_init, 0, &vec![b'0'; 512]).unwrap();
    mount_a.close(h_init).unwrap();

    let h_a = mount_a.open(f_res.inode, OpenFlags::SHARED_WRITE).unwrap();
    let h_b = mount_b.open(f_res.inode, OpenFlags::SHARED_WRITE).unwrap();
    mount_b.write(h_b, 256, &vec![b'B'; 256]).unwrap();
    let snap = mount_b.export_mount_state();

    // A advances file version 1 -> 2 while B checkpoints/resumes.
    mount_a.write(h_a, 0, &vec![b'A'; 256]).unwrap();
    mount_a.close(h_a).unwrap();

    let (resumed_b, revoked) = SharedVolumeMount::restore_resume(
        &snap,
        PlacementEpoch(2),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    assert!(revoked.is_empty());
    let err = resumed_b.publish_dirty(f_res.inode).unwrap_err();
    assert!(
        matches!(
            err,
            VolumeClientError::ExtentVersionConflict {
                file_offset: 0,
                expected: 1,
                actual: 2,
                ..
            }
        ),
        "resumed RVVS v1 dirty page without exact sub-page ranges must fail closed, got {err:?}"
    );
    // Verify A's bytes remain intact on the server.
    let h_r = mount_a.open(f_res.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(
        &mount_a.read(h_r, 0, 256).unwrap()[..],
        &vec![b'A'; 256][..]
    );
    mount_a.close(h_r).unwrap();
}

#[test]
fn flush_dir_batch_sets_snapshot_barrier_for_concurrent_writes_before_rebase() {
    struct HookedTransport {
        inner: Arc<MockVolumeServer>,
        on_publish_dir_batch: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl VolumeTransport for HookedTransport {
        fn send_request(
            &self,
            envelope: VolumeRequestEnvelope,
        ) -> Result<VolumeResponse, VolumeClientError> {
            if matches!(envelope.request, VolumeRequest::PublishDirBatch { .. })
                && let Some(hook) = self.on_publish_dir_batch.lock().unwrap().take()
            {
                hook();
            }
            self.inner.send_request(envelope)
        }
    }

    let srv = MockVolumeServer::new(104);
    let blobs = MockBlobStore::new();
    let hooked = Arc::new(HookedTransport {
        inner: Arc::clone(&srv),
        on_publish_dir_batch: Mutex::new(None),
    });

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(104, JobId::new(0, 1), PlacementEpoch(1)),
            Arc::clone(&hooked),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(104, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Create a file under a directory lease and write [0..128) locally (`gen = 1`).
    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let f = mount_a
        .create(ROOT_INODE, "batched.bin", 0o644, 0, 0)
        .unwrap();
    let h_a = mount_a.open(f.inode, OpenFlags::SHARED_WRITE).unwrap();
    mount_a.write(h_a, 0, &[b'1'; 128]).unwrap();

    // Inject a concurrent local write to [128..256) (`gen = 2`) while `PublishDirBatch` is in flight!
    let mount_a_hook = Arc::clone(&mount_a);
    *hooked.on_publish_dir_batch.lock().unwrap() = Some(Box::new(move || {
        mount_a_hook.write(h_a, 128, &[b'2'; 128]).unwrap();
    }));

    // Flush the dir batch: commits [0..128) at v1 while [128..256) stays dirty with `base_version=1`.
    mount_a.flush_dir_batch(ROOT_INODE).unwrap();
    assert_eq!(mount_a.dirty_bytes(f.inode), 256);

    // Mount B now opens the published file and updates [0..128) to 'B' (v1 -> v2).
    let h_b = mount_b.open(f.inode, OpenFlags::SHARED_WRITE).unwrap();
    mount_b.write(h_b, 0, &[b'B'; 128]).unwrap();
    mount_b.close(h_b).unwrap();

    // Mount A now publishes its remaining dirty write [128..256):
    // RebaseSubPage MUST re-apply ONLY [128..256) and preserve Mount B's [0..128) = 'B'!
    mount_a.close(h_a).unwrap();

    let h_r = mount_b.open(f.inode, OpenFlags::READ_ONLY).unwrap();
    let final_bytes = mount_b.read(h_r, 0, 256).unwrap();
    mount_b.close(h_r).unwrap();
    assert_eq!(&final_bytes[0..128], &vec![b'B'; 128][..]);
    assert_eq!(&final_bytes[128..256], &vec![b'2'; 128][..]);
}

#[test]
fn flush_all_and_release_idle_flushes_dirs_publishes_dirty_and_releases_leases() {
    let srv = MockVolumeServer::new(105);
    let blobs = MockBlobStore::new();
    let cfg = MountConfig::new(105, JobId::new(0, 1), PlacementEpoch(1))
        .with_fsync_mode(VolumeFsyncMode::LocalOnly);
    let mount_a = SharedVolumeMount::mount(
        cfg,
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Create a subdirectory and hold directory leases on both root and subdir.
    let sub = mount_a.mkdir(ROOT_INODE, "sub", 0o755, 0, 0).unwrap();
    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let root_file = mount_a.create(ROOT_INODE, "root.txt", 0o644, 0, 0).unwrap();
    let hr = mount_a
        .open(root_file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(hr, 0, b"from-root-lease").unwrap();
    mount_a.close(hr).unwrap();

    mount_a.acquire_dir_lease(sub.inode).unwrap();
    let sub_file = mount_a.create(sub.inode, "sub.txt", 0o644, 0, 0).unwrap();
    let hs = mount_a
        .open(sub_file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(hs, 0, b"from-sub-lease").unwrap();
    mount_a.close(hs).unwrap();

    // Also create a standalone file outside a dir lease so it holds a file write lease + dirty data.
    let extra = mount_a
        .create(ROOT_INODE, "extra.txt", 0o644, 0, 0)
        .unwrap();
    mount_a.flush_dir_batch(ROOT_INODE).unwrap();
    let he = mount_a
        .open(extra.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(he, 0, b"extra-dirty").unwrap();
    mount_a.close(he).unwrap();

    let before = mount_a.export_mount_state();
    assert_eq!(before.held_dir_leases.len(), 2);
    assert!(!before.dirty_inodes.is_empty());

    mount_a.flush_all_and_release_idle().unwrap();

    let after = mount_a.export_mount_state();
    assert!(after.held_dir_leases.is_empty(), "{after:?}");
    assert!(after.held_file_leases.is_empty(), "{after:?}");
    assert!(after.dirty_inodes.is_empty(), "{after:?}");
    assert!(after.open_handles.is_empty(), "{after:?}");

    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(105, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    for (parent, name, expected) in [
        (ROOT_INODE, "root.txt", b"from-root-lease".as_slice()),
        (sub.inode, "sub.txt", b"from-sub-lease".as_slice()),
        (ROOT_INODE, "extra.txt", b"extra-dirty".as_slice()),
    ] {
        let attr = mount_b.lookup(parent, name).unwrap();
        let h = mount_b.open(attr.inode, OpenFlags::READ_ONLY).unwrap();
        let got = mount_b.read(h, 0, expected.len()).unwrap();
        mount_b.close(h).unwrap();
        assert_eq!(got, expected);
    }
}

#[test]
fn release_idle_leases_reports_rpc_failure_and_retries_pending() {
    use std::sync::atomic::AtomicBool;

    struct FailReleaseTransport {
        inner: Arc<MockVolumeServer>,
        fail_release_dir: AtomicBool,
        fail_publish: AtomicBool,
        fail_release_file: AtomicBool,
    }

    impl VolumeTransport for FailReleaseTransport {
        fn send_request(
            &self,
            envelope: VolumeRequestEnvelope,
        ) -> Result<VolumeResponse, VolumeClientError> {
            if matches!(envelope.request, VolumeRequest::ReleaseDirLease { .. })
                && self.fail_release_dir.load(Ordering::Relaxed)
            {
                return Err(VolumeClientError::Remote {
                    code: rvisor_warden_volume::wire_code::IO,
                    message: "injected release-dir failure".into(),
                });
            }
            if matches!(envelope.request, VolumeRequest::Publish { .. })
                && self.fail_publish.load(Ordering::Relaxed)
            {
                return Err(VolumeClientError::Remote {
                    code: rvisor_warden_volume::wire_code::IO,
                    message: "injected publish failure".into(),
                });
            }
            if matches!(envelope.request, VolumeRequest::ReleaseLease { .. })
                && self.fail_release_file.load(Ordering::Relaxed)
            {
                return Err(VolumeClientError::Remote {
                    code: rvisor_warden_volume::wire_code::IO,
                    message: "injected release-file failure".into(),
                });
            }
            self.inner.send_request(envelope)
        }
    }

    let srv = MockVolumeServer::new(106);
    let blobs = MockBlobStore::new();
    let transport = Arc::new(FailReleaseTransport {
        inner: Arc::clone(&srv),
        fail_release_dir: AtomicBool::new(true),
        fail_publish: AtomicBool::new(false),
        fail_release_file: AtomicBool::new(false),
    });
    let cfg = MountConfig::new(106, JobId::new(0, 1), PlacementEpoch(1))
        .with_fsync_mode(VolumeFsyncMode::LocalOnly);
    let mount = SharedVolumeMount::mount(
        cfg,
        Arc::clone(&transport),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let f = mount.create(ROOT_INODE, "a.txt", 0o644, 0, 0).unwrap();
    let h = mount.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount.write(h, 0, b"abc").unwrap();
    mount.close(h).unwrap();

    // Flush the dir batch first so only the empty dir lease remains for `release_idle_leases`.
    mount.sync_mount().unwrap();
    let err = mount.release_idle_leases().unwrap_err();
    assert!(matches!(err, VolumeClientError::Remote { .. }), "{err:?}");
    // Unconfirmed release must be retained in pending_releases, not forgotten.
    assert_eq!(mount.debug_recall_state_counts().4, 1);

    transport.fail_release_dir.store(false, Ordering::Relaxed);
    mount.release_idle_leases().unwrap();
    assert!(mount.export_mount_state().held_dir_leases.is_empty());
    assert_eq!(mount.debug_recall_state_counts().4, 0);

    // Leave a closed file with dirty data + held file lease by failing Publish on close,
    // publish it via sync_mount while ReleaseLease fails, then verify release_idle_leases
    // reports the pending ReleaseLease failure and confirms it on retry.
    let h2 = mount.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount.write(h2, 0, b"xyz").unwrap();
    transport.fail_publish.store(true, Ordering::Relaxed);
    assert!(mount.close(h2).is_err());
    transport.fail_publish.store(false, Ordering::Relaxed);
    transport.fail_release_file.store(true, Ordering::Relaxed);

    mount.sync_mount().unwrap();
    let err = mount.release_idle_leases().unwrap_err();
    assert!(matches!(err, VolumeClientError::Remote { .. }), "{err:?}");
    assert_eq!(mount.debug_recall_state_counts().4, 1);

    transport.fail_release_file.store(false, Ordering::Relaxed);
    mount.release_idle_leases().unwrap();
    let state = mount.export_mount_state();
    assert!(state.held_file_leases.is_empty());
    assert!(state.dirty_inodes.is_empty());
    assert_eq!(mount.debug_recall_state_counts().4, 0);
}

#[test]
fn poll_recalls_skipped_when_no_leases_held_and_active_while_leased() {
    struct DrainCountingTransport {
        inner: Arc<MockVolumeServer>,
        drain_calls: AtomicUsize,
        pushed: Mutex<Vec<RecallNotice>>,
    }

    impl VolumeTransport for DrainCountingTransport {
        fn send_request(
            &self,
            envelope: VolumeRequestEnvelope,
        ) -> Result<VolumeResponse, VolumeClientError> {
            self.inner.send_request(envelope)
        }

        fn drain_recalls(&self) -> Result<Vec<RecallNotice>, VolumeClientError> {
            self.drain_calls.fetch_add(1, Ordering::AcqRel);
            Ok(std::mem::take(&mut *self.pushed.lock().unwrap()))
        }
    }

    let count_poll_recalls = |srv: &MockVolumeServer| -> usize {
        srv.rpc_log()
            .iter()
            .filter(|r| matches!(r.request, VolumeRequest::PollRecalls { .. }))
            .count()
    };

    let srv = MockVolumeServer::new(105);
    let blobs = MockBlobStore::new();
    let transport = Arc::new(DrainCountingTransport {
        inner: Arc::clone(&srv),
        drain_calls: AtomicUsize::new(0),
        pushed: Mutex::new(Vec::new()),
    });
    let job = JobId::new(0, 1);

    let mount = SharedVolumeMount::mount(
        MountConfig::new(105, job, PlacementEpoch(1)),
        Arc::clone(&transport),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // 1. No leases held: poll_and_handle_recalls(true) sends ZERO PollRecalls RPCs,
    //    while still draining transport-pushed notices.
    transport
        .pushed
        .lock()
        .unwrap()
        .push(RecallNotice::FileRecall {
            volume_id: 105,
            inode: 9999,
            epoch: 1,
            reason: RecallReason::ExclusiveConflict,
        });
    let drained_outcomes = mount.poll_and_handle_recalls(true).unwrap();
    assert_eq!(count_poll_recalls(&srv), 0);
    assert_eq!(transport.drain_calls.load(Ordering::Acquire), 1);
    assert_eq!(
        drained_outcomes,
        vec![RecallOutcome::File(FileRecallOutcome::AlreadyReleased {
            inode: 9999,
            epoch: 1,
        })]
    );

    // Create a file and perform read-only open/read/close: still zero leases -> zero PollRecalls.
    let file = mount.create(ROOT_INODE, "idle.txt", 0o644, 0, 0).unwrap();
    let hr = mount.open(file.inode, OpenFlags::READ_ONLY).unwrap();
    assert!(mount.read(hr, 0, 64).unwrap().is_empty());
    mount.close(hr).unwrap();
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), 0);
    assert_eq!(transport.drain_calls.load(Ordering::Acquire), 2);

    // 2. Exclusive file lease: polls PollRecalls and handles pending recall; stops after release.
    let hw = mount.open(file.inode, OpenFlags::READ_WRITE).unwrap();
    let (mode, ex_epoch) = mount.file_lease(file.inode).expect("exclusive lease held");
    assert_eq!(mode, LeaseMode::Exclusive);

    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), 1);

    // Queue a pending file recall and confirm poll_and_handle_recalls(true) handles it.
    mount.write(hw, 0, b"dirty-before-recall").unwrap();
    srv.queue_recall(
        job,
        RecallNotice::FileRecall {
            volume_id: 105,
            inode: file.inode,
            epoch: ex_epoch,
            reason: RecallReason::ExclusiveConflict,
        },
    );
    let outcomes = mount.poll_and_handle_recalls(true).unwrap();
    assert_eq!(count_poll_recalls(&srv), 2);
    assert!(matches!(
        outcomes.as_slice(),
        [RecallOutcome::File(FileRecallOutcome::Released { inode, epoch, .. })]
            if *inode == file.inode && *epoch == ex_epoch
    ));
    assert!(mount.file_lease(file.inode).is_none());

    // After the file lease was released by recall, polling stops.
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), 2);
    mount.close(hw).unwrap();

    // 3. SharedWrite file lease: polls while held, stops after idle release on close.
    let hsw = mount.open(file.inode, OpenFlags::SHARED_WRITE).unwrap();
    assert_eq!(
        mount.file_lease(file.inode).map(|(m, _)| m),
        Some(LeaseMode::SharedWrite)
    );
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), 3);

    mount.close(hsw).unwrap();
    assert!(mount.file_lease(file.inode).is_none());
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), 3);

    // 4. Directory lease: polls while held, handles DirRecall, stops after release.
    let dir_epoch = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), 4);

    let _batched = mount
        .create(ROOT_INODE, "under_dir_lease.txt", 0o644, 0, 0)
        .unwrap();
    srv.queue_recall(
        job,
        RecallNotice::DirRecall {
            volume_id: 105,
            dir_inode: ROOT_INODE,
            epoch: dir_epoch,
            reason: RecallReason::DirLookup,
        },
    );
    let dir_outcomes = mount.poll_and_handle_recalls(true).unwrap();
    assert_eq!(count_poll_recalls(&srv), 5);
    assert!(matches!(
        dir_outcomes.as_slice(),
        [RecallOutcome::Dir(DirRecallOutcome::Released { dir_inode, epoch, ops_flushed: 1 })]
            if *dir_inode == ROOT_INODE && *epoch == dir_epoch
    ));
    assert!(mount.dir_lease(ROOT_INODE).is_none());

    // After the directory lease was released, polling stops.
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), 5);

    // 5. Restored mount from snapshot: restore_resume keeps polling for surviving leases,
    //    while restore_clone strips leases and sends zero PollRecalls.
    let _hw_snap = mount.open(file.inode, OpenFlags::READ_WRITE).unwrap();
    let snap = mount.export_mount_state();

    let cloned = SharedVolumeMount::restore_clone(
        &snap,
        JobId::new(0, 99),
        PlacementEpoch(2),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let polls_before_clone = count_poll_recalls(&srv);
    assert!(cloned.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), polls_before_clone);

    let (resumed, revoked) = SharedVolumeMount::restore_resume(
        &snap,
        PlacementEpoch(2),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    assert!(revoked.is_empty());
    let polls_before_resume = count_poll_recalls(&srv);
    assert!(resumed.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), polls_before_resume + 1);
}

#[test]
fn poll_recalls_still_polls_while_lease_acquire_is_in_flight() {
    struct AcquireHookTransport {
        inner: Arc<MockVolumeServer>,
        on_acquire_file: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        on_acquire_dir: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        on_publish: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        fail_next_release: Mutex<bool>,
    }

    impl VolumeTransport for AcquireHookTransport {
        fn send_request(
            &self,
            envelope: VolumeRequestEnvelope,
        ) -> Result<VolumeResponse, VolumeClientError> {
            match envelope.request {
                VolumeRequest::AcquireLease { .. } => {
                    if let Some(hook) = self.on_acquire_file.lock().unwrap().take() {
                        hook();
                    }
                }
                VolumeRequest::AcquireDirLease { .. } => {
                    if let Some(hook) = self.on_acquire_dir.lock().unwrap().take() {
                        hook();
                    }
                }
                VolumeRequest::Publish { .. } => {
                    if let Some(hook) = self.on_publish.lock().unwrap().take() {
                        hook();
                    }
                }
                VolumeRequest::ReleaseLease { .. } => {
                    let mut flag = self.fail_next_release.lock().unwrap();
                    if *flag {
                        *flag = false;
                        return Err(VolumeClientError::Timeout);
                    }
                }
                _ => {}
            }
            self.inner.send_request(envelope)
        }
    }

    let count_poll_recalls = |srv: &MockVolumeServer| -> usize {
        srv.rpc_log()
            .iter()
            .filter(|r| matches!(r.request, VolumeRequest::PollRecalls { .. }))
            .count()
    };

    let srv = MockVolumeServer::new(106);
    let blobs = MockBlobStore::new();
    let hooked = Arc::new(AcquireHookTransport {
        inner: Arc::clone(&srv),
        on_acquire_file: Mutex::new(None),
        on_acquire_dir: Mutex::new(None),
        on_publish: Mutex::new(None),
        fail_next_release: Mutex::new(false),
    });

    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(106, JobId::new(0, 1), PlacementEpoch(1)),
            Arc::clone(&hooked),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let file = mount
        .create(ROOT_INODE, "inflight.txt", 0o644, 0, 0)
        .unwrap();

    // Baseline: idle mount does not poll.
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), 0);

    // While AcquireLease is in flight, a concurrent poll_and_handle_recalls(true) MUST poll.
    let mount_for_file = Arc::clone(&mount);
    *hooked.on_acquire_file.lock().unwrap() = Some(Box::new(move || {
        mount_for_file.poll_and_handle_recalls(true).unwrap();
    }));
    let hw = mount.open(file.inode, OpenFlags::READ_WRITE).unwrap();
    assert_eq!(count_poll_recalls(&srv), 1);

    // While a lease is marked `recalling == true` (during recall publish before ReleaseLease),
    // poll_and_handle_recalls(true) MUST still poll.
    mount.write(hw, 0, b"recalling-data").unwrap();
    let (_, ex_epoch) = mount.file_lease(file.inode).unwrap();
    let mount_for_recall = Arc::clone(&mount);
    *hooked.on_publish.lock().unwrap() = Some(Box::new(move || {
        mount_for_recall.poll_and_handle_recalls(true).unwrap();
    }));
    // Also fail ReleaseLease once with Timeout: local usability is dropped immediately,
    // and the next poll_and_handle_recalls(true) retries the pending release so polling stops.
    *hooked.fail_next_release.lock().unwrap() = true;
    assert!(matches!(
        mount.handle_file_recall(file.inode, ex_epoch),
        Err(VolumeClientError::Timeout)
    ));
    assert_eq!(count_poll_recalls(&srv), 2);
    assert!(mount.file_lease(file.inode).is_none());
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), 2);
    mount.close(hw).unwrap();

    // After release, idle again -> zero new polls.
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), 2);

    // While AcquireDirLease is in flight, a concurrent poll_and_handle_recalls(true) MUST poll.
    let mount_for_dir = Arc::clone(&mount);
    *hooked.on_acquire_dir.lock().unwrap() = Some(Box::new(move || {
        mount_for_dir.poll_and_handle_recalls(true).unwrap();
    }));
    let dir_ep = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    assert_eq!(count_poll_recalls(&srv), 3);
    mount.handle_dir_recall(ROOT_INODE, dir_ep).unwrap();

    // After dir lease release, idle again -> zero new polls.
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls(&srv), 3);
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum FaultMode {
    BeforeApply,
    AfterApply,
}

type FaultDecider = Box<dyn FnMut(&VolumeRequest) -> Option<(FaultMode, VolumeClientError)> + Send>;

#[derive(Default)]
struct FaultHookState {
    acquire_file_faults: VecDeque<(FaultMode, VolumeClientError)>,
    acquire_dir_faults: VecDeque<(FaultMode, VolumeClientError)>,
    acquire_file_override_responses: VecDeque<VolumeResponse>,
    acquire_dir_override_responses: VecDeque<VolumeResponse>,
    release_file_faults: VecDeque<(FaultMode, VolumeClientError)>,
    release_dir_faults: VecDeque<(FaultMode, VolumeClientError)>,
    getattr_faults: VecDeque<(FaultMode, VolumeClientError)>,
    handover_locks_faults: VecDeque<(FaultMode, VolumeClientError)>,
    publish_dir_batch_faults: VecDeque<(FaultMode, VolumeClientError)>,
    fault_decider: Option<FaultDecider>,
    extra_open_session_revoked: Vec<HeldLease>,
    on_before_acquire_file: Option<Box<dyn FnOnce() + Send>>,
    on_after_acquire_file: Option<Box<dyn FnOnce(LeaseEpoch) + Send>>,
    on_after_acquire_dir: Option<Box<dyn FnOnce(DirLeaseEpoch) + Send>>,
    on_before_getattr: Option<Box<dyn FnOnce() + Send>>,
    on_after_getattr: Option<Box<dyn FnOnce() + Send>>,
    on_before_publish: Option<Box<dyn FnOnce() + Send>>,
    on_before_publish_dir_batch: Option<Box<dyn FnOnce() + Send>>,
    on_before_truncate: Option<Box<dyn FnOnce() + Send>>,
    on_before_release_file: Option<Box<dyn FnOnce() + Send>>,
    on_before_release_dir: Option<Box<dyn FnOnce() + Send>>,
    on_before_handover_locks: Option<Box<dyn FnOnce() + Send>>,
    pushed_recalls: Vec<RecallNotice>,
}

struct FailingBlobUploader {
    inner: Arc<MockBlobStore>,
    fail_uploads: AtomicBool,
}

impl FailingBlobUploader {
    fn new(inner: Arc<MockBlobStore>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            fail_uploads: AtomicBool::new(false),
        })
    }

    fn set_fail_uploads(&self, fail: bool) {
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

struct FaultHookTransport {
    inner: Arc<MockVolumeServer>,
    state: Mutex<FaultHookState>,
}

impl FaultHookTransport {
    fn new(inner: Arc<MockVolumeServer>) -> Arc<Self> {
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

fn count_poll_recalls_on(srv: &MockVolumeServer) -> usize {
    srv.rpc_log()
        .iter()
        .filter(|r| matches!(r.request, VolumeRequest::PollRecalls { .. }))
        .count()
}

#[test]
fn idle_release_timeout_after_commit_drops_local_lease_and_stops_polling() {
    let srv = MockVolumeServer::new(201);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(201, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(201, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount_a.create(ROOT_INODE, "f.txt", 0o644, 0, 0).unwrap();
    let h_a = mount_a.open(file.inode, OpenFlags::READ_WRITE).unwrap();
    mount_a.write(h_a, 0, b"v1").unwrap();

    // ReleaseLease commits on server, then reply times out before Mount A sees Unit.
    transport_a
        .state
        .lock()
        .unwrap()
        .release_file_faults
        .push_back((FaultMode::AfterApply, VolumeClientError::Timeout));
    assert_eq!(mount_a.close(h_a), Err(VolumeClientError::Timeout));
    assert!(
        mount_a.file_lease(file.inode).is_none(),
        "local lease must be unusable once ReleaseLease has been attempted"
    );
    assert!(mount_a.session().held_leases().is_empty());

    // Mount B writes v2 (no recall because server already committed A's release) and takes a
    // service-level exclusive lock on [0..4096).
    let h_b = mount_b.open(file.inode, OpenFlags::READ_WRITE).unwrap();
    mount_b.write(h_b, 0, b"v2-from-b").unwrap();
    mount_b.close(h_b).unwrap();
    assert_eq!(
        mount_b
            .lock(file.inode, 77, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );

    // Mount A opens READ_ONLY: must revalidate from service and see v2 (not stale v1).
    let h_a_ro = mount_a.open(file.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_a.read(h_a_ro, 0, 64).unwrap(), b"v2-from-b");
    mount_a.close(h_a_ro).unwrap();

    // Mount A tries to lock: must NOT grant a local lock from cache; must hit service and contend.
    assert_eq!(
        mount_a
            .lock(file.inode, 88, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Contended
    );

    // Next poll retries the pending ReleaseLease (server answers StaleLeaseEpoch), clearing it;
    // polling then stops.
    let polls_before = count_poll_recalls_on(&srv);
    let releases_before = srv
        .rpc_log()
        .iter()
        .filter(|r| matches!(r.request, VolumeRequest::ReleaseLease { .. }))
        .count();
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    let releases_after = srv
        .rpc_log()
        .iter()
        .filter(|r| matches!(r.request, VolumeRequest::ReleaseLease { .. }))
        .count();
    assert_eq!(
        releases_after,
        releases_before + 1,
        "poll_and_handle_recalls(true) must retry the unconfirmed ReleaseLease"
    );
    assert_eq!(count_poll_recalls_on(&srv), polls_before);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_before);

    mount_b.unlock(file.inode, 77, 0, 4096).unwrap();
}

#[test]
fn dir_recall_release_timeout_before_and_after_commit_drops_lease_and_retries() {
    let srv = MockVolumeServer::new(202);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(202, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(202, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    for (case_idx, fault_mode) in [FaultMode::AfterApply, FaultMode::BeforeApply]
        .into_iter()
        .enumerate()
    {
        let dir_ep = mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let batched_name = format!("batched_{case_idx}.txt");
        mount_a
            .create(ROOT_INODE, &batched_name, 0o644, 0, 0)
            .unwrap();

        srv.queue_recall(
            job_a,
            RecallNotice::DirRecall {
                volume_id: 202,
                dir_inode: ROOT_INODE,
                epoch: dir_ep,
                reason: RecallReason::DirMutation,
            },
        );
        transport_a
            .state
            .lock()
            .unwrap()
            .release_dir_faults
            .push_back((fault_mode, VolumeClientError::Timeout));

        // Poll drains recall, flushes batched_name, and times out on ReleaseDirLease.
        assert_eq!(
            mount_a.poll_and_handle_recalls(true),
            Err(VolumeClientError::Timeout)
        );
        assert!(
            mount_a.dir_lease(ROOT_INODE).is_none(),
            "dir lease must be unusable immediately after ReleaseDirLease attempt (case {case_idx})"
        );
        assert!(mount_a.session().held_leases().is_empty());

        // Subsequent create must go directly to the service (NOT locally batched against dead lease).
        let log_start = srv.rpc_log().len();
        let direct_name = format!("direct_{case_idx}.txt");
        mount_a
            .create(ROOT_INODE, &direct_name, 0o644, 0, 0)
            .unwrap();
        assert_eq!(mount_a.pending_dir_ops(ROOT_INODE), 0);
        assert!(
            srv.rpc_log()[log_start..].iter().any(
                |r| matches!(&r.request, VolumeRequest::Create { name, .. } if name == &direct_name)
            ),
            "create after failed ReleaseDirLease must issue Create RPC to service (case {case_idx})"
        );
        match fault_mode {
            FaultMode::AfterApply => {
                assert!(mount_b.lookup(ROOT_INODE, &direct_name).is_ok());
            }
            FaultMode::BeforeApply => {
                assert_eq!(
                    mount_b.lookup(ROOT_INODE, &direct_name),
                    Err(VolumeClientError::DirLeasePendingRecall {
                        dir_inode: ROOT_INODE,
                        holder_job_id: job_a,
                    })
                );
                assert!(mount_a.lookup(ROOT_INODE, &direct_name).is_ok());
            }
        }

        // Next poll retries ReleaseDirLease (StaleLeaseEpoch on AfterApply, Unit on BeforeApply),
        // freeing the lease on the server and stopping PollRecalls.
        let polls_before = count_poll_recalls_on(&srv);
        assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
        assert!(!srv.has_dir_lease(ROOT_INODE, job_a));
        assert!(mount_b.lookup(ROOT_INODE, &direct_name).is_ok());
        assert_eq!(count_poll_recalls_on(&srv), polls_before);
        assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
        assert_eq!(count_poll_recalls_on(&srv), polls_before);
    }
}

#[test]
fn file_recall_via_poll_timeout_retries_on_next_poll_and_stops() {
    let srv = MockVolumeServer::new(203);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(203, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(203, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount_a.create(ROOT_INODE, "rec.txt", 0o644, 0, 0).unwrap();
    let hw = mount_a
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(hw, 0, b"payload-before-recall").unwrap();

    // Contender B triggers a FileRecall on the service.
    assert!(matches!(
        mount_b.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { .. })
    ));

    // Inject Timeout before apply on ReleaseLease once.
    transport_a
        .state
        .lock()
        .unwrap()
        .release_file_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));

    // First poll_and_handle_recalls(true) drains the recall, publishes dirty bytes, and times out
    // on ReleaseLease. Local usability is dropped immediately, server still holds the lease.
    assert_eq!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::Timeout)
    );
    assert_eq!(count_poll_recalls_on(&srv), 1);
    assert!(mount_a.file_lease(file.inode).is_none());
    assert!(mount_a.session().held_leases().is_empty());
    assert!(srv.has_file_lease(file.inode, job_a));

    // Second poll_and_handle_recalls(true) retries ReleaseLease, completes it, and stops polling.
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert!(!srv.has_file_lease(file.inode, job_a));
    assert_eq!(count_poll_recalls_on(&srv), 1);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), 1);

    // Mount B can now acquire Exclusive immediately and read published bytes.
    let hb = mount_b
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    assert_eq!(mount_b.read(hb, 0, 64).unwrap(), b"payload-before-recall");
    mount_b.close(hb).unwrap();
    mount_a.close(hw).unwrap();
}

#[test]
fn publish_conflict_release_timeout_leaves_no_session_orphan_and_stops_polling() {
    let srv = MockVolumeServer::new(204);
    let blobs = MockBlobStore::new();

    let parent = SharedVolumeMount::mount(
        MountConfig::new(204, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = parent
        .create(ROOT_INODE, "conflict.bin", 0o644, 0, 0)
        .unwrap();
    let h0 = parent.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    parent.write(h0, 0, b"v1-base").unwrap();
    parent.close(h0).unwrap();

    // Parent dirties page 0 at base_version 1, snapshots, then publishes v2.
    let h1 = parent.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    parent.write(h1, 0, b"v2-from-parent").unwrap();
    let snap = parent.export_mount_state();
    parent.close(h1).unwrap();

    // Clone inherits strict dirty page (base_version=1) over server v2.
    let clone_job = JobId::new(0, 2);
    let transport_clone = FaultHookTransport::new(Arc::clone(&srv));
    let clone = SharedVolumeMount::restore_clone(
        &snap,
        clone_job,
        PlacementEpoch(1),
        Arc::clone(&transport_clone),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Fail the conflict-path ReleaseLease once with Timeout before apply.
    transport_clone
        .state
        .lock()
        .unwrap()
        .release_file_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));

    let err = clone.publish_dirty(file.inode).unwrap_err();
    assert!(matches!(
        err,
        VolumeClientError::ExtentVersionConflict {
            inode,
            file_offset: 0,
            expected: 1,
            actual: 2,
        } if inode == file.inode
    ));

    // No orphan in session.held_leases; server lease is released on next poll, then polling stops.
    assert!(
        clone.session().held_leases().is_empty(),
        "conflict path must not leave an orphan lease in session.held_leases"
    );
    assert!(srv.has_file_lease(file.inode, clone_job));

    let polls_before = count_poll_recalls_on(&srv);
    assert!(clone.poll_and_handle_recalls(true).unwrap().is_empty());
    assert!(!srv.has_file_lease(file.inode, clone_job));
    assert_eq!(count_poll_recalls_on(&srv), polls_before);
    assert!(clone.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_before);
}

#[test]
fn stale_epoch_and_reopen_revocation_for_old_epoch_preserve_newer_lease() {
    let srv = MockVolumeServer::new(205);
    let blobs = MockBlobStore::new();
    let transport = FaultHookTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 1);

    let mount = SharedVolumeMount::mount(
        MountConfig::new(205, job, PlacementEpoch(1)),
        Arc::clone(&transport),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount.create(ROOT_INODE, "ep.txt", 0o644, 0, 0).unwrap();

    // Acquire and release E1, then acquire newer E2.
    let h1 = mount.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, e1) = mount.file_lease(file.inode).unwrap();
    mount.close(h1).unwrap();

    let h2 = mount.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, e2) = mount.file_lease(file.inode).unwrap();
    assert!(e2 > e1);

    // Acquire and release D1, then acquire newer D2.
    let d1 = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    mount.handle_dir_recall(ROOT_INODE, d1).unwrap();
    let d2 = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    assert!(d2 > d1);

    // 1. Stale-epoch recalls for old epochs E1 / D1 must not untrack or clear E2 / D2.
    assert_eq!(
        mount.handle_file_recall(file.inode, e1).unwrap(),
        FileRecallOutcome::AlreadyReleased {
            inode: file.inode,
            epoch: e1,
        }
    );
    assert_eq!(
        mount.handle_dir_recall(ROOT_INODE, d1).unwrap(),
        DirRecallOutcome::AlreadyReleased {
            dir_inode: ROOT_INODE,
            epoch: d1,
        }
    );
    assert_eq!(
        mount.file_lease(file.inode),
        Some((LeaseMode::Exclusive, e2))
    );
    assert!(!mount.is_lease_revoked(file.inode));
    assert_eq!(mount.dir_lease(ROOT_INODE), Some(d2));
    assert!(mount.session().held_leases().contains(&HeldLease::File {
        inode: file.inode,
        mode: LeaseMode::Exclusive,
        epoch: e2,
    }));
    assert!(mount.session().held_leases().contains(&HeldLease::Dir {
        dir_inode: ROOT_INODE,
        epoch: d2,
    }));

    // 2. Reopen-time revocation reporting old epochs E1 / D1 (both on explicit reconnect and
    //    automatic reopen) must not untrack or clear newer E2 / D2.
    transport
        .state
        .lock()
        .unwrap()
        .extra_open_session_revoked
        .extend([
            HeldLease::File {
                inode: file.inode,
                mode: LeaseMode::Exclusive,
                epoch: e1,
            },
            HeldLease::Dir {
                dir_inode: ROOT_INODE,
                epoch: d1,
            },
        ]);
    let rec = mount.reconnect(PlacementEpoch(2)).unwrap();
    assert_eq!(rec.revoked_leases.len(), 2);
    assert_eq!(
        mount.file_lease(file.inode),
        Some((LeaseMode::Exclusive, e2))
    );
    assert!(!mount.is_lease_revoked(file.inode));
    assert_eq!(mount.dir_lease(ROOT_INODE), Some(d2));
    assert!(mount.session().held_leases().contains(&HeldLease::File {
        inode: file.inode,
        mode: LeaseMode::Exclusive,
        epoch: e2,
    }));
    assert!(mount.session().held_leases().contains(&HeldLease::Dir {
        dir_inode: ROOT_INODE,
        epoch: d2,
    }));

    // Also verify automatic reopen_if_unchanged + reconcile_session_revocations.
    transport
        .state
        .lock()
        .unwrap()
        .extra_open_session_revoked
        .extend([
            HeldLease::File {
                inode: file.inode,
                mode: LeaseMode::Exclusive,
                epoch: e1,
            },
            HeldLease::Dir {
                dir_inode: ROOT_INODE,
                epoch: d1,
            },
        ]);
    srv.set_disconnect_before_apply(1);
    let _ = mount.lookup(ROOT_INODE, "ep.txt").unwrap();
    assert_eq!(
        mount.file_lease(file.inode),
        Some((LeaseMode::Exclusive, e2))
    );
    assert!(!mount.is_lease_revoked(file.inode));
    assert_eq!(mount.dir_lease(ROOT_INODE), Some(d2));
    assert!(mount.session().held_leases().contains(&HeldLease::File {
        inode: file.inode,
        mode: LeaseMode::Exclusive,
        epoch: e2,
    }));
    assert!(mount.session().held_leases().contains(&HeldLease::Dir {
        dir_inode: ROOT_INODE,
        epoch: d2,
    }));

    mount.close(h2).unwrap();
    mount.handle_dir_recall(ROOT_INODE, d2).unwrap();
}

#[test]
fn untracked_recall_notice_sends_release_without_in_flight_acquire() {
    let srv = MockVolumeServer::new(206);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(206, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(206, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount_a
        .create(ROOT_INODE, "orphan.txt", 0o644, 0, 0)
        .unwrap();

    // Create an orphan file lease directly on the server (untracked in mount_a's cache/session).
    let orphan_file_epoch = match mount_a
        .session()
        .call(VolumeRequest::AcquireLease {
            inode: file.inode,
            mode: LeaseMode::Exclusive,
        })
        .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected response: {other:?}"),
    };
    assert!(mount_a.file_lease(file.inode).is_none());
    assert!(srv.has_file_lease(file.inode, job_a));

    // Push recall for the untracked file lease with no acquire in flight -> must send ReleaseLease!
    transport_a
        .state
        .lock()
        .unwrap()
        .pushed_recalls
        .push(RecallNotice::FileRecall {
            volume_id: 206,
            inode: file.inode,
            epoch: orphan_file_epoch,
            reason: RecallReason::ExclusiveConflict,
        });
    let outcomes = mount_a.poll_and_handle_recalls(false).unwrap();
    assert!(matches!(
        outcomes.as_slice(),
        [RecallOutcome::File(FileRecallOutcome::Released { inode, epoch, .. })]
            if *inode == file.inode && *epoch == orphan_file_epoch
    ));
    assert!(!srv.has_file_lease(file.inode, job_a));
    let hb = mount_b
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_b.close(hb).unwrap();

    // Same for an untracked directory lease.
    let orphan_dir_epoch = match mount_a
        .session()
        .call(VolumeRequest::AcquireDirLease {
            dir_inode: ROOT_INODE,
            reserved_ino_count: 16,
        })
        .unwrap()
    {
        VolumeResponse::DirLeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected response: {other:?}"),
    };
    assert!(mount_a.dir_lease(ROOT_INODE).is_none());
    assert!(srv.has_dir_lease(ROOT_INODE, job_a));

    transport_a
        .state
        .lock()
        .unwrap()
        .pushed_recalls
        .push(RecallNotice::DirRecall {
            volume_id: 206,
            dir_inode: ROOT_INODE,
            epoch: orphan_dir_epoch,
            reason: RecallReason::ExclusiveConflict,
        });
    let dir_outcomes = mount_a.poll_and_handle_recalls(false).unwrap();
    assert!(matches!(
        dir_outcomes.as_slice(),
        [RecallOutcome::Dir(DirRecallOutcome::Released { dir_inode, epoch, ops_flushed: 0 })]
            if *dir_inode == ROOT_INODE && *epoch == orphan_dir_epoch
    ));
    assert!(!srv.has_dir_lease(ROOT_INODE, job_a));
    let d_b = mount_b.acquire_dir_lease(ROOT_INODE).unwrap();
    mount_b.handle_dir_recall(ROOT_INODE, d_b).unwrap();

    // Stale-epoch answer for a completely unknown recall is treated as success (AlreadyReleased)
    // and leaves no pending release.
    transport_a
        .state
        .lock()
        .unwrap()
        .pushed_recalls
        .push(RecallNotice::FileRecall {
            volume_id: 206,
            inode: file.inode,
            epoch: 99999,
            reason: RecallReason::ExclusiveConflict,
        });
    let stale_out = mount_a.poll_and_handle_recalls(false).unwrap();
    assert_eq!(
        stale_out,
        vec![RecallOutcome::File(FileRecallOutcome::AlreadyReleased {
            inode: file.inode,
            epoch: 99999,
        })]
    );
    let polls_before = count_poll_recalls_on(&srv);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_before);
}

#[test]
fn recall_during_in_flight_acquire_is_deferred_and_handled_on_next_poll() {
    let srv = MockVolumeServer::new(207);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(207, job_a, PlacementEpoch(1)),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(207, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount_a
        .create(ROOT_INODE, "defer.txt", 0o644, 0, 0)
        .unwrap();

    // 1. File acquire: right after server grants AcquireLease (before mount_a installs entry.lease),
    //    queue a FileRecall and invoke poll_and_handle_recalls(true). It must defer the notice
    //    instead of discarding it or releasing prematurely.
    let mount_a_hook = Arc::clone(&mount_a);
    let srv_hook = Arc::clone(&srv);
    let file_ino = file.inode;
    transport_a.state.lock().unwrap().on_after_acquire_file = Some(Box::new(move |epoch| {
        srv_hook.queue_recall(
            job_a,
            RecallNotice::FileRecall {
                volume_id: 207,
                inode: file_ino,
                epoch,
                reason: RecallReason::ExclusiveConflict,
            },
        );
        let in_flight_out = mount_a_hook.poll_and_handle_recalls(true).unwrap();
        assert!(
            in_flight_out.is_empty(),
            "recall arriving while acquire is in flight must be deferred, got {in_flight_out:?}"
        );
    }));

    let hw = mount_a
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, ex_epoch) = mount_a
        .file_lease(file.inode)
        .expect("acquired lease must still be installed after deferred recall");
    assert!(srv.has_file_lease(file.inode, job_a));

    // Write dirty bytes before the next poll runs.
    mount_a.write(hw, 0, b"deferred-file-payload").unwrap();

    // Next poll_and_handle_recalls(true) handles the deferred notice, publishing dirty data and
    // releasing the lease cleanly; polling then stops.
    let outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert!(matches!(
        outcomes.as_slice(),
        [RecallOutcome::File(FileRecallOutcome::Released { inode, epoch, .. })]
            if *inode == file.inode && *epoch == ex_epoch
    ));
    assert!(mount_a.file_lease(file.inode).is_none());
    assert!(!srv.has_file_lease(file.inode, job_a));

    let hb = mount_b.open(file.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(hb, 0, 64).unwrap(), b"deferred-file-payload");
    mount_b.close(hb).unwrap();
    mount_a.close(hw).unwrap();

    let polls_after_file = count_poll_recalls_on(&srv);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_after_file);

    // 2. Directory acquire: same interleaving for DirRecall.
    let mount_a_dir_hook = Arc::clone(&mount_a);
    let srv_dir_hook = Arc::clone(&srv);
    transport_a.state.lock().unwrap().on_after_acquire_dir = Some(Box::new(move |epoch| {
        srv_dir_hook.queue_recall(
            job_a,
            RecallNotice::DirRecall {
                volume_id: 207,
                dir_inode: ROOT_INODE,
                epoch,
                reason: RecallReason::ExclusiveConflict,
            },
        );
        let in_flight_out = mount_a_dir_hook.poll_and_handle_recalls(true).unwrap();
        assert!(
            in_flight_out.is_empty(),
            "dir recall arriving while acquire is in flight must be deferred, got {in_flight_out:?}"
        );
    }));

    let dir_ep = mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    assert_eq!(mount_a.dir_lease(ROOT_INODE), Some(dir_ep));
    mount_a
        .create(ROOT_INODE, "under_deferred_dir.txt", 0o644, 0, 0)
        .unwrap();

    let dir_outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert!(matches!(
        dir_outcomes.as_slice(),
        [RecallOutcome::Dir(DirRecallOutcome::Released { dir_inode, epoch, ops_flushed: 1 })]
            if *dir_inode == ROOT_INODE && *epoch == dir_ep
    ));
    assert!(mount_a.dir_lease(ROOT_INODE).is_none());
    assert!(!srv.has_dir_lease(ROOT_INODE, job_a));
    assert!(mount_b.lookup(ROOT_INODE, "under_deferred_dir.txt").is_ok());

    let polls_after_dir = count_poll_recalls_on(&srv);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_after_dir);
}

#[test]
fn open_failed_fetch_getattr_does_not_leave_held_lease() {
    let srv = MockVolumeServer::new(208);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(208, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(208, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Create file via Mount B so Mount A does NOT have it cached (need_attr == true in open()).
    let file = mount_b
        .create(ROOT_INODE, "uncached.txt", 0o644, 0, 0)
        .unwrap();

    // Fail Getattr once with Timeout right after Mount A's AcquireLease succeeds.
    transport_a
        .state
        .lock()
        .unwrap()
        .getattr_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));

    assert_eq!(
        mount_a.open(file.inode, OpenFlags::READ_WRITE),
        Err(VolumeClientError::Timeout)
    );
    assert!(mount_a.file_lease(file.inode).is_none());
    assert!(
        mount_a.session().held_leases().is_empty(),
        "failed fetch_getattr in open() must not leave a tracked lease in session"
    );
    assert!(
        !srv.has_file_lease(file.inode, job_a),
        "failed fetch_getattr in open() must release the acquired lease on the server"
    );

    // Mount B can acquire Exclusive immediately, and Mount A sends zero PollRecalls.
    let hb = mount_b
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_b.close(hb).unwrap();

    let polls_before = count_poll_recalls_on(&srv);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_before);
}

#[test]
fn acquire_over_pending_release_retries_release_first() {
    let srv = MockVolumeServer::new(209);
    let blobs = MockBlobStore::new();
    let transport = FaultHookTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 1);

    let mount = SharedVolumeMount::mount(
        MountConfig::new(209, job, PlacementEpoch(1)),
        Arc::clone(&transport),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount.create(ROOT_INODE, "reacq.txt", 0o644, 0, 0).unwrap();

    // 1. File lease: fail idle release before apply -> pending release recorded for E1.
    let h1 = mount.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, e1) = mount.file_lease(file.inode).unwrap();
    transport
        .state
        .lock()
        .unwrap()
        .release_file_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    assert_eq!(mount.close(h1), Err(VolumeClientError::Timeout));
    assert!(srv.has_file_lease(file.inode, job));

    // If the retried release fails again, open() must fail with that error and NOT send AcquireLease.
    transport
        .state
        .lock()
        .unwrap()
        .release_file_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    let log_start = srv.rpc_log().len();
    assert_eq!(
        mount.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::Timeout)
    );
    assert!(
        !srv.rpc_log()[log_start..]
            .iter()
            .any(|r| matches!(r.request, VolumeRequest::AcquireLease { .. })),
        "AcquireLease must not be sent while pending release retry still fails"
    );

    // Once the release succeeds, open() retries ReleaseLease(E1) FIRST, then AcquireLease gets E2 != E1.
    let log_start = srv.rpc_log().len();
    let h2 = mount.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, e2) = mount.file_lease(file.inode).unwrap();
    assert_ne!(
        e2, e1,
        "new acquire must not reuse pending-release epoch E1"
    );
    let slice = &srv.rpc_log()[log_start..];
    let rel_idx = slice
        .iter()
        .position(|r| {
            matches!(
                r.request,
                VolumeRequest::ReleaseLease { inode, epoch } if inode == file.inode && epoch == e1
            )
        })
        .expect("ReleaseLease(E1) must be retried before AcquireLease");
    let acq_idx = slice
        .iter()
        .position(|r| matches!(r.request, VolumeRequest::AcquireLease { inode, .. } if inode == file.inode))
        .expect("AcquireLease must follow successful pending release retry");
    assert!(rel_idx < acq_idx);
    mount.close(h2).unwrap();

    // 2. Directory lease: same rule for AcquireDirLease over pending ReleaseDirLease.
    let d1 = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    transport
        .state
        .lock()
        .unwrap()
        .release_dir_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    assert_eq!(
        mount.handle_dir_recall(ROOT_INODE, d1),
        Err(VolumeClientError::Timeout)
    );
    assert!(srv.has_dir_lease(ROOT_INODE, job));

    // Failing retry aborts AcquireDirLease without sending it.
    transport
        .state
        .lock()
        .unwrap()
        .release_dir_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    let log_start = srv.rpc_log().len();
    assert_eq!(
        mount.acquire_dir_lease(ROOT_INODE),
        Err(VolumeClientError::Timeout)
    );
    assert!(
        !srv.rpc_log()[log_start..]
            .iter()
            .any(|r| matches!(r.request, VolumeRequest::AcquireDirLease { .. }))
    );

    // Succeeding retry sends ReleaseDirLease(D1) strictly before AcquireDirLease -> D2 != D1.
    let log_start = srv.rpc_log().len();
    let d2 = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    assert_ne!(d2, d1);
    let slice = &srv.rpc_log()[log_start..];
    let rel_idx = slice
        .iter()
        .position(|r| {
            matches!(
                r.request,
                VolumeRequest::ReleaseDirLease { dir_inode, epoch }
                    if dir_inode == ROOT_INODE && epoch == d1
            )
        })
        .expect("ReleaseDirLease(D1) must precede AcquireDirLease");
    let acq_idx = slice
        .iter()
        .position(|r| matches!(r.request, VolumeRequest::AcquireDirLease { dir_inode, .. } if dir_inode == ROOT_INODE))
        .expect("AcquireDirLease must follow pending release retry");
    assert!(rel_idx < acq_idx);
    mount.handle_dir_recall(ROOT_INODE, d2).unwrap();
}

#[test]
fn write_during_recall_in_progress_does_not_resurrect_lease() {
    let srv = MockVolumeServer::new(210);
    let blobs = MockBlobStore::new();
    let transport = FaultHookTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 1);

    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(210, job, PlacementEpoch(1)),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    let file = mount
        .create(ROOT_INODE, "resurrect.txt", 0o644, 0, 0)
        .unwrap();
    let hw = mount.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, ex_epoch) = mount.file_lease(file.inode).unwrap();
    mount.write(hw, 0, b"before-recall").unwrap();

    // During recall publish (recalling == true, ReleaseLease not yet sent), a concurrent write
    // must NOT re-acquire the same epoch and clear `recalling`.
    let mount_hook = Arc::clone(&mount);
    let write_result = Arc::new(Mutex::new(None));
    let write_result_hook = Arc::clone(&write_result);
    transport.state.lock().unwrap().on_before_publish = Some(Box::new(move || {
        let res = mount_hook.write(hw, 0, b"during-recall-attempt");
        *write_result_hook.lock().unwrap() = Some(res);
    }));

    let log_start = srv.rpc_log().len();
    let outcome = mount.handle_file_recall(file.inode, ex_epoch).unwrap();
    assert!(matches!(
        outcome,
        FileRecallOutcome::Released { inode, epoch, .. }
            if inode == file.inode && epoch == ex_epoch
    ));

    let res = write_result
        .lock()
        .unwrap()
        .take()
        .expect("on_before_publish hook must have run");
    assert!(
        matches!(res, Err(VolumeClientError::LeasePendingRecall { inode, .. }) if inode == file.inode),
        "write during in-progress recall must be rejected with LeasePendingRecall, got {res:?}"
    );
    assert!(
        !srv.rpc_log()[log_start..]
            .iter()
            .any(|r| matches!(r.request, VolumeRequest::AcquireLease { .. })),
        "write during recall must not issue AcquireLease"
    );
    assert!(mount.file_lease(file.inode).is_none());
    assert!(!srv.has_file_lease(file.inode, job));
    mount.close(hw).unwrap();
}

#[test]
fn reconnect_replayed_acquire_is_tracked_and_released_on_recall() {
    let srv = MockVolumeServer::new(211);
    let blobs = MockBlobStore::new();
    let job_a = JobId::new(0, 1);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(211, job_a, PlacementEpoch(1)).with_max_reconnect_retries(0),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(211, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount_a
        .create(ROOT_INODE, "replayed.txt", 0o644, 0, 0)
        .unwrap();

    // Disconnect before apply on AcquireLease -> fails and stays in session.pending_unacked.
    srv.set_disconnect_before_apply(1);
    assert!(
        mount_a
            .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
            .unwrap_err()
            .is_transient_disconnect()
    );
    assert!(!srv.has_file_lease(file.inode, job_a));

    // Reconnect replays AcquireLease with nobody waiting for the reply; server grants it!
    let rec = mount_a.reconnect(PlacementEpoch(2)).unwrap();
    assert_eq!(rec.replayed.len(), 1);
    assert!(matches!(
        rec.replayed[0].1,
        Ok(VolumeResponse::LeaseGranted { .. })
    ));
    assert!(srv.has_file_lease(file.inode, job_a));
    assert!(
        !mount_a.session().held_leases().is_empty(),
        "replayed AcquireLease grant must be tracked in session.held_leases"
    );

    // Mount B contends -> service queues FileRecall for Mount A.
    assert!(matches!(
        mount_b.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { .. })
    ));

    // Mount A polls (because session tracks the replayed grant) and Decision 4 releases it!
    let outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert!(matches!(
        outcomes.as_slice(),
        [RecallOutcome::File(FileRecallOutcome::Released { inode, .. })] if *inode == file.inode
    ));
    assert!(!srv.has_file_lease(file.inode, job_a));
    assert!(mount_a.session().held_leases().is_empty());

    // Mount B can now acquire Exclusive immediately, and Mount A stops polling.
    let hb = mount_b
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_b.close(hb).unwrap();

    let polls_before = count_poll_recalls_on(&srv);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_before);
}

#[test]
fn concurrent_open_racing_release_lease_from_recall_gets_new_epoch() {
    let srv = MockVolumeServer::new(212);
    let blobs = MockBlobStore::new();
    let transport = FaultHookTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 1);

    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(212, job, PlacementEpoch(1)),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    let file = mount
        .create(ROOT_INODE, "race_recall.txt", 0o644, 0, 0)
        .unwrap();
    let h1 = mount.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, e1) = mount.file_lease(file.inode).unwrap();

    // First, the recall's ReleaseLease(E1) times out BeforeApply, finishing the active recall
    // with PendingRelease::File(E1) recorded. Then Stage 1 of poll_and_handle_recalls retries
    // ReleaseLease(E1) while a concurrent open races it at on_before_release_file.
    transport
        .state
        .lock()
        .unwrap()
        .release_file_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    assert_eq!(
        mount.handle_file_recall(file.inode, e1),
        Err(VolumeClientError::Timeout)
    );

    let mount_hook = Arc::clone(&mount);
    let ino = file.inode;
    let hook_out = Arc::new(Mutex::new(None));
    let hook_out_clone = Arc::clone(&hook_out);
    transport.state.lock().unwrap().on_before_release_file = Some(Box::new(move || {
        let h2 = mount_hook.open(ino, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        let lease_after = mount_hook.file_lease(ino);
        *hook_out_clone.lock().unwrap() = Some((h2, lease_after));
    }));

    let log_start = srv.rpc_log().len();
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());

    let (h2, lease_after) = hook_out
        .lock()
        .unwrap()
        .take()
        .expect("on_before_release_file hook must have run");
    let (_, e2) = lease_after.expect("concurrent open must hold a lease");
    assert_ne!(
        e2, e1,
        "concurrent open racing ReleaseLease must flush E1 first and acquire a newer epoch"
    );
    assert!(e2 > e1);

    let slice = &srv.rpc_log()[log_start..];
    let first_rel_idx = slice
        .iter()
        .position(|r| {
            matches!(
                r.request,
                VolumeRequest::ReleaseLease { inode, epoch } if inode == file.inode && epoch == e1
            )
        })
        .expect("ReleaseLease(E1) must reach the service");
    let acq_idx = slice
        .iter()
        .position(|r| matches!(r.request, VolumeRequest::AcquireLease { inode, .. } if inode == file.inode))
        .expect("AcquireLease must follow the confirmed release");
    assert!(
        first_rel_idx < acq_idx,
        "ReleaseLease(E1) must be confirmed before AcquireLease is sent"
    );

    assert_eq!(
        mount.file_lease(file.inode),
        Some((LeaseMode::Exclusive, e2))
    );
    assert_eq!(
        srv.file_lease_epoch(file.inode, job),
        Some(e2),
        "service must still hold the newer epoch E2 after the racing ReleaseLease(E1) finishes"
    );

    mount.close(h1).unwrap();
    mount.close(h2).unwrap();
    assert!(!srv.has_file_lease(file.inode, job));
}

#[test]
fn concurrent_open_racing_idle_release_gets_new_epoch() {
    let srv = MockVolumeServer::new(213);
    let blobs = MockBlobStore::new();
    let transport = FaultHookTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 1);

    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(213, job, PlacementEpoch(1)),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    let file = mount
        .create(ROOT_INODE, "race_idle.txt", 0o644, 0, 0)
        .unwrap();
    let h1 = mount.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, e1) = mount.file_lease(file.inode).unwrap();

    let mount_hook = Arc::clone(&mount);
    let ino = file.inode;
    let hook_out = Arc::new(Mutex::new(None));
    let hook_out_clone = Arc::clone(&hook_out);
    transport.state.lock().unwrap().on_before_release_file = Some(Box::new(move || {
        let h2 = mount_hook.open(ino, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        let lease_after = mount_hook.file_lease(ino);
        *hook_out_clone.lock().unwrap() = Some((h2, lease_after));
    }));

    let log_start = srv.rpc_log().len();
    mount.close(h1).unwrap();

    let (h2, lease_after) = hook_out
        .lock()
        .unwrap()
        .take()
        .expect("on_before_release_file hook must have run");
    let (_, e2) = lease_after.expect("concurrent open must hold a lease");
    assert_ne!(e2, e1);
    assert!(e2 > e1);

    let slice = &srv.rpc_log()[log_start..];
    let first_rel_idx = slice
        .iter()
        .position(|r| {
            matches!(
                r.request,
                VolumeRequest::ReleaseLease { inode, epoch } if inode == file.inode && epoch == e1
            )
        })
        .expect("ReleaseLease(E1) must precede AcquireLease");
    let acq_idx = slice
        .iter()
        .position(|r| matches!(r.request, VolumeRequest::AcquireLease { inode, .. } if inode == file.inode))
        .expect("AcquireLease must run after ReleaseLease(E1)");
    assert!(first_rel_idx < acq_idx);

    assert_eq!(
        mount.file_lease(file.inode),
        Some((LeaseMode::Exclusive, e2))
    );
    assert_eq!(srv.file_lease_epoch(file.inode, job), Some(e2));

    mount.write(h2, 0, b"written-under-e2").unwrap();
    mount.close(h2).unwrap();
    assert!(!srv.has_file_lease(file.inode, job));

    // Also verify that if the outer releaser's ReleaseLease(E3) fails with Timeout AFTER the
    // concurrent open flusher already confirmed E3, E3 is NOT re-inserted into pending_releases.
    let h3 = mount.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, e3) = mount.file_lease(file.inode).unwrap();
    let mount_hook2 = Arc::clone(&mount);
    let transport_hook2 = Arc::clone(&transport);
    let hook_out2 = Arc::new(Mutex::new(None));
    let hook_out2_clone = Arc::clone(&hook_out2);
    transport.state.lock().unwrap().on_before_release_file = Some(Box::new(move || {
        let h4 = mount_hook2.open(ino, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        let lease_after = mount_hook2.file_lease(ino);
        // Inject Timeout for the outer releaser's ReleaseLease(E3) after open already confirmed E3.
        transport_hook2
            .state
            .lock()
            .unwrap()
            .release_file_faults
            .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
        *hook_out2_clone.lock().unwrap() = Some((h4, lease_after));
    }));

    assert_eq!(mount.close(h3), Err(VolumeClientError::Timeout));
    let (h4, lease_after2) = hook_out2.lock().unwrap().take().unwrap();
    let (_, e4) = lease_after2.unwrap();
    assert!(e4 > e3);
    assert_eq!(srv.file_lease_epoch(file.inode, job), Some(e4));

    mount.close(h4).unwrap();
    assert!(!srv.has_file_lease(file.inode, job));

    // Polling must not retry already-confirmed E3 and must send zero PollRecalls.
    let log_start = srv.rpc_log().len();
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert!(
        srv.rpc_log()[log_start..].is_empty(),
        "already-confirmed E3 must not be re-inserted into pending_releases after outer timeout"
    );
}

#[test]
fn concurrent_shared_write_open_racing_idle_release_keeps_server_lease() {
    let srv = MockVolumeServer::new(214);
    let blobs = MockBlobStore::new();
    let transport = FaultHookTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 1);

    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(214, job, PlacementEpoch(1)),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    let file = mount
        .create(ROOT_INODE, "race_shared.txt", 0o644, 0, 0)
        .unwrap();
    let h1 = mount.open(file.inode, OpenFlags::SHARED_WRITE).unwrap();
    let (mode1, e1) = mount.file_lease(file.inode).unwrap();
    assert_eq!(mode1, LeaseMode::SharedWrite);

    // While a second SHARED_WRITE open has entered InFlightAcquireGuard, passed
    // flush_pending_releases_for_target, and received E1 back from the service, h1 closes and
    // calls maybe_release_idle_lease: it must skip releasing E1 while the acquire is in flight.
    let mount_hook = Arc::clone(&mount);
    let closed_in_hook = Arc::new(Mutex::new(false));
    let closed_flag = Arc::clone(&closed_in_hook);
    transport.state.lock().unwrap().on_after_acquire_file = Some(Box::new(move |granted_ep| {
        assert_eq!(granted_ep, e1);
        mount_hook.close(h1).unwrap();
        *closed_flag.lock().unwrap() = true;
    }));

    let h2 = mount.open(file.inode, OpenFlags::SHARED_WRITE).unwrap();
    assert!(*closed_in_hook.lock().unwrap());

    assert_eq!(
        mount.file_lease(file.inode),
        Some((LeaseMode::SharedWrite, e1))
    );
    assert_eq!(
        srv.file_lease_epoch(file.inode, job),
        Some(e1),
        "maybe_release_idle_lease must not release E1 while a SharedWrite acquire is in flight"
    );

    // Subsequent write and close must publish cleanly under E1 and release it once idle.
    mount.write(h2, 0, b"shared-payload").unwrap();
    mount.close(h2).unwrap();
    assert!(!srv.has_file_lease(file.inode, job));

    let polls_before = count_poll_recalls_on(&srv);
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_before);
}

#[test]
fn concurrent_acquire_dir_lease_racing_release_dir_lease_gets_new_epoch_and_keeps_create() {
    let srv = MockVolumeServer::new(215);
    let blobs = MockBlobStore::new();
    let transport = FaultHookTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 1);

    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(215, job, PlacementEpoch(1)),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(215, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let d1 = mount.acquire_dir_lease(ROOT_INODE).unwrap();

    // First, the recall's ReleaseDirLease(D1) times out BeforeApply, finishing the active recall
    // with PendingRelease::Dir(D1) recorded. Then Stage 1 of poll_and_handle_recalls retries
    // ReleaseDirLease(D1) while a concurrent acquire_dir_lease races it at on_before_release_dir.
    transport
        .state
        .lock()
        .unwrap()
        .release_dir_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    assert_eq!(
        mount.handle_dir_recall(ROOT_INODE, d1),
        Err(VolumeClientError::Timeout)
    );

    let mount_hook = Arc::clone(&mount);
    let hook_epoch = Arc::new(Mutex::new(None));
    let hook_epoch_clone = Arc::clone(&hook_epoch);
    transport.state.lock().unwrap().on_before_release_dir = Some(Box::new(move || {
        let d2 = mount_hook.acquire_dir_lease(ROOT_INODE).unwrap();
        mount_hook
            .create(ROOT_INODE, "kept_after_race.txt", 0o644, 0, 0)
            .unwrap();
        *hook_epoch_clone.lock().unwrap() = Some(d2);
    }));

    let log_start = srv.rpc_log().len();
    assert!(mount.poll_and_handle_recalls(true).unwrap().is_empty());

    let d2 = hook_epoch
        .lock()
        .unwrap()
        .take()
        .expect("on_before_release_dir hook must have run");
    assert_ne!(
        d2, d1,
        "concurrent acquire_dir_lease racing ReleaseDirLease must get a newer epoch"
    );
    assert!(d2 > d1);

    let slice = &srv.rpc_log()[log_start..];
    let first_rel_idx = slice
        .iter()
        .position(|r| {
            matches!(
                r.request,
                VolumeRequest::ReleaseDirLease { dir_inode, epoch }
                    if dir_inode == ROOT_INODE && epoch == d1
            )
        })
        .expect("ReleaseDirLease(D1) must precede AcquireDirLease");
    let acq_idx = slice
        .iter()
        .position(|r| {
            matches!(
                r.request,
                VolumeRequest::AcquireDirLease { dir_inode, .. } if dir_inode == ROOT_INODE
            )
        })
        .expect("AcquireDirLease must follow ReleaseDirLease(D1)");
    assert!(first_rel_idx < acq_idx);

    assert_eq!(mount.dir_lease(ROOT_INODE), Some(d2));
    assert_eq!(srv.dir_lease_epoch(ROOT_INODE, job), Some(d2));

    // The local create buffered under D2 must flush cleanly to the service (not lost!).
    assert_eq!(mount.flush_dir_batch(ROOT_INODE).unwrap(), 1);
    mount.handle_dir_recall(ROOT_INODE, d2).unwrap();
    assert!(!srv.has_dir_lease(ROOT_INODE, job));
    assert!(mount_b.lookup(ROOT_INODE, "kept_after_race.txt").is_ok());
}

#[test]
fn handover_locks_timeout_during_poll_recall_retries_and_does_not_wedge() {
    let srv = MockVolumeServer::new(216);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(216, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(216, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount_a
        .create(ROOT_INODE, "locked_recall.txt", 0o644, 0, 0)
        .unwrap();
    let hw = mount_a
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, e1) = mount_a.file_lease(file.inode).unwrap();
    mount_a.write(hw, 0, b"locked-data").unwrap();
    assert_eq!(
        mount_a
            .lock(file.inode, 42, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );

    // Mount B contends, queuing FileRecall(file.inode, e1) on the service.
    assert!(matches!(
        mount_b.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { .. })
    ));

    // Inject one Timeout before apply on HandoverLocks.
    transport_a
        .state
        .lock()
        .unwrap()
        .handover_locks_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));

    // First poll drains FileRecall from the service, publishes dirty bytes, and fails on HandoverLocks.
    assert_eq!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::Timeout)
    );
    assert!(srv.has_file_lease(file.inode, job_a));

    // Next poll retries the re-deferred FileRecall (service will NOT re-send it), hands over the
    // lock, releases E1, and stops polling.
    let outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert!(matches!(
        outcomes.as_slice(),
        [RecallOutcome::File(FileRecallOutcome::Released {
            inode,
            epoch,
            locks_handed_over: 1,
            ..
        })] if *inode == file.inode && *epoch == e1
    ));
    assert!(mount_a.file_lease(file.inode).is_none());
    assert!(!srv.has_file_lease(file.inode, job_a));

    // The handed-over lock reached the service and contends with Mount B.
    let srv_locks = srv.server_locks(file.inode);
    assert_eq!(srv_locks.len(), 1);
    assert_eq!(srv_locks[0].owner, 42);
    assert_eq!(
        mount_b
            .lock(file.inode, 99, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Contended
    );

    // Polling stops once the recall completes.
    let polls_after = count_poll_recalls_on(&srv);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_after);

    // Inode is NOT wedged: write and open for write succeed afterwards.
    mount_a.write(hw, 0, b"after-handover-retry").unwrap();
    let hw2 = mount_a.open(file.inode, OpenFlags::READ_WRITE).unwrap();
    mount_a.close(hw2).unwrap();
    mount_a.close(hw).unwrap();
    mount_a.unlock(file.inode, 42, 0, 4096).unwrap();

    // Termination check: if HandoverLocks fails and the service revokes the lease before retry,
    // the next poll returns RevokedPreservedDirty and stops polling (never re-defers forever).
    let hw3 = mount_a
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, e3) = mount_a.file_lease(file.inode).unwrap();
    assert_eq!(
        mount_a
            .lock(file.inode, 43, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );
    srv.queue_recall(
        job_a,
        RecallNotice::FileRecall {
            volume_id: 216,
            inode: file.inode,
            epoch: e3,
            reason: RecallReason::ExclusiveConflict,
        },
    );
    transport_a
        .state
        .lock()
        .unwrap()
        .handover_locks_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::Timeout)
    );
    srv.force_revoke_file_lease(file.inode, job_a);

    let revoked = mount_a.poll_and_handle_recalls(true).unwrap();
    assert!(matches!(
        revoked.as_slice(),
        [RecallOutcome::File(FileRecallOutcome::RevokedPreservedDirty { inode, epoch, .. })]
            if *inode == file.inode && *epoch == e3
    ));
    let polls_done = count_poll_recalls_on(&srv);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_done);
    mount_a.close(hw3).unwrap();
}

#[test]
fn publish_dir_batch_timeout_during_poll_recall_retries_and_preserves_creates() {
    let srv = MockVolumeServer::new(217);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(217, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(217, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let dir_ep = mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    mount_a
        .create(ROOT_INODE, "batch_1.txt", 0o644, 0, 0)
        .unwrap();
    mount_a
        .create(ROOT_INODE, "batch_2.txt", 0o644, 0, 0)
        .unwrap();

    // Mount B's lookup conflicts with Mount A's dir lease and queues DirRecall on the service.
    assert_eq!(
        mount_b.lookup(ROOT_INODE, "batch_1.txt"),
        Err(VolumeClientError::DirLeasePendingRecall {
            dir_inode: ROOT_INODE,
            holder_job_id: job_a,
        })
    );

    // Inject one Timeout before apply on PublishDirBatch.
    transport_a
        .state
        .lock()
        .unwrap()
        .publish_dir_batch_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));

    // First poll drains DirRecall from service and fails on PublishDirBatch.
    assert_eq!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::Timeout)
    );
    assert!(srv.has_dir_lease(ROOT_INODE, job_a));

    // Next poll retries the re-deferred DirRecall, publishes both creates, releases the dir lease,
    // and stops polling.
    let outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes,
        vec![RecallOutcome::Dir(DirRecallOutcome::Released {
            dir_inode: ROOT_INODE,
            epoch: dir_ep,
            ops_flushed: 2,
        })]
    );
    assert!(mount_a.dir_lease(ROOT_INODE).is_none());
    assert!(!srv.has_dir_lease(ROOT_INODE, job_a));
    assert!(mount_b.lookup(ROOT_INODE, "batch_1.txt").is_ok());
    assert!(mount_b.lookup(ROOT_INODE, "batch_2.txt").is_ok());

    let polls_after = count_poll_recalls_on(&srv);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_after);

    // Termination check: if PublishDirBatch fails and the service revokes the dir lease before
    // retry, the next poll returns Revoked and stops polling.
    let dir_ep2 = mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    mount_a
        .create(ROOT_INODE, "batch_3.txt", 0o644, 0, 0)
        .unwrap();
    srv.queue_recall(
        job_a,
        RecallNotice::DirRecall {
            volume_id: 217,
            dir_inode: ROOT_INODE,
            epoch: dir_ep2,
            reason: RecallReason::DirMutation,
        },
    );
    transport_a
        .state
        .lock()
        .unwrap()
        .publish_dir_batch_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::Timeout)
    );
    srv.force_revoke_dir_lease(ROOT_INODE);

    let revoked = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        revoked,
        vec![RecallOutcome::Dir(DirRecallOutcome::Revoked {
            dir_inode: ROOT_INODE,
            epoch: dir_ep2,
        })]
    );
    let polls_done = count_poll_recalls_on(&srv);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_done);
}

#[test]
fn deferred_recall_notices_deduplicate_on_insert() {
    let srv = MockVolumeServer::new(218);
    let blobs = MockBlobStore::new();
    let transport = FaultHookTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 1);

    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(218, job, PlacementEpoch(1)),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    let file = mount.create(ROOT_INODE, "dedup.txt", 0o644, 0, 0).unwrap();
    let file_ino = file.inode;

    let mount_hook = Arc::clone(&mount);
    let transport_hook = Arc::clone(&transport);
    transport.state.lock().unwrap().on_after_acquire_file = Some(Box::new(move |epoch| {
        // Push three notices for the same (inode, epoch) while the acquire is in flight.
        {
            let mut st = transport_hook.state.lock().unwrap();
            st.pushed_recalls.push(RecallNotice::FileRecall {
                volume_id: 218,
                inode: file_ino,
                epoch,
                reason: RecallReason::ExclusiveConflict,
            });
            st.pushed_recalls.push(RecallNotice::FileRecall {
                volume_id: 218,
                inode: file_ino,
                epoch,
                reason: RecallReason::ExclusiveConflict,
            });
            st.pushed_recalls.push(RecallNotice::FileRecall {
                volume_id: 218,
                inode: file_ino,
                epoch,
                reason: RecallReason::WriteConflict,
            });
        }
        assert!(
            mount_hook
                .poll_and_handle_recalls(false)
                .unwrap()
                .is_empty()
        );

        // Deliver another duplicate on a second poll while still in flight.
        transport_hook
            .state
            .lock()
            .unwrap()
            .pushed_recalls
            .push(RecallNotice::FileRecall {
                volume_id: 218,
                inode: file_ino,
                epoch,
                reason: RecallReason::ExclusiveConflict,
            });
        assert!(
            mount_hook
                .poll_and_handle_recalls(false)
                .unwrap()
                .is_empty()
        );
    }));

    let hw = mount.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, epoch) = mount.file_lease(file.inode).unwrap();

    let log_start = srv.rpc_log().len();
    let outcomes = mount.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes.len(),
        1,
        "deferred recall list must deduplicate duplicate notices for the same target and epoch, got {outcomes:?}"
    );
    assert!(matches!(
        outcomes[0],
        RecallOutcome::File(FileRecallOutcome::Released { inode, epoch: ep, .. })
            if inode == file.inode && ep == epoch
    ));
    let release_count = srv.rpc_log()[log_start..]
        .iter()
        .filter(|r| matches!(r.request, VolumeRequest::ReleaseLease { .. }))
        .count();
    assert_eq!(
        release_count, 1,
        "deduplicated deferred recall must send ReleaseLease exactly once"
    );
    mount.close(hw).unwrap();
}

#[test]
fn reconnect_replayed_acquire_does_not_overwrite_newer_tracked_epoch() {
    let srv = MockVolumeServer::new(219);
    let blobs = MockBlobStore::new();
    let transport = FaultHookTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 1);

    let mount = SharedVolumeMount::mount(
        MountConfig::new(219, job, PlacementEpoch(1)).with_max_reconnect_retries(0),
        Arc::clone(&transport),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount
        .create(ROOT_INODE, "reconnect_guard.txt", 0o644, 0, 0)
        .unwrap();

    // 1. File lease: AcquireLease applies on server (epoch E1) then disconnects before ack,
    //    leaving its seq in session.pending_unacked.
    srv.set_disconnect_after_apply(1);
    assert!(
        mount
            .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
            .unwrap_err()
            .is_transient_disconnect()
    );
    let e1 = srv
        .file_lease_epoch(file.inode, job)
        .expect("server applied E1 before disconnect");

    // Server revokes E1; mount acquires strictly newer E2 > E1.
    srv.force_revoke_file_lease(file.inode, job);
    let hw = mount.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, e2) = mount.file_lease(file.inode).unwrap();
    assert!(e2 > e1);

    // Reconnect replays the old unacked AcquireLease seq; inject a stale reply carrying E1
    // (simulating an older cached/out-of-order reply). session.held_leases must keep E2.
    transport
        .state
        .lock()
        .unwrap()
        .acquire_file_override_responses
        .push_back(VolumeResponse::LeaseGranted {
            epoch: e1,
            size: 0,
            extents: Vec::new(),
            has_more_extents: false,
        });
    let rec = mount.reconnect(PlacementEpoch(2)).unwrap();
    assert!(rec.replayed.iter().any(|(_, r)| matches!(
        r,
        Ok(VolumeResponse::LeaseGranted { epoch, .. }) if *epoch == e1
    )));
    assert!(
        mount.session().held_leases().contains(&HeldLease::File {
            inode: file.inode,
            mode: LeaseMode::Exclusive,
            epoch: e2,
        }),
        "replayed older AcquireLease(E1) must not overwrite newer tracked epoch E2; held={:?}",
        mount.session().held_leases()
    );
    mount.close(hw).unwrap();

    // 2. Directory lease: same check for D1 < D2.
    srv.set_disconnect_after_apply(1);
    assert!(
        mount
            .acquire_dir_lease(ROOT_INODE)
            .unwrap_err()
            .is_transient_disconnect()
    );
    let d1 = srv
        .dir_lease_epoch(ROOT_INODE, job)
        .expect("server applied D1 before disconnect");

    srv.force_revoke_dir_lease(ROOT_INODE);
    let d2 = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    assert!(d2 > d1);

    transport
        .state
        .lock()
        .unwrap()
        .acquire_dir_override_responses
        .push_back(VolumeResponse::DirLeaseGranted {
            ownership: Default::default(),
            epoch: d1,
            ino_start: 1000,
            ino_count: 16,
        });
    let rec_dir = mount.reconnect(PlacementEpoch(3)).unwrap();
    assert!(rec_dir.replayed.iter().any(|(_, r)| matches!(
        r,
        Ok(VolumeResponse::DirLeaseGranted { epoch, .. }) if *epoch == d1
    )));
    assert!(
        mount.session().held_leases().contains(&HeldLease::Dir {
            dir_inode: ROOT_INODE,
            epoch: d2,
        }),
        "replayed older AcquireDirLease(D1) must not overwrite newer tracked epoch D2; held={:?}",
        mount.session().held_leases()
    );
    mount.handle_dir_recall(ROOT_INODE, d2).unwrap();
}

#[test]
fn failing_file_recall_does_not_starve_dir_recall_or_poll_recalls() {
    let srv = MockVolumeServer::new(220);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(220, job_a, PlacementEpoch(1))
            .with_extent_conflict_policy(ExtentConflictPolicy::FailClosed),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(220, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Create f1 at version 1, f3 for PollRecalls, and dir2 for the healthy directory recall.
    let f1 = mount_a
        .create(ROOT_INODE, "conflict_head.txt", 0o644, 0, 0)
        .unwrap();
    let h_init = mount_a.open(f1.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount_a.write(h_init, 0, b"v1-base").unwrap();
    mount_a.close(h_init).unwrap();

    let dir2 = mount_b
        .mkdir(ROOT_INODE, "healthy_dir", 0o755, 0, 0)
        .unwrap();
    let f3 = mount_a
        .create(ROOT_INODE, "polled_file.txt", 0o644, 0, 0)
        .unwrap();

    // Mount A dirties f1 at base_version=1 under SharedWrite, then Mount B publishes version 2
    // so Mount A's publish of f1 fails with ExtentVersionConflict every time under FailClosed.
    let h1 = mount_a.open(f1.inode, OpenFlags::SHARED_WRITE).unwrap();
    let (_, e1) = mount_a.file_lease(f1.inode).unwrap();
    mount_a.write(h1, 0, b"a-stale-write").unwrap();

    let hb1 = mount_b.open(f1.inode, OpenFlags::SHARED_WRITE).unwrap();
    mount_b.write(hb1, 0, b"b-v2-write").unwrap();
    mount_b.close(hb1).unwrap();

    // Healthy directory lease on dir2 with batched creates, plus a healthy exclusive file lease f3.
    let d2 = mount_a.acquire_dir_lease(dir2.inode).unwrap();
    mount_a
        .create(dir2.inode, "batched_a.txt", 0o644, 0, 0)
        .unwrap();
    mount_a
        .create(dir2.inode, "batched_b.txt", 0o644, 0, 0)
        .unwrap();
    assert_eq!(mount_a.pending_dir_ops(dir2.inode), 2);

    let h3 = mount_a.open(f3.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, e3) = mount_a.file_lease(f3.inode).unwrap();
    mount_a.write(h3, 0, b"f3-from-poll").unwrap();

    // Queue failing FileRecall(f1, e1) AHEAD of healthy DirRecall(dir2, d2), and queue
    // FileRecall(f3, e3) on the service so it is only discovered via PollRecalls.
    transport_a.state.lock().unwrap().pushed_recalls.extend([
        RecallNotice::FileRecall {
            volume_id: 220,
            inode: f1.inode,
            epoch: e1,
            reason: RecallReason::ExclusiveConflict,
        },
        RecallNotice::DirRecall {
            volume_id: 220,
            dir_inode: dir2.inode,
            epoch: d2,
            reason: RecallReason::DirMutation,
        },
    ]);
    srv.queue_recall(
        job_a,
        RecallNotice::FileRecall {
            volume_id: 220,
            inode: f3.inode,
            epoch: e3,
            reason: RecallReason::ExclusiveConflict,
        },
    );

    let polls_before = count_poll_recalls_on(&srv);
    let err = mount_a.poll_and_handle_recalls(true).unwrap_err();
    assert!(
        matches!(
            err,
            VolumeClientError::ExtentVersionConflict {
                inode,
                file_offset: 0,
                expected: 1,
                actual: 2,
            } if inode == f1.inode
        ),
        "expected ExtentVersionConflict from failing file recall, got {err:?}"
    );

    // Healthy DirRecall behind the failing FileRecall MUST have completed in the same call.
    assert!(
        mount_a.dir_lease(dir2.inode).is_none(),
        "healthy DirRecall must complete even when an earlier FileRecall failed"
    );
    assert!(!srv.has_dir_lease(dir2.inode, job_a));
    assert_eq!(mount_a.pending_dir_ops(dir2.inode), 0);
    assert!(mount_b.lookup(dir2.inode, "batched_a.txt").is_ok());
    assert!(mount_b.lookup(dir2.inode, "batched_b.txt").is_ok());

    // PollRecalls MUST have been sent in that same call, handling f3's recall too.
    assert_eq!(
        count_poll_recalls_on(&srv),
        polls_before + 1,
        "PollRecalls must still run in the same poll_and_handle_recalls(true) call"
    );
    assert!(mount_a.file_lease(f3.inode).is_none());
    assert!(!srv.has_file_lease(f3.inode, job_a));
    let hb3 = mount_b.open(f3.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(hb3, 0, 64).unwrap(), b"f3-from-poll");
    mount_b.close(hb3).unwrap();

    // The failed FileRecall(f1, e1) is still deferred and does not starve a subsequent recall.
    let d3 = mount_a.acquire_dir_lease(dir2.inode).unwrap();
    mount_a
        .create(dir2.inode, "batched_c.txt", 0o644, 0, 0)
        .unwrap();
    srv.queue_recall(
        job_a,
        RecallNotice::DirRecall {
            volume_id: 220,
            dir_inode: dir2.inode,
            epoch: d3,
            reason: RecallReason::DirMutation,
        },
    );
    let err2 = mount_a.poll_and_handle_recalls(true).unwrap_err();
    assert!(matches!(
        err2,
        VolumeClientError::ExtentVersionConflict { inode, .. } if inode == f1.inode
    ));
    assert!(mount_a.dir_lease(dir2.inode).is_none());
    assert!(mount_b.lookup(dir2.inode, "batched_c.txt").is_ok());

    // Once the service revokes f1, the still-deferred FileRecall finishes cleanly.
    srv.force_revoke_file_lease(f1.inode, job_a);
    let revoked = mount_a.poll_and_handle_recalls(true).unwrap();
    assert!(matches!(
        revoked.as_slice(),
        [RecallOutcome::File(FileRecallOutcome::RevokedPreservedDirty { inode, epoch, .. })]
            if *inode == f1.inode && *epoch == e1
    ));

    mount_a.close(h3).unwrap();
    let _ = mount_a.close(h1);
}

#[test]
fn recall_retry_limit_gives_up_file_and_dir_leases_on_persistent_blob_io() {
    let srv = MockVolumeServer::new(221);
    let blobs = MockBlobStore::new();
    let uploader = FailingBlobUploader::new(Arc::clone(&blobs));
    let job_a = JobId::new(0, 1);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(221, job_a, PlacementEpoch(1)).with_recall_retry_limit(3),
        Arc::clone(&srv),
        Arc::clone(&uploader),
        Arc::clone(&blobs),
    )
    .unwrap();

    // --- Part 1: File recall with persistent BlobIo before any metadata request ---
    let file = mount_a
        .create(ROOT_INODE, "blob_fail_file.txt", 0o644, 0, 0)
        .unwrap();
    let hw = mount_a
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, e1) = mount_a.file_lease(file.inode).unwrap();
    let payload = b"dirty-bytes-preserved-on-giveup";
    mount_a.write(hw, 0, payload).unwrap();

    uploader.set_fail_uploads(true);
    srv.queue_recall(
        job_a,
        RecallNotice::FileRecall {
            volume_id: 221,
            inode: file.inode,
            epoch: e1,
            reason: RecallReason::ExclusiveConflict,
        },
    );

    // Calls 1 and 2 fail with BlobIo and keep the notice deferred.
    assert!(matches!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::BlobIo(_))
    ));
    assert_eq!(
        mount_a.file_lease(file.inode),
        Some((LeaseMode::Exclusive, e1))
    );
    assert!(matches!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::BlobIo(_))
    ));
    assert_eq!(
        mount_a.file_lease(file.inode),
        Some((LeaseMode::Exclusive, e1))
    );

    // Call 3 hits recall_retry_limit (3): gives up the lease as revoked, sends ReleaseLease,
    // preserves dirty pages, drops the notice, and reports RevokedPreservedDirty.
    let log_before_giveup = srv.rpc_log().len();
    let outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes,
        vec![RecallOutcome::File(
            FileRecallOutcome::RevokedPreservedDirty {
                inode: file.inode,
                epoch: e1,
                preserved_dirty_bytes: payload.len() as u64,
                preserved_dirty_pages: 1,
            }
        )]
    );
    assert!(mount_a.file_lease(file.inode).is_none());
    assert!(mount_a.is_lease_revoked(file.inode));
    assert_eq!(mount_a.dirty_bytes(file.inode), payload.len() as u64);
    assert!(mount_a.session().held_leases().is_empty());
    assert!(!srv.has_file_lease(file.inode, job_a));
    assert!(srv.rpc_log()[log_before_giveup..].iter().any(|r| matches!(
        r.request,
        VolumeRequest::ReleaseLease { inode, epoch } if inode == file.inode && epoch == e1
    )));

    // Next call sends zero PollRecalls and returns Ok([]).
    let polls_after_file = count_poll_recalls_on(&srv);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_after_file);

    // Also verify the case where the service already revoked the file lease before give-up
    // (ReleaseLease returns StaleLeaseEpoch).
    let file2 = mount_a
        .create(ROOT_INODE, "blob_fail_file2.txt", 0o644, 0, 0)
        .unwrap();
    let hw2 = mount_a
        .open(file2.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, e2) = mount_a.file_lease(file2.inode).unwrap();
    mount_a.write(hw2, 0, payload).unwrap();
    srv.queue_recall(
        job_a,
        RecallNotice::FileRecall {
            volume_id: 221,
            inode: file2.inode,
            epoch: e2,
            reason: RecallReason::ExclusiveConflict,
        },
    );
    assert!(matches!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::BlobIo(_))
    ));
    assert!(matches!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::BlobIo(_))
    ));
    srv.force_revoke_file_lease(file2.inode, job_a);
    let outcomes2 = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes2,
        vec![RecallOutcome::File(
            FileRecallOutcome::RevokedPreservedDirty {
                inode: file2.inode,
                epoch: e2,
                preserved_dirty_bytes: payload.len() as u64,
                preserved_dirty_pages: 1,
            }
        )]
    );
    assert!(mount_a.file_lease(file2.inode).is_none());
    assert_eq!(mount_a.dirty_bytes(file2.inode), payload.len() as u64);
    let polls_after_file2 = count_poll_recalls_on(&srv);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_after_file2);

    // --- Part 2: Directory recall with persistent BlobIo before any metadata request ---
    let d1 = mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let lost_file = mount_a
        .create(ROOT_INODE, "lost_batched.txt", 0o644, 0, 0)
        .unwrap();
    let h_lost = mount_a
        .open(lost_file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(h_lost, 0, b"batched-file-payload").unwrap();
    let _lost_sub = mount_a
        .mkdir(ROOT_INODE, "lost_subdir", 0o755, 0, 0)
        .unwrap();
    assert_eq!(mount_a.pending_dir_ops(ROOT_INODE), 2);

    srv.queue_recall(
        job_a,
        RecallNotice::DirRecall {
            volume_id: 221,
            dir_inode: ROOT_INODE,
            epoch: d1,
            reason: RecallReason::DirMutation,
        },
    );

    assert!(matches!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::BlobIo(_))
    ));
    assert_eq!(mount_a.dir_lease(ROOT_INODE), Some(d1));
    assert!(matches!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::BlobIo(_))
    ));
    assert_eq!(mount_a.dir_lease(ROOT_INODE), Some(d1));

    let log_before_dir_giveup = srv.rpc_log().len();
    let dir_outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        dir_outcomes,
        vec![RecallOutcome::Dir(DirRecallOutcome::Revoked {
            dir_inode: ROOT_INODE,
            epoch: d1,
        })]
    );
    assert!(mount_a.dir_lease(ROOT_INODE).is_none());
    assert_eq!(mount_a.pending_dir_ops(ROOT_INODE), 0);
    assert!(!mount_a.is_unpublished_dir_file(lost_file.inode));
    assert!(mount_a.session().held_leases().is_empty());
    assert!(!srv.has_dir_lease(ROOT_INODE, job_a));
    assert!(
        srv.rpc_log()[log_before_dir_giveup..]
            .iter()
            .any(|r| matches!(
                r.request,
                VolumeRequest::ReleaseDirLease { dir_inode, epoch }
                    if dir_inode == ROOT_INODE && epoch == d1
            ))
    );

    // Next call sends zero PollRecalls and returns Ok([]).
    let polls_after_dir = count_poll_recalls_on(&srv);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(count_poll_recalls_on(&srv), polls_after_dir);

    // Unpublished directory batch was discarded (matching stale-epoch path): guest sees NotFound
    // when looking up or accessing the unpublished file/subdir on the service.
    assert!(matches!(
        mount_a.lookup(ROOT_INODE, "lost_batched.txt"),
        Err(VolumeClientError::NotFound(_))
    ));
    assert!(matches!(
        mount_a.lookup(ROOT_INODE, "lost_subdir"),
        Err(VolumeClientError::NotFound(_))
    ));
    assert!(matches!(
        mount_a.getattr(lost_file.inode),
        Err(VolumeClientError::NotFound(_))
    ));
    assert!(matches!(
        mount_a.close(h_lost),
        Err(VolumeClientError::NotFound(_))
    ));
    let _ = mount_a.close(hw);
    let _ = mount_a.close(hw2);
}

#[test]
fn acquire_nested_dir_lease_flushes_pending_ancestor_release_first() {
    let srv = MockVolumeServer::new(222);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(222, job_a, PlacementEpoch(1)),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(222, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // --- Part 1: Single-threaded pending ReleaseDirLease(ROOT_INODE) ---
    let d1 = mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let sub1 = mount_a.mkdir(ROOT_INODE, "sub1", 0o755, 0, 0).unwrap();

    // Recall flushes sub1 into root's nested_dirs on the mock, then ReleaseDirLease times out
    // BeforeApply, leaving PendingRelease::Dir(ROOT_INODE, d1).
    transport_a
        .state
        .lock()
        .unwrap()
        .release_dir_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.handle_dir_recall(ROOT_INODE, d1),
        Err(VolumeClientError::Timeout)
    );
    assert!(srv.has_dir_lease(ROOT_INODE, job_a));
    assert_eq!(srv.dir_lease_owner(sub1.inode), Some(ROOT_INODE));

    let log_start = srv.rpc_log().len();
    let d2 = mount_a.acquire_dir_lease(sub1.inode).unwrap();
    // Run poll_and_handle_recalls(true) so any unflushed ReleaseDirLease(ROOT_INODE, d1) would
    // run now and corrupt dir_lease_owner_by_inode[sub1] if the order had been wrong.
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());

    let slice = &srv.rpc_log()[log_start..];
    let rel_idx = slice
        .iter()
        .position(|r| {
            matches!(
                r.request,
                VolumeRequest::ReleaseDirLease { dir_inode, epoch }
                    if dir_inode == ROOT_INODE && epoch == d1
            )
        })
        .expect("ReleaseDirLease(ROOT_INODE, d1) must reach the mock");
    let acq_idx = slice
        .iter()
        .position(|r| {
            matches!(
                r.request,
                VolumeRequest::AcquireDirLease { dir_inode, .. } if dir_inode == sub1.inode
            )
        })
        .expect("AcquireDirLease(sub1) must reach the mock");
    assert!(
        rel_idx < acq_idx,
        "ReleaseDirLease(ROOT_INODE, d1) must commit BEFORE AcquireDirLease(sub1)"
    );
    assert!(!srv.has_dir_lease(ROOT_INODE, job_a));
    assert_eq!(srv.dir_lease_epoch(sub1.inode, job_a), Some(d2));
    assert_eq!(
        srv.dir_lease_owner(sub1.inode),
        Some(sub1.inode),
        "mock dir_lease_owner_by_inode[sub1] must remain intact"
    );
    assert_eq!(
        mount_b.lookup(sub1.inode, "anything"),
        Err(VolumeClientError::DirLeasePendingRecall {
            dir_inode: sub1.inode,
            holder_job_id: job_a,
        }),
        "contending lookup on sub1 must still observe Mount A's active lease on sub1"
    );
    let part1_outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        part1_outcomes,
        vec![RecallOutcome::Dir(DirRecallOutcome::Released {
            dir_inode: sub1.inode,
            epoch: d2,
            ops_flushed: 0,
        })]
    );

    // --- Part 2: Concurrent form with hook just before ReleaseDirLease is sent ---
    let d3 = mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let sub2 = mount_a.mkdir(ROOT_INODE, "sub2", 0o755, 0, 0).unwrap();

    // Leave ReleaseDirLease(ROOT_INODE, d3) pending so Stage 1 of poll_and_handle_recalls retries
    // it without an active recall guard, then race acquire_dir_lease(sub2) at on_before_release_dir.
    transport_a
        .state
        .lock()
        .unwrap()
        .release_dir_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.handle_dir_recall(ROOT_INODE, d3),
        Err(VolumeClientError::Timeout)
    );
    assert_eq!(srv.dir_lease_owner(sub2.inode), Some(ROOT_INODE));

    let mount_a_hook = Arc::clone(&mount_a);
    let sub2_ino = sub2.inode;
    let hook_epoch = Arc::new(Mutex::new(None));
    let hook_epoch_clone = Arc::clone(&hook_epoch);
    transport_a.state.lock().unwrap().on_before_release_dir = Some(Box::new(move || {
        let ep = mount_a_hook.acquire_dir_lease(sub2_ino).unwrap();
        *hook_epoch_clone.lock().unwrap() = Some(ep);
    }));

    let log_start = srv.rpc_log().len();
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());

    let d4 = hook_epoch
        .lock()
        .unwrap()
        .take()
        .expect("on_before_release_dir hook must have run");
    let slice = &srv.rpc_log()[log_start..];
    let first_rel_idx = slice
        .iter()
        .position(|r| {
            matches!(
                r.request,
                VolumeRequest::ReleaseDirLease { dir_inode, epoch }
                    if dir_inode == ROOT_INODE && epoch == d3
            )
        })
        .expect("ReleaseDirLease(ROOT_INODE, d3) must reach the mock");
    let acq_idx = slice
        .iter()
        .position(|r| {
            matches!(
                r.request,
                VolumeRequest::AcquireDirLease { dir_inode, .. } if dir_inode == sub2.inode
            )
        })
        .expect("AcquireDirLease(sub2) must reach the mock");
    assert!(
        first_rel_idx < acq_idx,
        "concurrent acquire_dir_lease(sub2) must flush ReleaseDirLease(ROOT_INODE, d3) first"
    );
    assert!(!srv.has_dir_lease(ROOT_INODE, job_a));
    assert_eq!(mount_a.dir_lease(sub2.inode), Some(d4));
    assert_eq!(srv.dir_lease_epoch(sub2.inode, job_a), Some(d4));
    assert_eq!(
        srv.dir_lease_owner(sub2.inode),
        Some(sub2.inode),
        "mock dir_lease_owner_by_inode[sub2] must not be erased by outer ReleaseDirLease(ROOT)"
    );
    assert_eq!(
        mount_b.lookup(sub2.inode, "anything"),
        Err(VolumeClientError::DirLeasePendingRecall {
            dir_inode: sub2.inode,
            holder_job_id: job_a,
        })
    );
    let part2_outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        part2_outcomes,
        vec![RecallOutcome::Dir(DirRecallOutcome::Released {
            dir_inode: sub2.inode,
            epoch: d4,
            ops_flushed: 0,
        })]
    );
}

#[test]
fn acquire_and_recall_mutually_exclude_and_never_install_released_epoch() {
    let srv = MockVolumeServer::new(223);
    let blobs = MockBlobStore::new();
    let transport = FaultHookTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 1);

    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(223, job, PlacementEpoch(1)),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    // --- (a) Untracked file lease recall vs concurrent open(EXCLUSIVE_WRITE) ---
    let f_a = mount
        .create(ROOT_INODE, "untracked_race.txt", 0o644, 0, 0)
        .unwrap();

    // (a1) Recall starts via poll_and_handle_recalls; concurrent open starts after recall began.
    let e_a1 = match mount
        .session()
        .call(VolumeRequest::AcquireLease {
            inode: f_a.inode,
            mode: LeaseMode::Exclusive,
        })
        .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected response: {other:?}"),
    };
    assert!(mount.file_lease(f_a.inode).is_none());
    transport
        .state
        .lock()
        .unwrap()
        .pushed_recalls
        .push(RecallNotice::FileRecall {
            volume_id: 223,
            inode: f_a.inode,
            epoch: e_a1,
            reason: RecallReason::ExclusiveConflict,
        });
    let mount_hook = Arc::clone(&mount);
    let f_a_ino = f_a.inode;
    let a1_res = Arc::new(Mutex::new(None));
    let a1_res_clone = Arc::clone(&a1_res);
    transport.state.lock().unwrap().on_before_release_file = Some(Box::new(move || {
        let res = mount_hook.open(f_a_ino, OpenFlags::EXCLUSIVE_WRITE);
        *a1_res_clone.lock().unwrap() = Some(res);
    }));
    let outcomes = mount.poll_and_handle_recalls(false).unwrap();
    assert!(matches!(
        outcomes.as_slice(),
        [RecallOutcome::File(FileRecallOutcome::Released { inode, epoch, .. })]
            if *inode == f_a.inode && *epoch == e_a1
    ));
    let open_a1 = a1_res.lock().unwrap().take().expect("hook must run");
    assert!(
        matches!(
            open_a1,
            Err(VolumeClientError::LeasePendingRecall { inode, .. }) if inode == f_a.inode
        ),
        "(a1) open during active untracked recall must return LeasePendingRecall, got {open_a1:?}"
    );
    assert_eq!(mount.file_lease(f_a.inode), None);
    assert_eq!(srv.file_lease_epoch(f_a.inode, job), None);

    // (a2) Untracked lease on server: open gets e_a2, recall fires before open installs locally.
    let e_a2 = match mount
        .session()
        .call(VolumeRequest::AcquireLease {
            inode: f_a.inode,
            mode: LeaseMode::Exclusive,
        })
        .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected response: {other:?}"),
    };
    let mount_hook = Arc::clone(&mount);
    let recall_a2_res = Arc::new(Mutex::new(None));
    let recall_a2_clone = Arc::clone(&recall_a2_res);
    transport.state.lock().unwrap().on_after_acquire_file = Some(Box::new(move |ep| {
        assert_eq!(ep, e_a2);
        let res = mount_hook.handle_file_recall(f_a_ino, e_a2);
        *recall_a2_clone.lock().unwrap() = Some(res);
    }));
    let h_a2 = mount.open(f_a.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let r_a2 = recall_a2_res.lock().unwrap().take().expect("hook must run");
    assert!(
        matches!(
            r_a2,
            Err(VolumeClientError::LeasePendingRecall { inode, .. }) if inode == f_a.inode
        ),
        "(a2) recall during in-flight open must not release e_a2 underneath open, got {r_a2:?}"
    );
    assert_eq!(
        mount.file_lease(f_a.inode),
        Some((LeaseMode::Exclusive, e_a2))
    );
    assert_eq!(
        srv.file_lease_epoch(f_a.inode, job),
        Some(e_a2),
        "(a2) local and mock must agree on who holds e_a2"
    );
    mount.close(h_a2).unwrap();
    assert_eq!(srv.file_lease_epoch(f_a.inode, job), None);

    // --- (b) Tracked SharedWrite lease recalled vs concurrent open(SHARED_WRITE) ---
    let f_b = mount
        .create(ROOT_INODE, "shared_race.txt", 0o644, 0, 0)
        .unwrap();
    let h_b1 = mount.open(f_b.inode, OpenFlags::SHARED_WRITE).unwrap();
    let (_, e_b1) = mount.file_lease(f_b.inode).unwrap();
    let f_b_ino = f_b.inode;

    // (b1) Recall active via poll_and_handle_recalls; concurrent open(SHARED_WRITE) starts.
    srv.queue_recall(
        job,
        RecallNotice::FileRecall {
            volume_id: 223,
            inode: f_b.inode,
            epoch: e_b1,
            reason: RecallReason::ExclusiveConflict,
        },
    );
    let mount_hook = Arc::clone(&mount);
    let b1_res = Arc::new(Mutex::new(None));
    let b1_res_clone = Arc::clone(&b1_res);
    transport.state.lock().unwrap().on_before_release_file = Some(Box::new(move || {
        let res = mount_hook.open(f_b_ino, OpenFlags::SHARED_WRITE);
        *b1_res_clone.lock().unwrap() = Some(res);
    }));
    let b1_outcomes = mount.poll_and_handle_recalls(true).unwrap();
    assert!(matches!(
        b1_outcomes.as_slice(),
        [RecallOutcome::File(FileRecallOutcome::Released { inode, epoch, .. })]
            if *inode == f_b.inode && *epoch == e_b1
    ));
    let open_b1 = b1_res.lock().unwrap().take().expect("hook must run");
    assert!(
        matches!(
            open_b1,
            Err(VolumeClientError::LeasePendingRecall { inode, .. }) if inode == f_b.inode
        ),
        "(b1) open(SHARED_WRITE) during active recall must return LeasePendingRecall, got {open_b1:?}"
    );
    assert_eq!(mount.file_lease(f_b.inode), None);
    assert_eq!(srv.file_lease_epoch(f_b.inode, job), None);

    // (b2) Tracked SharedWrite e_b2: second open(SHARED_WRITE) receives e_b2 and pauses before
    // installing; recall fires and must NOT release e_b2 while open is in flight.
    let h_b2 = mount.open(f_b.inode, OpenFlags::SHARED_WRITE).unwrap();
    let (_, e_b2) = mount.file_lease(f_b.inode).unwrap();
    let mount_hook = Arc::clone(&mount);
    let recall_b2_res = Arc::new(Mutex::new(None));
    let recall_b2_clone = Arc::clone(&recall_b2_res);
    transport.state.lock().unwrap().on_after_acquire_file = Some(Box::new(move |ep| {
        assert_eq!(ep, e_b2);
        let res = mount_hook.handle_file_recall(f_b_ino, e_b2);
        *recall_b2_clone.lock().unwrap() = Some(res);
    }));
    let h_b3 = mount.open(f_b.inode, OpenFlags::SHARED_WRITE).unwrap();
    let r_b2 = recall_b2_res.lock().unwrap().take().expect("hook must run");
    assert!(
        matches!(
            r_b2,
            Err(VolumeClientError::LeasePendingRecall { inode, .. }) if inode == f_b.inode
        ),
        "(b2) recall during in-flight SharedWrite open must not release e_b2, got {r_b2:?}"
    );
    assert_eq!(
        mount.file_lease(f_b.inode),
        Some((LeaseMode::SharedWrite, e_b2))
    );
    assert_eq!(
        srv.file_lease_epoch(f_b.inode, job),
        Some(e_b2),
        "(b2) local and mock must agree on e_b2"
    );
    mount.close(h_b1).unwrap();
    mount.close(h_b2).unwrap();
    mount.close(h_b3).unwrap();
    assert_eq!(srv.file_lease_epoch(f_b.inode, job), None);

    // --- (c) Directory recall vs concurrent acquire_dir_lease ---
    let sub_c = mount.mkdir(ROOT_INODE, "sub_c", 0o755, 0, 0).unwrap();
    let d_c1 = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    mount
        .create(ROOT_INODE, "dir_race_file.txt", 0o644, 0, 0)
        .unwrap();
    srv.queue_recall(
        job,
        RecallNotice::DirRecall {
            volume_id: 223,
            dir_inode: ROOT_INODE,
            epoch: d_c1,
            reason: RecallReason::DirMutation,
        },
    );

    // (c1) During PublishDirBatch (still tracked locally!) AND before ReleaseDirLease,
    // concurrent acquire_dir_lease on root or another dir must return DirLeasePendingRecall.
    let mount_hook1 = Arc::clone(&mount);
    let c1_batch_res = Arc::new(Mutex::new(None));
    let c1_batch_clone = Arc::clone(&c1_batch_res);
    transport.state.lock().unwrap().on_before_publish_dir_batch = Some(Box::new(move || {
        let res = mount_hook1.acquire_dir_lease(ROOT_INODE);
        *c1_batch_clone.lock().unwrap() = Some(res);
    }));
    let mount_hook2 = Arc::clone(&mount);
    let sub_c_ino = sub_c.inode;
    let c1_rel_res = Arc::new(Mutex::new(None));
    let c1_rel_clone = Arc::clone(&c1_rel_res);
    transport.state.lock().unwrap().on_before_release_dir = Some(Box::new(move || {
        let res = mount_hook2.acquire_dir_lease(sub_c_ino);
        *c1_rel_clone.lock().unwrap() = Some(res);
    }));
    let c1_outcomes = mount.poll_and_handle_recalls(true).unwrap();
    assert!(matches!(
        c1_outcomes.as_slice(),
        [RecallOutcome::Dir(DirRecallOutcome::Released { dir_inode, epoch, ops_flushed: 1 })]
            if *dir_inode == ROOT_INODE && *epoch == d_c1
    ));
    let acq_c1_batch = c1_batch_res
        .lock()
        .unwrap()
        .take()
        .expect("on_before_publish_dir_batch hook must run");
    assert!(
        matches!(
            acq_c1_batch,
            Err(VolumeClientError::DirLeasePendingRecall { dir_inode, .. })
                if dir_inode == ROOT_INODE
        ),
        "(c1) acquire_dir_lease during PublishDirBatch of active recall must return DirLeasePendingRecall, got {acq_c1_batch:?}"
    );
    let acq_c1_rel = c1_rel_res
        .lock()
        .unwrap()
        .take()
        .expect("on_before_release_dir hook must run");
    assert!(
        matches!(
            acq_c1_rel,
            Err(VolumeClientError::DirLeasePendingRecall { dir_inode, .. })
                if dir_inode == sub_c.inode
        ),
        "(c1) acquire_dir_lease(sub) during ReleaseDirLease of active recall must return DirLeasePendingRecall, got {acq_c1_rel:?}"
    );
    assert_eq!(mount.dir_lease(ROOT_INODE), None);
    assert_eq!(srv.dir_lease_epoch(ROOT_INODE, job), None);
    assert_eq!(mount.dir_lease(sub_c.inode), None);
    assert_eq!(srv.dir_lease_epoch(sub_c.inode, job), None);

    // (c2) Untracked dir lease on server: acquire_dir_lease receives d_c2 and pauses before
    // installing; recall fires and must NOT release d_c2 underneath acquire_dir_lease.
    let d_c2 = match mount
        .session()
        .call(VolumeRequest::AcquireDirLease {
            dir_inode: ROOT_INODE,
            reserved_ino_count: 16,
        })
        .unwrap()
    {
        VolumeResponse::DirLeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected response: {other:?}"),
    };
    let mount_hook = Arc::clone(&mount);
    let recall_c2_res = Arc::new(Mutex::new(None));
    let recall_c2_clone = Arc::clone(&recall_c2_res);
    transport.state.lock().unwrap().on_after_acquire_dir = Some(Box::new(move |ep| {
        assert_eq!(ep, d_c2);
        let res = mount_hook.handle_dir_recall(ROOT_INODE, d_c2);
        *recall_c2_clone.lock().unwrap() = Some(res);
    }));
    let got_d_c2 = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    assert_eq!(got_d_c2, d_c2);
    let r_c2 = recall_c2_res.lock().unwrap().take().expect("hook must run");
    assert!(
        matches!(
            r_c2,
            Err(VolumeClientError::DirLeasePendingRecall { dir_inode, .. })
                if dir_inode == ROOT_INODE
        ),
        "(c2) dir recall during in-flight acquire_dir_lease must not release d_c2, got {r_c2:?}"
    );
    assert_eq!(mount.dir_lease(ROOT_INODE), Some(d_c2));
    assert_eq!(
        srv.dir_lease_epoch(ROOT_INODE, job),
        Some(d_c2),
        "(c2) local and mock must agree on d_c2"
    );
    mount.handle_dir_recall(ROOT_INODE, d_c2).unwrap();
}

#[test]
fn direct_recall_handler_during_in_flight_acquire_returns_pending_recall_and_preserves_lease() {
    let srv = MockVolumeServer::new(224);
    let blobs = MockBlobStore::new();
    let transport = FaultHookTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 1);

    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(224, job, PlacementEpoch(1)),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    // 1. Direct handle_file_recall while open() is in flight.
    let file = mount
        .create(ROOT_INODE, "direct_file.txt", 0o644, 0, 0)
        .unwrap();
    let file_ino = file.inode;
    let mount_hook = Arc::clone(&mount);
    let file_recall_res = Arc::new(Mutex::new(None));
    let file_recall_clone = Arc::clone(&file_recall_res);
    let log_before_file = srv.rpc_log().len();
    transport.state.lock().unwrap().on_after_acquire_file = Some(Box::new(move |ep| {
        let res = mount_hook.handle_file_recall(file_ino, ep);
        *file_recall_clone.lock().unwrap() = Some(res);
    }));

    let h = mount.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, ex_epoch) = mount.file_lease(file.inode).unwrap();
    let direct_file = file_recall_res
        .lock()
        .unwrap()
        .take()
        .expect("on_after_acquire_file hook must run");
    assert_eq!(
        direct_file,
        Err(VolumeClientError::LeasePendingRecall {
            inode: file.inode,
            holder_job_id: job,
        })
    );
    assert!(
        !srv.rpc_log()[log_before_file..]
            .iter()
            .any(|r| matches!(r.request, VolumeRequest::ReleaseLease { .. })),
        "direct handle_file_recall during in-flight acquire must not send ReleaseLease"
    );
    assert_eq!(
        mount.file_lease(file.inode),
        Some((LeaseMode::Exclusive, ex_epoch))
    );
    assert_eq!(srv.file_lease_epoch(file.inode, job), Some(ex_epoch));
    mount.close(h).unwrap();

    // 2. Direct handle_dir_recall while acquire_dir_lease() is in flight (including nested dir).
    let sub = mount.mkdir(ROOT_INODE, "direct_sub", 0o755, 0, 0).unwrap();
    let mount_hook = Arc::clone(&mount);
    let dir_recall_same = Arc::new(Mutex::new(None));
    let dir_recall_same_clone = Arc::clone(&dir_recall_same);
    let dir_recall_root = Arc::new(Mutex::new(None));
    let dir_recall_root_clone = Arc::clone(&dir_recall_root);
    let sub_ino = sub.inode;
    let log_before_dir = srv.rpc_log().len();
    transport.state.lock().unwrap().on_after_acquire_dir = Some(Box::new(move |ep| {
        *dir_recall_same_clone.lock().unwrap() = Some(mount_hook.handle_dir_recall(sub_ino, ep));
        *dir_recall_root_clone.lock().unwrap() = Some(mount_hook.handle_dir_recall(ROOT_INODE, ep));
    }));

    let dir_ep = mount.acquire_dir_lease(sub.inode).unwrap();
    assert_eq!(
        dir_recall_same.lock().unwrap().take().unwrap(),
        Err(VolumeClientError::DirLeasePendingRecall {
            dir_inode: sub.inode,
            holder_job_id: job,
        })
    );
    assert_eq!(
        dir_recall_root.lock().unwrap().take().unwrap(),
        Err(VolumeClientError::DirLeasePendingRecall {
            dir_inode: ROOT_INODE,
            holder_job_id: job,
        })
    );
    assert!(
        !srv.rpc_log()[log_before_dir..]
            .iter()
            .any(|r| matches!(r.request, VolumeRequest::ReleaseDirLease { .. })),
        "direct handle_dir_recall during in-flight acquire must not send ReleaseDirLease"
    );
    assert_eq!(mount.dir_lease(sub.inode), Some(dir_ep));
    assert_eq!(srv.dir_lease_epoch(sub.inode, job), Some(dir_ep));
    mount.handle_dir_recall(sub.inode, dir_ep).unwrap();

    // 3. Deferring a notice via process_recall_notices while an acquire is in flight must NOT
    //    count as a failed attempt toward recall_retry_limit.
    let srv_def = MockVolumeServer::new(225);
    let transport_def = FaultHookTransport::new(Arc::clone(&srv_def));
    let mount_def = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(225, job, PlacementEpoch(1)).with_recall_retry_limit(2),
            Arc::clone(&transport_def),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let f_def = mount_def
        .create(ROOT_INODE, "defer_no_count.txt", 0o644, 0, 0)
        .unwrap();
    let f_def_ino = f_def.inode;
    let mount_def_hook = Arc::clone(&mount_def);
    let transport_def_hook = Arc::clone(&transport_def);
    transport_def.state.lock().unwrap().on_after_acquire_file = Some(Box::new(move |ep| {
        transport_def_hook
            .state
            .lock()
            .unwrap()
            .pushed_recalls
            .push(RecallNotice::FileRecall {
                volume_id: 225,
                inode: f_def_ino,
                epoch: ep,
                reason: RecallReason::ExclusiveConflict,
            });
        // Defer the same notice 4 times (> recall_retry_limit == 2) while acquire is in flight.
        for _ in 0..4 {
            assert!(
                mount_def_hook
                    .poll_and_handle_recalls(false)
                    .unwrap()
                    .is_empty()
            );
        }
    }));
    let h_def = mount_def
        .open(f_def.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, ep_def) = mount_def.file_lease(f_def.inode).unwrap();
    mount_def.write(h_def, 0, b"deferred-not-failed").unwrap();

    let def_outcomes = mount_def.poll_and_handle_recalls(true).unwrap();
    assert!(matches!(
        def_outcomes.as_slice(),
        [RecallOutcome::File(FileRecallOutcome::Released { inode, epoch, .. })]
            if *inode == f_def.inode && *epoch == ep_def
    ));
    assert!(mount_def.file_lease(f_def.inode).is_none());
    assert!(!srv_def.has_file_lease(f_def.inode, job));
    mount_def.close(h_def).unwrap();
}

#[test]
fn deferred_recall_blocks_new_conflicting_acquires_until_handled() {
    let srv = MockVolumeServer::new(226);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(226, job_a, PlacementEpoch(1)),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(226, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // --- Part 1: DirRecall deferred behind an in-flight acquire of an unrelated directory ---
    let dir1 = mount_b.mkdir(ROOT_INODE, "wait_d1", 0o755, 0, 0).unwrap();
    let dir2 = mount_b.mkdir(ROOT_INODE, "wait_d2", 0o755, 0, 0).unwrap();
    let dir3 = mount_b.mkdir(ROOT_INODE, "wait_d3", 0o755, 0, 0).unwrap();

    let d1 = mount_a.acquire_dir_lease(dir1.inode).unwrap();
    mount_a
        .create(dir1.inode, "batched_wait.txt", 0o644, 0, 0)
        .unwrap();
    assert_eq!(mount_a.pending_dir_ops(dir1.inode), 1);

    // Mount B contends on dir1, queuing DirRecall(dir1, d1) on the mock.
    assert_eq!(
        mount_b.lookup(dir1.inode, "batched_wait.txt"),
        Err(VolumeClientError::DirLeasePendingRecall {
            dir_inode: dir1.inode,
            holder_job_id: job_a,
        })
    );

    // While acquire_dir_lease(dir2) is in flight, poll_and_handle_recalls(true) defers
    // DirRecall(dir1, d1). A new acquire_dir_lease(dir3) started while it waits MUST get
    // DirLeasePendingRecall (both during dir2's acquire and after dir2 finishes before poll).
    let mount_a_hook = Arc::clone(&mount_a);
    let dir3_ino = dir3.inode;
    let dir3_during_hook = Arc::new(Mutex::new(None));
    let dir3_during_hook_clone = Arc::clone(&dir3_during_hook);
    transport_a.state.lock().unwrap().on_after_acquire_dir = Some(Box::new(move |_| {
        assert!(
            mount_a_hook
                .poll_and_handle_recalls(true)
                .unwrap()
                .is_empty()
        );
        *dir3_during_hook_clone.lock().unwrap() = Some(mount_a_hook.acquire_dir_lease(dir3_ino));
    }));

    let d2 = mount_a.acquire_dir_lease(dir2.inode).unwrap();
    let res_during = dir3_during_hook
        .lock()
        .unwrap()
        .take()
        .expect("on_after_acquire_dir hook must run");
    assert_eq!(
        res_during,
        Err(VolumeClientError::DirLeasePendingRecall {
            dir_inode: dir3.inode,
            holder_job_id: job_a,
        }),
        "acquire_dir_lease(dir3) while DirRecall(dir1) waits behind dir2 must be refused"
    );

    // After dir2's acquire completes (no acquire in flight), a new acquire_dir_lease(dir3)
    // before the next poll MUST STILL be refused so DirRecall(dir1) wins next.
    assert_eq!(
        mount_a.acquire_dir_lease(dir3.inode),
        Err(VolumeClientError::DirLeasePendingRecall {
            dir_inode: dir3.inode,
            holder_job_id: job_a,
        }),
        "acquire_dir_lease(dir3) while DirRecall(dir1) is waiting must be refused"
    );

    // Next poll runs the waiting DirRecall(dir1, d1) and flushes its batched create to the mock.
    let dir_outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        dir_outcomes,
        vec![RecallOutcome::Dir(DirRecallOutcome::Released {
            dir_inode: dir1.inode,
            epoch: d1,
            ops_flushed: 1,
        })]
    );
    assert!(mount_a.dir_lease(dir1.inode).is_none());
    assert!(!srv.has_dir_lease(dir1.inode, job_a));
    assert!(mount_b.lookup(dir1.inode, "batched_wait.txt").is_ok());
    assert_eq!(
        mount_a.debug_recall_state_counts(),
        (0, 0, 0, 0, 0),
        "waiting_recalls and all recall guards must be empty after waiting DirRecall completes"
    );

    // After the waiting recall completes, directory acquires succeed again.
    let d3 = mount_a.acquire_dir_lease(dir3.inode).unwrap();
    assert_eq!(mount_a.dir_lease(dir3.inode), Some(d3));
    mount_a.handle_dir_recall(dir2.inode, d2).unwrap();
    mount_a.handle_dir_recall(dir3.inode, d3).unwrap();

    // --- Part 2: FileRecall deferred behind an in-flight open of the same inode ---
    let file = mount_b
        .create(ROOT_INODE, "wait_file.txt", 0o644, 0, 0)
        .unwrap();
    let h1 = mount_a.open(file.inode, OpenFlags::SHARED_WRITE).unwrap();
    let (_, e1) = mount_a.file_lease(file.inode).unwrap();
    mount_a.write(h1, 0, b"before-file-wait").unwrap();

    // Mount B contends for Exclusive, queuing FileRecall(file, e1) on the mock.
    assert_eq!(
        mount_b.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall {
            inode: file.inode,
            holder_job_id: job_a,
        })
    );

    let mount_a_hook = Arc::clone(&mount_a);
    let file_ino = file.inode;
    let open3_during_hook = Arc::new(Mutex::new(None));
    let open3_during_hook_clone = Arc::clone(&open3_during_hook);
    transport_a.state.lock().unwrap().on_after_acquire_file = Some(Box::new(move |_| {
        assert!(
            mount_a_hook
                .poll_and_handle_recalls(true)
                .unwrap()
                .is_empty()
        );
        *open3_during_hook_clone.lock().unwrap() =
            Some(mount_a_hook.open(file_ino, OpenFlags::SHARED_WRITE));
    }));

    let h2 = mount_a.open(file.inode, OpenFlags::SHARED_WRITE).unwrap();
    let open3_res = open3_during_hook
        .lock()
        .unwrap()
        .take()
        .expect("on_after_acquire_file hook must run");
    assert_eq!(
        open3_res,
        Err(VolumeClientError::LeasePendingRecall {
            inode: file.inode,
            holder_job_id: job_a,
        }),
        "new open(SHARED_WRITE) while FileRecall waits behind in-flight open must be refused"
    );

    // After h2's open completes, a new open before the next poll must still be refused.
    assert_eq!(
        mount_a.open(file.inode, OpenFlags::SHARED_WRITE),
        Err(VolumeClientError::LeasePendingRecall {
            inode: file.inode,
            holder_job_id: job_a,
        }),
        "new open(SHARED_WRITE) while FileRecall is waiting must be refused"
    );

    // Next poll runs the waiting FileRecall, publishing dirty bytes and releasing e1.
    let file_outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert!(matches!(
        file_outcomes.as_slice(),
        [RecallOutcome::File(FileRecallOutcome::Released { inode, epoch, .. })]
            if *inode == file.inode && *epoch == e1
    ));
    assert!(mount_a.file_lease(file.inode).is_none());
    assert!(!srv.has_file_lease(file.inode, job_a));
    assert_eq!(
        mount_a.debug_recall_state_counts(),
        (0, 0, 0, 0, 0),
        "waiting_recalls and all recall guards must be empty after waiting FileRecall completes"
    );

    let hb_ro = mount_b.open(file.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(hb_ro, 0, 64).unwrap(), b"before-file-wait");
    mount_b.close(hb_ro).unwrap();

    // After the waiting recall completes, opening the file for write succeeds again.
    let h3 = mount_a.open(file.inode, OpenFlags::SHARED_WRITE).unwrap();
    let (_, e2) = mount_a.file_lease(file.inode).unwrap();
    assert!(e2 > e1);
    mount_a.close(h1).unwrap();
    mount_a.close(h2).unwrap();
    mount_a.close(h3).unwrap();
}

#[test]
fn failed_redeferred_recall_does_not_block_new_acquires() {
    let srv = MockVolumeServer::new(227);
    let blobs = MockBlobStore::new();
    let uploader = FailingBlobUploader::new(Arc::clone(&blobs));
    let job_a = JobId::new(0, 1);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(227, job_a, PlacementEpoch(1)).with_recall_retry_limit(5),
        Arc::clone(&srv),
        Arc::clone(&uploader),
        Arc::clone(&blobs),
    )
    .unwrap();

    let dir1 = mount_a.mkdir(ROOT_INODE, "fail_d1", 0o755, 0, 0).unwrap();
    let dir2 = mount_a.mkdir(ROOT_INODE, "fail_d2", 0o755, 0, 0).unwrap();
    let f1 = mount_a
        .create(ROOT_INODE, "fail_f1.txt", 0o644, 0, 0)
        .unwrap();
    let f2 = mount_a
        .create(ROOT_INODE, "fail_f2.txt", 0o644, 0, 0)
        .unwrap();

    // 1. Failing DirRecall on dir1 re-defers on BlobIo; acquiring dir2 must still succeed.
    let d1 = mount_a.acquire_dir_lease(dir1.inode).unwrap();
    let batched = mount_a
        .create(dir1.inode, "dirty_batched.txt", 0o644, 0, 0)
        .unwrap();
    let h_batched = mount_a
        .open(batched.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(h_batched, 0, b"needs-upload").unwrap();

    uploader.set_fail_uploads(true);
    srv.queue_recall(
        job_a,
        RecallNotice::DirRecall {
            volume_id: 227,
            dir_inode: dir1.inode,
            epoch: d1,
            reason: RecallReason::DirMutation,
        },
    );
    assert!(matches!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::BlobIo(_))
    ));
    assert_eq!(
        mount_a.debug_recall_state_counts().2,
        0,
        "failed re-deferred DirRecall must not set waiting_recalls"
    );

    // A new directory acquire on dir2 MUST NOT be blocked by dir1's failed re-deferred recall.
    let d2 = mount_a.acquire_dir_lease(dir2.inode).unwrap();
    assert_eq!(mount_a.dir_lease(dir2.inode), Some(d2));

    // 2. Failing FileRecall on f1 re-defers on BlobIo; opening f2 (and f1 SHARED_WRITE) must
    //    not be blocked.
    let h_f1 = mount_a.open(f1.inode, OpenFlags::SHARED_WRITE).unwrap();
    let (_, e1) = mount_a.file_lease(f1.inode).unwrap();
    mount_a.write(h_f1, 0, b"dirty-f1").unwrap();
    srv.queue_recall(
        job_a,
        RecallNotice::FileRecall {
            volume_id: 227,
            inode: f1.inode,
            epoch: e1,
            reason: RecallReason::ExclusiveConflict,
        },
    );
    assert!(matches!(
        mount_a.poll_and_handle_recalls(true),
        Err(VolumeClientError::BlobIo(_))
    ));
    assert_eq!(
        mount_a.debug_recall_state_counts().2,
        0,
        "failed re-deferred FileRecall must not set waiting_recalls"
    );

    let h_f2 = mount_a.open(f2.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let h_f1_second = mount_a.open(f1.inode, OpenFlags::SHARED_WRITE).unwrap();

    // Restore uploads and verify both re-deferred recalls finish cleanly on the next poll.
    uploader.set_fail_uploads(false);
    let outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(outcomes.len(), 2);
    mount_a.handle_dir_recall(dir2.inode, d2).unwrap();
    mount_a.close(h_batched).unwrap();
    mount_a.close(h_f2).unwrap();
    mount_a.close(h_f1).unwrap();
    mount_a.close(h_f1_second).unwrap();
}

#[test]
fn open_failed_fetch_getattr_preserves_lease_shared_with_concurrent_opener() {
    let srv = MockVolumeServer::new(228);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(228, job_a, PlacementEpoch(1)),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(228, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // --- Variant A: second opener paused just before installing the lease in cache ---
    let file_a = mount_b
        .create(ROOT_INODE, "uncached_race_a.txt", 0o644, 0, 0)
        .unwrap();
    let file_a_ino = file_a.inode;

    let b_t2_paused = Arc::new(std::sync::Barrier::new(2));
    let b_t1_failed = Arc::new(std::sync::Barrier::new(2));
    let t2_handle: Arc<Mutex<Option<thread::JoinHandle<Result<_, VolumeClientError>>>>> =
        Arc::new(Mutex::new(None));

    let mount_a_for_hook = Arc::clone(&mount_a);
    let transport_for_hook = Arc::clone(&transport_a);
    let b_t2_paused_hook = Arc::clone(&b_t2_paused);
    let b_t1_failed_hook = Arc::clone(&b_t1_failed);
    let t2_handle_hook = Arc::clone(&t2_handle);

    let log_start_a = srv.rpc_log().len();
    transport_a.state.lock().unwrap().on_before_getattr = Some(Box::new(move || {
        // Install on_after_getattr for opener 2 so opener 2 pauses right before locking cache.
        let b_paused = Arc::clone(&b_t2_paused_hook);
        let b_failed = Arc::clone(&b_t1_failed_hook);
        transport_for_hook.state.lock().unwrap().on_after_getattr = Some(Box::new(move || {
            b_paused.wait();
            b_failed.wait();
        }));

        let m2 = Arc::clone(&mount_a_for_hook);
        let jh = thread::spawn(move || m2.open(file_a_ino, OpenFlags::EXCLUSIVE_WRITE));
        *t2_handle_hook.lock().unwrap() = Some(jh);

        // Wait until opener 2 has received e1 + Getattr and is paused before cache install.
        b_t2_paused_hook.wait();

        // Fail opener 1's Getattr with Timeout.
        transport_for_hook
            .state
            .lock()
            .unwrap()
            .getattr_faults
            .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    }));

    let open1_res = mount_a.open(file_a.inode, OpenFlags::EXCLUSIVE_WRITE);
    // Unblock opener 2 regardless of open1_res so the test cannot hang on failure.
    b_t1_failed.wait();
    let h2_a = t2_handle
        .lock()
        .unwrap()
        .take()
        .expect("opener 2 must have been spawned")
        .join()
        .unwrap()
        .unwrap();

    assert_eq!(open1_res, Err(VolumeClientError::Timeout));
    assert!(
        !srv.rpc_log()[log_start_a..]
            .iter()
            .any(|r| matches!(r.request, VolumeRequest::ReleaseLease { inode, .. } if inode == file_a.inode)),
        "(Variant A) failed fetch_getattr must not send ReleaseLease while opener 2 is in flight"
    );
    let (mode_a, e_a) = mount_a
        .file_lease(file_a.inode)
        .expect("(Variant A) opener 2 must hold local lease");
    assert_eq!(mode_a, LeaseMode::Exclusive);
    assert_eq!(
        srv.file_lease_epoch(file_a.inode, job_a),
        Some(e_a),
        "(Variant A) mock must still hold epoch {e_a} for survivor"
    );
    mount_a.write(h2_a, 0, b"variant-a-ok").unwrap();
    assert_eq!(
        mount_a
            .lock(file_a.inode, 101, LockKind::Exclusive, 0, 4096)
            .unwrap(),
        LockResult::Acquired
    );
    assert_eq!(mount_a.local_locks(file_a.inode).len(), 1);
    mount_a.unlock(file_a.inode, 101, 0, 4096).unwrap();
    mount_a.close(h2_a).unwrap();
    assert!(!srv.has_file_lease(file_a.inode, job_a));

    // --- Variant B: second opener already completed, wrote, and took a local lock ---
    let file_b = mount_b
        .create(ROOT_INODE, "uncached_race_b.txt", 0o644, 0, 0)
        .unwrap();
    let file_b_ino = file_b.inode;

    let mount_a_for_hook = Arc::clone(&mount_a);
    let transport_for_hook = Arc::clone(&transport_a);
    let h2_b_slot = Arc::new(Mutex::new(None));
    let h2_b_slot_clone = Arc::clone(&h2_b_slot);
    let log_start_b = srv.rpc_log().len();
    transport_a.state.lock().unwrap().on_before_getattr = Some(Box::new(move || {
        let h2 = mount_a_for_hook
            .open(file_b_ino, OpenFlags::EXCLUSIVE_WRITE)
            .unwrap();
        mount_a_for_hook.write(h2, 0, b"variant-b-ok").unwrap();
        assert_eq!(
            mount_a_for_hook
                .lock(file_b_ino, 202, LockKind::Exclusive, 0, 4096)
                .unwrap(),
            LockResult::Acquired
        );
        *h2_b_slot_clone.lock().unwrap() = Some(h2);
        transport_for_hook
            .state
            .lock()
            .unwrap()
            .getattr_faults
            .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    }));

    assert_eq!(
        mount_a.open(file_b.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::Timeout)
    );
    let h2_b = h2_b_slot
        .lock()
        .unwrap()
        .take()
        .expect("opener 2 must have completed in hook");
    assert!(
        !srv.rpc_log()[log_start_b..]
            .iter()
            .any(|r| matches!(r.request, VolumeRequest::ReleaseLease { inode, .. } if inode == file_b.inode)),
        "(Variant B) failed fetch_getattr must not send ReleaseLease when opener 2 holds the lease"
    );
    let (mode_b, e_b) = mount_a
        .file_lease(file_b.inode)
        .expect("(Variant B) survivor must keep local lease");
    assert_eq!(mode_b, LeaseMode::Exclusive);
    assert_eq!(
        srv.file_lease_epoch(file_b.inode, job_a),
        Some(e_b),
        "(Variant B) mock must still hold epoch {e_b} for survivor"
    );
    let locks_b = mount_a.local_locks(file_b.inode);
    assert_eq!(locks_b.len(), 1);
    assert_eq!(locks_b[0].owner, 202);
    assert_eq!(
        mount_a.dirty_bytes(file_b.inode),
        b"variant-b-ok".len() as u64
    );

    mount_a.unlock(file_b.inode, 202, 0, 4096).unwrap();
    mount_a.close(h2_b).unwrap();
    assert!(!srv.has_file_lease(file_b.inode, job_a));

    let hb_ro = mount_b.open(file_b.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(hb_ro, 0, 64).unwrap(), b"variant-b-ok");
    mount_b.close(hb_ro).unwrap();
}

struct SeededRng(u64);

impl SeededRng {
    fn new(seed: u64) -> Self {
        Self(seed ^ 0x9E37_79B9_7F4A_7C15)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }
}

fn is_expected_concurrent_error(err: &VolumeClientError) -> bool {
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

fn make_seeded_fault_decider(seed: u64, fault_pct: u64) -> FaultDecider {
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

fn run_multithreaded_invariant_seed(seed_idx: usize, seed: u64) {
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

#[test]
fn multithreaded_lease_recall_and_fault_invariants() {
    const SEEDS: [u64; 8] = [
        0x1570_0001,
        0x1570_0002,
        0x243F_6A88_85A3_08D3,
        0x1319_8A2E_0370_7344,
        0xA409_3822_299F_31D0,
        0x082E_FA98_EC4E_6C89,
        0x4528_21E6_38D0_1377,
        0xBE54_66CF_34E9_0C6C,
    ];
    for (idx, &seed) in SEEDS.iter().enumerate() {
        run_multithreaded_invariant_seed(idx, seed);
    }
}

#[test]
fn acquire_file_lease_lost_reply_after_apply_keeps_polling_and_releases_orphan() {
    let srv = MockVolumeServer::new(320);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(320, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(320, job_b, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount_a
        .create(ROOT_INODE, "orphan.bin", 0o644, 0, 0)
        .unwrap();

    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_file_faults
        .push_back((FaultMode::AfterApply, VolumeClientError::Timeout));

    assert_eq!(
        mount_a.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::Timeout)
    );
    assert_eq!(mount_a.file_lease(file.inode), None);
    assert!(mount_a.session().held_leases().is_empty());
    assert!(mount_a.may_hold_any_lease());
    assert_eq!(mount_a.debug_possible_orphan_count(), 1);
    assert!(srv.has_file_lease(file.inode, job_a));
    let orphan_epoch = srv.file_lease_epoch(file.inode, job_a).unwrap();

    // Contender triggers recall of the orphaned lease.
    assert!(matches!(
        mount_b.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == file.inode && holder_job_id == job_a
    ));

    // ONE poll_and_handle_recalls(true) fetches the notice and releases the orphan.
    let outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes,
        vec![RecallOutcome::File(FileRecallOutcome::Released {
            inode: file.inode,
            epoch: orphan_epoch,
            chunks_published: 0,
            bytes_published: 0,
            progress_reports_sent: 0,
            locks_handed_over: 0,
            shared_mmap_revoked: false,
        })]
    );
    assert!(!srv.has_file_lease(file.inode, job_a));

    // Contender's acquire now succeeds.
    let h_b = mount_b
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_b.close(h_b).unwrap();

    // Orphan set is empty and next poll on mount_a sends no PollRecalls.
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());
    let polls_before = srv.count_poll_recalls_for_job(job_a);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(srv.count_poll_recalls_for_job(job_a), polls_before);
}

#[test]
fn acquire_dir_lease_lost_reply_after_apply_keeps_polling_and_releases_orphan() {
    let srv = MockVolumeServer::new(321);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(321, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(321, job_b, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let dir = mount_a
        .mkdir(ROOT_INODE, "orphan_dir", 0o755, 0, 0)
        .unwrap();

    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_dir_faults
        .push_back((FaultMode::AfterApply, VolumeClientError::Timeout));

    assert_eq!(
        mount_a.acquire_dir_lease(dir.inode),
        Err(VolumeClientError::Timeout)
    );
    assert_eq!(mount_a.dir_lease(dir.inode), None);
    assert!(mount_a.session().held_leases().is_empty());
    assert!(mount_a.may_hold_any_lease());
    assert_eq!(mount_a.debug_possible_orphan_count(), 1);
    assert!(srv.has_dir_lease(dir.inode, job_a));
    let orphan_epoch = srv.dir_lease_epoch(dir.inode, job_a).unwrap();

    // Contender triggers recall of the orphaned directory lease.
    assert!(matches!(
        mount_b.acquire_dir_lease(dir.inode),
        Err(VolumeClientError::DirLeasePendingRecall { dir_inode, holder_job_id })
            if dir_inode == dir.inode && holder_job_id == job_a
    ));

    // ONE poll_and_handle_recalls(true) fetches the notice and releases the orphan.
    let outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes,
        vec![RecallOutcome::Dir(DirRecallOutcome::Released {
            dir_inode: dir.inode,
            epoch: orphan_epoch,
            ops_flushed: 0,
        })]
    );
    assert!(!srv.has_dir_lease(dir.inode, job_a));

    // Contender's acquire now succeeds.
    assert!(mount_b.acquire_dir_lease(dir.inode).is_ok());

    // Orphan set is empty and next poll on mount_a sends no PollRecalls.
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());
    let polls_before = srv.count_poll_recalls_for_job(job_a);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(srv.count_poll_recalls_for_job(job_a), polls_before);
}

#[test]
fn upgrade_file_lease_lost_reply_recall_drops_superseded_epoch_and_preserves_strict_dirty() {
    let srv = MockVolumeServer::new(322);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(322, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(322, job_b, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let shared_flags = OpenFlags {
        read: true,
        write: true,
        truncate: false,
        append: false,
        requested_lease: Some(LeaseMode::SharedWrite),
    };

    // Case 1: contender modifies the extent after recall -> fsync fails closed with ExtentVersionConflict.
    let f_conflict = mount_a
        .create(ROOT_INODE, "upg_conflict.bin", 0o644, 0, 0)
        .unwrap();
    let h_a1 = mount_a.open(f_conflict.inode, shared_flags).unwrap();
    let (mode_e1, epoch_e1) = mount_a.file_lease(f_conflict.inode).unwrap();
    assert_eq!(mode_e1, LeaseMode::SharedWrite);
    mount_a.write(h_a1, 0, b"mount-a-dirty").unwrap();

    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_file_faults
        .push_back((FaultMode::AfterApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.open(f_conflict.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::Timeout)
    );
    assert_eq!(
        mount_a.file_lease(f_conflict.inode),
        Some((LeaseMode::SharedWrite, epoch_e1))
    );
    assert_eq!(mount_a.debug_possible_orphan_count(), 1);
    assert!(mount_a.may_hold_any_lease());
    let upgraded_e1 = srv.file_lease_epoch(f_conflict.inode, job_a).unwrap();
    assert!(upgraded_e1 > epoch_e1);

    assert!(matches!(
        mount_b.open(f_conflict.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == f_conflict.inode && holder_job_id == job_a
    ));

    let outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes,
        vec![RecallOutcome::File(FileRecallOutcome::Released {
            inode: f_conflict.inode,
            epoch: upgraded_e1,
            chunks_published: 0,
            bytes_published: 0,
            progress_reports_sent: 0,
            locks_handed_over: 0,
            shared_mmap_revoked: false,
        })]
    );
    assert!(!srv.has_file_lease(f_conflict.inode, job_a));
    assert_eq!(mount_a.file_lease(f_conflict.inode), None);
    assert!(mount_a.is_lease_revoked(f_conflict.inode));
    assert_eq!(mount_a.dirty_bytes(f_conflict.inode), 13);
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());

    // Mount B writes at offset 0 (advancing version 0 -> 1).
    let h_b1 = mount_b
        .open(f_conflict.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_b.write(h_b1, 0, b"mount-b-wins!").unwrap();
    mount_b.close(h_b1).unwrap();

    // Mount A's fsync MUST fail closed with ExtentVersionConflict (strict version check).
    assert_eq!(
        mount_a.fsync(h_a1),
        Err(VolumeClientError::ExtentVersionConflict {
            inode: f_conflict.inode,
            file_offset: 0,
            expected: 0,
            actual: 1,
        })
    );
    assert_eq!(mount_a.dirty_bytes(f_conflict.inode), 13);

    // Case 2: contender does NOT modify the extent -> fsync republishes cleanly under a new lease.
    let f_clean = mount_a
        .create(ROOT_INODE, "upg_clean.bin", 0o644, 0, 0)
        .unwrap();
    let h_a2 = mount_a.open(f_clean.inode, shared_flags).unwrap();
    let (_, epoch_e2) = mount_a.file_lease(f_clean.inode).unwrap();
    mount_a.write(h_a2, 0, b"republish-me").unwrap();

    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_file_faults
        .push_back((FaultMode::AfterApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.open(f_clean.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::Timeout)
    );
    assert_eq!(mount_a.debug_possible_orphan_count(), 1);
    assert!(mount_a.may_hold_any_lease());
    let upgraded_e2 = srv.file_lease_epoch(f_clean.inode, job_a).unwrap();
    assert!(upgraded_e2 > epoch_e2);

    assert!(matches!(
        mount_b.open(f_clean.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == f_clean.inode && holder_job_id == job_a
    ));
    let outcomes2 = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes2,
        vec![RecallOutcome::File(FileRecallOutcome::Released {
            inode: f_clean.inode,
            epoch: upgraded_e2,
            chunks_published: 0,
            bytes_published: 0,
            progress_reports_sent: 0,
            locks_handed_over: 0,
            shared_mmap_revoked: false,
        })]
    );
    assert_eq!(mount_a.file_lease(f_clean.inode), None);
    assert_eq!(mount_a.dirty_bytes(f_clean.inode), 12);
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());

    let h_b2 = mount_b
        .open(f_clean.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_b.close(h_b2).unwrap();

    mount_a.fsync(h_a2).unwrap();
    assert_eq!(mount_a.dirty_bytes(f_clean.inode), 0);
    mount_a.close(h_a2).unwrap();

    let h_b2_ro = mount_b.open(f_clean.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(h_b2_ro, 0, 64).unwrap(), b"republish-me");
    mount_b.close(h_b2_ro).unwrap();

    // Case 3: upgrade reply lost, then local close sends ReleaseLease(E) -> StaleLeaseEpoch;
    // mount MUST keep polling until the newer epoch E+1 is recalled and released.
    let f_stale = mount_a
        .create(ROOT_INODE, "upg_stale.bin", 0o644, 0, 0)
        .unwrap();
    let h_a3 = mount_a.open(f_stale.inode, shared_flags).unwrap();
    let (_, epoch_e3) = mount_a.file_lease(f_stale.inode).unwrap();

    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_file_faults
        .push_back((FaultMode::AfterApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.open(f_stale.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::Timeout)
    );
    let upgraded_e3 = srv.file_lease_epoch(f_stale.inode, job_a).unwrap();
    assert!(upgraded_e3 > epoch_e3);

    // Close releases local epoch E -> StaleLeaseEpoch from server (which holds E+1).
    mount_a.close(h_a3).unwrap();
    assert_eq!(mount_a.file_lease(f_stale.inode), None);
    assert!(mount_a.session().held_leases().is_empty());
    assert_eq!(mount_a.debug_possible_orphan_count(), 1);
    assert!(mount_a.may_hold_any_lease());
    assert_eq!(
        srv.file_lease_epoch(f_stale.inode, job_a),
        Some(upgraded_e3)
    );

    assert!(matches!(
        mount_b.open(f_stale.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == f_stale.inode && holder_job_id == job_a
    ));
    let outcomes3 = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes3,
        vec![RecallOutcome::File(FileRecallOutcome::Released {
            inode: f_stale.inode,
            epoch: upgraded_e3,
            chunks_published: 0,
            bytes_published: 0,
            progress_reports_sent: 0,
            locks_handed_over: 0,
            shared_mmap_revoked: false,
        })]
    );
    assert!(!srv.has_file_lease(f_stale.inode, job_a));
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());

    let polls_before = srv.count_poll_recalls_for_job(job_a);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(srv.count_poll_recalls_for_job(job_a), polls_before);
}

#[test]
fn refused_acquires_do_not_record_possible_orphan_and_keep_skipping_poll() {
    let srv = MockVolumeServer::new(323);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(323, job_a, PlacementEpoch(1)),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(323, job_b, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let f1 = mount_b
        .create(ROOT_INODE, "held_by_b.bin", 0o644, 0, 0)
        .unwrap();
    let d1 = mount_b
        .mkdir(ROOT_INODE, "held_dir_b", 0o755, 0, 0)
        .unwrap();
    let h_b = mount_b.open(f1.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount_b.acquire_dir_lease(d1.inode).unwrap();

    // Pending-recall refusals from the service do not put targets in possible_orphans.
    assert!(matches!(
        mount_a.open(f1.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { .. })
    ));
    assert!(matches!(
        mount_a.acquire_dir_lease(d1.inode),
        Err(VolumeClientError::DirLeasePendingRecall { .. })
    ));
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());
    let polls_before = srv.count_poll_recalls_for_job(job_a);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(srv.count_poll_recalls_for_job(job_a), polls_before);

    // PermissionDenied refusals do not put targets in possible_orphans.
    {
        let mut st = transport_a.state.lock().unwrap();
        st.acquire_file_faults.push_back((
            FaultMode::BeforeApply,
            VolumeClientError::PermissionDenied("denied".into()),
        ));
        st.acquire_dir_faults.push_back((
            FaultMode::BeforeApply,
            VolumeClientError::PermissionDenied("denied".into()),
        ));
    }
    assert!(matches!(
        mount_a.open(f1.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::PermissionDenied(_))
    ));
    assert!(matches!(
        mount_a.acquire_dir_lease(d1.inode),
        Err(VolumeClientError::PermissionDenied(_))
    ));
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());
    let polls_before = srv.count_poll_recalls_for_job(job_a);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(srv.count_poll_recalls_for_job(job_a), polls_before);

    mount_b.close(h_b).unwrap();

    // Local guard refusal (ActiveRecallGuard blocking InFlightAcquireGuard before anything is sent).
    let f2 = mount_a
        .create(ROOT_INODE, "local_guard.bin", 0o644, 0, 0)
        .unwrap();
    let h_a2 = mount_a.open(f2.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount_a.write(h_a2, 0, b"dirty").unwrap();
    let (_, ep2) = mount_a.file_lease(f2.inode).unwrap();

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    transport_a.state.lock().unwrap().on_before_publish = Some(Box::new(move || {
        entered_tx.send(()).unwrap();
        resume_rx.recv().unwrap();
    }));

    let m_a_recall = Arc::clone(&mount_a);
    let recall_t = thread::spawn(move || m_a_recall.handle_file_recall(f2.inode, ep2));
    entered_rx.recv().unwrap();

    // Refused locally by InFlightAcquireGuard before any RPC is sent.
    assert!(matches!(
        mount_a.open(f2.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == f2.inode && holder_job_id == job_a
    ));

    resume_tx.send(()).unwrap();
    assert!(matches!(
        recall_t.join().unwrap(),
        Ok(FileRecallOutcome::Released { .. })
    ));
    mount_a.close(h_a2).unwrap();

    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());
    let polls_before = srv.count_poll_recalls_for_job(job_a);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(srv.count_poll_recalls_for_job(job_a), polls_before);
}

#[test]
fn later_successful_acquire_clears_possible_orphan() {
    let srv = MockVolumeServer::new(324);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(324, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount_a
        .create(ROOT_INODE, "clear_file.bin", 0o644, 0, 0)
        .unwrap();
    let dir = mount_a.mkdir(ROOT_INODE, "clear_dir", 0o755, 0, 0).unwrap();

    // File: Timeout before apply records possible_orphan -> polls until cleared by later acquire.
    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_file_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::Timeout)
    );
    assert_eq!(mount_a.debug_possible_orphan_count(), 1);
    assert!(mount_a.may_hold_any_lease());
    let polls_before = srv.count_poll_recalls_for_job(job_a);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(srv.count_poll_recalls_for_job(job_a), polls_before + 1);

    // Later successful acquire clears the entry; closing releases the lease and stops polling.
    let h = mount_a
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    mount_a.close(h).unwrap();
    assert!(!mount_a.may_hold_any_lease());
    let polls_before = srv.count_poll_recalls_for_job(job_a);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(srv.count_poll_recalls_for_job(job_a), polls_before);

    // Dir: Timeout before apply records possible_orphan -> later successful acquire clears it.
    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_dir_faults
        .push_back((FaultMode::BeforeApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.acquire_dir_lease(dir.inode),
        Err(VolumeClientError::Timeout)
    );
    assert_eq!(mount_a.debug_possible_orphan_count(), 1);
    assert!(mount_a.may_hold_any_lease());
    let polls_before = srv.count_poll_recalls_for_job(job_a);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(srv.count_poll_recalls_for_job(job_a), polls_before + 1);

    let dir_ep = mount_a.acquire_dir_lease(dir.inode).unwrap();
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(matches!(
        mount_a.handle_dir_recall(dir.inode, dir_ep),
        Ok(DirRecallOutcome::Released { .. })
    ));
    assert!(!mount_a.may_hold_any_lease());
    let polls_before = srv.count_poll_recalls_for_job(job_a);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(srv.count_poll_recalls_for_job(job_a), polls_before);
}

#[test]
fn stale_queued_recall_after_uncertain_acquire_keeps_possible_orphan_and_releases_newer_epoch() {
    let srv = MockVolumeServer::new(325);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(325, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(325, job_b, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Directory lease sequence (deterministic reproduction of seed 0x13198a2e03707344):
    // 1. Mount A holds D1; Mount B contends, queueing DirRecall(dir, D1).
    let dir = mount_a.mkdir(ROOT_INODE, "stale_dir", 0o755, 0, 0).unwrap();
    let d1 = mount_a.acquire_dir_lease(dir.inode).unwrap();
    assert!(matches!(
        mount_b.lookup(dir.inode, "probe"),
        Err(VolumeClientError::DirLeasePendingRecall { dir_inode, holder_job_id })
            if dir_inode == dir.inode && holder_job_id == job_a
    ));

    // 2. Before polling the queued notice, Mount A releases D1 directly (local lease is None),
    //    leaving the stale DirRecall(dir, D1) sitting in the server's recall queue.
    assert!(matches!(
        mount_a.handle_dir_recall(dir.inode, d1),
        Ok(DirRecallOutcome::Released { dir_inode, epoch, .. })
            if dir_inode == dir.inode && epoch == d1
    ));
    assert_eq!(mount_a.dir_lease(dir.inode), None);

    // 3. Uncertain acquire grants D2 > D1 at the server and loses the reply.
    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_dir_faults
        .push_back((FaultMode::AfterApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.acquire_dir_lease(dir.inode),
        Err(VolumeClientError::Timeout)
    );
    let d2 = srv.dir_lease_epoch(dir.inode, job_a).unwrap();
    assert!(d2 > d1);
    assert_eq!(mount_a.debug_possible_orphan_count(), 1);
    assert!(mount_a.may_hold_any_lease());

    // 4. Poll answers the stale queued notice DirRecall(dir, D1) -> StaleLeaseEpoch.
    //    The possible_orphan entry MUST stay and mount_a MUST keep polling.
    let outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes,
        vec![RecallOutcome::Dir(DirRecallOutcome::AlreadyReleased {
            dir_inode: dir.inode,
            epoch: d1,
        })]
    );
    assert_eq!(srv.dir_lease_epoch(dir.inode, job_a), Some(d2));
    assert_eq!(
        mount_a.debug_possible_orphan_count(),
        1,
        "stale-epoch release for old dir notice D1 must not clear possible_orphan for live D2"
    );
    assert!(
        mount_a.may_hold_any_lease(),
        "mount_a must keep polling while D2 is still held at the service"
    );

    // 5. Mount B contends -> service queues DirRecall(dir, D2); next poll releases D2 with Unit.
    assert!(matches!(
        mount_b.lookup(dir.inode, "probe"),
        Err(VolumeClientError::DirLeasePendingRecall { dir_inode, holder_job_id })
            if dir_inode == dir.inode && holder_job_id == job_a
    ));
    let outcomes2 = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes2,
        vec![RecallOutcome::Dir(DirRecallOutcome::Released {
            dir_inode: dir.inode,
            epoch: d2,
            ops_flushed: 0,
        })]
    );
    assert!(!srv.has_dir_lease(dir.inode, job_a));
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());
    assert!(mount_b.acquire_dir_lease(dir.inode).is_ok());

    // File lease sequence (same pattern):
    let file = mount_a
        .create(ROOT_INODE, "stale_file.bin", 0o644, 0, 0)
        .unwrap();
    let h_a = mount_a
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, e1) = mount_a.file_lease(file.inode).unwrap();
    assert!(matches!(
        mount_b.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == file.inode && holder_job_id == job_a
    ));
    mount_a.close(h_a).unwrap();
    assert_eq!(mount_a.file_lease(file.inode), None);

    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_file_faults
        .push_back((FaultMode::AfterApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::Timeout)
    );
    let e2 = srv.file_lease_epoch(file.inode, job_a).unwrap();
    assert!(e2 > e1);

    let file_outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        file_outcomes,
        vec![RecallOutcome::File(FileRecallOutcome::AlreadyReleased {
            inode: file.inode,
            epoch: e1,
        })]
    );
    assert_eq!(srv.file_lease_epoch(file.inode, job_a), Some(e2));
    assert_eq!(
        mount_a.debug_possible_orphan_count(),
        1,
        "stale-epoch release for old file notice E1 must not clear possible_orphan for live E2"
    );
    assert!(mount_a.may_hold_any_lease());

    assert!(matches!(
        mount_b.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == file.inode && holder_job_id == job_a
    ));
    let file_outcomes2 = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        file_outcomes2,
        vec![RecallOutcome::File(FileRecallOutcome::Released {
            inode: file.inode,
            epoch: e2,
            chunks_published: 0,
            bytes_published: 0,
            progress_reports_sent: 0,
            locks_handed_over: 0,
            shared_mmap_revoked: false,
        })]
    );
    assert!(!srv.has_file_lease(file.inode, job_a));
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());
    let h_b = mount_b
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_b.close(h_b).unwrap();
}

#[test]
fn two_consecutive_uncertain_acquires_stale_middle_recall_keeps_possible_orphan_for_latest_epoch() {
    let srv = MockVolumeServer::new(326);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(326, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(326, job_b, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let shared_flags = OpenFlags {
        read: true,
        write: true,
        truncate: false,
        append: false,
        requested_lease: Some(LeaseMode::SharedWrite),
    };

    let file = mount_a
        .create(ROOT_INODE, "double_uncertain.bin", 0o644, 0, 0)
        .unwrap();
    let h_a = mount_a.open(file.inode, shared_flags).unwrap();
    let (_, e1) = mount_a.file_lease(file.inode).unwrap();

    // Acquire 1 (Exclusive): applies E2 > E1 at service, reply lost.
    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_file_faults
        .push_back((FaultMode::AfterApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::Timeout)
    );
    let e2 = srv.file_lease_epoch(file.inode, job_a).unwrap();
    assert!(e2 > e1);

    // Contender queues FileRecall(file, E2).
    assert!(matches!(
        mount_b.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == file.inode && holder_job_id == job_a
    ));

    // Before Mount A polls FileRecall(E2), Acquire 2 (SharedWrite) applies E3 > E2, reply lost.
    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_file_faults
        .push_back((FaultMode::AfterApply, VolumeClientError::Timeout));
    assert_eq!(
        mount_a.open(file.inode, shared_flags),
        Err(VolumeClientError::Timeout)
    );
    let e3 = srv.file_lease_epoch(file.inode, job_a).unwrap();
    assert!(e3 > e2);

    // Mount A polls FileRecall(file, E2) -> sends ReleaseLease(E2) -> StaleLeaseEpoch (service holds E3).
    // Local E1 is dropped because E1 <= E2, so only possible_orphans keeps mount_a polling!
    let outcomes1 = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes1,
        vec![RecallOutcome::File(FileRecallOutcome::AlreadyReleased {
            inode: file.inode,
            epoch: e2,
        })]
    );
    assert_eq!(mount_a.file_lease(file.inode), None);
    assert!(mount_a.session().held_leases().is_empty());
    assert_eq!(srv.file_lease_epoch(file.inode, job_a), Some(e3));
    assert_eq!(
        mount_a.debug_possible_orphan_count(),
        1,
        "stale-epoch answer for middle epoch E2 must not clear possible_orphan for live E3"
    );
    assert!(
        mount_a.may_hold_any_lease(),
        "mount_a must keep polling until live epoch E3 is recalled and released"
    );

    // Contender triggers FileRecall(file, E3); Mount A polls and releases E3 cleanly.
    assert!(matches!(
        mount_b.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == file.inode && holder_job_id == job_a
    ));
    let outcomes2 = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes2,
        vec![RecallOutcome::File(FileRecallOutcome::Released {
            inode: file.inode,
            epoch: e3,
            chunks_published: 0,
            bytes_published: 0,
            progress_reports_sent: 0,
            locks_handed_over: 0,
            shared_mmap_revoked: false,
        })]
    );
    assert!(!srv.has_file_lease(file.inode, job_a));
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());

    let h_b = mount_b
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_b.close(h_b).unwrap();
    mount_a.close(h_a).unwrap();
}

#[test]
fn acquire_disconnected_after_apply_then_replayed_pending_recall_or_refusal_records_possible_orphan()
 {
    let srv = MockVolumeServer::new(327);
    // Model a reopen where the original seq is no longer in the service's dedup table
    // (evicted past `max_session_dedup_entries`), so the replay executes anew and may
    // receive `*PendingRecall` or a refusal even though attempt 0 already granted the lease.
    srv.set_max_session_dedup_entries(0);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(327, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(327, job_b, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Case 1a: File AcquireLease attempt 0 applies + Disconnected; attempt 1 returns LeasePendingRecall.
    let f1 = mount_a
        .create(ROOT_INODE, "disc_f1.bin", 0o644, 0, 0)
        .unwrap();
    {
        let mut st = transport_a.state.lock().unwrap();
        st.acquire_file_faults.push_back((
            FaultMode::AfterApply,
            VolumeClientError::Disconnected("lost after apply".into()),
        ));
        st.acquire_file_override_responses
            .push_back(VolumeResponse::LeasePendingRecall {
                holder_job_id: job_b,
            });
    }
    assert!(matches!(
        mount_a.open(f1.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == f1.inode && holder_job_id == job_b
    ));
    let e1 = srv.file_lease_epoch(f1.inode, job_a).unwrap();
    assert!(mount_a.session().pending_unacked_seqs().is_empty());
    assert_eq!(
        mount_a.debug_possible_orphan_count(),
        1,
        "replayed AcquireLease getting LeasePendingRecall after disconnect must record possible_orphan"
    );
    assert!(mount_a.may_hold_any_lease());

    assert!(matches!(
        mount_b.open(f1.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == f1.inode && holder_job_id == job_a
    ));
    let out1 = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        out1,
        vec![RecallOutcome::File(FileRecallOutcome::Released {
            inode: f1.inode,
            epoch: e1,
            chunks_published: 0,
            bytes_published: 0,
            progress_reports_sent: 0,
            locks_handed_over: 0,
            shared_mmap_revoked: false,
        })]
    );
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());
    let hb1 = mount_b.open(f1.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount_b.close(hb1).unwrap();

    // Case 1b: File AcquireLease attempt 0 applies + Disconnected; attempt 1 returns QuiesceInProgress refusal.
    let f2 = mount_a
        .create(ROOT_INODE, "disc_f2.bin", 0o644, 0, 0)
        .unwrap();
    {
        let mut st = transport_a.state.lock().unwrap();
        st.acquire_file_faults.push_back((
            FaultMode::AfterApply,
            VolumeClientError::Disconnected("lost after apply".into()),
        ));
        st.acquire_file_faults.push_back((
            FaultMode::BeforeApply,
            VolumeClientError::Remote {
                code: wire_code::QUIESCE_IN_PROGRESS,
                message: "quiescing".into(),
            },
        ));
    }
    assert!(matches!(
        mount_a.open(f2.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::Remote { code, .. }) if code == wire_code::QUIESCE_IN_PROGRESS
    ));
    let e2 = srv.file_lease_epoch(f2.inode, job_a).unwrap();
    assert!(mount_a.session().pending_unacked_seqs().is_empty());
    assert_eq!(
        mount_a.debug_possible_orphan_count(),
        1,
        "replayed AcquireLease getting refusal error after disconnect must record possible_orphan"
    );
    assert!(mount_a.may_hold_any_lease());

    assert!(matches!(
        mount_b.open(f2.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == f2.inode && holder_job_id == job_a
    ));
    let out2 = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        out2,
        vec![RecallOutcome::File(FileRecallOutcome::Released {
            inode: f2.inode,
            epoch: e2,
            chunks_published: 0,
            bytes_published: 0,
            progress_reports_sent: 0,
            locks_handed_over: 0,
            shared_mmap_revoked: false,
        })]
    );
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());

    // Case 2a: Dir AcquireDirLease attempt 0 applies + Disconnected; attempt 1 returns DirLeasePendingRecall.
    let d1 = mount_a.mkdir(ROOT_INODE, "disc_d1", 0o755, 0, 0).unwrap();
    {
        let mut st = transport_a.state.lock().unwrap();
        st.acquire_dir_faults.push_back((
            FaultMode::AfterApply,
            VolumeClientError::Disconnected("lost after apply".into()),
        ));
        st.acquire_dir_override_responses
            .push_back(VolumeResponse::DirLeasePendingRecall {
                holder_job_id: job_b,
            });
    }
    assert!(matches!(
        mount_a.acquire_dir_lease(d1.inode),
        Err(VolumeClientError::DirLeasePendingRecall { dir_inode, holder_job_id })
            if dir_inode == d1.inode && holder_job_id == job_b
    ));
    let de1 = srv.dir_lease_epoch(d1.inode, job_a).unwrap();
    assert!(mount_a.session().pending_unacked_seqs().is_empty());
    assert_eq!(
        mount_a.debug_possible_orphan_count(),
        1,
        "replayed AcquireDirLease getting DirLeasePendingRecall after disconnect must record possible_orphan"
    );
    assert!(mount_a.may_hold_any_lease());

    assert!(matches!(
        mount_b.acquire_dir_lease(d1.inode),
        Err(VolumeClientError::DirLeasePendingRecall { dir_inode, holder_job_id })
            if dir_inode == d1.inode && holder_job_id == job_a
    ));
    let out_d1 = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        out_d1,
        vec![RecallOutcome::Dir(DirRecallOutcome::Released {
            dir_inode: d1.inode,
            epoch: de1,
            ops_flushed: 0,
        })]
    );
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());

    // Case 2b: Dir AcquireDirLease attempt 0 applies + Disconnected; attempt 1 returns PermissionDenied refusal.
    let d2 = mount_a.mkdir(ROOT_INODE, "disc_d2", 0o755, 0, 0).unwrap();
    {
        let mut st = transport_a.state.lock().unwrap();
        st.acquire_dir_faults.push_back((
            FaultMode::AfterApply,
            VolumeClientError::Disconnected("lost after apply".into()),
        ));
        st.acquire_dir_faults.push_back((
            FaultMode::BeforeApply,
            VolumeClientError::PermissionDenied("refused on replay".into()),
        ));
    }
    assert!(matches!(
        mount_a.acquire_dir_lease(d2.inode),
        Err(VolumeClientError::PermissionDenied(_))
    ));
    let de2 = srv.dir_lease_epoch(d2.inode, job_a).unwrap();
    assert!(mount_a.session().pending_unacked_seqs().is_empty());
    assert_eq!(
        mount_a.debug_possible_orphan_count(),
        1,
        "replayed AcquireDirLease getting refusal error after disconnect must record possible_orphan"
    );
    assert!(mount_a.may_hold_any_lease());

    assert!(matches!(
        mount_b.acquire_dir_lease(d2.inode),
        Err(VolumeClientError::DirLeasePendingRecall { dir_inode, holder_job_id })
            if dir_inode == d2.inode && holder_job_id == job_a
    ));
    let out_d2 = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        out_d2,
        vec![RecallOutcome::Dir(DirRecallOutcome::Released {
            dir_inode: d2.inode,
            epoch: de2,
            ops_flushed: 0,
        })]
    );
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());
}

#[test]
fn acquire_disconnected_after_apply_replayed_at_same_epoch_returns_grant_without_orphan() {
    let srv = MockVolumeServer::new(330);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(330, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // 1. File AcquireLease: attempt 0 applies on server then disconnects before reply.
    //    Same-instance same-epoch reopen preserves applied_seqs, so attempt 1 receives
    //    the cached LeaseGranted with the original epoch, tracks the lease, and records
    //    no possible_orphan.
    let f1 = mount_a
        .create(ROOT_INODE, "same_epoch_file.bin", 0o644, 0, 0)
        .unwrap();
    let sid_before_file = mount_a.session_info().session_id;
    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_file_faults
        .push_back((
            FaultMode::AfterApply,
            VolumeClientError::Disconnected("lost file grant reply".into()),
        ));

    let h = mount_a
        .open(f1.inode, OpenFlags::EXCLUSIVE_WRITE)
        .expect("replayed file acquire at same epoch must return original grant from dedup table");
    let srv_file_epoch = srv.file_lease_epoch(f1.inode, job_a).unwrap();
    assert_ne!(
        mount_a.session_info().session_id,
        sid_before_file,
        "disconnect must have triggered a session reopen"
    );
    assert_eq!(
        mount_a.file_lease(f1.inode),
        Some((LeaseMode::Exclusive, srv_file_epoch))
    );
    assert_eq!(
        mount_a.debug_possible_orphan_count(),
        0,
        "replayed applied file acquire answered from dedup table must record no possible_orphan"
    );
    mount_a.close(h).unwrap();
    assert_eq!(mount_a.file_lease(f1.inode), None);
    assert!(!srv.has_file_lease(f1.inode, job_a));

    // 2. Dir AcquireDirLease: attempt 0 applies then disconnects before reply.
    //    Same-instance same-epoch reopen replays from applied_seqs, returns the original
    //    DirLeaseGranted, tracks the dir lease, and records no possible_orphan.
    let d1 = mount_a
        .mkdir(ROOT_INODE, "same_epoch_dir", 0o755, 0, 0)
        .unwrap();
    let sid_before_dir = mount_a.session_info().session_id;
    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_dir_faults
        .push_back((
            FaultMode::AfterApply,
            VolumeClientError::Disconnected("lost dir grant reply".into()),
        ));

    let granted_dir_epoch = mount_a
        .acquire_dir_lease(d1.inode)
        .expect("replayed dir acquire at same epoch must return original grant from dedup table");
    let srv_dir_epoch = srv.dir_lease_epoch(d1.inode, job_a).unwrap();
    assert_ne!(
        mount_a.session_info().session_id,
        sid_before_dir,
        "disconnect must have triggered a session reopen"
    );
    assert_eq!(granted_dir_epoch, srv_dir_epoch);
    assert_eq!(mount_a.dir_lease(d1.inode), Some(srv_dir_epoch));
    assert_eq!(
        mount_a.debug_possible_orphan_count(),
        0,
        "replayed applied dir acquire answered from dedup table must record no possible_orphan"
    );
}

#[test]
fn acquire_retries_exhausted_while_disconnected_keeps_polling_then_reconnect_pending_recall_records_possible_orphan()
 {
    let srv = MockVolumeServer::new(328);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(328, job_a, PlacementEpoch(1)).with_max_reconnect_retries(1),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(328, job_b, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // File lease: attempt 0 applies + Disconnected, attempt 1 also Disconnected -> retries exhausted.
    let f1 = mount_a
        .create(ROOT_INODE, "rec_f1.bin", 0o644, 0, 0)
        .unwrap();
    {
        let mut st = transport_a.state.lock().unwrap();
        st.acquire_file_faults.push_back((
            FaultMode::AfterApply,
            VolumeClientError::Disconnected("attempt 0 lost after apply".into()),
        ));
        st.acquire_file_faults.push_back((
            FaultMode::BeforeApply,
            VolumeClientError::Disconnected("attempt 1 lost".into()),
        ));
    }
    assert!(
        mount_a
            .open(f1.inode, OpenFlags::EXCLUSIVE_WRITE)
            .unwrap_err()
            .is_transient_disconnect()
    );
    let e1 = srv.file_lease_epoch(f1.inode, job_a).unwrap();

    // Request stays in pending_unacked; mount keeps polling via has_held_or_pending_lease().
    assert_eq!(mount_a.session().pending_unacked_seqs().len(), 1);
    assert!(mount_a.session().has_held_or_pending_lease());
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(mount_a.may_hold_any_lease());
    let polls_before = srv.count_poll_recalls_for_job(job_a);
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(srv.count_poll_recalls_for_job(job_a), polls_before + 1);

    // Explicit reconnect replays it and receives LeasePendingRecall -> possible_orphan recorded.
    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_file_override_responses
        .push_back(VolumeResponse::LeasePendingRecall {
            holder_job_id: job_b,
        });
    let rec = mount_a.reconnect(PlacementEpoch(2)).unwrap();
    assert_eq!(rec.replayed.len(), 1);
    assert!(mount_a.session().pending_unacked_seqs().is_empty());
    assert_eq!(
        mount_a.debug_possible_orphan_count(),
        1,
        "reconnect replay getting LeasePendingRecall must record possible_orphan before dropping pending_unacked"
    );
    assert!(mount_a.may_hold_any_lease());

    assert!(matches!(
        mount_b.open(f1.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == f1.inode && holder_job_id == job_a
    ));
    let out_f = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        out_f,
        vec![RecallOutcome::File(FileRecallOutcome::Released {
            inode: f1.inode,
            epoch: e1,
            chunks_published: 0,
            bytes_published: 0,
            progress_reports_sent: 0,
            locks_handed_over: 0,
            shared_mmap_revoked: false,
        })]
    );
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());

    // Directory lease: retries exhausted while disconnected, then reconnect replay gets DirLeasePendingRecall.
    let d1 = mount_a.mkdir(ROOT_INODE, "rec_d1", 0o755, 0, 0).unwrap();
    {
        let mut st = transport_a.state.lock().unwrap();
        st.acquire_dir_faults.push_back((
            FaultMode::AfterApply,
            VolumeClientError::Disconnected("attempt 0 dir lost after apply".into()),
        ));
        st.acquire_dir_faults.push_back((
            FaultMode::BeforeApply,
            VolumeClientError::Disconnected("attempt 1 dir lost".into()),
        ));
    }
    assert!(
        mount_a
            .acquire_dir_lease(d1.inode)
            .unwrap_err()
            .is_transient_disconnect()
    );
    let de1 = srv.dir_lease_epoch(d1.inode, job_a).unwrap();
    assert_eq!(mount_a.session().pending_unacked_seqs().len(), 1);
    assert!(mount_a.session().has_held_or_pending_lease());
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(mount_a.may_hold_any_lease());

    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_dir_override_responses
        .push_back(VolumeResponse::DirLeasePendingRecall {
            holder_job_id: job_b,
        });
    let rec_dir = mount_a.reconnect(PlacementEpoch(3)).unwrap();
    assert_eq!(rec_dir.replayed.len(), 1);
    assert!(mount_a.session().pending_unacked_seqs().is_empty());
    assert_eq!(
        mount_a.debug_possible_orphan_count(),
        1,
        "reconnect replay getting DirLeasePendingRecall must record possible_orphan before dropping pending_unacked"
    );
    assert!(mount_a.may_hold_any_lease());

    assert!(matches!(
        mount_b.acquire_dir_lease(d1.inode),
        Err(VolumeClientError::DirLeasePendingRecall { dir_inode, holder_job_id })
            if dir_inode == d1.inode && holder_job_id == job_a
    ));
    let out_d = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        out_d,
        vec![RecallOutcome::Dir(DirRecallOutcome::Released {
            dir_inode: d1.inode,
            epoch: de1,
            ops_flushed: 0,
        })]
    );
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());
    assert!(mount_b.acquire_dir_lease(d1.inode).is_ok());

    // Refusal error on reconnect replay (QuiesceInProgress) also records possible_orphan before
    // dropping pending_unacked.
    let f2 = mount_a
        .create(ROOT_INODE, "rec_f2.bin", 0o644, 0, 0)
        .unwrap();
    {
        let mut st = transport_a.state.lock().unwrap();
        st.acquire_file_faults.push_back((
            FaultMode::AfterApply,
            VolumeClientError::Disconnected("attempt 0 lost after apply".into()),
        ));
        st.acquire_file_faults.push_back((
            FaultMode::BeforeApply,
            VolumeClientError::Disconnected("attempt 1 lost".into()),
        ));
    }
    assert!(
        mount_a
            .open(f2.inode, OpenFlags::EXCLUSIVE_WRITE)
            .unwrap_err()
            .is_transient_disconnect()
    );
    let e2 = srv.file_lease_epoch(f2.inode, job_a).unwrap();
    assert_eq!(mount_a.session().pending_unacked_seqs().len(), 1);
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(mount_a.may_hold_any_lease());

    transport_a
        .state
        .lock()
        .unwrap()
        .acquire_file_faults
        .push_back((
            FaultMode::BeforeApply,
            VolumeClientError::Remote {
                code: wire_code::QUIESCE_IN_PROGRESS,
                message: "quiescing".into(),
            },
        ));
    let rec_refused = mount_a.reconnect(PlacementEpoch(4)).unwrap();
    assert_eq!(rec_refused.replayed.len(), 1);
    assert!(mount_a.session().pending_unacked_seqs().is_empty());
    assert_eq!(mount_a.debug_possible_orphan_count(), 1);
    assert!(mount_a.may_hold_any_lease());

    assert!(matches!(
        mount_b.open(f2.inode, OpenFlags::EXCLUSIVE_WRITE),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == f2.inode && holder_job_id == job_a
    ));
    let out_f2 = mount_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        out_f2,
        vec![RecallOutcome::File(FileRecallOutcome::Released {
            inode: f2.inode,
            epoch: e2,
            chunks_published: 0,
            bytes_published: 0,
            progress_reports_sent: 0,
            locks_handed_over: 0,
            shared_mmap_revoked: false,
        })]
    );
    assert_eq!(mount_a.debug_possible_orphan_count(), 0);
    assert!(!mount_a.may_hold_any_lease());
}

#[test]
fn acquire_blob_io_or_not_leader_after_apply_records_possible_orphan() {
    let srv = MockVolumeServer::new(329);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(329, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(329, job_b, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    for (idx, err) in [
        VolumeClientError::BlobIo("auto-flush put_index failed".into()),
        VolumeClientError::NotLeader("auto-flush RootFlushed step-down".into()),
        VolumeClientError::InvalidArgument("auto-flush envelope overflow".into()),
    ]
    .into_iter()
    .enumerate()
    {
        // File lease:
        let file = mount_a
            .create(ROOT_INODE, &format!("post_commit_f{idx}.bin"), 0o644, 0, 0)
            .unwrap();
        transport_a
            .state
            .lock()
            .unwrap()
            .acquire_file_faults
            .push_back((FaultMode::AfterApply, err.clone()));
        assert_eq!(
            mount_a.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
            Err(err.clone())
        );
        let fe = srv.file_lease_epoch(file.inode, job_a).unwrap();
        assert_eq!(
            mount_a.debug_possible_orphan_count(),
            1,
            "AcquireLease error {err:?} after apply must record possible_orphan"
        );
        assert!(mount_a.may_hold_any_lease());

        assert!(matches!(
            mount_b.open(file.inode, OpenFlags::EXCLUSIVE_WRITE),
            Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
                if inode == file.inode && holder_job_id == job_a
        ));
        let out_f = mount_a.poll_and_handle_recalls(true).unwrap();
        assert_eq!(
            out_f,
            vec![RecallOutcome::File(FileRecallOutcome::Released {
                inode: file.inode,
                epoch: fe,
                chunks_published: 0,
                bytes_published: 0,
                progress_reports_sent: 0,
                locks_handed_over: 0,
                shared_mmap_revoked: false,
            })]
        );
        assert_eq!(mount_a.debug_possible_orphan_count(), 0);
        assert!(!mount_a.may_hold_any_lease());

        // Dir lease:
        let dir = mount_a
            .mkdir(ROOT_INODE, &format!("post_commit_d{idx}"), 0o755, 0, 0)
            .unwrap();
        transport_a
            .state
            .lock()
            .unwrap()
            .acquire_dir_faults
            .push_back((FaultMode::AfterApply, err.clone()));
        assert_eq!(mount_a.acquire_dir_lease(dir.inode), Err(err.clone()));
        let de = srv.dir_lease_epoch(dir.inode, job_a).unwrap();
        assert_eq!(
            mount_a.debug_possible_orphan_count(),
            1,
            "AcquireDirLease error {err:?} after apply must record possible_orphan"
        );
        assert!(mount_a.may_hold_any_lease());

        assert!(matches!(
            mount_b.acquire_dir_lease(dir.inode),
            Err(VolumeClientError::DirLeasePendingRecall { dir_inode, holder_job_id })
                if dir_inode == dir.inode && holder_job_id == job_a
        ));
        let out_d = mount_a.poll_and_handle_recalls(true).unwrap();
        assert_eq!(
            out_d,
            vec![RecallOutcome::Dir(DirRecallOutcome::Released {
                dir_inode: dir.inode,
                epoch: de,
                ops_flushed: 0,
            })]
        );
        assert_eq!(mount_a.debug_possible_orphan_count(), 0);
        assert!(!mount_a.may_hold_any_lease());
    }
}

struct ReopenGateState {
    /// Number of non-OpenSession requests to hold until `fail_gate_target` arrive, then fail all.
    fail_gate_target: usize,
    fail_gate_arrived: usize,
    /// If true, pause the next `OpenSession` AFTER server execution until `release_open` is set.
    pause_next_open: bool,
    open_paused_count: usize,
    release_open: bool,
    open_calls: usize,
    open_in_flight: usize,
    open_max_concurrent: usize,
}

struct ReopenGateTransport {
    srv: Arc<MockVolumeServer>,
    state: Mutex<ReopenGateState>,
    cv: std::sync::Condvar,
}

impl ReopenGateTransport {
    fn new(srv: Arc<MockVolumeServer>) -> Arc<Self> {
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

    fn wait_cond(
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

fn join_with_timeout<T: Send + 'static>(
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

#[test]
fn concurrent_reopen_if_unchanged_sends_single_open_session_and_stores_current_id() {
    let srv = MockVolumeServer::new(340);
    let transport = ReopenGateTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 40);

    let (session, _) = VolumeSession::open(
        340,
        job,
        PlacementEpoch(1),
        Vec::new(),
        Arc::clone(&transport),
    )
    .unwrap();
    let session = Arc::new(session);
    let initial_sid = session.info().session_id;
    assert_eq!(srv.active_session_id(job), Some(initial_sid));

    // Arm gate so both worker threads fail on `initial_sid` simultaneously, and pause the
    // first OpenSession after server execution so the second thread reaches reopen_lock
    // while the first OpenSession is in flight.
    {
        let mut st = transport.state.lock().unwrap();
        st.fail_gate_target = 2;
        st.fail_gate_arrived = 0;
        st.pause_next_open = true;
        st.release_open = false;
        st.open_calls = 0;
        st.open_max_concurrent = 0;
    }

    let s1 = Arc::clone(&session);
    let t1 = thread::spawn(move || s1.call(VolumeRequest::Getattr { inode: ROOT_INODE }));
    let s2 = Arc::clone(&session);
    let t2 = thread::spawn(move || s2.call(VolumeRequest::Getattr { inode: ROOT_INODE }));

    // Wait until the winning thread's OpenSession has executed on the mock and paused.
    transport.wait_cond(Duration::from_secs(5), "first reopen paused", |st| {
        st.open_paused_count == 1
    });
    // Give the losing thread time to reach `reopen_if_unchanged` and block on `reopen_lock`.
    thread::sleep(Duration::from_millis(50));
    {
        let mut st = transport.state.lock().unwrap();
        assert_eq!(
            st.open_calls, 1,
            "second thread must wait on reopen_lock and not send a concurrent OpenSession"
        );
        assert_eq!(st.open_max_concurrent, 1);
        st.release_open = true;
        transport.cv.notify_all();
    }

    let r1 = join_with_timeout(t1, Duration::from_secs(5), "worker t1").unwrap();
    let r2 = join_with_timeout(t2, Duration::from_secs(5), "worker t2").unwrap();
    assert!(matches!(r1, VolumeResponse::Getattr { .. }));
    assert!(matches!(r2, VolumeResponse::Getattr { .. }));

    let st = transport.state.lock().unwrap();
    assert_eq!(
        st.open_calls, 1,
        "exactly one OpenSession must be sent when two threads fail on the same session"
    );
    assert_eq!(st.open_max_concurrent, 1);
    drop(st);

    let stored_sid = session.info().session_id;
    assert_ne!(stored_sid, initial_sid);
    assert_eq!(
        Some(stored_sid),
        srv.active_session_id(job),
        "stored session_id must match the service's current active session"
    );

    // Subsequent call succeeds without another OpenSession.
    assert!(matches!(
        session
            .call(VolumeRequest::Getattr { inode: ROOT_INODE })
            .unwrap(),
        VolumeResponse::Getattr { .. }
    ));
    assert_eq!(transport.state.lock().unwrap().open_calls, 1);
}

#[test]
fn reconnect_racing_reopen_serializes_open_session_and_stores_servers_current_id() {
    let srv = MockVolumeServer::new(341);
    let transport = ReopenGateTransport::new(Arc::clone(&srv));
    let job = JobId::new(0, 41);

    let (session, _) = VolumeSession::open(
        341,
        job,
        PlacementEpoch(1),
        Vec::new(),
        Arc::clone(&transport),
    )
    .unwrap();
    let session = Arc::new(session);
    let sid1 = session.info().session_id;

    // Ordering A: `reconnect(PlacementEpoch(2))` holds `reopen_lock` while a failing `call`
    // enters `reopen_if_unchanged(sid1)`. Only ONE OpenSession (from reconnect) must be sent.
    {
        let mut st = transport.state.lock().unwrap();
        st.fail_gate_target = 1;
        st.fail_gate_arrived = 0;
        st.pause_next_open = true;
        st.open_paused_count = 0;
        st.release_open = false;
        st.open_calls = 0;
        st.open_max_concurrent = 0;
    }

    let s_rec = Arc::clone(&session);
    let t_rec = thread::spawn(move || s_rec.reconnect(PlacementEpoch(2)));
    transport.wait_cond(
        Duration::from_secs(5),
        "reconnect OpenSession paused",
        |st| st.open_paused_count == 1,
    );

    // Launch a call that fails on `sid1` while `reconnect` is still inside `OpenSession`.
    let s_call = Arc::clone(&session);
    let t_call = thread::spawn(move || s_call.call(VolumeRequest::Getattr { inode: ROOT_INODE }));
    transport.wait_cond(Duration::from_secs(5), "call failed on sid1", |st| {
        st.fail_gate_arrived == 1
    });
    thread::sleep(Duration::from_millis(50));
    {
        let mut st = transport.state.lock().unwrap();
        assert_eq!(
            st.open_calls, 1,
            "reopen_if_unchanged must wait on reopen_lock while reconnect is opening"
        );
        st.release_open = true;
        transport.cv.notify_all();
    }

    let rec_out = join_with_timeout(t_rec, Duration::from_secs(5), "reconnect A").unwrap();
    let call_out = join_with_timeout(t_call, Duration::from_secs(5), "call A").unwrap();
    assert!(matches!(call_out, VolumeResponse::Getattr { .. }));
    assert_ne!(rec_out.session_id, sid1);
    assert_eq!(session.info().session_id, rec_out.session_id);
    assert_eq!(session.info().placement_epoch, PlacementEpoch(2));
    assert_eq!(srv.active_session_id(job), Some(rec_out.session_id));
    {
        let st = transport.state.lock().unwrap();
        assert_eq!(
            st.open_calls, 1,
            "after reconnect stores the new session id, waiting reopen_if_unchanged must not open again"
        );
        assert_eq!(st.open_max_concurrent, 1);
    }

    // Ordering B: `reopen_if_unchanged` acquires `reopen_lock` first and pauses AFTER the server
    // allocates S3 (evicting S2), while `reconnect(PlacementEpoch(2))` races it.
    // Without `reopen_lock`, reconnect could allocate S4 (evicting S3), store S4, and then
    // `reopen_if_unchanged` would overwrite `st.session_id` with the evicted S3!
    {
        let mut st = transport.state.lock().unwrap();
        st.fail_gate_target = 1;
        st.fail_gate_arrived = 0;
        st.pause_next_open = true;
        st.open_paused_count = 0;
        st.release_open = false;
        st.open_calls = 0;
        st.open_max_concurrent = 0;
    }

    let s_call2 = Arc::clone(&session);
    let t_call2 = thread::spawn(move || s_call2.call(VolumeRequest::Getattr { inode: ROOT_INODE }));
    transport.wait_cond(Duration::from_secs(5), "reopen OpenSession paused", |st| {
        st.open_paused_count == 1
    });

    let s_rec2 = Arc::clone(&session);
    let t_rec2 = thread::spawn(move || s_rec2.reconnect(PlacementEpoch(2)));
    thread::sleep(Duration::from_millis(50));
    {
        let mut st = transport.state.lock().unwrap();
        assert_eq!(
            st.open_calls, 1,
            "reconnect must block on reopen_lock until in-flight reopen finishes storing its session id"
        );
        assert_eq!(st.open_max_concurrent, 1);
        st.release_open = true;
        transport.cv.notify_all();
    }

    let rec_out2 = join_with_timeout(t_rec2, Duration::from_secs(5), "reconnect B").unwrap();
    let call_out2 = join_with_timeout(t_call2, Duration::from_secs(5), "call B").unwrap();
    assert!(matches!(call_out2, VolumeResponse::Getattr { .. }));
    assert_eq!(
        session.info().session_id,
        srv.active_session_id(job).unwrap(),
        "stored session_id must match the service's current active session (never an evicted id)"
    );
    assert_eq!(session.info().session_id, rec_out2.session_id);
    assert_eq!(transport.state.lock().unwrap().open_max_concurrent, 1);

    // Subsequent call must succeed immediately with zero extra OpenSession RPCs.
    let opens_before = transport.state.lock().unwrap().open_calls;
    assert!(matches!(
        session
            .call(VolumeRequest::Getattr { inode: ROOT_INODE })
            .unwrap(),
        VolumeResponse::Getattr { .. }
    ));
    assert_eq!(transport.state.lock().unwrap().open_calls, opens_before);
}

#[test]
fn restore_resume_same_epoch_from_older_snapshot_does_not_replay_cached_reply_of_different_request()
{
    let srv = MockVolumeServer::new(342);
    let blobs = MockBlobStore::new();
    let job = JobId::new(0, 42);

    let orig = SharedVolumeMount::mount(
        MountConfig::new(342, job, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let orig_instance = orig.session_info().client_instance;
    assert_ne!(orig_instance, 0);

    // Take a mount snapshot before the original mount issues another mutating request.
    let snap = orig.export_mount_state();
    let encoded = snap.encode().unwrap();
    let decoded = VolumeMountSnapshot::decode(&encoded).unwrap();
    let shared_seq = decoded.next_seq;

    // Original mount keeps running after the snapshot and creates "file_a.txt" under `shared_seq`.
    let attr_a = orig.create(ROOT_INODE, "file_a.txt", 0o644, 0, 0).unwrap();
    assert_eq!(
        srv.lookup_child(ROOT_INODE, "file_a.txt"),
        Some(attr_a.inode)
    );

    // Restore-resume from the older snapshot at the SAME placement epoch.
    let (resumed, revoked) = SharedVolumeMount::restore_resume(
        &decoded,
        PlacementEpoch(1),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    assert!(revoked.is_empty());
    assert_eq!(resumed.session_info().next_seq, shared_seq);

    // Run a different mutating request (`Create` of "file_b.txt") on the restored mount; it
    // carries the exact same sequence number `shared_seq`.
    let attr_b = resumed
        .create(ROOT_INODE, "file_b.txt", 0o644, 0, 0)
        .unwrap();

    // Assert that "file_b.txt" exists on the service with its own inode and the reply is B's, not A's.
    assert_ne!(
        attr_b.inode, attr_a.inode,
        "restored mount's Create(file_b.txt) must not receive cached Create(file_a.txt) reply"
    );
    assert_eq!(
        srv.lookup_child(ROOT_INODE, "file_b.txt"),
        Some(attr_b.inode),
        "file_b.txt must exist on the service with the returned inode"
    );
    assert_eq!(
        srv.lookup_child(ROOT_INODE, "file_a.txt"),
        Some(attr_a.inode),
        "file_a.txt must remain on the service with its own inode"
    );
    assert_ne!(
        resumed.session_info().client_instance,
        orig_instance,
        "restore_resume must allocate a fresh client_instance"
    );
}

// ---------------------------------------------------------------------------
// Exit sync_mount() with deferred / waiting / transport-pushed recalls (#1723)
// ---------------------------------------------------------------------------

const SYNC_RECALL_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

struct SyncTestLatch {
    ready: Mutex<bool>,
    cv: std::sync::Condvar,
}

impl SyncTestLatch {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            ready: Mutex::new(false),
            cv: std::sync::Condvar::new(),
        })
    }

    fn signal(&self) {
        let mut ready = self.ready.lock().unwrap_or_else(|e| e.into_inner());
        *ready = true;
        self.cv.notify_all();
    }

    fn wait(&self, what: &str) {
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

struct SignalOnDrop(Arc<SyncTestLatch>);

impl Drop for SignalOnDrop {
    fn drop(&mut self) {
        self.0.signal();
    }
}

/// Helper: open `inode` for `EXCLUSIVE_WRITE` on `mount_a` while a hook pauses after the server
/// grants the lease, contends from `mount_b` to queue `FileRecall`, and runs one
/// `poll_and_handle_recalls(true)` on another thread so the recall is deferred behind the
/// in-flight acquire and `File(inode)` stays in `waiting_recalls` once `open` returns.
fn open_with_deferred_file_recall(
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

#[test]
fn sync_mount_handles_waiting_file_recall_and_publishes_unleased_dirty_inode() {
    // Review sequence A: unleased dirty inode; an acquire for it is held in flight by the hook;
    // a file recall for that inode is delivered by one `poll_and_handle_recalls(true)` on another
    // thread (so it is deferred and the target is waiting); the acquire ends without a lease; no
    // further poll runs. `sync_mount()` must clear the waiting recall, publish the dirty data,
    // and leave nothing waiting or deferred.
    let srv = MockVolumeServer::new(330);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(330, job_a, PlacementEpoch(1)),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(330, job_b, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount_b
        .create(ROOT_INODE, "seq_a_unleased_dirty.txt", 0o644, 0, 0)
        .unwrap();

    // Write dirty bytes under an exclusive lease, then revoke on the service so `close()` fails
    // with `StaleLeaseEpoch`, leaving the inode unleased (`lease == None`) with dirty pages kept.
    let h1 = mount_a
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, e1) = mount_a.file_lease(file.inode).unwrap();
    mount_a.write(h1, 0, b"seq-a-dirty-payload").unwrap();
    srv.force_revoke_file_lease(file.inode, job_a);
    assert!(
        mount_a
            .close(h1)
            .expect_err("close after revocation must fail with StaleLeaseEpoch")
            .is_stale_lease_epoch()
    );
    assert!(mount_a.file_lease(file.inode).is_none());

    // Queue a file recall for the old epoch on the service.
    srv.queue_recall(
        job_a,
        RecallNotice::FileRecall {
            volume_id: 330,
            inode: file.inode,
            epoch: e1,
            reason: RecallReason::ExclusiveConflict,
        },
    );

    // Hold a fresh acquire for `file.inode` in flight on another thread, run one
    // `poll_and_handle_recalls(true)` while it is in flight so the recall is deferred and
    // `File(file.inode)` is inserted into `waiting_recalls`, then end the acquire without a lease.
    let entered = SyncTestLatch::new();
    let release = SyncTestLatch::new();
    let entered_hook = Arc::clone(&entered);
    let release_hook = Arc::clone(&release);
    {
        let mut st = transport_a.state.lock().unwrap();
        st.on_before_acquire_file = Some(Box::new(move || {
            entered_hook.signal();
            release_hook.wait("poll thread to defer FileRecall during sequence A acquire");
        }));
        st.acquire_file_faults.push_back((
            FaultMode::BeforeApply,
            VolumeClientError::LeasePendingRecall {
                inode: file.inode,
                holder_job_id: job_b,
            },
        ));
    }

    let _release_guard = SignalOnDrop(Arc::clone(&release));
    let (res_tx, res_rx) = std::sync::mpsc::channel();
    let mount_a_open = Arc::clone(&mount_a);
    let entered_abort = Arc::clone(&entered);
    let acquire_thread = thread::spawn(move || {
        let _entered_guard = SignalOnDrop(entered_abort);
        let res = mount_a_open.open(file.inode, OpenFlags::EXCLUSIVE_WRITE);
        let _ = res_tx.send(res);
    });

    entered.wait("sequence A acquire to enter hook");
    let poll_outcomes = mount_a.poll_and_handle_recalls(true).unwrap();
    assert!(
        poll_outcomes.is_empty(),
        "FileRecall during in-flight acquire must be deferred"
    );
    assert_eq!(
        mount_a.debug_recall_state_counts(),
        (1, 0, 1, 1, 0),
        "expected 1 in-flight acquire, 1 waiting recall, 1 deferred recall"
    );

    release.signal();
    let acquire_res = res_rx
        .recv_timeout(SYNC_RECALL_WAIT_TIMEOUT)
        .expect("timed out waiting for sequence A acquire thread");
    acquire_thread
        .join()
        .expect("sequence A acquire thread panicked");
    assert_eq!(
        acquire_res,
        Err(VolumeClientError::LeasePendingRecall {
            inode: file.inode,
            holder_job_id: job_b,
        })
    );

    // Acquire ended without a lease; no further poll runs before exit `sync_mount()`.
    assert!(mount_a.file_lease(file.inode).is_none());
    assert_eq!(mount_a.debug_recall_state_counts(), (0, 0, 1, 1, 0));

    let poll_count_before = srv.count_poll_recalls_for_job(job_a);
    assert_eq!(
        mount_a
            .sync_mount()
            .expect("sync_mount must clear waiting recall and publish unleased dirty inode"),
        0
    );
    assert_eq!(
        srv.count_poll_recalls_for_job(job_a),
        poll_count_before,
        "sync_mount must not send PollRecalls"
    );
    assert_eq!(
        mount_a.debug_recall_state_counts(),
        (0, 0, 0, 0, 0),
        "nothing may remain waiting, deferred, or pending after sync_mount"
    );
    assert!(mount_a.file_lease(file.inode).is_none());
    assert!(!srv.has_file_lease(file.inode, job_a));

    let hb = mount_b.open(file.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(
        mount_b.read(hb, 0, 64).unwrap(),
        b"seq-a-dirty-payload",
        "service must hold the published bytes"
    );
    mount_b.close(hb).unwrap();
}

#[test]
fn sync_mount_releases_lease_for_waiting_file_recall_with_dirty_data() {
    // Review sequence B (dirty case): waiting recall on an inode holding an exclusive lease with
    // dirty data. `sync_mount()` must publish the dirty bytes, send `ReleaseLease` for that epoch,
    // clear the local lease, and let another mount open the file for write at once.
    let srv = MockVolumeServer::new(331);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(331, job_a, PlacementEpoch(1)).with_max_reconnect_retries(0),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(331, job_b, PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    let f_dirty = mount_b
        .create(ROOT_INODE, "seq_b_dirty.txt", 0o644, 0, 0)
        .unwrap();
    let (h_dirty, e_dirty) = open_with_deferred_file_recall(
        &srv,
        &transport_a,
        &mount_a,
        &mount_b,
        job_a,
        f_dirty.inode,
    );
    mount_a.write(h_dirty, 0, b"seq-b-dirty-bytes").unwrap();
    // Simulate a transient close publish failure leaving the inode idle with dirty data and lease.
    transport_a.state.lock().unwrap().fault_decider = Some(Box::new(|req| {
        if matches!(req, VolumeRequest::Publish { .. }) {
            Some((
                FaultMode::BeforeApply,
                VolumeClientError::Disconnected("transient close outage".into()),
            ))
        } else {
            None
        }
    }));
    assert!(matches!(
        mount_a.close(h_dirty),
        Err(VolumeClientError::Disconnected(_))
    ));
    transport_a.state.lock().unwrap().fault_decider = None;
    assert_eq!(
        mount_a.file_lease(f_dirty.inode),
        Some((LeaseMode::Exclusive, e_dirty))
    );
    assert_eq!(mount_a.debug_recall_state_counts(), (0, 0, 1, 1, 0));

    let log_start = srv.rpc_log().len();
    let poll_count_before = srv.count_poll_recalls_for_job(job_a);
    assert_eq!(mount_a.sync_mount().unwrap(), 0);
    assert_eq!(srv.count_poll_recalls_for_job(job_a), poll_count_before);
    assert!(
        srv.rpc_log()[log_start..].iter().any(|r| matches!(
            r.request,
            VolumeRequest::ReleaseLease { inode, epoch }
                if inode == f_dirty.inode && epoch == e_dirty
        )),
        "sync_mount must send ReleaseLease for the deferred recall epoch (dirty case)"
    );
    assert!(mount_a.file_lease(f_dirty.inode).is_none());
    assert!(!srv.has_file_lease(f_dirty.inode, job_a));
    assert_eq!(mount_a.debug_recall_state_counts(), (0, 0, 0, 0, 0));

    let hb_dirty = mount_b
        .open(f_dirty.inode, OpenFlags::EXCLUSIVE_WRITE)
        .expect("mount_b must open dirty-recalled file for write at once after sync_mount");
    assert_eq!(mount_b.read(hb_dirty, 0, 64).unwrap(), b"seq-b-dirty-bytes");
    mount_b.close(hb_dirty).unwrap();
}

#[test]
fn sync_mount_releases_lease_for_waiting_file_recall_after_close_publish() {
    // Review sequence B (already-published case): waiting recall on an inode whose dirty data was
    // already published by `close()` while skipping the idle release due to `waiting_recalls`.
    let srv = MockVolumeServer::new(335);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(335, job_a, PlacementEpoch(1)),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(335, job_b, PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    let f_clean = mount_b
        .create(ROOT_INODE, "seq_b_clean.txt", 0o644, 0, 0)
        .unwrap();
    let (h_clean, e_clean) = open_with_deferred_file_recall(
        &srv,
        &transport_a,
        &mount_a,
        &mount_b,
        job_a,
        f_clean.inode,
    );
    mount_a
        .write(h_clean, 0, b"seq-b-published-on-close")
        .unwrap();
    // `close()` publishes using `e_clean`, then skips idle release because `waiting_recalls` is set.
    mount_a.close(h_clean).unwrap();
    assert_eq!(
        mount_a.file_lease(f_clean.inode),
        Some((LeaseMode::Exclusive, e_clean)),
        "close must have skipped idle release while recall was waiting"
    );
    assert_eq!(mount_a.debug_recall_state_counts(), (0, 0, 1, 1, 0));

    let log_start = srv.rpc_log().len();
    let poll_count_before = srv.count_poll_recalls_for_job(job_a);
    assert_eq!(mount_a.sync_mount().unwrap(), 0);
    assert_eq!(srv.count_poll_recalls_for_job(job_a), poll_count_before);
    assert!(
        srv.rpc_log()[log_start..].iter().any(|r| matches!(
            r.request,
            VolumeRequest::ReleaseLease { inode, epoch }
                if inode == f_clean.inode && epoch == e_clean
        )),
        "sync_mount must send ReleaseLease for the deferred recall epoch (already-published case)"
    );
    assert!(mount_a.file_lease(f_clean.inode).is_none());
    assert!(!srv.has_file_lease(f_clean.inode, job_a));
    assert_eq!(mount_a.debug_recall_state_counts(), (0, 0, 0, 0, 0));

    let hb_clean = mount_b
        .open(f_clean.inode, OpenFlags::EXCLUSIVE_WRITE)
        .expect("mount_b must open clean-recalled file for write at once after sync_mount");
    assert_eq!(
        mount_b.read(hb_clean, 0, 64).unwrap(),
        b"seq-b-published-on-close"
    );
    mount_b.close(hb_clean).unwrap();
}

#[test]
fn sync_mount_handles_deferred_dir_recall_flushes_batch_and_counts_ops() {
    let srv = MockVolumeServer::new(332);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(332, job_a, PlacementEpoch(1)),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(332, job_b, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let dir1 = mount_b
        .mkdir(ROOT_INODE, "sync_recall_d1", 0o755, 0, 0)
        .unwrap();
    let dir2 = mount_b
        .mkdir(ROOT_INODE, "sync_recall_d2", 0o755, 0, 0)
        .unwrap();

    let d1 = mount_a.acquire_dir_lease(dir1.inode).unwrap();
    mount_a
        .create(dir1.inode, "batched_a.txt", 0o644, 0, 0)
        .unwrap();
    mount_a
        .create(dir1.inode, "batched_b.txt", 0o644, 0, 0)
        .unwrap();
    mount_a
        .mkdir(dir1.inode, "batched_sub", 0o755, 0, 0)
        .unwrap();
    assert_eq!(mount_a.pending_dir_ops(dir1.inode), 3);

    // Mount B contends on dir1, queuing DirRecall(dir1, d1) on the service.
    assert_eq!(
        mount_b.lookup(dir1.inode, "batched_a.txt"),
        Err(VolumeClientError::DirLeasePendingRecall {
            dir_inode: dir1.inode,
            holder_job_id: job_a,
        })
    );

    // Defer DirRecall(dir1, d1) behind an in-flight acquire_dir_lease(dir2) on another thread.
    let entered = SyncTestLatch::new();
    let release = SyncTestLatch::new();
    let entered_hook = Arc::clone(&entered);
    let release_hook = Arc::clone(&release);
    transport_a.state.lock().unwrap().on_after_acquire_dir = Some(Box::new(move |_| {
        entered_hook.signal();
        release_hook.wait("poll thread to defer DirRecall behind acquire_dir_lease(dir2)");
    }));

    let _release_guard = SignalOnDrop(Arc::clone(&release));
    let (res_tx, res_rx) = std::sync::mpsc::channel();
    let mount_a_acq = Arc::clone(&mount_a);
    let dir2_ino = dir2.inode;
    let entered_abort = Arc::clone(&entered);
    let acq_thread = thread::spawn(move || {
        let _entered_guard = SignalOnDrop(entered_abort);
        let res = mount_a_acq.acquire_dir_lease(dir2_ino);
        let _ = res_tx.send(res);
    });

    entered.wait("acquire_dir_lease(dir2) to enter hook");
    assert!(mount_a.poll_and_handle_recalls(true).unwrap().is_empty());
    assert_eq!(mount_a.debug_recall_state_counts(), (1, 0, 1, 1, 0));

    release.signal();
    let d2 = res_rx
        .recv_timeout(SYNC_RECALL_WAIT_TIMEOUT)
        .expect("timed out waiting for acquire_dir_lease(dir2)")
        .expect("acquire_dir_lease(dir2) must succeed");
    acq_thread
        .join()
        .expect("acquire_dir_lease(dir2) thread panicked");
    assert_eq!(mount_a.debug_recall_state_counts(), (0, 0, 1, 1, 0));
    assert_eq!(mount_a.dir_lease(dir1.inode), Some(d1));

    let log_start = srv.rpc_log().len();
    let poll_count_before = srv.count_poll_recalls_for_job(job_a);
    let applied = mount_a
        .sync_mount()
        .expect("sync_mount must flush deferred DirRecall batch and release lease");
    assert_eq!(
        applied, 3,
        "sync_mount return value must count the 3 ops flushed by the deferred directory recall"
    );
    assert_eq!(srv.count_poll_recalls_for_job(job_a), poll_count_before);
    assert!(
        srv.rpc_log()[log_start..].iter().any(|r| matches!(
            r.request,
            VolumeRequest::ReleaseDirLease { dir_inode, epoch }
                if dir_inode == dir1.inode && epoch == d1
        )),
        "sync_mount must send ReleaseDirLease for the deferred DirRecall"
    );
    assert!(mount_a.dir_lease(dir1.inode).is_none());
    assert!(!srv.has_dir_lease(dir1.inode, job_a));
    assert_eq!(mount_a.debug_recall_state_counts(), (0, 0, 0, 0, 0));
    assert!(mount_b.lookup(dir1.inode, "batched_a.txt").is_ok());
    assert!(mount_b.lookup(dir1.inode, "batched_b.txt").is_ok());
    assert!(mount_b.lookup(dir1.inode, "batched_sub").is_ok());

    mount_a.handle_dir_recall(dir2.inode, d2).unwrap();
}

#[test]
fn sync_mount_short_circuits_on_unreachable_deferred_recall_and_recovers() {
    let srv = MockVolumeServer::new(333);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(333, job_a, PlacementEpoch(1)).with_max_reconnect_retries(0),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(333, job_b, PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    // Two files with deferred FileRecalls + one standalone dirty file + one pending dir batch.
    let f1 = mount_b
        .create(ROOT_INODE, "unreach_f1.txt", 0o644, 0, 0)
        .unwrap();
    let f3 = mount_b
        .create(ROOT_INODE, "unreach_f3.txt", 0o644, 0, 0)
        .unwrap();
    let f2 = mount_b
        .create(ROOT_INODE, "unreach_f2.txt", 0o644, 0, 0)
        .unwrap();
    let dir1 = mount_b
        .mkdir(ROOT_INODE, "unreach_dir", 0o755, 0, 0)
        .unwrap();

    let (h1, e1) =
        open_with_deferred_file_recall(&srv, &transport_a, &mount_a, &mount_b, job_a, f1.inode);
    mount_a.write(h1, 0, b"deferred-dirty-1").unwrap();

    // Queue a second recall for f3 through the transport's push buffer so sync_mount sees two
    // local recalls (one deferred, one pushed) and must abort after the first transport failure
    // while preserving the second recall for recovery.
    let h3 = mount_a.open(f3.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, e3) = mount_a.file_lease(f3.inode).unwrap();
    mount_a.write(h3, 0, b"deferred-dirty-3").unwrap();
    transport_a
        .state
        .lock()
        .unwrap()
        .pushed_recalls
        .push(RecallNotice::FileRecall {
            volume_id: 333,
            inode: f3.inode,
            epoch: e3,
            reason: RecallReason::ExclusiveConflict,
        });

    let h2 = mount_a.open(f2.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount_a.write(h2, 0, b"standalone-dirty-2").unwrap();

    let d1 = mount_a.acquire_dir_lease(dir1.inode).unwrap();
    mount_a
        .create(dir1.inode, "batched_in_dir.txt", 0o644, 0, 0)
        .unwrap();

    // Service becomes unreachable; close all three file handles so they remain idle & dirty.
    let unreachable = Arc::new(AtomicBool::new(true));
    let failed_reqs: Arc<Mutex<Vec<VolumeRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let unreachable_hook = Arc::clone(&unreachable);
    let failed_reqs_hook = Arc::clone(&failed_reqs);
    transport_a.state.lock().unwrap().fault_decider = Some(Box::new(move |req| {
        if unreachable_hook.load(Ordering::Acquire) {
            failed_reqs_hook.lock().unwrap().push(req.clone());
            return Some((
                FaultMode::BeforeApply,
                VolumeClientError::Disconnected("service unreachable".into()),
            ));
        }
        None
    }));

    assert!(matches!(
        mount_a.close(h1),
        Err(VolumeClientError::Disconnected(_))
    ));
    assert!(matches!(
        mount_a.close(h3),
        Err(VolumeClientError::Disconnected(_))
    ));
    assert!(matches!(
        mount_a.close(h2),
        Err(VolumeClientError::Disconnected(_))
    ));
    failed_reqs.lock().unwrap().clear();

    // First sync_mount() while service is unreachable: must make ONE failed attempt (for f1's
    // deferred recall), skip the second deferred recall and both walks, and report all 3 dirty
    // inodes and 1 batched dir op still unpublished.
    let err = mount_a
        .sync_mount()
        .expect_err("sync_mount must fail while service is unreachable");
    let attempted = failed_reqs.lock().unwrap().clone();
    assert_eq!(
        attempted.len(),
        1,
        "sync_mount must stop after one transport-wide failure in the recall stage and skip the walks, attempted: {attempted:?}"
    );
    assert!(
        matches!(attempted[0], VolumeRequest::Publish { inode, .. } if inode == f1.inode),
        "expected the single failed attempt to be the deferred recall publish for f1, got: {attempted:?}"
    );
    let msg = err.to_string();
    assert!(
        msg.contains("3 dirty inode(s) still unpublished")
            && msg.contains("1 batched dir op(s) still unpublished"),
        "expected error to report all 3 dirty inodes and 1 batched dir op, got: {msg}"
    );

    // Service recovers; second sync_mount() must succeed, publish everything, and release leases.
    unreachable.store(false, Ordering::Release);
    let log_start = srv.rpc_log().len();
    assert_eq!(
        mount_a
            .sync_mount()
            .expect("second sync_mount must succeed once service returns"),
        1
    );
    assert!(
        srv.rpc_log()[log_start..].iter().any(|r| matches!(
            r.request,
            VolumeRequest::ReleaseLease { inode, epoch } if inode == f1.inode && epoch == e1
        )),
        "recovery sync_mount must release f1's recalled lease"
    );
    assert!(
        srv.rpc_log()[log_start..].iter().any(|r| matches!(
            r.request,
            VolumeRequest::ReleaseLease { inode, epoch } if inode == f3.inode && epoch == e3
        )),
        "recovery sync_mount must release f3's recalled lease"
    );
    assert!(mount_a.file_lease(f1.inode).is_none());
    assert!(mount_a.file_lease(f2.inode).is_none());
    assert!(mount_a.file_lease(f3.inode).is_none());
    assert_eq!(mount_a.debug_recall_state_counts(), (0, 0, 0, 0, 0));

    let hb1 = mount_b
        .open(f1.inode, OpenFlags::EXCLUSIVE_WRITE)
        .expect("mount_b must open f1 for write immediately after recovery sync_mount");
    assert_eq!(mount_b.read(hb1, 0, 64).unwrap(), b"deferred-dirty-1");
    mount_b.close(hb1).unwrap();

    let hb3 = mount_b
        .open(f3.inode, OpenFlags::EXCLUSIVE_WRITE)
        .expect("mount_b must open f3 for write immediately after recovery sync_mount");
    assert_eq!(mount_b.read(hb3, 0, 64).unwrap(), b"deferred-dirty-3");
    mount_b.close(hb3).unwrap();

    let hb2 = mount_b.open(f2.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(hb2, 0, 64).unwrap(), b"standalone-dirty-2");
    mount_b.close(hb2).unwrap();

    mount_a.handle_dir_recall(dir1.inode, d1).unwrap();
    assert!(mount_b.lookup(dir1.inode, "batched_in_dir.txt").is_ok());
}

#[test]
fn sync_mount_handles_transport_pushed_recall_without_polling() {
    let srv = MockVolumeServer::new(334);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(0, 1);
    let job_b = JobId::new(0, 2);

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(334, job_a, PlacementEpoch(1)),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(334, job_b, PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let file = mount_b
        .create(ROOT_INODE, "pushed_recall.txt", 0o644, 0, 0)
        .unwrap();
    let h = mount_a
        .open(file.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, epoch) = mount_a.file_lease(file.inode).unwrap();
    mount_a.write(h, 0, b"pushed-recall-payload").unwrap();

    // Deliver recall through the transport's push buffer without ever calling poll_and_handle_recalls.
    transport_a
        .state
        .lock()
        .unwrap()
        .pushed_recalls
        .push(RecallNotice::FileRecall {
            volume_id: 334,
            inode: file.inode,
            epoch,
            reason: RecallReason::ExclusiveConflict,
        });

    let log_start = srv.rpc_log().len();
    assert_eq!(mount_a.sync_mount().unwrap(), 0);
    assert_eq!(
        srv.count_poll_recalls_for_job(job_a),
        0,
        "sync_mount must not send PollRecalls"
    );
    assert!(
        srv.rpc_log()[log_start..].iter().any(|r| matches!(
            r.request,
            VolumeRequest::ReleaseLease { inode, epoch: ep } if inode == file.inode && ep == epoch
        )),
        "sync_mount must handle transport-pushed recall and release the lease"
    );
    assert!(mount_a.file_lease(file.inode).is_none());
    assert!(!srv.has_file_lease(file.inode, job_a));

    let hb = mount_b.open(file.inode, OpenFlags::EXCLUSIVE_WRITE).expect(
        "mount_b must open file for write at once after pushed recall handled by sync_mount",
    );
    assert_eq!(mount_b.read(hb, 0, 64).unwrap(), b"pushed-recall-payload");
    mount_b.close(hb).unwrap();
    mount_a.close(h).unwrap();
}

#[test]
fn announce_pause_not_replayed_after_lost_reply_and_reconnect() {
    let srv = MockVolumeServer::new(335);
    let job_a = JobId::new(0, 1);
    let (session, revoked) = VolumeSession::open_with_retries(
        335,
        job_a,
        PlacementEpoch(1),
        vec![],
        Arc::clone(&srv),
        0,
    )
    .unwrap();
    assert!(revoked.is_empty());
    let t_pause = 9_999_999_999u64;

    // Attempt 0 applies AnnouncePause at epoch 1 and loses its reply, exhausting retries (0).
    srv.set_disconnect_after_apply(1);
    let err = session.announce_pause(t_pause).unwrap_err();
    assert!(
        err.is_transient_disconnect(),
        "expected transient disconnect, got {err:?}"
    );
    assert_eq!(session.info().placement_epoch, PlacementEpoch(1));
    assert!(
        session.pending_unacked_seqs().is_empty(),
        "failed announce_pause must not leave an entry in pending_unacked"
    );

    let pause_rpcs: Vec<_> = srv
        .rpc_log()
        .into_iter()
        .filter(|r| matches!(r.request, VolumeRequest::AnnouncePause { .. }))
        .collect();
    assert_eq!(pause_rpcs.len(), 1);
    assert!(
        pause_rpcs.iter().all(|r| r.seq == 0),
        "untracked AnnouncePause must use seq=0: {pause_rpcs:?}"
    );

    // Explicit reconnect at a newer epoch must NOT replay the prior-epoch AnnouncePause.
    let log_start = srv.rpc_log().len();
    let outcome = session.reconnect(PlacementEpoch(2)).unwrap();
    assert!(
        outcome.replayed.is_empty(),
        "reconnect(E+1) must not replay prior-epoch AnnouncePause: {:?}",
        outcome.replayed
    );
    let sent_on_new_session = &srv.rpc_log()[log_start..];
    assert!(
        !sent_on_new_session
            .iter()
            .any(|r| matches!(r.request, VolumeRequest::AnnouncePause { .. })),
        "no AnnouncePause may be sent on the new session after reconnect: {sent_on_new_session:?}"
    );

    // A transient disconnect within the same epoch still auto-retries and succeeds when
    // max_reconnect_retries > 0.
    let job_b = JobId::new(0, 2);
    let (retry_session, _) = VolumeSession::open_with_retries(
        335,
        job_b,
        PlacementEpoch(1),
        vec![],
        Arc::clone(&srv),
        1,
    )
    .unwrap();
    let sid_b1 = retry_session.info().session_id;
    srv.set_disconnect_after_apply(1);
    retry_session.announce_pause(t_pause + 1_000).unwrap();
    assert_ne!(
        retry_session.info().session_id,
        sid_b1,
        "transient disconnect during announce_pause must reopen and retry within the same epoch"
    );
    assert_eq!(retry_session.info().placement_epoch, PlacementEpoch(1));
    assert!(retry_session.pending_unacked_seqs().is_empty());
}

// ---------------------------------------------------------------------------
// Issue #1790: truncate-only and write+truncate sequences under dir lease vs non-dir-lease
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug)]
enum DirFlushMode {
    FsyncDir,
    FsyncFile,
    SyncMount,
    DirRecall,
}

fn verify_second_mount_file(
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

#[test]
fn dir_lease_truncate_only_publishes_size() {
    let sizes = [4096u64, 5000u64, 16384u64];
    let flush_modes = [
        DirFlushMode::FsyncDir,
        DirFlushMode::FsyncFile,
        DirFlushMode::SyncMount,
        DirFlushMode::DirRecall,
    ];

    for flush_mode in flush_modes {
        for close_before_flush in [true, false] {
            for target_size in sizes {
                let srv = MockVolumeServer::new(401);
                let blobs = MockBlobStore::new();
                let mount_a = SharedVolumeMount::mount(
                    MountConfig::new(401, JobId::new(0, 1), PlacementEpoch(1)),
                    Arc::clone(&srv),
                    Arc::clone(&blobs),
                    Arc::clone(&blobs),
                )
                .unwrap();
                let mount_b = SharedVolumeMount::mount(
                    MountConfig::new(401, JobId::new(0, 2), PlacementEpoch(1)),
                    Arc::clone(&srv),
                    Arc::clone(&blobs),
                    Arc::clone(&blobs),
                )
                .unwrap();

                let dir_epoch = mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
                let name = format!("trunc_only_{target_size}.bin");
                let created = mount_a.create(ROOT_INODE, &name, 0o644, 0, 0).unwrap();
                let ha = mount_a
                    .open(created.inode, OpenFlags::EXCLUSIVE_WRITE)
                    .unwrap();
                let trunc_attr = mount_a.truncate(created.inode, target_size).unwrap();
                assert_eq!(trunc_attr.size, target_size);
                assert_eq!(mount_a.getattr(created.inode).unwrap().size, target_size);
                let expected = vec![0u8; target_size as usize];
                assert_eq!(
                    mount_a.read(ha, 0, target_size as usize + 64).unwrap(),
                    expected
                );

                if close_before_flush {
                    mount_a.close(ha).unwrap();
                }

                let uploads_before = blobs.upload_count();
                match flush_mode {
                    DirFlushMode::FsyncDir => {
                        mount_a.fsync_dir(ROOT_INODE).unwrap();
                    }
                    DirFlushMode::FsyncFile => {
                        mount_a.fsync_file(created.inode).unwrap();
                    }
                    DirFlushMode::SyncMount => {
                        mount_a.sync_mount().unwrap();
                    }
                    DirFlushMode::DirRecall => {
                        let outcome = mount_a.handle_dir_recall(ROOT_INODE, dir_epoch).unwrap();
                        assert!(matches!(outcome, DirRecallOutcome::Released { .. }));
                    }
                }
                assert_eq!(
                    blobs.upload_count(),
                    uploads_before,
                    "truncate-only file should not upload zero data blobs ({flush_mode:?}, close={close_before_flush}, size={target_size})"
                );

                let ctx = format!(
                    "dir_lease truncate-only ({flush_mode:?}, close={close_before_flush}, size={target_size})"
                );
                verify_second_mount_file(&mount_b, created.inode, &expected, &ctx);

                if !close_before_flush {
                    mount_a.close(ha).unwrap();
                }
            }
        }
    }
}

#[test]
fn dir_lease_write_then_extend_publishes_size_and_data() {
    for flush_mode in [DirFlushMode::FsyncDir, DirFlushMode::SyncMount] {
        for close_before_flush in [true, false] {
            let srv = MockVolumeServer::new(402);
            let blobs = MockBlobStore::new();
            let mount_a = SharedVolumeMount::mount(
                MountConfig::new(402, JobId::new(0, 1), PlacementEpoch(1)),
                Arc::clone(&srv),
                Arc::clone(&blobs),
                Arc::clone(&blobs),
            )
            .unwrap();
            let mount_b = SharedVolumeMount::mount(
                MountConfig::new(402, JobId::new(0, 2), PlacementEpoch(1)),
                Arc::clone(&srv),
                Arc::clone(&blobs),
                Arc::clone(&blobs),
            )
            .unwrap();

            mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
            let created = mount_a
                .create(ROOT_INODE, "w_ext.bin", 0o644, 0, 0)
                .unwrap();
            let ha = mount_a
                .open(created.inode, OpenFlags::EXCLUSIVE_WRITE)
                .unwrap();
            let prefix = vec![0xABu8; 100];
            assert_eq!(mount_a.write(ha, 0, &prefix).unwrap(), 100);
            mount_a.truncate(created.inode, 10000).unwrap();

            let mut expected = vec![0u8; 10000];
            expected[..100].copy_from_slice(&prefix);
            assert_eq!(mount_a.getattr(created.inode).unwrap().size, 10000);
            assert_eq!(mount_a.read(ha, 0, 10064).unwrap(), expected);

            if close_before_flush {
                mount_a.close(ha).unwrap();
            }
            match flush_mode {
                DirFlushMode::FsyncDir => {
                    mount_a.fsync_dir(ROOT_INODE).unwrap();
                }
                DirFlushMode::SyncMount => {
                    mount_a.sync_mount().unwrap();
                }
                DirFlushMode::FsyncFile | DirFlushMode::DirRecall => unreachable!(),
            }

            let ctx =
                format!("dir_lease write+extend ({flush_mode:?}, close={close_before_flush})");
            verify_second_mount_file(&mount_b, created.inode, &expected, &ctx);

            if !close_before_flush {
                mount_a.close(ha).unwrap();
            }
        }
    }
}

#[test]
fn dir_lease_write_then_shrink_publishes_truncated_data() {
    for flush_mode in [DirFlushMode::FsyncDir, DirFlushMode::SyncMount] {
        for close_before_flush in [true, false] {
            for target_size in [100u64, 0u64] {
                let srv = MockVolumeServer::new(403);
                let blobs = MockBlobStore::new();
                let mount_a = SharedVolumeMount::mount(
                    MountConfig::new(403, JobId::new(0, 1), PlacementEpoch(1)),
                    Arc::clone(&srv),
                    Arc::clone(&blobs),
                    Arc::clone(&blobs),
                )
                .unwrap();
                let mount_b = SharedVolumeMount::mount(
                    MountConfig::new(403, JobId::new(0, 2), PlacementEpoch(1)),
                    Arc::clone(&srv),
                    Arc::clone(&blobs),
                    Arc::clone(&blobs),
                )
                .unwrap();

                mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
                let created = mount_a
                    .create(ROOT_INODE, "w_shrink.bin", 0o644, 0, 0)
                    .unwrap();
                let ha = mount_a
                    .open(created.inode, OpenFlags::EXCLUSIVE_WRITE)
                    .unwrap();
                let payload: Vec<u8> = (0..10000).map(|i| (i % 251) as u8).collect();
                assert_eq!(mount_a.write(ha, 0, &payload).unwrap(), 10000);
                mount_a.truncate(created.inode, target_size).unwrap();

                let expected = payload[..target_size as usize].to_vec();
                assert_eq!(mount_a.getattr(created.inode).unwrap().size, target_size);
                assert_eq!(mount_a.read(ha, 0, 10064).unwrap(), expected);

                if close_before_flush {
                    mount_a.close(ha).unwrap();
                }
                match flush_mode {
                    DirFlushMode::FsyncDir => {
                        mount_a.fsync_dir(ROOT_INODE).unwrap();
                    }
                    DirFlushMode::SyncMount => {
                        mount_a.sync_mount().unwrap();
                    }
                    DirFlushMode::FsyncFile | DirFlushMode::DirRecall => unreachable!(),
                }

                let ctx = format!(
                    "dir_lease write+shrink ({flush_mode:?}, close={close_before_flush}, target={target_size})"
                );
                verify_second_mount_file(&mount_b, created.inode, &expected, &ctx);

                if !close_before_flush {
                    mount_a.close(ha).unwrap();
                }
            }
        }
    }
}

#[test]
fn dir_lease_shrink_then_extend_has_no_stale_bytes() {
    for flush_mode in [DirFlushMode::FsyncDir, DirFlushMode::SyncMount] {
        for close_before_flush in [true, false] {
            // Subcase A: write 10000 -> truncate 100 -> truncate 8192.
            {
                let srv = MockVolumeServer::new(404);
                let blobs = MockBlobStore::new();
                let mount_a = SharedVolumeMount::mount(
                    MountConfig::new(404, JobId::new(0, 1), PlacementEpoch(1)),
                    Arc::clone(&srv),
                    Arc::clone(&blobs),
                    Arc::clone(&blobs),
                )
                .unwrap();
                let mount_b = SharedVolumeMount::mount(
                    MountConfig::new(404, JobId::new(0, 2), PlacementEpoch(1)),
                    Arc::clone(&srv),
                    Arc::clone(&blobs),
                    Arc::clone(&blobs),
                )
                .unwrap();

                mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
                let created = mount_a
                    .create(ROOT_INODE, "shrink_ext.bin", 0o644, 0, 0)
                    .unwrap();
                let ha = mount_a
                    .open(created.inode, OpenFlags::EXCLUSIVE_WRITE)
                    .unwrap();
                let payload = vec![0xEFu8; 10000];
                assert_eq!(mount_a.write(ha, 0, &payload).unwrap(), 10000);
                mount_a.truncate(created.inode, 100).unwrap();
                mount_a.truncate(created.inode, 8192).unwrap();

                let mut expected = vec![0u8; 8192];
                expected[..100].fill(0xEF);
                assert_eq!(mount_a.getattr(created.inode).unwrap().size, 8192);
                assert_eq!(mount_a.read(ha, 0, 8256).unwrap(), expected);

                if close_before_flush {
                    mount_a.close(ha).unwrap();
                }
                match flush_mode {
                    DirFlushMode::FsyncDir => {
                        mount_a.fsync_dir(ROOT_INODE).unwrap();
                    }
                    DirFlushMode::SyncMount => {
                        mount_a.sync_mount().unwrap();
                    }
                    DirFlushMode::FsyncFile | DirFlushMode::DirRecall => unreachable!(),
                }

                let ctx = format!(
                    "dir_lease shrink(100)+extend(8192) ({flush_mode:?}, close={close_before_flush})"
                );
                verify_second_mount_file(&mount_b, created.inode, &expected, &ctx);

                if !close_before_flush {
                    mount_a.close(ha).unwrap();
                }
            }

            // Subcase B: write 100 -> truncate 0 -> truncate 4096 (empties dirty_pages, then extends size-only).
            {
                let srv = MockVolumeServer::new(405);
                let blobs = MockBlobStore::new();
                let mount_a = SharedVolumeMount::mount(
                    MountConfig::new(405, JobId::new(0, 1), PlacementEpoch(1)),
                    Arc::clone(&srv),
                    Arc::clone(&blobs),
                    Arc::clone(&blobs),
                )
                .unwrap();
                let mount_b = SharedVolumeMount::mount(
                    MountConfig::new(405, JobId::new(0, 2), PlacementEpoch(1)),
                    Arc::clone(&srv),
                    Arc::clone(&blobs),
                    Arc::clone(&blobs),
                )
                .unwrap();

                mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
                let created = mount_a
                    .create(ROOT_INODE, "shrink0_ext.bin", 0o644, 0, 0)
                    .unwrap();
                let ha = mount_a
                    .open(created.inode, OpenFlags::EXCLUSIVE_WRITE)
                    .unwrap();
                assert_eq!(mount_a.write(ha, 0, &[0xCCu8; 100]).unwrap(), 100);
                mount_a.truncate(created.inode, 0).unwrap();
                mount_a.truncate(created.inode, 4096).unwrap();

                let expected = vec![0u8; 4096];
                assert_eq!(mount_a.getattr(created.inode).unwrap().size, 4096);
                assert_eq!(mount_a.read(ha, 0, 4160).unwrap(), expected);

                if close_before_flush {
                    mount_a.close(ha).unwrap();
                }
                match flush_mode {
                    DirFlushMode::FsyncDir => {
                        mount_a.fsync_dir(ROOT_INODE).unwrap();
                    }
                    DirFlushMode::SyncMount => {
                        mount_a.sync_mount().unwrap();
                    }
                    DirFlushMode::FsyncFile | DirFlushMode::DirRecall => unreachable!(),
                }

                let ctx = format!(
                    "dir_lease shrink(0)+extend(4096) ({flush_mode:?}, close={close_before_flush})"
                );
                verify_second_mount_file(&mount_b, created.inode, &expected, &ctx);

                if !close_before_flush {
                    mount_a.close(ha).unwrap();
                }
            }
        }
    }
}

#[test]
fn no_dir_lease_truncate_sequences_comparison() {
    for close_before_flush in [true, false] {
        let srv = MockVolumeServer::new(406);
        let blobs = MockBlobStore::new();
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(406, JobId::new(0, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(406, JobId::new(0, 2), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        // 1. Truncate-only: 4096, 5000, 16384.
        for sz in [4096u64, 5000u64, 16384u64] {
            let f = mount_a
                .create(ROOT_INODE, &format!("plain_trunc_{sz}.bin"), 0o644, 0, 0)
                .unwrap();
            let h = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
            mount_a.truncate(f.inode, sz).unwrap();
            if close_before_flush {
                mount_a.close(h).unwrap();
            }
            mount_a.sync_mount().unwrap();
            verify_second_mount_file(
                &mount_b,
                f.inode,
                &vec![0u8; sz as usize],
                &format!("no-dir-lease truncate-only {sz} (close={close_before_flush})"),
            );
            if !close_before_flush {
                mount_a.close(h).unwrap();
            }
        }

        // 2. Write 100 then extend to 10000.
        {
            let f = mount_a
                .create(ROOT_INODE, "plain_w_ext.bin", 0o644, 0, 0)
                .unwrap();
            let h = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
            mount_a.write(h, 0, &[0xABu8; 100]).unwrap();
            mount_a.truncate(f.inode, 10000).unwrap();
            if close_before_flush {
                mount_a.close(h).unwrap();
            }
            mount_a.sync_mount().unwrap();
            let mut expected = vec![0u8; 10000];
            expected[..100].fill(0xAB);
            verify_second_mount_file(
                &mount_b,
                f.inode,
                &expected,
                &format!("no-dir-lease write+extend (close={close_before_flush})"),
            );
            if !close_before_flush {
                mount_a.close(h).unwrap();
            }
        }

        // 3. Write 10000 then shrink to 100, and separately to 0.
        for sz in [100u64, 0u64] {
            let f = mount_a
                .create(ROOT_INODE, &format!("plain_w_shrink_{sz}.bin"), 0o644, 0, 0)
                .unwrap();
            let h = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
            let payload: Vec<u8> = (0..10000).map(|i| (i % 251) as u8).collect();
            mount_a.write(h, 0, &payload).unwrap();
            mount_a.truncate(f.inode, sz).unwrap();
            if close_before_flush {
                mount_a.close(h).unwrap();
            }
            mount_a.sync_mount().unwrap();
            verify_second_mount_file(
                &mount_b,
                f.inode,
                &payload[..sz as usize],
                &format!("no-dir-lease write+shrink {sz} (close={close_before_flush})"),
            );
            if !close_before_flush {
                mount_a.close(h).unwrap();
            }
        }

        // 4. Write 10000 -> truncate 100 -> truncate 8192 (both before publish and after publish).
        for intermediate_fsync in [false, true] {
            let f = mount_a
                .create(
                    ROOT_INODE,
                    &format!("plain_shrink_ext_{intermediate_fsync}.bin"),
                    0o644,
                    0,
                    0,
                )
                .unwrap();
            let h = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
            mount_a.write(h, 0, &vec![0xEFu8; 10000]).unwrap();
            if intermediate_fsync {
                mount_a.fsync_file(f.inode).unwrap();
            }
            mount_a.truncate(f.inode, 100).unwrap();
            mount_a.truncate(f.inode, 8192).unwrap();
            if close_before_flush {
                mount_a.close(h).unwrap();
            }
            mount_a.sync_mount().unwrap();
            let mut expected = vec![0u8; 8192];
            expected[..100].fill(0xEF);
            verify_second_mount_file(
                &mount_b,
                f.inode,
                &expected,
                &format!(
                    "no-dir-lease shrink+extend (fsync={intermediate_fsync}, close={close_before_flush})"
                ),
            );
            if !close_before_flush {
                mount_a.close(h).unwrap();
            }
        }

        // 5. Write 100 -> truncate 0 -> truncate 4096.
        {
            let f = mount_a
                .create(ROOT_INODE, "plain_shrink0_ext.bin", 0o644, 0, 0)
                .unwrap();
            let h = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
            mount_a.write(h, 0, &[0xCCu8; 100]).unwrap();
            mount_a.truncate(f.inode, 0).unwrap();
            mount_a.truncate(f.inode, 4096).unwrap();
            if close_before_flush {
                mount_a.close(h).unwrap();
            }
            mount_a.sync_mount().unwrap();
            verify_second_mount_file(
                &mount_b,
                f.inode,
                &vec![0u8; 4096],
                &format!("no-dir-lease shrink0+extend (close={close_before_flush})"),
            );
            if !close_before_flush {
                mount_a.close(h).unwrap();
            }
        }
    }
}

#[test]
fn dir_lease_size_only_sync_mount_unlinked_and_revoked() {
    // 1. Unlinked size-only file under dir lease is skipped cleanly by sync_mount.
    {
        let srv = MockVolumeServer::new(407);
        let blobs = MockBlobStore::new();
        let mount = SharedVolumeMount::mount(
            MountConfig::new(407, JobId::new(0, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        mount.acquire_dir_lease(ROOT_INODE).unwrap();
        let f = mount
            .create(ROOT_INODE, "ephemeral_trunc.bin", 0o644, 0, 0)
            .unwrap();
        mount.truncate(f.inode, 4096).unwrap();
        mount
            .unlink(ROOT_INODE, "ephemeral_trunc.bin", false)
            .unwrap();

        // Both CreateFile and Unlink are applied, and the unlinked size-only inode is not treated
        // as an unpublished dirty inode.
        assert_eq!(mount.sync_mount().unwrap(), 2);
    }

    // 2. Revoked dir lease with a size-only file: sync_mount must fail and count it as an
    //    unpublished dirty inode (and report the discarded dir batch op).
    {
        let srv = MockVolumeServer::new(408);
        let blobs = MockBlobStore::new();
        let mount = SharedVolumeMount::mount(
            MountConfig::new(408, JobId::new(0, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        mount.acquire_dir_lease(ROOT_INODE).unwrap();
        let f = mount
            .create(ROOT_INODE, "revoked_trunc.bin", 0o644, 0, 0)
            .unwrap();
        mount.truncate(f.inode, 4096).unwrap();
        srv.force_revoke_dir_lease(ROOT_INODE);

        let err = mount
            .sync_mount()
            .expect_err("sync_mount must fail when a size-only dir-lease file is lost");
        let msg = err.to_string();
        assert!(
            msg.contains("1 dirty inode(s) still unpublished")
                && msg.contains("1 batched dir op(s) discarded"),
            "expected sync_mount error to report 1 dirty inode and 1 discarded dir op, got: {msg}"
        );
    }
}

#[test]
fn dir_lease_size_only_survives_snapshot_resume() {
    let srv = MockVolumeServer::new(409);
    let blobs = MockBlobStore::new();
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(409, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(409, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let f_closed = mount_a
        .create(ROOT_INODE, "snap_closed.bin", 0o644, 0, 0)
        .unwrap();
    let h_closed = mount_a
        .open(f_closed.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.truncate(f_closed.inode, 4096).unwrap();
    mount_a.close(h_closed).unwrap();

    let f_open = mount_a
        .create(ROOT_INODE, "snap_open.bin", 0o644, 0, 0)
        .unwrap();
    let h_open = mount_a
        .open(f_open.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.truncate(f_open.inode, 5000).unwrap();

    let snap = mount_a.export_mount_state();
    let encoded = snap.encode().unwrap();
    let decoded = VolumeMountSnapshot::decode(&encoded).unwrap();
    assert_eq!(decoded, snap);

    let (resumed, revoked) = SharedVolumeMount::restore_resume(
        &decoded,
        PlacementEpoch(2),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    assert!(revoked.is_empty());

    assert_eq!(resumed.getattr(f_closed.inode).unwrap().size, 4096);
    assert_eq!(resumed.getattr(f_open.inode).unwrap().size, 5000);
    assert_eq!(resumed.read(h_open, 0, 5064).unwrap(), vec![0u8; 5000]);

    resumed.sync_mount().unwrap();
    verify_second_mount_file(
        &mount_b,
        f_closed.inode,
        &vec![0u8; 4096],
        "snapshot resume closed size-only file",
    );
    verify_second_mount_file(
        &mount_b,
        f_open.inode,
        &vec![0u8; 5000],
        "snapshot resume open size-only file",
    );
    resumed.close(h_open).unwrap();
}

// ---------------------------------------------------------------------------
// PR #1865 review regression tests (findings 1-5 and failed-batch retry coverage)
// ---------------------------------------------------------------------------

fn count_truncates_on(srv: &MockVolumeServer, target_inode: InodeId) -> usize {
    srv.rpc_log()
        .iter()
        .filter(
            |r| matches!(r.request, VolumeRequest::Truncate { inode, .. } if inode == target_inode),
        )
        .count()
}

#[derive(Copy, Clone, Debug)]
enum CleanupTrigger {
    SyncMount,
    FlushAllAndReleaseIdle,
    CloseWriteHandle,
    Unlock,
}

#[test]
fn finding1_setattr_size_none_does_not_truncate_other_mount() {
    for b_grows in [true, false] {
        for trigger in [
            CleanupTrigger::SyncMount,
            CleanupTrigger::FlushAllAndReleaseIdle,
            CleanupTrigger::CloseWriteHandle,
            CleanupTrigger::Unlock,
        ] {
            let srv = MockVolumeServer::new(410);
            let blobs = MockBlobStore::new();
            let mount_a = SharedVolumeMount::mount(
                MountConfig::new(410, JobId::new(1, 1), PlacementEpoch(1)),
                Arc::clone(&srv),
                Arc::clone(&blobs),
                Arc::clone(&blobs),
            )
            .unwrap();
            let mount_b = SharedVolumeMount::mount(
                MountConfig::new(410, JobId::new(1, 2), PlacementEpoch(1)),
                Arc::clone(&srv),
                Arc::clone(&blobs),
                Arc::clone(&blobs),
            )
            .unwrap();

            let initial_bytes = if b_grows {
                vec![0x11u8; 100]
            } else {
                vec![0x33u8; 8192]
            };
            let f = mount_b
                .create(ROOT_INODE, "shared.bin", 0o644, 0, 0)
                .unwrap();
            let hb0 = mount_b.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
            mount_b.write(hb0, 0, &initial_bytes).unwrap();
            mount_b.close(hb0).unwrap();

            // Mount A caches f at its initial size without modifying it.
            let mut ha_write = None;
            match trigger {
                CleanupTrigger::SyncMount | CleanupTrigger::FlushAllAndReleaseIdle => {
                    assert_eq!(
                        mount_a.getattr(f.inode).unwrap().size,
                        initial_bytes.len() as u64
                    );
                }
                CleanupTrigger::CloseWriteHandle => {
                    let h = mount_a.open(f.inode, OpenFlags::SHARED_WRITE).unwrap();
                    ha_write = Some(h);
                }
                CleanupTrigger::Unlock => {
                    let h = mount_a.open(f.inode, OpenFlags::SHARED_WRITE).unwrap();
                    ha_write = Some(h);
                    assert_eq!(
                        mount_a
                            .lock(f.inode, 77, LockKind::Exclusive, 0, 16)
                            .unwrap(),
                        LockResult::Acquired
                    );
                }
            }

            // Mount B grows (100 -> 8192) or shrinks (8192 -> 100) and closes.
            let expected = if b_grows {
                let hb = mount_b.open(f.inode, OpenFlags::SHARED_WRITE).unwrap();
                let grown = vec![0x22u8; 8192];
                mount_b.write(hb, 0, &grown).unwrap();
                mount_b.close(hb).unwrap();
                grown
            } else {
                mount_b.truncate(f.inode, 100).unwrap();
                vec![0x33u8; 100]
            };

            let truncates_before = count_truncates_on(&srv, f.inode);

            // Mount A chmods (setattr with size: None).
            let attr_after_chmod = mount_a
                .setattr(f.inode, Some(0o600), None, None, None, None, None)
                .unwrap();
            assert_eq!(attr_after_chmod.size, expected.len() as u64);

            // Trigger Mount A's cleanup path.
            match trigger {
                CleanupTrigger::SyncMount => {
                    mount_a.sync_mount().unwrap();
                }
                CleanupTrigger::FlushAllAndReleaseIdle => {
                    mount_a.flush_all_and_release_idle().unwrap();
                }
                CleanupTrigger::CloseWriteHandle => {
                    mount_a.close(ha_write.take().unwrap()).unwrap();
                }
                CleanupTrigger::Unlock => {
                    mount_a.unlock(f.inode, 77, 0, 16).unwrap();
                    mount_a.close(ha_write.take().unwrap()).unwrap();
                }
            }

            let ctx = format!("finding1 (b_grows={b_grows}, trigger={trigger:?})");
            assert_eq!(
                count_truncates_on(&srv, f.inode),
                truncates_before,
                "{ctx}: Mount A must NOT send Truncate after chmod"
            );
            verify_second_mount_file(&mount_b, f.inode, &expected, &ctx);
            assert_eq!(
                mount_a.getattr(f.inode).unwrap().size,
                expected.len() as u64,
                "{ctx}: Mount A must observe B's size"
            );
        }
    }
}

#[derive(Copy, Clone, Debug)]
enum RevalidatePath {
    Getattr,
    Lock,
    Open,
    Lookup,
}

#[test]
fn finding2_revalidating_dirty_shared_write_after_other_mount_shrinks() {
    for path in [
        RevalidatePath::Getattr,
        RevalidatePath::Lock,
        RevalidatePath::Open,
        RevalidatePath::Lookup,
    ] {
        let srv = MockVolumeServer::new(411);
        let blobs = MockBlobStore::new();
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(411, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(411, JobId::new(1, 2), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let f = mount_b
            .create(ROOT_INODE, "shrink_dirty.bin", 0o644, 0, 0)
            .unwrap();
        let hb = mount_b.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        let mut init = vec![0xAAu8; 8192];
        init[4096..8192].fill(0xBB);
        mount_b.write(hb, 0, &init).unwrap();
        mount_b.close(hb).unwrap();

        // Mount A opens with SharedWrite and dirties only [0..10) on page 0.
        let ha = mount_a.open(f.inode, OpenFlags::SHARED_WRITE).unwrap();
        mount_a.write(ha, 0, &[0xCCu8; 10]).unwrap();

        // Mount B shrinks f from 8192 to 4096 (page 0's extent version does not change).
        mount_b.truncate(f.inode, 4096).unwrap();
        let truncates_before = count_truncates_on(&srv, f.inode);

        // Mount A revalidates before publishing.
        let mut extra_ro = None;
        match path {
            RevalidatePath::Getattr => {
                let _ = mount_a.getattr(f.inode).unwrap();
            }
            RevalidatePath::Lock => {
                assert_eq!(
                    mount_a
                        .lock(f.inode, 88, LockKind::Exclusive, 0, 16)
                        .unwrap(),
                    LockResult::Acquired
                );
                mount_a.unlock(f.inode, 88, 0, 16).unwrap();
            }
            RevalidatePath::Open => {
                extra_ro = Some(mount_a.open(f.inode, OpenFlags::READ_ONLY).unwrap());
            }
            RevalidatePath::Lookup => {
                let _ = mount_a.lookup(ROOT_INODE, "shrink_dirty.bin").unwrap();
            }
        }

        // Publish Mount A's dirty page.
        mount_a.close(ha).unwrap();
        if let Some(hro) = extra_ro {
            mount_a.close(hro).unwrap();
        }
        mount_a.sync_mount().unwrap();

        let ctx = format!("finding2 (revalidate={path:?})");
        assert_eq!(
            count_truncates_on(&srv, f.inode),
            truncates_before,
            "{ctx}: publishing a dirty page must NOT send a size-raising Truncate"
        );
        let mut expected = vec![0xAAu8; 4096];
        expected[..10].fill(0xCC);
        verify_second_mount_file(&mount_b, f.inode, &expected, &ctx);
    }

    // Companion check: when Mount A's dirty page genuinely lies beyond B's shrink
    // (12288 -> 4096, A wrote [8192..8202)), Publish extends the file to 8202 without Truncate.
    {
        let srv = MockVolumeServer::new(412);
        let blobs = MockBlobStore::new();
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(412, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(412, JobId::new(1, 2), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let f = mount_b
            .create(ROOT_INODE, "shrink_dirty_ext.bin", 0o644, 0, 0)
            .unwrap();
        let hb = mount_b.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount_b.write(hb, 0, &vec![0x11u8; 12288]).unwrap();
        mount_b.close(hb).unwrap();

        let ha = mount_a.open(f.inode, OpenFlags::SHARED_WRITE).unwrap();
        mount_a.write(ha, 8192, &[0xDDu8; 10]).unwrap();

        mount_b.truncate(f.inode, 4096).unwrap();
        let truncates_before = count_truncates_on(&srv, f.inode);
        let _ = mount_a.getattr(f.inode).unwrap();
        mount_a.close(ha).unwrap();
        mount_a.sync_mount().unwrap();

        assert_eq!(count_truncates_on(&srv, f.inode), truncates_before);
        // Page 8192 was a partial write on top of pre-shrink page 2 (valid_len = 4096 -> 12288),
        // or if base_version matched 0 after hole, server size reflects the published extent end.
        // Here page 8192 had base_version 1 while server truncated it to version 0, so RebaseSubPage
        // rebases [0..10) onto empty server hole (len=10) -> file size becomes 8202!
        let mut expected = vec![0u8; 8202];
        expected[..4096].fill(0x11);
        expected[8192..8202].fill(0xDD);
        verify_second_mount_file(
            &mount_b,
            f.inode,
            &expected,
            "finding2 legitimate dirty extension after shrink",
        );
    }
}

#[test]
fn finding3_sequence_a_no_deferred_truncate() {
    // Sequence A(a): truncate(f, 4096) races an in-flight flush_dir_batch that already snapshotted
    // size 0; afterwards Mount B grows f to 8192; Mount A lookup + sync_mount must not shrink f.
    {
        let srv = MockVolumeServer::new(413);
        let blobs = MockBlobStore::new();
        let transport_a = FaultHookTransport::new(Arc::clone(&srv));
        let mount_a = Arc::new(
            SharedVolumeMount::mount(
                MountConfig::new(413, JobId::new(1, 1), PlacementEpoch(1)),
                Arc::clone(&transport_a),
                Arc::clone(&blobs),
                Arc::clone(&blobs),
            )
            .unwrap(),
        );
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(413, JobId::new(1, 2), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let f = mount_a
            .create(ROOT_INODE, "race_a.bin", 0o644, 0, 0)
            .unwrap();

        let flush_entered = SyncTestLatch::new();
        let release_flush = SyncTestLatch::new();
        let _release_guard = SignalOnDrop(Arc::clone(&release_flush));
        {
            let entered = Arc::clone(&flush_entered);
            let release = Arc::clone(&release_flush);
            transport_a
                .state
                .lock()
                .unwrap()
                .on_before_publish_dir_batch = Some(Box::new(move || {
                entered.signal();
                release.wait("release PublishDirBatch in Sequence A(a)");
            }));
        }

        let m1 = Arc::clone(&mount_a);
        let t1 = thread::spawn(move || m1.flush_dir_batch(ROOT_INODE));
        flush_entered.wait("Thread 1 to enter PublishDirBatch in Sequence A(a)");

        let t2_started = SyncTestLatch::new();
        let m2 = Arc::clone(&mount_a);
        let t2_started_c = Arc::clone(&t2_started);
        let t2 = thread::spawn(move || {
            t2_started_c.signal();
            m2.truncate(f.inode, 4096)
        });
        t2_started.wait("Thread 2 to start truncate in Sequence A(a)");
        thread::sleep(Duration::from_millis(20));

        release_flush.signal();
        t1.join().unwrap().unwrap();
        t2.join().unwrap().unwrap();

        // Mount B now grows f to 8192 bytes.
        let hb = mount_b.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        let b_data = vec![0x44u8; 8192];
        mount_b.write(hb, 0, &b_data).unwrap();
        mount_b.close(hb).unwrap();

        let truncates_before = count_truncates_on(&srv, f.inode);
        let _ = mount_a.lookup(ROOT_INODE, "race_a.bin").unwrap();
        mount_a.sync_mount().unwrap();

        assert_eq!(
            count_truncates_on(&srv, f.inode),
            truncates_before,
            "Sequence A(a): sync_mount must not send a deferred Truncate"
        );
        verify_second_mount_file(&mount_b, f.inode, &b_data, "Sequence A(a)");
    }

    // Sequence A(b): restore_clone with a size-only SnapshotDirtyInode must NEVER send Truncate
    // for a file it did not create (both when parent published and Mount B grew it to 8192, and
    // when parent never published it).
    for parent_publishes_and_b_grows in [true, false] {
        let srv = MockVolumeServer::new(414);
        let blobs = MockBlobStore::new();
        let mount_parent = SharedVolumeMount::mount(
            MountConfig::new(414, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(414, JobId::new(1, 2), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        mount_parent.acquire_dir_lease(ROOT_INODE).unwrap();
        let f = mount_parent
            .create(ROOT_INODE, "clone_size_only.bin", 0o644, 0, 0)
            .unwrap();
        let hp = mount_parent
            .open(f.inode, OpenFlags::EXCLUSIVE_WRITE)
            .unwrap();
        mount_parent.truncate(f.inode, 4096).unwrap();

        let snap = mount_parent.export_mount_state();
        assert!(
            snap.dirty_inodes
                .iter()
                .any(|d| d.inode == f.inode && d.dirty_extents.is_empty()),
            "snapshot must contain a size-only dirty_inode record"
        );

        let b_data = vec![0x55u8; 8192];
        if parent_publishes_and_b_grows {
            mount_parent.sync_mount().unwrap();
            let hb = mount_b.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
            mount_b.write(hb, 0, &b_data).unwrap();
            mount_b.close(hb).unwrap();
        }

        let clone = SharedVolumeMount::restore_clone(
            &snap,
            JobId::new(2, 1),
            PlacementEpoch(2),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let truncates_before = count_truncates_on(&srv, f.inode);
        assert!(
            !clone.has_unpublished_state(f.inode),
            "Sequence A(b) (published={parent_publishes_and_b_grows}): clone must not mark size-only dir-lease record unpublished"
        );
        clone.publish_dirty(f.inode).unwrap();
        clone.sync_mount().unwrap();
        clone.flush_all_and_release_idle().unwrap();
        clone.close(hp).unwrap();

        assert_eq!(
            count_truncates_on(&srv, f.inode),
            truncates_before,
            "Sequence A(b) (published={parent_publishes_and_b_grows}): clone must never send Truncate"
        );
        if parent_publishes_and_b_grows {
            verify_second_mount_file(&mount_b, f.inode, &b_data, "Sequence A(b)");
        }
        mount_parent.close(hp).unwrap();
    }

    // Sequence A(c): size-only file whose dir lease was revoked before publish: sync_mount and
    // publish_dirty must NOT send Truncate and must leave the inode counted as unpublished.
    {
        let srv = MockVolumeServer::new(415);
        let blobs = MockBlobStore::new();
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(415, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let f = mount_a
            .create(ROOT_INODE, "revoked_size_only.bin", 0o644, 0, 0)
            .unwrap();
        mount_a.truncate(f.inode, 4096).unwrap();
        srv.force_revoke_dir_lease(ROOT_INODE);

        let truncates_before = count_truncates_on(&srv, f.inode);
        let err = mount_a
            .sync_mount()
            .expect_err("Sequence A(c): revoked size-only dir-lease file must fail sync_mount");
        let msg = err.to_string();
        assert!(
            msg.contains("1 dirty inode(s) still unpublished")
                && msg.contains("1 batched dir op(s) discarded"),
            "Sequence A(c): unexpected error message: {msg}"
        );
        assert_eq!(
            count_truncates_on(&srv, f.inode),
            truncates_before,
            "Sequence A(c): sync_mount must never send Truncate for revoked size-only file"
        );
        // Subsequent publish_dirty and sync_mount also send zero Truncates and keep counting it.
        assert!(mount_a.publish_dirty(f.inode).is_err());
        assert!(mount_a.has_unpublished_state(f.inode));
        let err2 = mount_a.sync_mount().unwrap_err();
        assert!(
            err2.to_string()
                .contains("1 dirty inode(s) still unpublished"),
            "Sequence A(c) second sync_mount: {err2}"
        );
        assert_eq!(count_truncates_on(&srv, f.inode), truncates_before);
    }

    // Sequence A(c) variant: published file with lease revoked + chmod drift vs Mount B growth.
    {
        let srv = MockVolumeServer::new(416);
        let blobs = MockBlobStore::new();
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(416, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(416, JobId::new(1, 2), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let f = mount_b
            .create(ROOT_INODE, "revoked_file_lease.bin", 0o644, 0, 0)
            .unwrap();
        mount_b.truncate(f.inode, 4096).unwrap();

        let ha = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        srv.force_revoke_file_lease(f.inode, JobId::new(1, 1));
        mount_b.truncate(f.inode, 100).unwrap();
        let _ = mount_a
            .setattr(f.inode, Some(0o600), None, None, None, None, None)
            .unwrap();
        let hb = mount_b.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        let b_data = vec![0x66u8; 8192];
        mount_b.write(hb, 0, &b_data).unwrap();
        mount_b.close(hb).unwrap();

        let truncates_before = count_truncates_on(&srv, f.inode);
        mount_a.close(ha).unwrap();
        mount_a.sync_mount().unwrap();
        assert_eq!(count_truncates_on(&srv, f.inode), truncates_before);
        verify_second_mount_file(&mount_b, f.inode, &b_data, "Sequence A(c) file lease");
    }
}

#[test]
fn finding3_sequence_b_no_stale_publish_truncate() {
    let srv = MockVolumeServer::new(417);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(417, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(417, JobId::new(1, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let f = mount_b
        .create(ROOT_INODE, "seq_b.bin", 0o644, 0, 0)
        .unwrap();
    mount_b.truncate(f.inode, 4096).unwrap();

    // Mount A holds a SharedWrite lease at size 4096; B shrinks to 100; A chmods.
    let ha = mount_a.open(f.inode, OpenFlags::SHARED_WRITE).unwrap();
    mount_b.truncate(f.inode, 100).unwrap();
    mount_a
        .setattr(f.inode, Some(0o600), None, None, None, None, None)
        .unwrap();

    let trunc_entered = SyncTestLatch::new();
    let release_trunc = SyncTestLatch::new();
    let _release_guard = SignalOnDrop(Arc::clone(&release_trunc));
    let trunc_hit = Arc::new(AtomicBool::new(false));
    {
        let entered = Arc::clone(&trunc_entered);
        let release = Arc::clone(&release_trunc);
        let hit = Arc::clone(&trunc_hit);
        transport_a.state.lock().unwrap().on_before_truncate = Some(Box::new(move || {
            hit.store(true, Ordering::Release);
            entered.signal();
            release.wait("release stale Truncate in Sequence B");
        }));
    }

    let t1_done = SyncTestLatch::new();
    let m1 = Arc::clone(&mount_a);
    let t1_done_c = Arc::clone(&t1_done);
    let t1 = thread::spawn(move || {
        let res = m1.publish_dirty(f.inode);
        t1_done_c.signal();
        res
    });

    // Wait until either Thread 1 enters a deferred Truncate (at 8c3587a2) or finishes without one.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !trunc_hit.load(Ordering::Acquire) {
        if *t1_done.ready.lock().unwrap() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for Thread 1 in Sequence B"
        );
        thread::sleep(Duration::from_millis(1));
    }

    // Clear any unused hook so Thread 2's legitimate truncate proceeds immediately.
    transport_a.state.lock().unwrap().on_before_truncate = None;

    // Thread 2 writes 8192 bytes and publishes.
    let new_data = vec![0x77u8; 8192];
    mount_a.write(ha, 0, &new_data).unwrap();
    mount_a.publish_dirty(f.inode).unwrap();

    // Release Thread 1 if it was paused inside a deferred Truncate.
    release_trunc.signal();
    t1.join().unwrap().unwrap();

    assert!(
        !trunc_hit.load(Ordering::Acquire),
        "Sequence B: publish_inode_internal must never send a deferred Truncate"
    );
    verify_second_mount_file(&mount_b, f.inode, &new_data, "Sequence B");
    mount_a.close(ha).unwrap();
}

#[derive(Copy, Clone, Debug)]
enum ConcurrentBatchOp {
    Truncate(u64),
    ExtendingWrite,
}

#[test]
fn finding4_concurrent_truncate_and_write_during_dir_batch_flush() {
    for fail_first_batch in [false, true] {
        for initial_has_data in [true, false] {
            for op in [
                ConcurrentBatchOp::Truncate(100),
                ConcurrentBatchOp::Truncate(0),
                ConcurrentBatchOp::Truncate(10000),
                ConcurrentBatchOp::ExtendingWrite,
            ] {
                let srv = MockVolumeServer::new(418);
                let blobs = MockBlobStore::new();
                let transport_a = FaultHookTransport::new(Arc::clone(&srv));
                let mount_a = Arc::new(
                    SharedVolumeMount::mount(
                        MountConfig::new(418, JobId::new(1, 1), PlacementEpoch(1))
                            .with_max_reconnect_retries(0),
                        Arc::clone(&transport_a),
                        Arc::clone(&blobs),
                        Arc::clone(&blobs),
                    )
                    .unwrap(),
                );
                let mount_b = SharedVolumeMount::mount(
                    MountConfig::new(418, JobId::new(1, 2), PlacementEpoch(1)),
                    Arc::clone(&srv),
                    Arc::clone(&blobs),
                    Arc::clone(&blobs),
                )
                .unwrap();

                mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
                let f = mount_a
                    .create(ROOT_INODE, "race4.bin", 0o644, 0, 0)
                    .unwrap();
                let ha = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
                if initial_has_data {
                    mount_a.write(ha, 0, &[0xAAu8; 4096]).unwrap();
                } else {
                    mount_a.truncate(f.inode, 4096).unwrap();
                }

                let flush_entered = SyncTestLatch::new();
                let release_flush = SyncTestLatch::new();
                let _release_guard = SignalOnDrop(Arc::clone(&release_flush));
                {
                    let mut st = transport_a.state.lock().unwrap();
                    let entered = Arc::clone(&flush_entered);
                    let release = Arc::clone(&release_flush);
                    st.on_before_publish_dir_batch = Some(Box::new(move || {
                        entered.signal();
                        release.wait("release PublishDirBatch in finding4");
                    }));
                    if fail_first_batch {
                        st.publish_dir_batch_faults.push_back((
                            FaultMode::BeforeApply,
                            VolumeClientError::Disconnected("transient batch failure".into()),
                        ));
                    }
                }

                // Thread 1 flushes ROOT_INODE and pauses inside PublishDirBatch (after snapshotting 4096).
                let m1 = Arc::clone(&mount_a);
                let t1 = thread::spawn(move || m1.flush_dir_batch(ROOT_INODE));
                flush_entered.wait("Thread 1 to enter PublishDirBatch in finding4");

                // Thread 2 runs the concurrent truncate or extending write while flush is in flight.
                let t2_started = SyncTestLatch::new();
                let m2 = Arc::clone(&mount_a);
                let t2_started_c = Arc::clone(&t2_started);
                let t2 = thread::spawn(move || -> Result<(), VolumeClientError> {
                    t2_started_c.signal();
                    match op {
                        ConcurrentBatchOp::Truncate(sz) => {
                            let _ = m2.truncate(f.inode, sz)?;
                            Ok(())
                        }
                        ConcurrentBatchOp::ExtendingWrite => {
                            // Overlap tail of page 0 and extend into pages 1..2 ([3000..9096)).
                            let n = m2.write(ha, 3000, &[0xBBu8; 6096])?;
                            assert_eq!(n, 6096);
                            Ok(())
                        }
                    }
                });
                t2_started.wait("Thread 2 to start concurrent op in finding4");
                thread::sleep(Duration::from_millis(15));

                release_flush.signal();
                let t1_res = t1.join().unwrap();
                if fail_first_batch {
                    assert!(
                        t1_res.is_err(),
                        "expected first PublishDirBatch to fail transiently"
                    );
                } else {
                    t1_res.unwrap();
                }
                t2.join().unwrap().unwrap();

                // Sync any remaining unpublished state (required after failed batch or extending write).
                mount_a.sync_mount().unwrap();

                let expected: Vec<u8> = match op {
                    ConcurrentBatchOp::Truncate(sz) => {
                        let mut v = vec![0u8; sz as usize];
                        if initial_has_data {
                            let fill = (sz as usize).min(4096);
                            v[..fill].fill(0xAA);
                        }
                        v
                    }
                    ConcurrentBatchOp::ExtendingWrite => {
                        let mut v = vec![0u8; 9096];
                        if initial_has_data {
                            v[..3000].fill(0xAA);
                        }
                        v[3000..9096].fill(0xBB);
                        v
                    }
                };

                let ctx = format!(
                    "finding4 (fail={fail_first_batch}, data={initial_has_data}, op={op:?})"
                );
                assert_eq!(
                    mount_a.getattr(f.inode).unwrap().size,
                    expected.len() as u64,
                    "{ctx}: mount_a getattr wrong size"
                );
                assert_eq!(
                    mount_a.read(ha, 0, expected.len() + 64).unwrap(),
                    expected,
                    "{ctx}: mount_a read wrong bytes"
                );
                verify_second_mount_file(&mount_b, f.inode, &expected, &ctx);
                mount_a.close(ha).unwrap();
            }
        }
    }
}

#[test]
fn finding5_getattr_returns_local_size_for_non_exclusive_dirty_inode() {
    let srv = MockVolumeServer::new(419);
    let blobs = MockBlobStore::new();
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(419, JobId::new(1, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let f = mount_a
        .create(ROOT_INODE, "shared_dirty.bin", 0o644, 0, 0)
        .unwrap();

    // 1. SharedWrite lease with unpublished extending write: getattr must return 5000, not 0.
    let ha = mount_a.open(f.inode, OpenFlags::SHARED_WRITE).unwrap();
    mount_a.write(ha, 0, &[0xABu8; 5000]).unwrap();
    assert_eq!(mount_a.cached_attr(f.inode).unwrap().size, 5000);
    assert_eq!(
        mount_a.getattr(f.inode).unwrap().size,
        5000,
        "finding5: getattr under SharedWrite must return local_size (5000)"
    );

    // 2. After restore_clone (unleased dirty inode): getattr must return 5000, not 0.
    let snap = mount_a.export_mount_state();
    let clone = SharedVolumeMount::restore_clone(
        &snap,
        JobId::new(2, 1),
        PlacementEpoch(2),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    assert_eq!(
        clone.getattr(f.inode).unwrap().size,
        5000,
        "finding5: getattr on cloned unleased dirty inode must return local_size (5000)"
    );

    // 3. After file lease revocation preserving dirty pages: getattr must return 5000, not 0.
    srv.force_revoke_file_lease(f.inode, JobId::new(1, 1));
    let _ = mount_a.publish_dirty(f.inode); // marks lease revoked preserving dirty
    assert!(mount_a.is_lease_revoked(f.inode));
    assert_eq!(
        mount_a.getattr(f.inode).unwrap().size,
        5000,
        "finding5: getattr after lease revocation must return local_size (5000)"
    );

    mount_a.close(ha).unwrap();
}

#[test]
fn dir_lease_failed_batch_retry_after_truncate_zero_and_unlink() {
    // 1. Failed batch flush -> truncate(0) -> retry: publishes size=0, extents=[], and updated mtime.
    {
        let srv = MockVolumeServer::new(420);
        let blobs = MockBlobStore::new();
        let transport_a = FaultHookTransport::new(Arc::clone(&srv));
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(420, JobId::new(1, 1), PlacementEpoch(1))
                .with_max_reconnect_retries(0),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(420, JobId::new(1, 2), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let f = mount_a
            .create(ROOT_INODE, "retry_zero.bin", 0o644, 0, 0)
            .unwrap();
        let ha = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount_a.write(ha, 0, &[0xEEu8; 5000]).unwrap();

        transport_a
            .state
            .lock()
            .unwrap()
            .publish_dir_batch_faults
            .push_back((
                FaultMode::BeforeApply,
                VolumeClientError::Disconnected("transient batch error".into()),
            ));
        assert!(mount_a.flush_dir_batch(ROOT_INODE).is_err());

        // Sleep 2ms so truncate's mtime is strictly newer than the write's mtime.
        thread::sleep(Duration::from_millis(2));
        let trunc_attr = mount_a.truncate(f.inode, 0).unwrap();
        assert_eq!(trunc_attr.size, 0);
        mount_a.close(ha).unwrap();

        let uploads_before_retry = blobs.upload_count();
        mount_a.sync_mount().unwrap();
        assert_eq!(
            blobs.upload_count(),
            uploads_before_retry,
            "retry after truncate(0) should not upload any blobs"
        );
        assert!(!mount_a.has_unpublished_state(f.inode));

        // Inspect the committed CreateFile op in the server RPC log.
        let last_batch_create = srv
            .rpc_log()
            .into_iter()
            .rev()
            .find_map(|r| match r.request {
                VolumeRequest::PublishDirBatch { ops, .. } => ops.into_iter().find_map(|op| {
                    if let DirBatchOp::CreateFile {
                        inode,
                        extents,
                        size,
                        mtime_unix_ms,
                        ..
                    } = op
                        && inode == f.inode
                    {
                        Some((extents, size, mtime_unix_ms))
                    } else {
                        None
                    }
                }),
                _ => None,
            })
            .expect("must have committed PublishDirBatch with CreateFile");
        assert!(last_batch_create.0.is_empty(), "extents must be cleared");
        assert_eq!(last_batch_create.1, 0, "size must be 0");
        assert_eq!(
            last_batch_create.2, trunc_attr.mtime_unix_ms,
            "truncate mtime must be propagated in CreateFile"
        );

        verify_second_mount_file(&mount_b, f.inode, &[], "retry after truncate(0)");
    }

    // 2. Failed batch flush -> truncate(0) -> unlink -> close -> retry: CreateFile carries
    //    size=0 and empty extents (not prior attempt's 5000 bytes), Unlink removes it cleanly.
    {
        let srv = MockVolumeServer::new(421);
        let blobs = MockBlobStore::new();
        let transport_a = FaultHookTransport::new(Arc::clone(&srv));
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(421, JobId::new(1, 1), PlacementEpoch(1))
                .with_max_reconnect_retries(0),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(421, JobId::new(1, 2), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let f = mount_a
            .create(ROOT_INODE, "retry_zero_unlink.bin", 0o644, 0, 0)
            .unwrap();
        let ha = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount_a.write(ha, 0, &[0xDDu8; 5000]).unwrap();

        transport_a
            .state
            .lock()
            .unwrap()
            .publish_dir_batch_faults
            .push_back((
                FaultMode::BeforeApply,
                VolumeClientError::Disconnected("transient batch error".into()),
            ));
        assert!(mount_a.flush_dir_batch(ROOT_INODE).is_err());

        mount_a.truncate(f.inode, 0).unwrap();
        mount_a
            .unlink(ROOT_INODE, "retry_zero_unlink.bin", false)
            .unwrap();
        mount_a.close(ha).unwrap();

        assert_eq!(mount_a.sync_mount().unwrap(), 2);
        assert!(!mount_a.has_unpublished_state(f.inode));

        let last_batch_create = srv
            .rpc_log()
            .into_iter()
            .rev()
            .find_map(|r| match r.request {
                VolumeRequest::PublishDirBatch { ops, .. } => ops.into_iter().find_map(|op| {
                    if let DirBatchOp::CreateFile {
                        inode,
                        extents,
                        size,
                        ..
                    } = op
                        && inode == f.inode
                    {
                        Some((extents, size))
                    } else {
                        None
                    }
                }),
                _ => None,
            })
            .expect("must have committed PublishDirBatch with CreateFile");
        assert!(
            last_batch_create.0.is_empty(),
            "unlinked file retry must clear prior attempt's extents"
        );
        assert_eq!(
            last_batch_create.1, 0,
            "unlinked file retry must clear prior attempt's size"
        );
        mount_a.flush_all_and_release_idle().unwrap();
        assert!(matches!(
            mount_b.lookup(ROOT_INODE, "retry_zero_unlink.bin"),
            Err(VolumeClientError::NotFound(_))
        ));
        assert!(matches!(
            mount_b.getattr(f.inode),
            Err(VolumeClientError::NotFound(_))
        ));
    }

    // 3. Failed batch flush -> unlink (without truncate) -> close -> retry: CreateFile + Unlink
    //    commits cleanly and leaves the file removed at the service and clean on mount A.
    {
        let srv = MockVolumeServer::new(422);
        let blobs = MockBlobStore::new();
        let transport_a = FaultHookTransport::new(Arc::clone(&srv));
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(422, JobId::new(1, 1), PlacementEpoch(1))
                .with_max_reconnect_retries(0),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(422, JobId::new(1, 2), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let f = mount_a
            .create(ROOT_INODE, "retry_unlink_only.bin", 0o644, 0, 0)
            .unwrap();
        let ha = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount_a.write(ha, 0, &[0xEEu8; 5000]).unwrap();

        transport_a
            .state
            .lock()
            .unwrap()
            .publish_dir_batch_faults
            .push_back((
                FaultMode::BeforeApply,
                VolumeClientError::Disconnected("transient batch error".into()),
            ));
        assert!(mount_a.flush_dir_batch(ROOT_INODE).is_err());

        mount_a
            .unlink(ROOT_INODE, "retry_unlink_only.bin", false)
            .unwrap();
        mount_a.close(ha).unwrap();

        assert_eq!(mount_a.sync_mount().unwrap(), 2);
        assert!(!mount_a.has_unpublished_state(f.inode));
        mount_a.flush_all_and_release_idle().unwrap();
        assert!(matches!(
            mount_b.lookup(ROOT_INODE, "retry_unlink_only.bin"),
            Err(VolumeClientError::NotFound(_))
        ));
        assert!(matches!(
            mount_b.getattr(f.inode),
            Err(VolumeClientError::NotFound(_))
        ));
    }
}

// ---------------------------------------------------------------------------
// PR #1865 second-review regression tests
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Review2RevokeSeq {
    /// Sequence A: directory lease is revoked while suspended / during `restore_resume`.
    WhileSuspended,
    /// Sequence B: directory lease is already revoked before `export_mount_state`.
    BeforeSnapshot,
}

fn assert_restore_resume_revoked_dir_lease_size_only(seq: Review2RevokeSeq, base_vol_id: u64) {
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

#[test]
fn review2_restore_resume_dir_lease_revoked_while_suspended_size_only() {
    assert_restore_resume_revoked_dir_lease_size_only(Review2RevokeSeq::WhileSuspended, 430);
}

#[test]
fn review2_restore_resume_dir_lease_revoked_before_snapshot_size_only() {
    assert_restore_resume_revoked_dir_lease_size_only(Review2RevokeSeq::BeforeSnapshot, 440);
}

#[test]
fn review2_unlinked_open_size_only_dir_lease_file_fsync_before_flush() {
    // Mount `fsync_file` (and `fsync`) on an open, locally unlinked size-only file under an
    // intact directory lease must succeed (as on `main`), then batch flush commits CreateFile
    // (size=4096) + Unlink and close succeeds.
    let srv = MockVolumeServer::new(450);
    let blobs = MockBlobStore::new();
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(450, JobId::new(1, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(450, JobId::new(1, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let f = mount_a
        .create(ROOT_INODE, "unlinked_fsync.bin", 0o644, 0, 0)
        .unwrap();
    let ha = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount_a.truncate(f.inode, 4096).unwrap();
    mount_a
        .unlink(ROOT_INODE, "unlinked_fsync.bin", false)
        .unwrap();

    mount_a
        .fsync_file(f.inode)
        .expect("fsync_file on open unlinked size-only dir-lease file must succeed");
    mount_a
        .fsync(ha)
        .expect("fsync on open unlinked size-only dir-lease file must succeed");
    assert!(
        mount_a.has_unpublished_state(f.inode),
        "unpublished_size marker must stay intact until the batch commits"
    );

    assert_eq!(mount_a.sync_mount().unwrap(), 2);
    assert!(!mount_a.has_unpublished_state(f.inode));

    let committed_ops = srv
        .rpc_log()
        .into_iter()
        .rev()
        .find_map(|r| match r.request {
            VolumeRequest::PublishDirBatch { ops, .. } => Some(ops),
            _ => None,
        })
        .expect("must have committed PublishDirBatch");
    assert!(committed_ops.iter().any(|op| matches!(
        op,
        DirBatchOp::CreateFile { inode, size, extents, .. }
            if *inode == f.inode && *size == 4096 && extents.is_empty()
    )));
    assert!(committed_ops.iter().any(|op| matches!(
        op,
        DirBatchOp::Unlink { parent, name, is_dir: false }
            if *parent == ROOT_INODE && name == "unlinked_fsync.bin"
    )));

    mount_a.close(ha).unwrap();
    mount_a.flush_all_and_release_idle().unwrap();
    assert!(matches!(
        mount_b.lookup(ROOT_INODE, "unlinked_fsync.bin"),
        Err(VolumeClientError::NotFound(_))
    ));
    assert!(matches!(
        mount_b.getattr(f.inode),
        Err(VolumeClientError::NotFound(_))
    ));
}

#[test]
fn review2_unlinked_open_size_only_dir_lease_file_unlock_before_flush() {
    // Mount `unlock` after `lock` on an open, locally unlinked size-only file under an intact
    // directory lease must NOT fail in `publish_inode_internal` with "directory lease loss":
    // like on `main`, `publish_inode_internal` succeeds and `unlock` reaches `VolumeRequest::Lock`
    // (which returns `NotFound` because CreateFile is still batched); then batch flush commits
    // CreateFile + Unlink and close succeeds.
    let srv = MockVolumeServer::new(451);
    let blobs = MockBlobStore::new();
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(451, JobId::new(1, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(451, JobId::new(1, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let f = mount_a
        .create(ROOT_INODE, "unlinked_unlock.bin", 0o644, 0, 0)
        .unwrap();
    let ha = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount_a.truncate(f.inode, 4096).unwrap();
    mount_a
        .unlink(ROOT_INODE, "unlinked_unlock.bin", false)
        .unwrap();

    // `lock` has no dir-lease fast path and hits the service while CreateFile is still batched.
    assert!(matches!(
        mount_a.lock(f.inode, 77, LockKind::Exclusive, 0, 4096),
        Err(VolumeClientError::NotFound(_))
    ));

    let unlock_res = mount_a.unlock(f.inode, 77, 0, 4096);
    assert!(
        matches!(unlock_res, Err(VolumeClientError::NotFound(_))),
        "unlock must pass publish_inode_internal cleanly and reach Lock RPC (NotFound), not fail with dir-lease loss; got: {unlock_res:?}"
    );
    assert!(
        srv.rpc_log().iter().any(|r| matches!(
            r.request,
            VolumeRequest::Lock { inode, owner: 77, kind: LockKind::Unlock, .. } if inode == f.inode
        )),
        "unlock must reach VolumeRequest::Lock(Unlock) instead of aborting in publish_inode_internal"
    );
    assert!(
        mount_a.has_unpublished_state(f.inode),
        "unpublished_size marker must stay intact until the batch commits"
    );

    assert_eq!(mount_a.sync_mount().unwrap(), 2);
    assert!(!mount_a.has_unpublished_state(f.inode));
    mount_a.close(ha).unwrap();
    mount_a.flush_all_and_release_idle().unwrap();
    assert!(matches!(
        mount_b.lookup(ROOT_INODE, "unlinked_unlock.bin"),
        Err(VolumeClientError::NotFound(_))
    ));
    assert!(matches!(
        mount_b.getattr(f.inode),
        Err(VolumeClientError::NotFound(_))
    ));
}

// ---------------------------------------------------------------------------
// Issue #1710: stop path (sync_mount + release_idle_leases), unlinked inodes,
// recalls, version conflicts, and unreachable service
// ---------------------------------------------------------------------------

#[test]
fn stop_unlinked_dirty_no_handle_after_failed_publish_and_dir_lease_local_unlink() {
    // (a) Published file: write dirty pages, fail Publish on close, guest unlinks file
    //     (no handle open), then stop (`flush_all_and_release_idle`).
    {
        let srv = MockVolumeServer::new(460);
        let blobs = MockBlobStore::new();
        let transport_a = FaultHookTransport::new(Arc::clone(&srv));
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(460, JobId::new(1, 1), PlacementEpoch(1))
                .with_max_reconnect_retries(0),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let f = mount_a
            .create(ROOT_INODE, "failed_then_unlinked.bin", 0o644, 0, 0)
            .unwrap();
        let h = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount_a.write(h, 0, b"dirty-before-failed-publish").unwrap();

        let fail_publish = Arc::new(AtomicBool::new(true));
        let fail_flag = Arc::clone(&fail_publish);
        transport_a.state.lock().unwrap().fault_decider = Some(Box::new(move |req| {
            if fail_flag.load(Ordering::Acquire) && matches!(req, VolumeRequest::Publish { .. }) {
                return Some((
                    FaultMode::BeforeApply,
                    VolumeClientError::Disconnected("publish failed".into()),
                ));
            }
            None
        }));
        assert!(matches!(
            mount_a.close(h),
            Err(VolumeClientError::Disconnected(_))
        ));
        fail_publish.store(false, Ordering::Release);

        // Guest unlinks the file after the failed close (no handle open).
        mount_a
            .unlink(ROOT_INODE, "failed_then_unlinked.bin", false)
            .unwrap();
        mount_a.mark_inode_unlinked(f.inode);

        let log_start = srv.rpc_log().len();
        mount_a
            .flush_all_and_release_idle()
            .expect("stop path (a) must succeed for unlinked dirty inode with no handle");

        let sent_publish = srv.rpc_log()[log_start..]
            .iter()
            .any(|r| matches!(r.request, VolumeRequest::Publish { inode, .. } if inode == f.inode));
        assert!(
            !sent_publish,
            "stop path (a) must send no Publish RPC for unlinked inode"
        );
        assert_eq!(
            mount_a.dirty_bytes(f.inode),
            0,
            "stop path (a) must drop dirty pages of unreferenced unlinked inode"
        );
        let snap = mount_a.export_mount_state();
        assert!(snap.dirty_inodes.is_empty(), "{snap:?}");
        assert!(snap.held_file_leases.is_empty(), "{snap:?}");
        assert!(snap.held_dir_leases.is_empty(), "{snap:?}");
        assert!(snap.open_handles.is_empty(), "{snap:?}");
    }

    // (b1) Never-published file created under an active directory lease, written, closed,
    //      unlinked locally (dir lease intact), then stop.
    {
        let srv = MockVolumeServer::new(461);
        let blobs = MockBlobStore::new();
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(461, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let f = mount_a
            .create(ROOT_INODE, "local_unlinked_intact.bin", 0o644, 0, 0)
            .unwrap();
        let h = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount_a.write(h, 0, b"never-published-intact").unwrap();
        mount_a.close(h).unwrap();
        mount_a
            .unlink(ROOT_INODE, "local_unlinked_intact.bin", false)
            .unwrap();

        let log_start = srv.rpc_log().len();
        mount_a
            .flush_all_and_release_idle()
            .expect("stop path (b1) must succeed for locally unlinked dir-lease inode");

        let sent_publish = srv.rpc_log()[log_start..]
            .iter()
            .any(|r| matches!(r.request, VolumeRequest::Publish { inode, .. } if inode == f.inode));
        assert!(
            !sent_publish,
            "stop path (b1) must send no Publish RPC for unlinked inode"
        );
        assert_eq!(mount_a.dirty_bytes(f.inode), 0);
        let snap = mount_a.export_mount_state();
        assert!(snap.dirty_inodes.is_empty(), "{snap:?}");
        assert!(snap.held_file_leases.is_empty(), "{snap:?}");
        assert!(snap.held_dir_leases.is_empty(), "{snap:?}");
        assert!(snap.open_handles.is_empty(), "{snap:?}");
    }

    // (b2) Never-published files (one with dirty pages, one size-only truncated) created under
    //      a directory lease, closed, unlinked locally, then directory lease is lost/revoked
    //      before stop (`flush_all_and_release_idle`).
    {
        let srv = MockVolumeServer::new(462);
        let blobs = MockBlobStore::new();
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(462, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let f_dirty = mount_a
            .create(ROOT_INODE, "local_unlinked_dirty_lost.bin", 0o644, 0, 0)
            .unwrap();
        let h1 = mount_a
            .open(f_dirty.inode, OpenFlags::EXCLUSIVE_WRITE)
            .unwrap();
        mount_a.write(h1, 0, b"never-published-revoked").unwrap();
        mount_a.close(h1).unwrap();
        mount_a
            .unlink(ROOT_INODE, "local_unlinked_dirty_lost.bin", false)
            .unwrap();

        let f_size = mount_a
            .create(ROOT_INODE, "local_unlinked_size_lost.bin", 0o644, 0, 0)
            .unwrap();
        let h2 = mount_a
            .open(f_size.inode, OpenFlags::EXCLUSIVE_WRITE)
            .unwrap();
        mount_a.truncate(f_size.inode, 4096).unwrap();
        mount_a.close(h2).unwrap();
        mount_a
            .unlink(ROOT_INODE, "local_unlinked_size_lost.bin", false)
            .unwrap();

        // Directory lease is revoked before stop.
        srv.force_revoke_dir_lease(ROOT_INODE);
        let _ = mount_a.flush_dir_batch(ROOT_INODE);

        let log_start = srv.rpc_log().len();
        mount_a
            .flush_all_and_release_idle()
            .expect("stop path (b2) must succeed for locally unlinked files after dir lease loss");

        let sent_publish = srv.rpc_log()[log_start..].iter().any(|r| {
            matches!(
                r.request,
                VolumeRequest::Publish { inode, .. }
                    if inode == f_dirty.inode || inode == f_size.inode
            )
        });
        assert!(
            !sent_publish,
            "stop path (b2) must send no Publish RPC for unlinked inodes"
        );
        assert_eq!(mount_a.dirty_bytes(f_dirty.inode), 0);
        assert!(!mount_a.has_unpublished_state(f_dirty.inode));
        assert!(!mount_a.has_unpublished_state(f_size.inode));
        let snap = mount_a.export_mount_state();
        assert!(snap.dirty_inodes.is_empty(), "{snap:?}");
        assert!(snap.held_file_leases.is_empty(), "{snap:?}");
        assert!(snap.held_dir_leases.is_empty(), "{snap:?}");
        assert!(snap.open_handles.is_empty(), "{snap:?}");
    }
}

#[test]
fn stop_unlinked_dirty_with_open_handle_does_not_publish_or_lose_handle() {
    // (a) Published file with dirty pages, unlinked while handle stays open.
    {
        let srv = MockVolumeServer::new(463);
        let blobs = MockBlobStore::new();
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(463, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let f = mount_a
            .create(ROOT_INODE, "open_unlinked_pub.bin", 0o644, 0, 0)
            .unwrap();
        let h = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount_a.write(h, 0, b"still-open-unlinked").unwrap();
        mount_a
            .unlink(ROOT_INODE, "open_unlinked_pub.bin", false)
            .unwrap();
        mount_a.mark_inode_unlinked(f.inode);

        let log_start = srv.rpc_log().len();
        mount_a
            .flush_all_and_release_idle()
            .expect("flush_all_and_release_idle must not fail on open unlinked dirty file");

        let sent_publish = srv.rpc_log()[log_start..]
            .iter()
            .any(|r| matches!(r.request, VolumeRequest::Publish { inode, .. } if inode == f.inode));
        assert!(!sent_publish, "must send no Publish for open unlinked file");

        let snap = mount_a.export_mount_state();
        assert!(
            snap.open_handles
                .iter()
                .any(|oh| oh.handle == h && oh.inode == f.inode),
            "must not lose track of open handle: {snap:?}"
        );
        assert!(
            snap.dirty_inodes.is_empty(),
            "unlinked inode must not appear in dirty_inodes: {snap:?}"
        );
        assert!(
            mount_a.file_lease(f.inode).is_some(),
            "write lease must stay held while write handle is open"
        );
        assert_eq!(
            mount_a.read(h, 0, 64).unwrap(),
            b"still-open-unlinked",
            "dirty pages must remain readable while handle is still open"
        );

        // Closing the last handle drops the dirty pages, sends no Publish, and releases the lease.
        let close_log_start = srv.rpc_log().len();
        mount_a.close(h).unwrap();
        assert!(
            !srv.rpc_log()[close_log_start..].iter().any(|r| {
                matches!(r.request, VolumeRequest::Publish { inode, .. } if inode == f.inode)
            }),
            "close of unlinked file must send no Publish"
        );
        assert_eq!(mount_a.dirty_bytes(f.inode), 0);
        assert!(mount_a.file_lease(f.inode).is_none());
        let after_close = mount_a.export_mount_state();
        assert!(after_close.open_handles.is_empty(), "{after_close:?}");
        assert!(after_close.dirty_inodes.is_empty(), "{after_close:?}");
        assert!(after_close.held_file_leases.is_empty(), "{after_close:?}");
    }

    // (b) Never-published dir-lease file with dirty pages, unlinked locally while handle stays open
    //     and dir lease is revoked before stop.
    {
        let srv = MockVolumeServer::new(464);
        let blobs = MockBlobStore::new();
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(464, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let f = mount_a
            .create(ROOT_INODE, "open_unlinked_dir.bin", 0o644, 0, 0)
            .unwrap();
        let h = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount_a.write(h, 0, b"dir-open-unlinked").unwrap();
        mount_a
            .unlink(ROOT_INODE, "open_unlinked_dir.bin", false)
            .unwrap();
        srv.force_revoke_dir_lease(ROOT_INODE);
        let _ = mount_a.flush_dir_batch(ROOT_INODE);

        let log_start = srv.rpc_log().len();
        mount_a
            .flush_all_and_release_idle()
            .expect("flush_all_and_release_idle must succeed on open unlinked dir-lease file");

        let sent_publish = srv.rpc_log()[log_start..]
            .iter()
            .any(|r| matches!(r.request, VolumeRequest::Publish { inode, .. } if inode == f.inode));
        assert!(!sent_publish, "must send no Publish for open unlinked file");

        let snap = mount_a.export_mount_state();
        assert!(
            snap.open_handles
                .iter()
                .any(|oh| oh.handle == h && oh.inode == f.inode),
            "must not lose track of open handle: {snap:?}"
        );
        assert!(
            snap.dirty_inodes.is_empty(),
            "unlinked inode must not appear in dirty_inodes: {snap:?}"
        );
        assert_eq!(mount_a.read(h, 0, 64).unwrap(), b"dir-open-unlinked");

        mount_a.close(h).unwrap();
        assert_eq!(mount_a.dirty_bytes(f.inode), 0);
        let after_close = mount_a.export_mount_state();
        assert!(after_close.open_handles.is_empty(), "{after_close:?}");
        assert!(after_close.dirty_inodes.is_empty(), "{after_close:?}");
    }
}

#[test]
fn stop_handles_queued_deferred_and_transport_pushed_recalls() {
    let srv = MockVolumeServer::new(465);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let job_a = JobId::new(1, 1);
    let job_b = JobId::new(1, 2);

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(465, job_a, PlacementEpoch(1)).with_max_reconnect_retries(0),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(465, job_b, PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );

    let f_deferred = mount_b
        .create(ROOT_INODE, "stop_deferred.txt", 0o644, 0, 0)
        .unwrap();
    let f_pushed = mount_b
        .create(ROOT_INODE, "stop_pushed.txt", 0o644, 0, 0)
        .unwrap();
    let dir_pushed = mount_b
        .mkdir(ROOT_INODE, "stop_dir_pushed", 0o755, 0, 0)
        .unwrap();

    // 1. Deferred FileRecall behind an in-flight acquire, then write + close (while recall stays
    //    queued in `deferred_recalls` and `waiting_recalls` blocks close's idle lease release).
    let (h_def, _e_def) = open_with_deferred_file_recall(
        &srv,
        &transport_a,
        &mount_a,
        &mount_b,
        job_a,
        f_deferred.inode,
    );
    mount_a.write(h_def, 0, b"deferred-stop-payload").unwrap();
    mount_a.close(h_def).unwrap();
    assert!(
        mount_a.debug_recall_state_counts().3 >= 1,
        "deferred recall must be queued before stop: {:?}",
        mount_a.debug_recall_state_counts()
    );

    // 2. Transport-pushed FileRecall on an idle file lease (close failed publish, leaving dirty
    //    data + lease, or LocalOnly/open-closed) + transport-pushed DirRecall.
    let h_push = mount_a
        .open(f_pushed.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    let (_, e_push) = mount_a.file_lease(f_pushed.inode).unwrap();
    mount_a.write(h_push, 0, b"pushed-stop-payload").unwrap();
    transport_a.state.lock().unwrap().fault_decider = Some(Box::new(|req| {
        if matches!(req, VolumeRequest::Publish { .. }) {
            return Some((
                FaultMode::BeforeApply,
                VolumeClientError::Disconnected("transient close fault".into()),
            ));
        }
        None
    }));
    assert!(mount_a.close(h_push).is_err());
    transport_a.state.lock().unwrap().fault_decider = None;

    let d_epoch = mount_a.acquire_dir_lease(dir_pushed.inode).unwrap();
    mount_a
        .create(dir_pushed.inode, "batched.txt", 0o644, 0, 0)
        .unwrap();

    {
        let mut st = transport_a.state.lock().unwrap();
        st.pushed_recalls.push(RecallNotice::FileRecall {
            volume_id: 465,
            inode: f_pushed.inode,
            epoch: e_push,
            reason: RecallReason::ExclusiveConflict,
        });
        st.pushed_recalls.push(RecallNotice::DirRecall {
            volume_id: 465,
            dir_inode: dir_pushed.inode,
            epoch: d_epoch,
            reason: RecallReason::ExclusiveConflict,
        });
    }

    let polls_before = srv.count_poll_recalls_for_job(job_a);
    mount_a
        .flush_all_and_release_idle()
        .expect("stop path must drain deferred and transport-pushed recalls cleanly");

    assert_eq!(
        srv.count_poll_recalls_for_job(job_a),
        polls_before,
        "stop path must handle queued recalls without sending PollRecalls"
    );
    assert_eq!(
        mount_a.debug_recall_state_counts(),
        (0, 0, 0, 0, 0),
        "no deferred, waiting, or pending recalls may remain after stop"
    );
    assert!(
        transport_a.state.lock().unwrap().pushed_recalls.is_empty(),
        "transport-pushed recalls must have been drained during stop, not left for a poll"
    );

    let snap = mount_a.export_mount_state();
    assert!(snap.dirty_inodes.is_empty(), "{snap:?}");
    assert!(snap.held_file_leases.is_empty(), "{snap:?}");
    assert!(snap.held_dir_leases.is_empty(), "{snap:?}");
    assert!(snap.open_handles.is_empty(), "{snap:?}");

    let hb1 = mount_b
        .open(f_deferred.inode, OpenFlags::EXCLUSIVE_WRITE)
        .expect("mount_b must open f_deferred immediately after stop");
    assert_eq!(mount_b.read(hb1, 0, 64).unwrap(), b"deferred-stop-payload");
    mount_b.close(hb1).unwrap();

    let hb2 = mount_b
        .open(f_pushed.inode, OpenFlags::EXCLUSIVE_WRITE)
        .expect("mount_b must open f_pushed immediately after stop");
    assert_eq!(mount_b.read(hb2, 0, 64).unwrap(), b"pushed-stop-payload");
    mount_b.close(hb2).unwrap();

    assert!(mount_b.lookup(dir_pushed.inode, "batched.txt").is_ok());
}

#[test]
fn stop_per_inode_version_conflict_publishes_others_and_keeps_conflicting_lease() {
    let srv = MockVolumeServer::new(466);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(466, JobId::new(1, 1), PlacementEpoch(1))
            .with_extent_conflict_policy(ExtentConflictPolicy::FailClosed)
            .with_max_reconnect_retries(0),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(466, JobId::new(1, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Create f_conflict (lower inode) and f_ok (higher inode).
    let f_conflict = mount_b
        .create(ROOT_INODE, "conflict.txt", 0o644, 0, 0)
        .unwrap();
    let f_ok = mount_b.create(ROOT_INODE, "ok.txt", 0o644, 0, 0).unwrap();
    assert!(f_conflict.inode < f_ok.inode);

    // Mount A opens f_conflict with SharedWrite so Mount B can concurrently advance version 0 -> 1
    // while Mount A retains its SharedWrite lease and dirty page at base_version 0.
    let ha_c = mount_a
        .open(f_conflict.inode, OpenFlags::SHARED_WRITE)
        .unwrap();
    mount_a.write(ha_c, 0, b"mount-a-stale-write").unwrap();

    let hb_c = mount_b
        .open(f_conflict.inode, OpenFlags::SHARED_WRITE)
        .unwrap();
    mount_b.write(hb_c, 0, b"mount-b-wins").unwrap();
    mount_b.close(hb_c).unwrap();

    // Close ha_c -> fails with ExtentVersionConflict, leaving f_conflict dirty AND leased.
    assert!(matches!(
        mount_a.close(ha_c),
        Err(VolumeClientError::ExtentVersionConflict { .. })
    ));
    assert!(mount_a.file_lease(f_conflict.inode).is_some());

    // Leave f_ok dirty + leased by injecting a transient publish failure on close.
    let ha_ok = mount_a
        .open(f_ok.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount_a.write(ha_ok, 0, b"healthy-inode-payload").unwrap();
    transport_a.state.lock().unwrap().fault_decider = Some(Box::new(|req| {
        if matches!(req, VolumeRequest::Publish { .. }) {
            return Some((
                FaultMode::BeforeApply,
                VolumeClientError::Disconnected("transient close fault".into()),
            ));
        }
        None
    }));
    assert!(mount_a.close(ha_ok).is_err());
    transport_a.state.lock().unwrap().fault_decider = None;

    let err = mount_a
        .flush_all_and_release_idle()
        .expect_err("stop path must fail when one inode has a version conflict");
    let msg = err.to_string();
    assert!(
        msg.contains("1 dirty inode(s) still unpublished"),
        "error must name what remains unpublished, got: {msg}"
    );

    // f_ok MUST still have been published and its lease released despite f_conflict failing first.
    let hb_ok = mount_b.open(f_ok.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(
        mount_b.read(hb_ok, 0, 64).unwrap(),
        b"healthy-inode-payload"
    );
    mount_b.close(hb_ok).unwrap();
    assert!(mount_a.file_lease(f_ok.inode).is_none());

    // The still-unpublished conflicting inode's lease MUST NOT have been released.
    assert!(
        mount_a.file_lease(f_conflict.inode).is_some(),
        "lease of still-unpublished inode must not be released"
    );
    assert!(mount_a.has_unpublished_state(f_conflict.inode));
}

#[test]
fn stop_unreachable_service_stops_after_one_attempt_and_recovers() {
    let srv = MockVolumeServer::new(467);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(467, JobId::new(1, 1), PlacementEpoch(1)).with_max_reconnect_retries(0),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(467, JobId::new(1, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Prepare 3 dirty closed files (with leases) and 2 leased directories with pending ops.
    let mut files = Vec::new();
    let mut handles = Vec::new();
    for i in 0..3 {
        let f = mount_a
            .create(ROOT_INODE, &format!("unreach_{i}.txt"), 0o644, 0, 0)
            .unwrap();
        let h = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount_a
            .write(h, 0, format!("payload-{i}").as_bytes())
            .unwrap();
        files.push(f.inode);
        handles.push(h);
    }
    let d1 = mount_a.mkdir(ROOT_INODE, "d1", 0o755, 0, 0).unwrap();
    let d2 = mount_a.mkdir(ROOT_INODE, "d2", 0o755, 0, 0).unwrap();
    mount_a.acquire_dir_lease(d1.inode).unwrap();
    mount_a.acquire_dir_lease(d2.inode).unwrap();
    mount_a.create(d1.inode, "b1.txt", 0o644, 0, 0).unwrap();
    mount_a.create(d2.inode, "b2.txt", 0o644, 0, 0).unwrap();

    // Service becomes unreachable; close the 3 file handles so they remain idle & dirty.
    let unreachable = Arc::new(AtomicBool::new(true));
    let attempts: Arc<Mutex<Vec<VolumeRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let unreachable_hook = Arc::clone(&unreachable);
    let attempts_hook = Arc::clone(&attempts);
    transport_a.state.lock().unwrap().fault_decider = Some(Box::new(move |req| {
        if unreachable_hook.load(Ordering::Acquire) {
            attempts_hook.lock().unwrap().push(req.clone());
            return Some((
                FaultMode::BeforeApply,
                VolumeClientError::Disconnected("service unreachable".into()),
            ));
        }
        None
    }));

    for h in handles {
        assert!(matches!(
            mount_a.close(h),
            Err(VolumeClientError::Disconnected(_))
        ));
    }
    attempts.lock().unwrap().clear();

    // Stop while unreachable must make ONE failed attempt, not one per inode or per lease.
    let err = mount_a
        .flush_all_and_release_idle()
        .expect_err("stop path must fail while service is unreachable");
    let attempted = attempts.lock().unwrap().clone();
    assert_eq!(
        attempted.len(),
        1,
        "stop path must make exactly ONE failed attempt when service is unreachable, got: {attempted:?}"
    );
    let msg = err.to_string();
    assert!(
        msg.contains("3 dirty inode(s) still unpublished")
            && msg.contains("2 batched dir op(s) still unpublished"),
        "error must report all remaining dirty inodes and dir ops, got: {msg}"
    );

    // Service recovers -> retry succeeds and leaves export completely empty.
    unreachable.store(false, Ordering::Release);
    mount_a
        .flush_all_and_release_idle()
        .expect("stop retry must succeed after service recovers");

    let snap = mount_a.export_mount_state();
    assert!(snap.dirty_inodes.is_empty(), "{snap:?}");
    assert!(snap.held_file_leases.is_empty(), "{snap:?}");
    assert!(snap.held_dir_leases.is_empty(), "{snap:?}");
    assert!(snap.open_handles.is_empty(), "{snap:?}");
    assert_eq!(mount_a.debug_recall_state_counts(), (0, 0, 0, 0, 0));

    for (i, ino) in files.into_iter().enumerate() {
        let hb = mount_b.open(ino, OpenFlags::READ_ONLY).unwrap();
        assert_eq!(
            mount_b.read(hb, 0, 64).unwrap(),
            format!("payload-{i}").as_bytes()
        );
        mount_b.close(hb).unwrap();
    }
    assert!(mount_b.lookup(d1.inode, "b1.txt").is_ok());
    assert!(mount_b.lookup(d2.inode, "b2.txt").is_ok());
}

#[test]
fn sync_mount_succeeds_when_only_a_recall_is_unhandled_and_service_is_unreachable() {
    let srv = MockVolumeServer::new(469);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(469, JobId::new(1, 1), PlacementEpoch(1)).with_max_reconnect_retries(0),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // A clean file lease (nothing written) with a recall for it already received.
    let f = mount_a
        .create(ROOT_INODE, "clean_recalled.txt", 0o644, 0, 0)
        .unwrap();
    let h = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, epoch) = mount_a.file_lease(f.inode).unwrap();
    transport_a
        .state
        .lock()
        .unwrap()
        .pushed_recalls
        .push(RecallNotice::FileRecall {
            volume_id: 469,
            inode: f.inode,
            epoch,
            reason: RecallReason::ExclusiveConflict,
        });

    let unreachable = Arc::new(AtomicBool::new(true));
    let attempts: Arc<Mutex<Vec<VolumeRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let unreachable_hook = Arc::clone(&unreachable);
    let attempts_hook = Arc::clone(&attempts);
    transport_a.state.lock().unwrap().fault_decider = Some(Box::new(move |req| {
        if unreachable_hook.load(Ordering::Acquire) {
            attempts_hook.lock().unwrap().push(req.clone());
            return Some((
                FaultMode::BeforeApply,
                VolumeClientError::Disconnected("service unreachable".into()),
            ));
        }
        None
    }));

    // Nothing is unpublished, so a sync has nothing to report, whatever happened to the recall.
    mount_a
        .sync_mount()
        .expect("sync_mount fails only when something is unpublished");
    let attempted = attempts.lock().unwrap().clone();
    assert!(
        attempted.len() <= 1,
        "at most one failed attempt for the queued recall, got: {attempted:?}"
    );
    assert!(
        !attempted
            .iter()
            .any(|req| matches!(req, VolumeRequest::Publish { .. })),
        "nothing to publish: {attempted:?}"
    );

    // Service recovers: the stop path converges with the handle closed.
    unreachable.store(false, Ordering::Release);
    mount_a.close(h).unwrap();
    mount_a
        .flush_all_and_release_idle()
        .expect("stop must succeed after service recovers");
    let snap = mount_a.export_mount_state();
    assert!(snap.dirty_inodes.is_empty(), "{snap:?}");
    assert!(snap.held_file_leases.is_empty(), "{snap:?}");
    assert!(snap.open_handles.is_empty(), "{snap:?}");
    assert_eq!(mount_a.debug_recall_state_counts(), (0, 0, 0, 0, 0));
}

#[test]
fn unlink_on_one_mount_leaves_other_mount_open_handle_unaffected() {
    let srv = MockVolumeServer::new(468);
    let blobs = MockBlobStore::new();
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(468, JobId::new(1, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(468, JobId::new(1, 2), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let f = mount_b
        .create(ROOT_INODE, "shared_open.bin", 0o644, 0, 0)
        .unwrap();
    let hb = mount_b.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount_b.write(hb, 0, b"mount-b-still-open").unwrap();

    // Mount A unlinks the name and runs stop cleanup on its own cache.
    mount_a
        .unlink(ROOT_INODE, "shared_open.bin", false)
        .unwrap();
    mount_a.mark_inode_unlinked(f.inode);
    mount_a.flush_all_and_release_idle().unwrap();

    // Mount B's own cache, open handle, dirty pages, and lease are completely unaffected.
    assert_eq!(mount_b.read(hb, 0, 64).unwrap(), b"mount-b-still-open");
    assert!(mount_b.file_lease(f.inode).is_some());
    assert!(mount_b.dirty_bytes(f.inode) > 0);
    // Cleanly close Mount B's handle (Note: MockVolumeServer removes inode on Unlink; what matters
    // is that Mount A's cache cleanup never disturbed Mount B's open handle or dirty overlay).
    let _ = mount_b.close(hb);
}

#[test]
fn release_idle_leases_rules_stale_epoch_errors_and_short_circuit() {
    use std::sync::atomic::AtomicBool;

    struct ScriptedReleaseTransport {
        inner: Arc<MockVolumeServer>,
        stale_dir: Mutex<Option<InodeId>>,
        fail_file_io: Mutex<Option<InodeId>>,
        fail_publish: AtomicBool,
        disconnected: AtomicBool,
        release_attempts: Mutex<Vec<InodeId>>,
    }

    impl VolumeTransport for ScriptedReleaseTransport {
        fn send_request(
            &self,
            envelope: VolumeRequestEnvelope,
        ) -> Result<VolumeResponse, VolumeClientError> {
            match &envelope.request {
                VolumeRequest::ReleaseDirLease { dir_inode, .. } => {
                    self.release_attempts.lock().unwrap().push(*dir_inode);
                }
                VolumeRequest::ReleaseLease { inode, .. } => {
                    self.release_attempts.lock().unwrap().push(*inode);
                }
                _ => {}
            }
            if self.disconnected.load(Ordering::Relaxed) {
                return Err(VolumeClientError::Disconnected("service down".into()));
            }
            match &envelope.request {
                VolumeRequest::Publish { .. } if self.fail_publish.load(Ordering::Relaxed) => {
                    return Err(VolumeClientError::Remote {
                        code: rvisor_warden_volume::wire_code::IO,
                        message: "injected publish failure".into(),
                    });
                }
                VolumeRequest::ReleaseDirLease { dir_inode, epoch }
                    if *self.stale_dir.lock().unwrap() == Some(*dir_inode) =>
                {
                    return Err(VolumeClientError::StaleLeaseEpoch {
                        inode: *dir_inode,
                        expected: Some(*epoch + 1),
                        provided: *epoch,
                    });
                }
                VolumeRequest::ReleaseLease { inode, .. }
                    if *self.fail_file_io.lock().unwrap() == Some(*inode) =>
                {
                    return Err(VolumeClientError::Remote {
                        code: rvisor_warden_volume::wire_code::IO,
                        message: format!("injected release failure for {inode}"),
                    });
                }
                _ => {}
            }
            self.inner.send_request(envelope)
        }
    }

    let srv = MockVolumeServer::new(469);
    let blobs = MockBlobStore::new();
    let transport = Arc::new(ScriptedReleaseTransport {
        inner: Arc::clone(&srv),
        stale_dir: Mutex::new(None),
        fail_file_io: Mutex::new(None),
        fail_publish: AtomicBool::new(false),
        disconnected: AtomicBool::new(false),
        release_attempts: Mutex::new(Vec::new()),
    });
    let mount = SharedVolumeMount::mount(
        MountConfig::new(469, JobId::new(1, 1), PlacementEpoch(1)),
        Arc::clone(&transport),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // 1. Directory leases: one with pending batch (must stay), one empty (must release),
    //    one empty whose ReleaseDirLease gets StaleLeaseEpoch (counts as released).
    let d_busy = mount.mkdir(ROOT_INODE, "d_busy", 0o755, 0, 0).unwrap();
    let d_empty = mount.mkdir(ROOT_INODE, "d_empty", 0o755, 0, 0).unwrap();
    let d_stale = mount.mkdir(ROOT_INODE, "d_stale", 0o755, 0, 0).unwrap();
    mount.acquire_dir_lease(d_busy.inode).unwrap();
    mount
        .create(d_busy.inode, "batched.txt", 0o644, 0, 0)
        .unwrap();
    mount.acquire_dir_lease(d_empty.inode).unwrap();
    mount.acquire_dir_lease(d_stale.inode).unwrap();
    *transport.stale_dir.lock().unwrap() = Some(d_stale.inode);

    // 2. File leases across every busy / idle condition:
    let f_write = mount.create(ROOT_INODE, "f_write", 0o644, 0, 0).unwrap();
    let h_write = mount
        .open(f_write.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();

    let f_mmap = mount.create(ROOT_INODE, "f_mmap", 0o644, 0, 0).unwrap();
    let h_mmap = mount
        .open(f_mmap.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount.mmap_shared_writable(f_mmap.inode).unwrap();
    mount.close(h_mmap).unwrap();

    let f_lock = mount.create(ROOT_INODE, "f_lock", 0o644, 0, 0).unwrap();
    let h_lock = mount
        .open(f_lock.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    assert_eq!(
        mount
            .lock(f_lock.inode, 1, LockKind::Exclusive, 0, 16)
            .unwrap(),
        LockResult::Acquired
    );
    mount.close(h_lock).unwrap();

    let f_dirty = mount.create(ROOT_INODE, "f_dirty", 0o644, 0, 0).unwrap();
    let h_dirty = mount
        .open(f_dirty.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    mount.write(h_dirty, 0, b"still-dirty").unwrap();
    // Simulate a failed close so the file stays closed with dirty pages + held lease.
    transport.fail_publish.store(true, Ordering::Relaxed);
    assert!(mount.close(h_dirty).is_err());
    transport.fail_publish.store(false, Ordering::Relaxed);

    // Also test a file lease held with only a read-only handle open, plus an already-unlinked
    // dirty inode whose dirty pages drop cleanly on last close / release_idle_leases.
    let f_ro = mount.create(ROOT_INODE, "f_ro", 0o644, 0, 0).unwrap();
    let h_ro_w = mount.open(f_ro.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let h_ro_r = mount.open(f_ro.inode, OpenFlags::READ_ONLY).unwrap();
    *transport.fail_file_io.lock().unwrap() = Some(f_ro.inode);
    assert!(mount.close(h_ro_w).is_err());
    *transport.fail_file_io.lock().unwrap() = None;
    mount.release_idle_leases().unwrap();
    assert!(
        mount.file_lease(f_ro.inode).is_none(),
        "file lease with only a read-only handle open must be released"
    );
    mount.close(h_ro_r).unwrap();

    // Check state after the first `release_idle_leases()`:
    // - d_empty & d_stale released (stale epoch counted as released, 0 pending releases)
    // - d_busy kept (non-empty batch)
    // - f_write, f_mmap, f_lock, f_dirty all kept
    let snap = mount.export_mount_state();
    assert!(
        snap.held_dir_leases
            .iter()
            .any(|d| d.root_dir == d_busy.inode)
    );
    assert!(
        !snap
            .held_dir_leases
            .iter()
            .any(|d| d.root_dir == d_empty.inode)
    );
    assert!(
        !snap
            .held_dir_leases
            .iter()
            .any(|d| d.root_dir == d_stale.inode)
    );
    for busy_ino in [f_write.inode, f_mmap.inode, f_lock.inode, f_dirty.inode] {
        assert!(
            mount.file_lease(busy_ino).is_some(),
            "busy inode {busy_ino} must keep its file lease"
        );
    }
    assert_eq!(mount.debug_recall_state_counts().4, 0);

    // 3. Non-transport failure on one lease continues releasing other idle leases and reports first.
    let d1 = mount.mkdir(ROOT_INODE, "d_err1", 0o755, 0, 0).unwrap();
    let d2 = mount.mkdir(ROOT_INODE, "d_err2", 0o755, 0, 0).unwrap();
    mount.acquire_dir_lease(d1.inode).unwrap();
    mount.acquire_dir_lease(d2.inode).unwrap();
    // Create an idle file whose lease is queued as a failing ReleaseLease via fail_file_io:
    let f_fail = mount.create(ROOT_INODE, "f_fail", 0o644, 0, 0).unwrap();
    let hf = mount
        .open(f_fail.inode, OpenFlags::EXCLUSIVE_WRITE)
        .unwrap();
    *transport.fail_file_io.lock().unwrap() = Some(f_fail.inode);
    assert!(mount.close(hf).is_err());
    // Pending release for f_fail fails with Remote(IO), but d1 and d2 MUST still be released!
    let err = mount.release_idle_leases().unwrap_err();
    assert!(matches!(err, VolumeClientError::Remote { .. }), "{err:?}");
    let snap = mount.export_mount_state();
    assert!(!snap.held_dir_leases.iter().any(|d| d.root_dir == d1.inode));
    assert!(!snap.held_dir_leases.iter().any(|d| d.root_dir == d2.inode));
    assert_eq!(mount.debug_recall_state_counts().4, 1);

    // Retry after clearing the injected IO error confirms the pending release.
    *transport.fail_file_io.lock().unwrap() = None;
    mount.release_idle_leases().unwrap();
    assert_eq!(mount.debug_recall_state_counts().4, 0);

    // 4. Transport-wide failure stops after ONE attempt across multiple empty dir leases,
    //    records the unconfirmed release in pending_releases, and succeeds on recovery.
    let d3 = mount.mkdir(ROOT_INODE, "d_disc1", 0o755, 0, 0).unwrap();
    let d4 = mount.mkdir(ROOT_INODE, "d_disc2", 0o755, 0, 0).unwrap();
    let d5 = mount.mkdir(ROOT_INODE, "d_disc3", 0o755, 0, 0).unwrap();
    mount.acquire_dir_lease(d3.inode).unwrap();
    mount.acquire_dir_lease(d4.inode).unwrap();
    mount.acquire_dir_lease(d5.inode).unwrap();

    transport.release_attempts.lock().unwrap().clear();
    transport.disconnected.store(true, Ordering::Relaxed);
    let err = mount.release_idle_leases().unwrap_err();
    assert!(
        matches!(err, VolumeClientError::Disconnected(_)),
        "expected Disconnected, got: {err:?}"
    );
    let distinct_attempts: std::collections::BTreeSet<InodeId> = transport
        .release_attempts
        .lock()
        .unwrap()
        .iter()
        .copied()
        .collect();
    assert_eq!(
        distinct_attempts,
        std::collections::BTreeSet::from([d3.inode]),
        "release_idle_leases must stop after 1 transport-wide failure and make zero attempts for d4/d5"
    );
    assert_eq!(mount.debug_recall_state_counts().4, 1);
    let mid_snap = mount.export_mount_state();
    assert!(
        mid_snap
            .held_dir_leases
            .iter()
            .any(|d| d.root_dir == d4.inode)
    );
    assert!(
        mid_snap
            .held_dir_leases
            .iter()
            .any(|d| d.root_dir == d5.inode)
    );

    transport.disconnected.store(false, Ordering::Relaxed);
    mount.release_idle_leases().unwrap();
    assert_eq!(mount.debug_recall_state_counts().4, 0);
    let snap = mount.export_mount_state();
    for dir_ino in [d3.inode, d4.inode, d5.inode] {
        assert!(!snap.held_dir_leases.iter().any(|d| d.root_dir == dir_ino));
    }

    // 5. Clean up busy resources and confirm everything releases cleanly.
    mount.close(h_write).unwrap();
    mount.munmap_shared(f_mmap.inode).unwrap();
    mount.unlock(f_lock.inode, 1, 0, 16).unwrap();
    mount.flush_all_and_release_idle().unwrap();
    let final_snap = mount.export_mount_state();
    assert!(final_snap.held_dir_leases.is_empty(), "{final_snap:?}");
    assert!(final_snap.held_file_leases.is_empty(), "{final_snap:?}");
    assert!(final_snap.dirty_inodes.is_empty(), "{final_snap:?}");
    assert!(final_snap.open_handles.is_empty(), "{final_snap:?}");
}

#[test]
fn recall_splits_file_only_suffix_after_publishing_a_long_link() {
    let server = MockVolumeServer::new(1);
    let blobs = MockBlobStore::new();
    let config = MountConfig::new(1, JobId::new(0, 1), PlacementEpoch(1)).with_dir_lease_config(
        DirLeaseConfig {
            max_batch_age: Duration::from_secs(3600),
            ..DirLeaseConfig::default()
        },
    );
    let mount = SharedVolumeMount::mount(config, server.clone(), blobs.clone(), blobs).unwrap();
    let epoch = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    mount
        .symlink(ROOT_INODE, "link", &vec![1; 4095], 0o777, 0, 0)
        .unwrap();
    let data = vec![3; 1200 * 4096];
    for name in ["a", "b", "c"] {
        let ino = mount.create(ROOT_INODE, name, 0o644, 0, 0).unwrap().inode;
        let h = mount.open(ino, OpenFlags::WRITE_ONLY).unwrap();
        mount.write(h, 0, &data).unwrap();
    }
    mount.handle_dir_recall(ROOT_INODE, epoch).unwrap();
    let mut counts = Vec::new();
    for envelope in server.rpc_log() {
        if let VolumeRequest::PublishDirBatch { ops, .. } = &envelope.request {
            counts.push(ops.len());
            let size = rvisor_warden_volume::VolumeMessage::Request(VolumeRequestEnvelope {
                session_id: envelope._session_id,
                seq: envelope.seq,
                request: envelope.request,
            })
            .encode_frame(1)
            .unwrap()
            .len();
            assert!(size <= 120 * 1024, "relay frame has {size} bytes");
        }
    }
    assert_eq!(counts.iter().sum::<usize>(), 4);
}

#[test]
fn oversized_single_file_batch_preserves_pending_data_without_sending_a_frame() {
    let server = MockVolumeServer::new(1);
    // Small enough that even a 0-extent `CreateFile` with a 40-byte name (151 bytes) cannot fit.
    server.set_max_frame_len(128);
    let blobs = MockBlobStore::new();
    let mount = SharedVolumeMount::mount(
        MountConfig::new(1, JobId::new(0, 1), PlacementEpoch(1)),
        server.clone(),
        blobs.clone(),
        blobs,
    )
    .unwrap();
    mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let name = "oversized_filename_exceeding_frame_limit";
    let ino = mount.create(ROOT_INODE, name, 0o644, 0, 0).unwrap().inode;
    let h = mount.open(ino, OpenFlags::WRITE_ONLY).unwrap();
    mount.write(h, 0, &[5; 4096]).unwrap();
    assert!(matches!(
        mount.flush_dir_batch(ROOT_INODE),
        Err(VolumeClientError::Wire(
            rvisor_protocol::WireError::FrameTooLarge { .. }
        ))
    ));
    assert_eq!(mount.pending_dir_ops(ROOT_INODE), 1);
    assert!(server.lookup_child(ROOT_INODE, name).is_none());
    assert!(
        server
            .rpc_log()
            .iter()
            .all(|call| !matches!(call.request, VolumeRequest::PublishDirBatch { .. }))
    );
    server.set_max_frame_len(rvisor_warden_volume::transport::MAX_RELAY_FRAME_LEN);
    assert_eq!(mount.flush_dir_batch(ROOT_INODE).unwrap(), 1);
    mount.close(h).unwrap();
    let reader = mount.open(ino, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount.read(reader, 0, 4096).unwrap(), vec![5; 4096]);
    mount.close(reader).unwrap();
}

#[test]
fn checkpoint_decode_rejects_invalid_pending_symlink_targets() {
    let server = MockVolumeServer::new(1);
    let blobs = MockBlobStore::new();
    let mount = SharedVolumeMount::mount(
        MountConfig::new(1, JobId::new(0, 1), PlacementEpoch(1)),
        server,
        blobs.clone(),
        blobs,
    )
    .unwrap();
    mount.acquire_dir_lease(ROOT_INODE).unwrap();
    mount
        .symlink(ROOT_INODE, "link", b"pending-target", 0o777, 0, 0)
        .unwrap();
    let snapshot = mount.export_mount_state().encode().unwrap();
    let start = snapshot
        .windows(14)
        .position(|v| v == b"pending-target")
        .unwrap();
    for invalid in [b"\0ending-target".to_vec(), vec![], vec![b'x'; 4096]] {
        let mut bad = snapshot.clone();
        bad[start - 4..start].copy_from_slice(&(invalid.len() as u32).to_le_bytes());
        bad.splice(start..start + 14, invalid);
        assert!(matches!(
            VolumeMountSnapshot::decode(&bad),
            Err(rvisor_protocol::WireError::InvalidField(
                "invalid symlink target"
            ))
        ));
    }
}

#[test]
fn oversized_directory_operation_is_reported_as_discarded_on_recall_exhaustion() {
    let server = MockVolumeServer::new(1);
    // Fits `symlink("first", b"s")` (109 bytes) and `symlink("last", b"s")`, while rejecting
    // even a 0-extent `CreateFile` with a 33-byte name (144 bytes).
    server.set_max_frame_len(140);
    let blobs = MockBlobStore::new();
    let job = JobId::new(0, 1);
    let config = MountConfig::new(1, job, PlacementEpoch(1))
        .with_recall_retry_limit(2)
        .with_dir_lease_config(DirLeaseConfig {
            max_batch_age: Duration::from_secs(3600),
            ..DirLeaseConfig::default()
        });
    let mount = SharedVolumeMount::mount(config, server.clone(), blobs.clone(), blobs).unwrap();
    let epoch = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    mount
        .symlink(ROOT_INODE, "first", b"s", 0o777, 0, 0)
        .unwrap();
    let large_name = "large_unsplittable_dir_entry_name";
    let file = mount.create(ROOT_INODE, large_name, 0o644, 0, 0).unwrap();
    let handle = mount.open(file.inode, OpenFlags::WRITE_ONLY).unwrap();
    mount.write(handle, 0, &[5; 4096]).unwrap();
    let last = mount
        .symlink(ROOT_INODE, "last", b"s", 0o777, 0, 0)
        .unwrap();
    server.queue_recall(
        job,
        RecallNotice::DirRecall {
            volume_id: 1,
            dir_inode: ROOT_INODE,
            epoch,
            reason: RecallReason::DirMutation,
        },
    );
    assert!(matches!(
        mount.poll_and_handle_recalls(true),
        Err(VolumeClientError::Wire(
            rvisor_protocol::WireError::FrameTooLarge { .. }
        ))
    ));
    assert_eq!(mount.pending_dir_ops(ROOT_INODE), 2);
    assert!(mount.discarded_data_error().is_none());
    assert!(server.lookup_child(ROOT_INODE, "first").is_some());
    assert!(server.lookup_child(ROOT_INODE, large_name).is_none());
    assert!(server.lookup_child(ROOT_INODE, "last").is_none());
    assert_eq!(mount.lookup(ROOT_INODE, "last").unwrap(), last);
    assert_eq!(mount.getattr(file.inode).unwrap().size, 4096);
    assert_eq!(
        mount.poll_and_handle_recalls(true).unwrap(),
        vec![RecallOutcome::Dir(DirRecallOutcome::Revoked {
            dir_inode: ROOT_INODE,
            epoch
        })]
    );
    assert_eq!(mount.pending_dir_ops(ROOT_INODE), 0);
    assert!(mount.dir_lease(ROOT_INODE).is_none());
    let error = mount.discarded_data_error().unwrap().to_string();
    assert!(error.contains("discarded 2 unpublished batched directory op(s)"));
    assert_eq!(
        mount.take_discarded_data_error().unwrap().to_string(),
        error
    );
    assert!(mount.take_discarded_data_error().is_none());
    for (name, inode) in [(large_name, file.inode), ("last", last.inode)] {
        assert!(server.lookup_child(ROOT_INODE, name).is_none());
        assert!(matches!(
            mount.lookup(ROOT_INODE, name),
            Err(VolumeClientError::NotFound(_))
        ));
        assert!(matches!(
            mount.getattr(inode),
            Err(VolumeClientError::NotFound(_))
        ));
    }
    assert!(matches!(
        mount.close(handle),
        Err(VolumeClientError::NotFound(_))
    ));
}

#[test]
fn published_root_getattr_ignores_pending_children() {
    let srv = MockVolumeServer::new(1);
    let blobs = MockBlobStore::new();
    let mount = SharedVolumeMount::mount(
        MountConfig::new(1, JobId::new(1, 1), PlacementEpoch(1)),
        srv.clone(),
        blobs.clone(),
        blobs,
    )
    .unwrap();
    mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let before = mount.getattr(ROOT_INODE).unwrap();
    mount.mkdir(ROOT_INODE, "keep", 0o755, 0, 0).unwrap();
    mount.mkdir(ROOT_INODE, "remove", 0o755, 0, 0).unwrap();
    mount.unlink(ROOT_INODE, "remove", true).unwrap();
    let calls = srv.rpc_count();
    assert_eq!(mount.getattr(ROOT_INODE).unwrap(), before);
    assert_eq!(srv.rpc_count() - calls, 1);
}

#[test]
fn published_root_getattr_accepts_reply_overlapping_flush() {
    let srv = MockVolumeServer::new(1);
    let blobs = MockBlobStore::new();
    let transport = FaultHookTransport::new(srv.clone());
    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(1, JobId::new(1, 1), PlacementEpoch(1)),
            transport.clone(),
            blobs.clone(),
            blobs,
        )
        .unwrap(),
    );
    mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let before = mount.getattr(ROOT_INODE).unwrap();
    mount.mkdir(ROOT_INODE, "child", 0o755, 0, 0).unwrap();
    let publisher = mount.clone();
    transport.state.lock().unwrap().on_after_getattr = Some(Box::new(move || {
        assert_eq!(publisher.flush_dir_batch(ROOT_INODE).unwrap(), 1);
    }));
    let calls = srv.rpc_count();
    let attr = mount.getattr(ROOT_INODE).unwrap();
    assert_eq!(
        srv.rpc_count() - calls,
        2,
        "one Getattr and one PublishDirBatch"
    );
    assert_eq!(attr, before);
}

#[test]
fn publish_ephemeral_lease_released_on_upload_error_and_unexpected_response() {
    // (a) Dirty-snapshot upload failure after acquiring an ephemeral lease releases the lease,
    //     while a pre-existing lease held before publish is NOT released on upload failure.
    {
        let srv = MockVolumeServer::new(470);
        let blobs = MockBlobStore::new();
        let uploader = FailingBlobUploader::new(Arc::clone(&blobs));

        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(470, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&uploader),
            Arc::clone(&blobs),
        )
        .unwrap();

        let f = mount_a
            .create(ROOT_INODE, "ephemeral_upload_fail.bin", 0o644, 0, 0)
            .unwrap();
        let ha = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount_a.write(ha, 0, b"ephemeral-dirty-payload").unwrap();

        // Snapshot dirty state into a clone mount (which holds NO lease for `f.inode`).
        let snap = mount_a.export_mount_state();
        let clone = SharedVolumeMount::restore_clone(
            &snap,
            JobId::new(2, 1),
            PlacementEpoch(2),
            Arc::clone(&srv),
            Arc::clone(&uploader),
            Arc::clone(&blobs),
        )
        .unwrap();

        // First verify that when `mount_a` ALREADY holds a lease, an upload failure during
        // `publish_dirty` does NOT release `mount_a`'s existing lease.
        let held_before = mount_a
            .file_lease(f.inode)
            .expect("mount_a must hold write lease");
        uploader.set_fail_uploads(true);
        let err_existing = mount_a.publish_dirty(f.inode).unwrap_err();
        assert!(matches!(err_existing, VolumeClientError::BlobIo(_)));
        assert_eq!(
            mount_a.file_lease(f.inode),
            Some(held_before),
            "pre-existing lease must not be released on upload error"
        );

        // Revoke `mount_a`'s lease on the service without publishing (so extent version stays 0)
        // so `clone` can acquire an ephemeral lease and reach `upload_dirty_snapshots`.
        srv.force_revoke_file_lease(f.inode, JobId::new(1, 1));

        // Attempt an unleased publish from `clone` while uploads fail.
        let log_start = srv.rpc_log().len();
        let err = clone.publish_dirty(f.inode).unwrap_err();
        assert!(
            matches!(err, VolumeClientError::BlobIo(_)),
            "expected BlobIo error, got {err:?}"
        );

        let rpcs = &srv.rpc_log()[log_start..];
        assert!(
            rpcs.iter()
                .any(|r| matches!(r.request, VolumeRequest::AcquireLease { inode, .. } if inode == f.inode)),
            "expected ephemeral AcquireLease RPC, got {rpcs:?}"
        );
        assert!(
            rpcs.iter()
                .any(|r| matches!(r.request, VolumeRequest::ReleaseLease { inode, .. } if inode == f.inode)),
            "ephemeral lease must be released when dirty upload fails, got {rpcs:?}"
        );
        assert!(
            clone.file_lease(f.inode).is_none(),
            "clone must not retain ephemeral lease after upload failure"
        );
        assert!(
            !clone.may_hold_any_lease(),
            "clone session must not keep tracking released ephemeral lease"
        );

        // Service must immediately grant a fresh lease to another mount with no conflict/recall.
        uploader.set_fail_uploads(false);
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(470, JobId::new(1, 2), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let hb = mount_b
            .open(f.inode, OpenFlags::EXCLUSIVE_WRITE)
            .expect("service must grant lease immediately after ephemeral release");
        mount_b.close(hb).unwrap();
    }

    // (b) Unexpected `VolumeResponse` variant for `Publish` after acquiring an ephemeral lease
    //     also releases the ephemeral lease instead of leaking it until recall expiry.
    {
        struct UnexpectedPublishTransport {
            inner: Arc<MockVolumeServer>,
            inject_unexpected: AtomicBool,
        }

        impl VolumeTransport for UnexpectedPublishTransport {
            fn send_request(
                &self,
                envelope: VolumeRequestEnvelope,
            ) -> Result<VolumeResponse, VolumeClientError> {
                if self.inject_unexpected.load(Ordering::Acquire)
                    && matches!(envelope.request, VolumeRequest::Publish { .. })
                {
                    return Ok(VolumeResponse::Unit);
                }
                self.inner.send_request(envelope)
            }
        }

        let srv = MockVolumeServer::new(471);
        let blobs = MockBlobStore::new();
        let transport = Arc::new(UnexpectedPublishTransport {
            inner: Arc::clone(&srv),
            inject_unexpected: AtomicBool::new(false),
        });

        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(471, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let f = mount_a
            .create(ROOT_INODE, "ephemeral_unexpected_resp.bin", 0o644, 0, 0)
            .unwrap();
        let ha = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount_a.write(ha, 0, b"unexpected-resp-dirty").unwrap();

        let snap = mount_a.export_mount_state();
        srv.force_revoke_file_lease(f.inode, JobId::new(1, 1));

        let clone = SharedVolumeMount::restore_clone(
            &snap,
            JobId::new(2, 1),
            PlacementEpoch(2),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        transport.inject_unexpected.store(true, Ordering::Release);
        let log_start = srv.rpc_log().len();
        let err = clone.publish_dirty(f.inode).unwrap_err();
        assert!(
            matches!(err, VolumeClientError::UnexpectedResponse("Publish")),
            "expected UnexpectedResponse(\"Publish\"), got {err:?}"
        );

        let rpcs = &srv.rpc_log()[log_start..];
        assert!(
            rpcs.iter()
                .any(|r| matches!(r.request, VolumeRequest::AcquireLease { inode, .. } if inode == f.inode)),
            "expected ephemeral AcquireLease RPC, got {rpcs:?}"
        );
        assert!(
            rpcs.iter()
                .any(|r| matches!(r.request, VolumeRequest::ReleaseLease { inode, .. } if inode == f.inode)),
            "ephemeral lease must be released on unexpected Publish response, got {rpcs:?}"
        );
        assert!(clone.file_lease(f.inode).is_none());
        assert!(!clone.may_hold_any_lease());

        // Another mount can immediately acquire the lease without conflict/recall.
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(471, JobId::new(1, 2), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let hb = mount_b
            .open(f.inode, OpenFlags::EXCLUSIVE_WRITE)
            .expect("service must grant lease immediately after ephemeral release");
        mount_b.close(hb).unwrap();
    }
}

#[test]
fn rename_evicts_replaced_destination_inode_and_tracked_lease() {
    // (a) Replacing a cached & leased file (with no open handles) evicts its cached attributes
    //     and untracks its file lease so `getattr(dst)` returns `NotFound` and recall polling stops.
    {
        let srv = MockVolumeServer::new(472);
        let blobs = MockBlobStore::new();
        let transport = FaultHookTransport::new(Arc::clone(&srv));
        let mount = SharedVolumeMount::mount(
            MountConfig::new(472, JobId::new(1, 1), PlacementEpoch(1))
                .with_max_reconnect_retries(0),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let dst = mount.create(ROOT_INODE, "dst.txt", 0o644, 0, 0).unwrap();
        let src = mount.create(ROOT_INODE, "src.txt", 0o644, 0, 0).unwrap();

        let h = mount.open(dst.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount.write(h, 0, b"stale-dst-data").unwrap();

        // Fail `close(h)` during `Publish` so `dst` remains cached with an active exclusive lease
        // and zero open handles.
        let fail_publish = Arc::new(AtomicBool::new(true));
        let fail_flag = Arc::clone(&fail_publish);
        transport.state.lock().unwrap().fault_decider = Some(Box::new(move |req| {
            if fail_flag.load(Ordering::Acquire) && matches!(req, VolumeRequest::Publish { .. }) {
                return Some((
                    FaultMode::BeforeApply,
                    VolumeClientError::Disconnected("publish failed".into()),
                ));
            }
            None
        }));
        assert!(matches!(
            mount.close(h),
            Err(VolumeClientError::Disconnected(_))
        ));
        fail_publish.store(false, Ordering::Release);

        assert!(mount.cached_attr(dst.inode).is_some());
        assert!(mount.file_lease(dst.inode).is_some());
        assert!(mount.may_hold_any_lease());

        // Rename `src.txt` over `dst.txt`.
        let moved = mount
            .rename(ROOT_INODE, "src.txt", ROOT_INODE, "dst.txt")
            .unwrap();
        assert_eq!(moved.inode, src.inode);

        assert!(
            mount.cached_attr(dst.inode).is_none(),
            "replaced destination must be evicted from inode cache"
        );
        assert!(
            mount.file_lease(dst.inode).is_none(),
            "replaced destination lease must be cleared"
        );
        assert!(
            !mount.may_hold_any_lease(),
            "replaced destination lease must be untracked from session"
        );
        assert!(mount.export_mount_state().held_file_leases.is_empty());
        assert!(
            matches!(
                mount.getattr(dst.inode),
                Err(VolumeClientError::NotFound(_))
            ),
            "getattr on replaced destination must hit service and return NotFound"
        );

        let poll_start = srv.rpc_log().len();
        mount.poll_and_handle_recalls(true).unwrap();
        assert!(
            !srv.rpc_log()[poll_start..]
                .iter()
                .any(|r| matches!(r.request, VolumeRequest::PollRecalls { .. })),
            "must not send spurious PollRecalls for deleted destination lease"
        );

        // Self-rename must NOT evict `src`.
        let same = mount
            .rename(ROOT_INODE, "dst.txt", ROOT_INODE, "dst.txt")
            .unwrap();
        assert_eq!(same.inode, src.inode);
        assert!(mount.cached_attr(src.inode).is_some());
    }

    // (b) Replacing an empty directory that held its own root dir lease evicts its cached attr
    //     and untracks its directory lease.
    {
        let srv = MockVolumeServer::new(473);
        let blobs = MockBlobStore::new();
        let mount = SharedVolumeMount::mount(
            MountConfig::new(473, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let dst_dir = mount.mkdir(ROOT_INODE, "dst_dir", 0o755, 0, 0).unwrap();
        let src_dir = mount.mkdir(ROOT_INODE, "src_dir", 0o755, 0, 0).unwrap();
        mount.acquire_dir_lease(dst_dir.inode).unwrap();
        assert!(mount.dir_lease(dst_dir.inode).is_some());
        assert!(mount.may_hold_any_lease());

        let moved = mount
            .rename(ROOT_INODE, "src_dir", ROOT_INODE, "dst_dir")
            .unwrap();
        assert_eq!(moved.inode, src_dir.inode);

        assert!(mount.cached_attr(dst_dir.inode).is_none());
        assert!(mount.dir_lease(dst_dir.inode).is_none());
        assert!(!mount.may_hold_any_lease());
        assert!(mount.export_mount_state().held_dir_leases.is_empty());
        assert!(matches!(
            mount.getattr(dst_dir.inode),
            Err(VolumeClientError::NotFound(_))
        ));

        let poll_start = srv.rpc_log().len();
        mount.poll_and_handle_recalls(true).unwrap();
        assert!(
            !srv.rpc_log()[poll_start..]
                .iter()
                .any(|r| matches!(r.request, VolumeRequest::PollRecalls { .. })),
            "must not send spurious PollRecalls for deleted destination dir lease"
        );
    }
}

#[test]
fn unlink_evicts_unreferenced_inode_and_lease_while_preserving_open_handle() {
    // (a) Unlinking a cached & leased file with no open handles evicts its cache entry and
    //     untracks its lease so `getattr` returns `NotFound` and recall polling stops.
    {
        let srv = MockVolumeServer::new(474);
        let blobs = MockBlobStore::new();
        let transport = FaultHookTransport::new(Arc::clone(&srv));
        let mount = SharedVolumeMount::mount(
            MountConfig::new(474, JobId::new(1, 1), PlacementEpoch(1))
                .with_max_reconnect_retries(0),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let victim = mount.create(ROOT_INODE, "victim.txt", 0o644, 0, 0).unwrap();
        let h = mount
            .open(victim.inode, OpenFlags::EXCLUSIVE_WRITE)
            .unwrap();
        mount.write(h, 0, b"unlinked-stale").unwrap();

        let fail_publish = Arc::new(AtomicBool::new(true));
        let fail_flag = Arc::clone(&fail_publish);
        transport.state.lock().unwrap().fault_decider = Some(Box::new(move |req| {
            if fail_flag.load(Ordering::Acquire) && matches!(req, VolumeRequest::Publish { .. }) {
                return Some((
                    FaultMode::BeforeApply,
                    VolumeClientError::Disconnected("publish failed".into()),
                ));
            }
            None
        }));
        assert!(matches!(
            mount.close(h),
            Err(VolumeClientError::Disconnected(_))
        ));
        fail_publish.store(false, Ordering::Release);

        assert!(mount.cached_attr(victim.inode).is_some());
        assert!(mount.file_lease(victim.inode).is_some());
        assert!(mount.may_hold_any_lease());

        mount.unlink(ROOT_INODE, "victim.txt", false).unwrap();

        assert!(mount.cached_attr(victim.inode).is_none());
        assert!(mount.file_lease(victim.inode).is_none());
        assert!(!mount.may_hold_any_lease());
        assert!(mount.export_mount_state().held_file_leases.is_empty());
        assert!(matches!(
            mount.getattr(victim.inode),
            Err(VolumeClientError::NotFound(_))
        ));

        let poll_start = srv.rpc_log().len();
        mount.poll_and_handle_recalls(true).unwrap();
        assert!(
            !srv.rpc_log()[poll_start..]
                .iter()
                .any(|r| matches!(r.request, VolumeRequest::PollRecalls { .. })),
            "must not send spurious PollRecalls for unlinked file lease"
        );
    }

    // (b) Unlinking an empty directory that held a root dir lease evicts it and untracks the lease.
    {
        let srv = MockVolumeServer::new(475);
        let blobs = MockBlobStore::new();
        let mount = SharedVolumeMount::mount(
            MountConfig::new(475, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let dir = mount.mkdir(ROOT_INODE, "victim_dir", 0o755, 0, 0).unwrap();
        mount.acquire_dir_lease(dir.inode).unwrap();
        assert!(mount.dir_lease(dir.inode).is_some());

        mount.unlink(ROOT_INODE, "victim_dir", true).unwrap();

        assert!(mount.cached_attr(dir.inode).is_none());
        assert!(mount.dir_lease(dir.inode).is_none());
        assert!(!mount.may_hold_any_lease());
        assert!(matches!(
            mount.getattr(dir.inode),
            Err(VolumeClientError::NotFound(_))
        ));
    }

    // (c) Unlinking a file that still has an open handle keeps the handle, dirty overlay, and
    //     lease intact until `close`, while suppressing `Publish` on flush/close.
    {
        let srv = MockVolumeServer::new(476);
        let blobs = MockBlobStore::new();
        let mount = SharedVolumeMount::mount(
            MountConfig::new(476, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let f = mount
            .create(ROOT_INODE, "open_victim.txt", 0o644, 0, 0)
            .unwrap();
        let h = mount.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
        mount.write(h, 0, b"still-open-after-unlink").unwrap();

        mount.unlink(ROOT_INODE, "open_victim.txt", false).unwrap();

        assert!(
            mount.file_lease(f.inode).is_some(),
            "lease must stay held while open handle remains"
        );
        assert_eq!(
            mount.read(h, 0, 64).unwrap(),
            b"still-open-after-unlink",
            "dirty data must remain readable on open handle after unlink"
        );

        let log_start = srv.rpc_log().len();
        mount.flush_all_and_release_idle().unwrap();
        assert!(
            !srv.rpc_log()[log_start..].iter().any(
                |r| matches!(r.request, VolumeRequest::Publish { inode, .. } if inode == f.inode)
            ),
            "unlinked open inode must not publish on flush"
        );

        mount.close(h).unwrap();
        assert_eq!(mount.dirty_bytes(f.inode), 0);
        assert!(mount.file_lease(f.inode).is_none());
        assert!(!mount.may_hold_any_lease());
    }
}

#[test]
fn concurrent_mount_rename_and_unlink_evicts_only_server_deleted_inode() {
    // (a) Open write handle with dirty data on `"foo"` (ino A):
    //     mount_b renames `"foo"` -> `"bar"` and creates a new `"foo"` (ino B).
    //     mount_a renames `"src"` -> `"foo"` (replacing ino B) and then unlinks `"foo"` (deleting
    //     `"src"`). mount_a must NOT mark ino A unlinked or discard its dirty writes, and MUST
    //     evict the actually deleted inodes (ino B and `"src"`).
    {
        let srv = MockVolumeServer::new(477);
        let blobs = MockBlobStore::new();
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(477, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(477, JobId::new(2, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let foo_a = mount_a.create(ROOT_INODE, "foo", 0o644, 0, 0).unwrap();
        let h_a = mount_a
            .open(foo_a.inode, OpenFlags::EXCLUSIVE_WRITE)
            .unwrap();
        mount_a.write(h_a, 0, b"live-data-at-bar").unwrap();

        // mount_b moves `"foo"` (foo_a) to `"bar"` and creates a brand-new `"foo"` (foo_b).
        let moved_bar = mount_b
            .rename(ROOT_INODE, "foo", ROOT_INODE, "bar")
            .unwrap();
        assert_eq!(moved_bar.inode, foo_a.inode);
        let foo_b = mount_b.create(ROOT_INODE, "foo", 0o644, 0, 0).unwrap();
        assert_ne!(foo_b.inode, foo_a.inode);

        // Cache foo_b on mount_a too so we also verify foo_b gets evicted when replaced.
        let looked_up_b = mount_a.lookup(ROOT_INODE, "foo").unwrap();
        assert_eq!(looked_up_b.inode, foo_b.inode);
        assert!(mount_a.cached_attr(foo_b.inode).is_some());

        // mount_a creates `"src"` and renames `"src"` -> `"foo"`, replacing foo_b on the service.
        let src_a = mount_a.create(ROOT_INODE, "src", 0o644, 0, 0).unwrap();
        let renamed_src = mount_a
            .rename(ROOT_INODE, "src", ROOT_INODE, "foo")
            .unwrap();
        assert_eq!(renamed_src.inode, src_a.inode);

        assert!(
            mount_a.cached_attr(foo_b.inode).is_none(),
            "replaced inode foo_b must be evicted"
        );
        assert!(matches!(
            mount_a.getattr(foo_b.inode),
            Err(VolumeClientError::NotFound(_))
        ));
        assert!(
            mount_a.file_lease(foo_a.inode).is_some(),
            "live renamed inode foo_a must keep its file lease"
        );
        assert!(
            mount_a.dirty_bytes(foo_a.inode) > 0,
            "live renamed inode foo_a must keep its dirty data"
        );

        // mount_a unlinks `"foo"` (now src_a).
        mount_a.unlink(ROOT_INODE, "foo", false).unwrap();
        assert!(
            mount_a.cached_attr(src_a.inode).is_none(),
            "unlinked inode src_a must be evicted"
        );
        assert!(matches!(
            mount_a.getattr(src_a.inode),
            Err(VolumeClientError::NotFound(_))
        ));
        assert!(
            mount_a.file_lease(foo_a.inode).is_some(),
            "live renamed inode foo_a must still hold its file lease after unlink of new foo"
        );

        // Closing h_a must publish foo_a's dirty writes, visible to mount_b at `"bar"`.
        mount_a.close(h_a).unwrap();
        let bar_attr = mount_b.lookup(ROOT_INODE, "bar").unwrap();
        assert_eq!(bar_attr.inode, foo_a.inode);
        let h_b = mount_b.open(bar_attr.inode, OpenFlags::READ_ONLY).unwrap();
        assert_eq!(
            mount_b.read(h_b, 0, 64).unwrap(),
            b"live-data-at-bar",
            "dirty writes on foo_a must be published and readable at bar"
        );
        mount_b.close(h_b).unwrap();
    }

    // (b) Cached file lease with no open handle (after a failed close) on `"foo2"` (ino A):
    //     mount_b renames `"foo2"` -> `"bar2"` and creates a new `"foo2"` (ino B).
    //     mount_a unlinks `"foo2"` (deleting ino B). mount_a must keep its live lease and dirty
    //     data for ino A so a subsequent flush publishes them to `"bar2"`.
    {
        let srv = MockVolumeServer::new(478);
        let blobs = MockBlobStore::new();
        let transport_a = FaultHookTransport::new(Arc::clone(&srv));
        let mount_a = SharedVolumeMount::mount(
            MountConfig::new(478, JobId::new(1, 1), PlacementEpoch(1))
                .with_max_reconnect_retries(0),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();
        let mount_b = SharedVolumeMount::mount(
            MountConfig::new(478, JobId::new(2, 1), PlacementEpoch(1)),
            Arc::clone(&srv),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap();

        let foo2_a = mount_a.create(ROOT_INODE, "foo2", 0o644, 0, 0).unwrap();
        let h_a = mount_a
            .open(foo2_a.inode, OpenFlags::EXCLUSIVE_WRITE)
            .unwrap();
        mount_a.write(h_a, 0, b"deferred-flush-at-bar2").unwrap();

        let fail_publish = Arc::new(AtomicBool::new(true));
        let fail_flag = Arc::clone(&fail_publish);
        transport_a.state.lock().unwrap().fault_decider = Some(Box::new(move |req| {
            if fail_flag.load(Ordering::Acquire) && matches!(req, VolumeRequest::Publish { .. }) {
                return Some((
                    FaultMode::BeforeApply,
                    VolumeClientError::Disconnected("publish failed".into()),
                ));
            }
            None
        }));
        assert!(matches!(
            mount_a.close(h_a),
            Err(VolumeClientError::Disconnected(_))
        ));
        fail_publish.store(false, Ordering::Release);

        assert!(mount_a.file_lease(foo2_a.inode).is_some());
        assert!(mount_a.may_hold_any_lease());

        mount_b
            .rename(ROOT_INODE, "foo2", ROOT_INODE, "bar2")
            .unwrap();
        let foo2_b = mount_b.create(ROOT_INODE, "foo2", 0o644, 0, 0).unwrap();
        assert_ne!(foo2_b.inode, foo2_a.inode);

        mount_a.unlink(ROOT_INODE, "foo2", false).unwrap();

        assert!(
            mount_a.cached_attr(foo2_a.inode).is_some(),
            "live renamed inode foo2_a must remain cached"
        );
        assert!(
            mount_a.file_lease(foo2_a.inode).is_some(),
            "live renamed inode foo2_a must keep its active lease"
        );
        assert!(
            mount_a.may_hold_any_lease(),
            "session must keep tracking foo2_a's live lease"
        );
        assert!(
            mount_a
                .export_mount_state()
                .held_file_leases
                .iter()
                .any(|l| l.inode == foo2_a.inode),
            "held_file_leases must still include foo2_a"
        );

        mount_a.flush_all_and_release_idle().unwrap();

        let bar2_attr = mount_b.lookup(ROOT_INODE, "bar2").unwrap();
        assert_eq!(bar2_attr.inode, foo2_a.inode);
        let h_b = mount_b.open(bar2_attr.inode, OpenFlags::READ_ONLY).unwrap();
        assert_eq!(
            mount_b.read(h_b, 0, 64).unwrap(),
            b"deferred-flush-at-bar2",
            "deferred dirty writes on foo2_a must be published and readable at bar2"
        );
        mount_b.close(h_b).unwrap();
    }
}

#[test]
fn contiguous_2200_page_leased_create_coalesces_to_single_extent_and_splits_on_overwrite() {
    let server = MockVolumeServer::new(10);
    let blobs = MockBlobStore::new();
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(10, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&server),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(10, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&server),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let ino = mount_a
        .create(ROOT_INODE, "contig_9m.bin", 0o644, 0, 0)
        .unwrap()
        .inode;
    let h = mount_a.open(ino, OpenFlags::WRITE_ONLY).unwrap();
    let mut payload = vec![0u8; 2200 * 4096];
    for (page, chunk) in payload.chunks_mut(4096).enumerate() {
        chunk.fill((page % 251) as u8);
    }
    mount_a.write(h, 0, &payload).unwrap();
    assert_eq!(mount_a.flush_dir_batch(ROOT_INODE).unwrap(), 1);
    mount_a.close(h).unwrap();

    // Must have coalesced all 2,200 contiguous pages into 2 blob-cap-bounded ExtentDeltas in 1 PublishDirBatch frame.
    let batch_rpcs: Vec<_> = server
        .rpc_log()
        .into_iter()
        .filter(|r| matches!(r.request, VolumeRequest::PublishDirBatch { .. }))
        .collect();
    assert_eq!(batch_rpcs.len(), 1);
    let encoded_len = VolumeMessage::Request(VolumeRequestEnvelope {
        session_id: 1,
        seq: 1,
        request: batch_rpcs[0].request.clone(),
    })
    .encode_frame(1)
    .unwrap()
    .len();
    assert!(
        encoded_len <= rvisor_warden_volume::transport::MAX_RELAY_FRAME_LEN,
        "PublishDirBatch frame {encoded_len} exceeded relay limit"
    );
    match &batch_rpcs[0].request {
        VolumeRequest::PublishDirBatch { ops, .. } => {
            assert_eq!(ops.len(), 1);
            match &ops[0] {
                DirBatchOp::CreateFile { extents, size, .. } => {
                    let blob_cap = rvisor_warden_volume::cache::MAX_EXTENT_UPLOAD_BYTES as u64;
                    assert_eq!(blob_cap, rvisor_blob::DEFAULT_BLOB_CAP as u64);
                    assert_eq!(
                        extents.len(),
                        2,
                        "2200 contiguous pages (9,011,200 B) must coalesce to 2 blob-cap-bounded extents"
                    );
                    assert_eq!(extents[0].file_offset, 0);
                    assert_eq!(extents[0].len, blob_cap);
                    assert_eq!(extents[1].file_offset, blob_cap);
                    assert_eq!(extents[1].len, (2200 * 4096) as u64 - blob_cap);
                    assert_eq!(*size, (2200 * 4096) as u64);
                }
                other => panic!("expected CreateFile, got {other:?}"),
            }
        }
        _ => unreachable!(),
    }

    // Release dir lease so mount_b can look up and read back identically.
    mount_a.release_idle_leases().unwrap();
    let attr_b = mount_b.lookup(ROOT_INODE, "contig_9m.bin").unwrap();
    assert_eq!(attr_b.size, (2200 * 4096) as u64);
    let hb = mount_b.open(attr_b.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(hb, 0, payload.len()).unwrap(), payload);
    mount_b.close(hb).unwrap();
    mount_b.release_idle_leases().unwrap();

    // Single-page mid-file overwrite must split the coalesced extent cleanly on both client and server.
    let mid_page = 1100usize;
    let mid_offset = (mid_page * 4096) as u64;
    let replacement = vec![0xEEu8; 4096];
    let hw = mount_a.open(ino, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount_a.write(hw, mid_offset, &replacement).unwrap();
    mount_a.close(hw).unwrap();
    mount_a.release_idle_leases().unwrap();

    payload[mid_page * 4096..(mid_page + 1) * 4096].copy_from_slice(&replacement);
    let hb2 = mount_b.open(attr_b.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(hb2, 0, payload.len()).unwrap(), payload);
    mount_b.close(hb2).unwrap();
}

#[test]
fn sparse_2200_page_leased_create_with_trailing_truncate_splits_and_publishes_within_relay_limit() {
    let server = MockVolumeServer::new(11);
    let blobs = MockBlobStore::new();
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(11, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&server),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(11, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&server),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let ino = mount_a
        .create(ROOT_INODE, "sparse_leased.bin", 0o644, 0, 0)
        .unwrap()
        .inode;
    let h = mount_a.open(ino, OpenFlags::WRITE_ONLY).unwrap();
    let num_pages = 2200usize;
    for i in 0..num_pages {
        let off = (i as u64) * 8192;
        let page = vec![(i % 251) as u8; 4096];
        mount_a.write(h, off, &page).unwrap();
    }
    let last_dirty_end = ((num_pages - 1) as u64) * 8192 + 4096;
    let trailing_size = last_dirty_end + 16384;
    mount_a.truncate(ino, trailing_size).unwrap();

    assert_eq!(mount_a.flush_dir_batch(ROOT_INODE).unwrap(), 1);
    assert!(!mount_a.has_unpublished_state(ino));
    mount_a.close(h).unwrap();

    // Every wire frame sent to the server must stay <= MAX_RELAY_FRAME_LEN.
    let mut dir_batch_count = 0usize;
    let mut publish_count = 0usize;
    let mut truncate_count = 0usize;
    for call in server.rpc_log() {
        let frame_len = VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 1,
            seq: 1,
            request: call.request.clone(),
        })
        .encode_frame(1)
        .unwrap()
        .len();
        assert!(
            frame_len <= rvisor_warden_volume::transport::MAX_RELAY_FRAME_LEN,
            "RPC {:?} frame length {frame_len} exceeded MAX_RELAY_FRAME_LEN",
            call.request
        );
        match call.request {
            VolumeRequest::PublishDirBatch { .. } => dir_batch_count += 1,
            VolumeRequest::Publish { .. } => publish_count += 1,
            VolumeRequest::Truncate { new_size, .. } if new_size == trailing_size => {
                truncate_count += 1;
            }
            _ => {}
        }
    }
    assert_eq!(dir_batch_count, 1);
    assert!(publish_count >= 1, "expected continuation Publish RPC(s)");
    assert_eq!(truncate_count, 1, "expected trailing Truncate RPC");

    // Verify full size and spot-check pages across prefix, continuation, sparse holes, and tail.
    mount_a.release_idle_leases().unwrap();
    let attr_b = mount_b.lookup(ROOT_INODE, "sparse_leased.bin").unwrap();
    assert_eq!(attr_b.size, trailing_size);
    let hb = mount_b.open(attr_b.inode, OpenFlags::READ_ONLY).unwrap();
    for i in [0usize, 1, 1000, 2000, 2115, 2116, 2150, 2199] {
        let off = (i as u64) * 8192;
        assert_eq!(
            mount_b.read(hb, off, 4096).unwrap(),
            vec![(i % 251) as u8; 4096],
            "mismatch at sparse page {i}"
        );
        assert_eq!(
            mount_b.read(hb, off + 4096, 4096).unwrap(),
            vec![0u8; 4096],
            "expected zero hole after sparse page {i}"
        );
    }
    assert_eq!(
        mount_b.read(hb, last_dirty_end, 16384).unwrap(),
        vec![0u8; 16384]
    );
    mount_b.close(hb).unwrap();
}

#[test]
fn sparse_2200_page_leased_create_mid_continuation_failure_retries_with_zero_data_loss() {
    let server = MockVolumeServer::new(12);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&server));
    let failed_once = Arc::new(AtomicBool::new(false));
    let failed_once_cb = Arc::clone(&failed_once);
    transport_a.state.lock().unwrap().fault_decider = Some(Box::new(move |req| {
        if matches!(req, VolumeRequest::Publish { .. })
            && !failed_once_cb.swap(true, Ordering::SeqCst)
        {
            Some((
                FaultMode::BeforeApply,
                VolumeClientError::Remote {
                    code: wire_code::IO,
                    message: "injected continuation publish failure".into(),
                },
            ))
        } else {
            None
        }
    }));

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(12, JobId::new(0, 1), PlacementEpoch(1)).with_max_reconnect_retries(0),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(12, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&server),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let ino = mount_a
        .create(ROOT_INODE, "sparse_retry.bin", 0o644, 0, 0)
        .unwrap()
        .inode;
    let h = mount_a.open(ino, OpenFlags::WRITE_ONLY).unwrap();
    let num_pages = 2200usize;
    for i in 0..num_pages {
        let off = (i as u64) * 8192;
        mount_a.write(h, off, &[(i % 241) as u8; 4096]).unwrap();
    }
    let last_dirty_end = ((num_pages - 1) as u64) * 8192 + 4096;
    let trailing_size = last_dirty_end + 8192;
    mount_a.truncate(ino, trailing_size).unwrap();

    // First flush commits the empty CreateFile, then fails on the first continuation Publish.
    assert!(matches!(
        mount_a.flush_dir_batch(ROOT_INODE),
        Err(VolumeClientError::Remote {
            code: wire_code::IO,
            ..
        })
    ));
    assert!(failed_once.load(Ordering::SeqCst));
    assert_eq!(mount_a.pending_dir_ops(ROOT_INODE), 0);
    assert!(
        mount_a.has_unpublished_state(ino),
        "remaining dirty pages and unpublished_size must be preserved after mid-continuation error"
    );

    // Retry via sync_mount completes remaining dirty pages + trailing truncate with zero data loss.
    mount_a.sync_mount().unwrap();
    assert!(!mount_a.has_unpublished_state(ino));
    mount_a.close(h).unwrap();
    mount_a.release_idle_leases().unwrap();

    let attr_b = mount_b.lookup(ROOT_INODE, "sparse_retry.bin").unwrap();
    assert_eq!(attr_b.size, trailing_size);
    let hb = mount_b.open(attr_b.inode, OpenFlags::READ_ONLY).unwrap();
    for i in [0usize, 1024, 2115, 2116, 2199] {
        let off = (i as u64) * 8192;
        assert_eq!(
            mount_b.read(hb, off, 4096).unwrap(),
            vec![(i % 241) as u8; 4096]
        );
    }
    assert_eq!(
        mount_b.read(hb, last_dirty_end, 8192).unwrap(),
        vec![0u8; 8192]
    );
    mount_b.close(hb).unwrap();
}

#[test]
fn sparse_2200_page_unleased_publish_with_expected_base_versions_chunks_within_relay_limit() {
    let server = MockVolumeServer::new(13);
    let blobs = MockBlobStore::new();
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(13, JobId::new(0, 1), PlacementEpoch(1))
            .with_extent_conflict_policy(ExtentConflictPolicy::FailClosed),
        Arc::clone(&server),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(13, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&server),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let ino = mount_a
        .create(ROOT_INODE, "sparse_unleased.bin", 0o644, 0, 0)
        .unwrap()
        .inode;
    let h = mount_a.open(ino, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let num_pages = 2200usize;
    for i in 0..num_pages {
        let off = (i as u64) * 8192;
        mount_a.write(h, off, &[(i % 239) as u8; 4096]).unwrap();
    }
    let published_bytes = mount_a.publish_dirty(ino).unwrap();
    assert_eq!(published_bytes, (num_pages * 4096) as u64);
    assert!(!mount_a.has_unpublished_state(ino));
    mount_a.close(h).unwrap();

    let mut publish_rpcs = 0usize;
    for call in server.rpc_log() {
        let frame_len = VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 1,
            seq: 1,
            request: call.request.clone(),
        })
        .encode_frame(1)
        .unwrap()
        .len();
        assert!(
            frame_len <= rvisor_warden_volume::transport::MAX_RELAY_FRAME_LEN,
            "RPC frame {frame_len} exceeded MAX_RELAY_FRAME_LEN"
        );
        if let VolumeRequest::Publish {
            expected_base_versions,
            ..
        } = &call.request
        {
            publish_rpcs += 1;
            assert!(
                expected_base_versions.is_some(),
                "FailClosed policy must send expected_base_versions"
            );
        }
    }
    assert!(
        publish_rpcs >= 2,
        "2,200 non-coalescible pages with expected_base_versions must chunk into >= 2 Publish RPCs, got {publish_rpcs}"
    );

    let attr_b = mount_b.lookup(ROOT_INODE, "sparse_unleased.bin").unwrap();
    assert_eq!(attr_b.size, ((num_pages - 1) as u64) * 8192 + 4096);
    let hb = mount_b.open(attr_b.inode, OpenFlags::READ_ONLY).unwrap();
    for i in [0usize, 500, 1600, 1650, 2199] {
        let off = (i as u64) * 8192;
        assert_eq!(
            mount_b.read(hb, off, 4096).unwrap(),
            vec![(i % 239) as u8; 4096]
        );
    }
    mount_b.close(hb).unwrap();
}

#[test]
fn dir_lease_lost_size_only_file_returns_inconsistent_state_without_rpcs() {
    let server = MockVolumeServer::new(14);
    let blobs = MockBlobStore::new();
    let mount = SharedVolumeMount::mount(
        MountConfig::new(14, JobId::new(0, 1), PlacementEpoch(1)),
        Arc::clone(&server),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let ino = mount
        .create(ROOT_INODE, "size_only_lost.bin", 0o644, 0, 0)
        .unwrap()
        .inode;
    // Extend local_size > attr.size (4096 > 0) with zero dirty pages, setting unpublished_size.
    mount.truncate(ino, 4096).unwrap();

    // Force-revoke the directory lease on the server before CreateFile ever publishes, then
    // trigger stale-epoch detection via flush_dir_batch.
    server.force_revoke_dir_lease(ROOT_INODE);
    assert!(matches!(
        mount.flush_dir_batch(ROOT_INODE),
        Err(VolumeClientError::StaleLeaseEpoch { .. })
    ));

    let rpcs_before = server.rpc_log().len();
    assert!(matches!(
        mount.publish_dirty(ino),
        Err(VolumeClientError::InconsistentState(_))
    ));
    let new_rpcs = &server.rpc_log()[rpcs_before..];
    assert!(
        new_rpcs.iter().all(|c| !matches!(
            c.request,
            VolumeRequest::AcquireLease { .. } | VolumeRequest::Truncate { .. }
        )),
        "dir-lease-lost size-only inode must not send AcquireLease or Truncate RPCs: {new_rpcs:?}"
    );
}

#[test]
fn sparse_2200_page_leased_create_trailing_truncate_failure_retries_via_sync_mount() {
    let server = MockVolumeServer::new(15);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&server));
    let failed_trunc = Arc::new(AtomicBool::new(false));
    let failed_trunc_cb = Arc::clone(&failed_trunc);
    transport_a.state.lock().unwrap().fault_decider = Some(Box::new(move |req| {
        if matches!(req, VolumeRequest::Truncate { .. })
            && !failed_trunc_cb.swap(true, Ordering::SeqCst)
        {
            Some((
                FaultMode::BeforeApply,
                VolumeClientError::Remote {
                    code: wire_code::IO,
                    message: "injected trailing truncate failure".into(),
                },
            ))
        } else {
            None
        }
    }));

    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(15, JobId::new(0, 1), PlacementEpoch(1)).with_max_reconnect_retries(0),
        Arc::clone(&transport_a),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(15, JobId::new(0, 2), PlacementEpoch(1)),
        Arc::clone(&server),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let ino = mount_a
        .create(ROOT_INODE, "sparse_trunc_retry.bin", 0o644, 0, 0)
        .unwrap()
        .inode;
    let h = mount_a.open(ino, OpenFlags::WRITE_ONLY).unwrap();
    let num_pages = 2200usize;
    for i in 0..num_pages {
        let off = (i as u64) * 8192;
        mount_a.write(h, off, &[(i % 233) as u8; 4096]).unwrap();
    }
    let last_dirty_end = ((num_pages - 1) as u64) * 8192 + 4096;
    let trailing_size = last_dirty_end + 12288;
    mount_a.truncate(ino, trailing_size).unwrap();

    // CreateFile + all continuation Publish chunks commit; only the final trailing Truncate fails.
    assert!(matches!(
        mount_a.flush_dir_batch(ROOT_INODE),
        Err(VolumeClientError::Remote {
            code: wire_code::IO,
            ..
        })
    ));
    assert!(failed_trunc.load(Ordering::SeqCst));
    assert_eq!(mount_a.pending_dir_ops(ROOT_INODE), 0);
    assert!(
        mount_a.has_unpublished_state(ino),
        "pending trailing truncate must keep inode marked unpublished"
    );

    // Retry via sync_mount issues the trailing Truncate without re-publishing clean extents.
    let publish_count_before = server
        .rpc_log()
        .iter()
        .filter(|c| matches!(c.request, VolumeRequest::Publish { .. }))
        .count();
    mount_a.sync_mount().unwrap();
    assert!(!mount_a.has_unpublished_state(ino));
    let publish_count_after = server
        .rpc_log()
        .iter()
        .filter(|c| matches!(c.request, VolumeRequest::Publish { .. }))
        .count();
    assert_eq!(
        publish_count_after, publish_count_before,
        "retry should only send trailing Truncate, not re-publish already-clean extents"
    );
    mount_a.close(h).unwrap();
    mount_a.release_idle_leases().unwrap();

    let attr_b = mount_b
        .lookup(ROOT_INODE, "sparse_trunc_retry.bin")
        .unwrap();
    assert_eq!(attr_b.size, trailing_size);
    let hb = mount_b.open(attr_b.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(
        mount_b.read(hb, last_dirty_end, 12288).unwrap(),
        vec![0u8; 12288]
    );
    assert_eq!(
        mount_b
            .read(hb, ((num_pages - 1) as u64) * 8192, 4096)
            .unwrap(),
        vec![((num_pages - 1) % 233) as u8; 4096]
    );
    mount_b.close(hb).unwrap();
}

#[test]
fn rename_dir_with_own_root_lease_preserves_dir_to_root() {
    let srv = MockVolumeServer::new(479);
    let blobs = MockBlobStore::new();
    let mount = SharedVolumeMount::mount(
        MountConfig::new(479, JobId::new(1, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let parent_a = mount.mkdir(ROOT_INODE, "parent_a", 0o755, 0, 0).unwrap();
    let child_own = mount
        .mkdir(parent_a.inode, "child_own", 0o755, 0, 0)
        .unwrap();
    let outside = mount.mkdir(ROOT_INODE, "outside", 0o755, 0, 0).unwrap();

    let ep_parent = mount.acquire_dir_lease(parent_a.inode).unwrap();
    let ep_child = mount.acquire_dir_lease(child_own.inode).unwrap();
    assert_ne!(ep_parent, ep_child);

    // Create a nested directory under `parent_a`'s lease as well.
    let nested_in_parent = mount
        .mkdir(parent_a.inode, "nested_in_parent", 0o755, 0, 0)
        .unwrap();
    assert_eq!(mount.dir_lease(nested_in_parent.inode), Some(ep_parent));

    // Move `child_own` (which holds its own root lease) out of `parent_a` into `outside`.
    mount
        .rename(parent_a.inode, "child_own", outside.inode, "child_moved")
        .unwrap();

    // `child_own`'s own root lease must still be tracked in `dir_to_root` and usable locally.
    assert_eq!(
        mount.dir_lease(child_own.inode),
        Some(ep_child),
        "moving a directory that holds its own root lease must preserve dir_to_root"
    );
    let rpcs_before = srv.rpc_count();
    let local_file = mount
        .create(child_own.inode, "under_moved.txt", 0o644, 0, 0)
        .unwrap();
    assert_eq!(
        srv.rpc_count(),
        rpcs_before,
        "child_own's own dir lease must still batch local creates with zero RPCs"
    );
    assert_eq!(
        mount
            .lookup(child_own.inode, "under_moved.txt")
            .unwrap()
            .inode,
        local_file.inode
    );

    // Moving `nested_in_parent` (owned by `parent_a`) out of `parent_a` must detach it.
    mount
        .rename(
            parent_a.inode,
            "nested_in_parent",
            outside.inode,
            "nested_moved",
        )
        .unwrap();
    assert_eq!(
        mount.dir_lease(nested_in_parent.inode),
        None,
        "moving a nested directory out of its leased root must detach it from dir_to_root"
    );
}

#[test]
fn unlock_waits_for_in_flight_handover_locks_during_file_recall() {
    let srv = MockVolumeServer::new(480);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(480, JobId::new(1, 1), PlacementEpoch(1)),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(480, JobId::new(2, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let f = mount_a
        .create(ROOT_INODE, "locked.txt", 0o644, 0, 0)
        .unwrap();
    let _h = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let (_, ep) = mount_a.file_lease(f.inode).unwrap();
    assert_eq!(
        mount_a
            .lock(f.inode, 77, LockKind::Exclusive, 0, 64)
            .unwrap(),
        LockResult::Acquired
    );

    let handover_entered = SyncTestLatch::new();
    let allow_handover = SyncTestLatch::new();
    {
        let entered = Arc::clone(&handover_entered);
        let allow = Arc::clone(&allow_handover);
        transport_a.state.lock().unwrap().on_before_handover_locks = Some(Box::new(move || {
            entered.signal();
            allow.wait("allow HandoverLocks to proceed");
        }));
    }

    let mount_a_recall = Arc::clone(&mount_a);
    let recall_thread = thread::spawn(move || mount_a_recall.handle_file_recall(f.inode, ep));

    handover_entered.wait("handle_file_recall paused before HandoverLocks");

    let unlock_finished = Arc::new(AtomicBool::new(false));
    let unlock_finished_bg = Arc::clone(&unlock_finished);
    let mount_a_unlock = Arc::clone(&mount_a);
    let unlock_thread = thread::spawn(move || {
        let res = mount_a_unlock.unlock(f.inode, 77, 0, 64);
        unlock_finished_bg.store(true, Ordering::Release);
        res
    });

    // Give `unlock` time to reach `recall_done_cv.wait(...)` and verify it does NOT
    // send `Lock(Unlock)` ahead of the in-flight `HandoverLocks`.
    thread::sleep(Duration::from_millis(25));
    assert!(
        !unlock_finished.load(Ordering::Acquire),
        "unlock must wait for active recall (in-flight HandoverLocks) to finish"
    );

    allow_handover.signal();

    let recall_outcome = recall_thread.join().unwrap().unwrap();
    assert!(matches!(
        recall_outcome,
        FileRecallOutcome::Released {
            locks_handed_over: 1,
            ..
        }
    ));
    unlock_thread.join().unwrap().unwrap();

    assert!(
        srv.server_locks(f.inode).is_empty(),
        "service must have zero locks remaining after HandoverLocks + Unlock"
    );
    assert_eq!(
        mount_b
            .lock(f.inode, 88, LockKind::Exclusive, 0, 64)
            .unwrap(),
        LockResult::Acquired,
        "another mount must immediately acquire an exclusive lock on the unlocked range"
    );
}

#[test]
fn concurrent_failing_opens_on_uncached_inode_release_orphaned_session_epoch() {
    let srv = MockVolumeServer::new(481);
    let blobs = MockBlobStore::new();
    let transport_a = FaultHookTransport::new(Arc::clone(&srv));
    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(481, JobId::new(1, 1), PlacementEpoch(1))
                .with_max_reconnect_retries(0),
            Arc::clone(&transport_a),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(481, JobId::new(2, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    // Create the file from `mount_b` so `f.inode` is uncached on `mount_a`.
    let f = mount_b
        .create(ROOT_INODE, "uncached.txt", 0o644, 0, 0)
        .unwrap();
    assert!(mount_a.cached_attr(f.inode).is_none());

    let a_in_getattr = SyncTestLatch::new();
    let allow_a_getattr_fail = SyncTestLatch::new();
    {
        let entered = Arc::clone(&a_in_getattr);
        let allow = Arc::clone(&allow_a_getattr_fail);
        let mut st = transport_a.state.lock().unwrap();
        st.on_before_getattr = Some(Box::new(move || {
            entered.signal();
            allow.wait("allow Open A Getattr failure");
        }));
        st.getattr_faults.push_back((
            FaultMode::BeforeApply,
            VolumeClientError::PermissionDenied("injected getattr failure for Open A".into()),
        ));
    }

    let mount_a_1 = Arc::clone(&mount_a);
    let open_a = thread::spawn(move || mount_a_1.open(f.inode, OpenFlags::EXCLUSIVE_WRITE));

    // Wait until Open A has acquired epoch E (tracked in session) and entered Getattr.
    a_in_getattr.wait("Open A entered Getattr after acquiring write lease");
    assert!(
        srv.has_file_lease(f.inode, JobId::new(1, 1)),
        "Open A must have acquired a file lease on the service before Getattr"
    );

    let b_in_acquire = SyncTestLatch::new();
    let allow_b_acquire_fail = SyncTestLatch::new();
    {
        let entered = Arc::clone(&b_in_acquire);
        let allow = Arc::clone(&allow_b_acquire_fail);
        let mut st = transport_a.state.lock().unwrap();
        st.on_before_acquire_file = Some(Box::new(move || {
            entered.signal();
            allow.wait("allow Open B AcquireLease failure");
        }));
        st.acquire_file_faults.push_back((
            FaultMode::BeforeApply,
            VolumeClientError::PermissionDenied("injected acquire failure for Open B".into()),
        ));
    }

    let mount_a_2 = Arc::clone(&mount_a);
    let open_b = thread::spawn(move || mount_a_2.open(f.inode, OpenFlags::EXCLUSIVE_WRITE));

    // Wait until Open B is also inside `InFlightAcquireGuard` (`in_flight_acquires == 2`).
    b_in_acquire.wait("Open B entered AcquireLease while Open A is in flight");

    // Let Open A fail first: its `release_file_lease_if_idle(Some(E))` sees `in_flight_acquires == 1`
    // and skips release.
    allow_a_getattr_fail.signal();
    assert!(
        open_a.join().unwrap().is_err(),
        "Open A must fail on injected Getattr error"
    );

    // Now let Open B fail: its `maybe_release_idle_lease` must fall back to the session's
    // tracked file lease epoch for the uncached inode and release E!
    allow_b_acquire_fail.signal();
    assert!(
        open_b.join().unwrap().is_err(),
        "Open B must fail on injected AcquireLease error"
    );

    assert!(
        !mount_a.may_hold_any_lease(),
        "session must not retain an orphaned file lease epoch after both opens fail"
    );
    assert!(
        mount_a.export_mount_state().held_file_leases.is_empty(),
        "held_file_leases must be empty"
    );
    assert!(
        !srv.has_file_lease(f.inode, JobId::new(1, 1)),
        "service must not retain an orphaned file lease after both opens fail"
    );
}

#[test]
fn extent_pagination_getattr_and_acquire_lease_reassemble_all_pages() {
    let srv = MockVolumeServer::new(490);
    let blobs = MockBlobStore::new();
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(490, JobId::new(1, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(490, JobId::new(2, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let f = mount_a
        .create(ROOT_INODE, "paged.bin", 0o644, 0, 0)
        .unwrap();
    let hw = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    for i in 0..10usize {
        mount_a
            .write(hw, (i as u64) * 8192, &[(i as u8) + 1; 4096])
            .unwrap();
    }
    mount_a.publish_dirty(f.inode).unwrap();
    mount_a.close(hw).unwrap();
    mount_a.release_idle_leases().unwrap();

    // Force small 3-extent pages -> 10 extents require 1 initial reply + 3 GetExtents RPCs.
    srv.state.lock().unwrap().max_extents_per_page = Some(3);
    srv.state.lock().unwrap().rpc_log.clear();

    // 1. Read-only open exercises Getattr + GetExtents pagination.
    let hr = mount_b.open(f.inode, OpenFlags::READ_ONLY).unwrap();
    for i in 0..10usize {
        let got = mount_b.read(hr, (i as u64) * 8192, 4096).unwrap();
        assert_eq!(got, vec![(i as u8) + 1; 4096], "page {i} mismatch");
    }
    let get_extents_ro = srv
        .state
        .lock()
        .unwrap()
        .rpc_log
        .iter()
        .filter(|r| matches!(r.request, VolumeRequest::GetExtents { .. }))
        .count();
    assert_eq!(get_extents_ro, 3);
    mount_b.close(hr).unwrap();

    // 2. Write open exercises AcquireLease + GetExtents pagination.
    srv.state.lock().unwrap().rpc_log.clear();
    let hbw = mount_b.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    let get_extents_rw = srv
        .state
        .lock()
        .unwrap()
        .rpc_log
        .iter()
        .filter(|r| matches!(r.request, VolumeRequest::GetExtents { .. }))
        .count();
    assert_eq!(get_extents_rw, 3);
    assert_eq!(mount_b.read(hbw, 9 * 8192, 4096).unwrap(), vec![10u8; 4096]);
    mount_b.close(hbw).unwrap();
    mount_b.release_idle_leases().unwrap();
}

#[test]
fn acquire_lease_mid_pagination_error_releases_newly_granted_lease() {
    let srv = MockVolumeServer::new(491);
    let blobs = MockBlobStore::new();
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(491, JobId::new(1, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(491, JobId::new(2, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let f = mount_a
        .create(ROOT_INODE, "midfail.bin", 0o644, 0, 0)
        .unwrap();
    let hw = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    for i in 0..5usize {
        mount_a.write(hw, (i as u64) * 8192, &[0x55; 4096]).unwrap();
    }
    mount_a.publish_dirty(f.inode).unwrap();
    mount_a.close(hw).unwrap();
    mount_a.release_idle_leases().unwrap();

    {
        let mut st = srv.state.lock().unwrap();
        st.max_extents_per_page = Some(2);
        st.get_extents_overrides
            .push_back(Err(VolumeClientError::PermissionDenied(
                "injected GetExtents failure".into(),
            )));
    }

    let err = mount_b
        .open(f.inode, OpenFlags::EXCLUSIVE_WRITE)
        .expect_err("mid-pagination GetExtents failure must fail open");
    assert!(matches!(err, VolumeClientError::PermissionDenied(_)));
    assert!(
        !mount_b.may_hold_any_lease(),
        "mount_b must release newly acquired lease when continuation GetExtents fails"
    );
    assert!(
        !srv.has_file_lease(f.inode, JobId::new(2, 1)),
        "service must not keep an orphaned file lease after mid-pagination failure"
    );
}

#[test]
fn extent_pagination_rejects_malformed_empty_or_non_ascending_pages() {
    let srv = MockVolumeServer::new(492);
    let blobs = MockBlobStore::new();
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(492, JobId::new(1, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(492, JobId::new(2, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let f = mount_a
        .create(ROOT_INODE, "malformed.bin", 0o644, 0, 0)
        .unwrap();
    let hw = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    for i in 0..4usize {
        mount_a.write(hw, (i as u64) * 8192, &[0x33; 4096]).unwrap();
    }
    mount_a.publish_dirty(f.inode).unwrap();
    mount_a.close(hw).unwrap();
    mount_a.release_idle_leases().unwrap();

    let first_ext = srv.state.lock().unwrap().inodes[&f.inode]
        .extents
        .values()
        .next()
        .unwrap()
        .clone();

    // 1. Empty page with has_more=true fails closed.
    {
        let mut st = srv.state.lock().unwrap();
        st.max_extents_per_page = Some(2);
        st.get_extents_overrides
            .push_back(Ok(VolumeResponse::Extents {
                size: 4 * 8192,
                extents: Vec::new(),
                has_more: true,
            }));
    }
    let err1 = mount_b
        .open(f.inode, OpenFlags::READ_ONLY)
        .expect_err("empty page with has_more=true must fail closed");
    assert!(matches!(err1, VolumeClientError::InconsistentState(_)));

    // 2. Non-ascending offset (repeats offset 0 after page 1 ended at 8192) fails closed.
    {
        let mut st = srv.state.lock().unwrap();
        st.get_extents_overrides
            .push_back(Ok(VolumeResponse::Extents {
                size: 4 * 8192,
                extents: vec![first_ext],
                has_more: false,
            }));
    }
    let err2 = mount_b
        .open(f.inode, OpenFlags::READ_ONLY)
        .expect_err("non-ascending extent offset must fail closed");
    assert!(matches!(err2, VolumeClientError::InconsistentState(_)));
}

#[test]
fn lock_extent_versions_truncated_triggers_paginated_getattr_refresh() {
    let srv = MockVolumeServer::new(493);
    let blobs = MockBlobStore::new();
    let mount_a = SharedVolumeMount::mount(
        MountConfig::new(493, JobId::new(1, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let mount_b = SharedVolumeMount::mount(
        MountConfig::new(493, JobId::new(2, 1), PlacementEpoch(1)),
        Arc::clone(&srv),
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    let f = mount_a
        .create(ROOT_INODE, "lock_trunc.bin", 0o644, 0, 0)
        .unwrap();
    let hwa = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    for i in 0..6usize {
        mount_a
            .write(hwa, (i as u64) * 8192, &[0x11; 4096])
            .unwrap();
    }
    mount_a.publish_dirty(f.inode).unwrap();
    mount_a.close(hwa).unwrap();
    mount_a.release_idle_leases().unwrap();

    // mount_b caches old bytes via READ_ONLY open.
    let hrb = mount_b.open(f.inode, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(mount_b.read(hrb, 5 * 8192, 4096).unwrap(), vec![0x11; 4096]);

    // mount_a updates the tail extent without changing file size.
    let hwa2 = mount_a.open(f.inode, OpenFlags::EXCLUSIVE_WRITE).unwrap();
    mount_a.write(hwa2, 5 * 8192, &[0x99; 4096]).unwrap();
    mount_a.publish_dirty(f.inode).unwrap();
    mount_a.close(hwa2).unwrap();
    mount_a.release_idle_leases().unwrap();

    // Force Lock to report `extent_versions_truncated = true` AND paginate Getattr at 2 extents/page.
    {
        let mut st = srv.state.lock().unwrap();
        st.force_lock_extent_versions_truncated = true;
        st.max_extents_per_page = Some(2);
    }
    assert_eq!(
        mount_b
            .lock(f.inode, 1, LockKind::Shared, 0, 0)
            .expect("lock with truncated extent_versions"),
        LockResult::Acquired
    );
    // mount_b must have refreshed all 6 extents via paginated Getattr + GetExtents and see 0x99!
    assert_eq!(mount_b.read(hrb, 5 * 8192, 4096).unwrap(), vec![0x99; 4096]);
    mount_b.unlock(f.inode, 1, 0, 0).unwrap();
    mount_b.close(hrb).unwrap();
}
