#![allow(dead_code)]

pub(crate) use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
pub(crate) use std::collections::{BTreeMap, HashMap};
pub(crate) use std::sync::{Arc, Mutex, OnceLock};
pub(crate) use std::time::{Duration, Instant};

pub(crate) use rvisor_kernel_abi::errno::Errno;
pub(crate) use rvisor_kernel_core::kind::FsContext;
pub(crate) use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
pub(crate) use rvisor_kernel_fs::{
    FdTable, MemFs, MountFlags, OpenFlags, RENAME_EXCHANGE, RENAME_NOREPLACE, S_IFDIR, S_IFIFO,
    S_IFLNK, S_IFMT, S_IFREG, SeekFrom, UtimeSpec, Vfs,
};
pub(crate) use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread, held_lock_count};
pub(crate) use rvisor_protocol::{
    BlobClass, BlobId, BlobTag, HashAlgorithm, JobId, LeaderTerm, PlacementEpoch,
};
pub(crate) use rvisor_warden_volume::{
    BlobReader, BlobSlice, BlobUploader, DEFAULT_RECALL_WAIT_TIMEOUT, DirBatchOp, DirEntry,
    DirLeaseEpoch, DirRecallOutcome, Extent, ExtentBacking, ExtentConflictPolicy, ExtentDelta,
    ExternalExtentRef, FileKind, HeldLease, InodeAttr, InodeId, LeaseEpoch, LeaseMode, MountConfig,
    ROOT_INODE, RecallNotice, RecallOutcome, RecallReason, SessionId, SharedVolumeMount,
    VOLUME_FILE_KIND, VolumeClientError, VolumeFs, VolumeFsConfig, VolumeFsHandle,
    VolumeFsRegistry, VolumeId, VolumeRequest, VolumeRequestEnvelope, VolumeResponse,
    VolumeTransport,
};

// ---------------------------------------------------------------------------
// Safe Rule-H1 TestHost (`#![forbid(unsafe_code)]`)
// ---------------------------------------------------------------------------

#[repr(C, align(4096))]
#[derive(Clone)]
pub(crate) struct AlignedPage([u8; 4096]);

pub(crate) struct TestHost {
    pub(crate) next_id: AtomicU64,
    pub(crate) monotonic_ns: AtomicU64,
    pub(crate) regions: Mutex<HashMap<RegionId, Box<[AlignedPage]>>>,
}

impl TestHost {
    pub(crate) fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            monotonic_ns: AtomicU64::new(1_000_000_000),
            regions: Mutex::new(HashMap::new()),
        }
    }
}

impl Host for TestHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let pages = len.div_ceil(4096);
        let actual_len = pages * 4096;
        let backing = vec![AlignedPage([0u8; 4096]); pages].into_boxed_slice();
        let base = backing.as_ptr() as usize;
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, backing);
        Ok(HostRegion {
            id,
            base,
            len: actual_len,
        })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(
        &self,
        _source_id: u64,
        _offset: u64,
        _len: usize,
    ) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions
            .lock()
            .unwrap()
            .remove(&region)
            .ok_or(HostError::NotFound)?;
        Ok(())
    }

    fn discard_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
    ) -> Result<(), HostError> {
        Ok(())
    }

    fn dirty_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
        _bitmap_out: &mut [u64],
    ) -> Result<usize, HostError> {
        Err(HostError::Unsupported)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(31).wrapping_add(7);
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.monotonic_ns.fetch_add(1_000_000, Ordering::AcqRel)
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        1_750_000_000_000_000_000u64.saturating_add(self.monotonic_nanos())
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

pub(crate) fn ensure_test_host() {
    static HOST: OnceLock<TestHost> = OnceLock::new();
    let h = HOST.get_or_init(TestHost::new);
    let _ = init_host(h);
}

// ---------------------------------------------------------------------------
// In-process shared mock blob store + mock volume metadata service
// ---------------------------------------------------------------------------

#[derive(Default)]
pub(crate) struct MockBlobStore {
    pub(crate) blobs: Mutex<HashMap<BlobId, Vec<u8>>>,
    pub(crate) next_id: AtomicUsize,
    pub(crate) sync_durable_calls: AtomicUsize,
    pub(crate) fail_uploads: AtomicBool,
    pub(crate) upload_attempts: AtomicUsize,
}

impl MockBlobStore {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn sync_durable_count(&self) -> usize {
        self.sync_durable_calls.load(Ordering::Acquire)
    }

    pub(crate) fn set_fail_uploads(&self, fail: bool) {
        self.fail_uploads.store(fail, Ordering::Release);
    }

    pub(crate) fn take_upload_attempts(&self) -> usize {
        self.upload_attempts.swap(0, Ordering::AcqRel)
    }
}

impl BlobUploader for MockBlobStore {
    fn upload_extent_data(&self, bytes: &[u8]) -> Result<(BlobId, u32, u32), VolumeClientError> {
        self.upload_attempts.fetch_add(1, Ordering::AcqRel);
        if self.fail_uploads.load(Ordering::Acquire) {
            return Err(VolumeClientError::BlobIo("pager unreachable".into()));
        }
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
        let guard = self.blobs.lock().unwrap();
        let data = guard
            .get(blob)
            .ok_or_else(|| VolumeClientError::BlobIo(format!("missing blob {blob:?}")))?;
        let start = offset as usize;
        let end = start + len as usize;
        if end > data.len() {
            return Err(VolumeClientError::BlobIo("blob slice out of range".into()));
        }
        Ok(data[start..end].to_vec())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ServerInode {
    pub(crate) attr: InodeAttr,
    pub(crate) extents: BTreeMap<u64, Extent>,
    pub(crate) children: BTreeMap<String, InodeId>,
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct ServerFileLease {
    pub(crate) mode: LeaseMode,
    pub(crate) epoch: LeaseEpoch,
}

pub(crate) struct MockVolumeState {
    pub(crate) volume_id: VolumeId,
    pub(crate) next_session_id: SessionId,
    pub(crate) next_inode: InodeId,
    pub(crate) next_lease_epoch: LeaseEpoch,
    pub(crate) clock_ms: u64,
    pub(crate) sessions: HashMap<SessionId, JobId>,
    pub(crate) inodes: HashMap<InodeId, ServerInode>,
    pub(crate) file_leases: HashMap<InodeId, HashMap<JobId, ServerFileLease>>,
    pub(crate) dir_leases: HashMap<InodeId, (JobId, DirLeaseEpoch)>,
    pub(crate) pending_recalls: HashMap<JobId, Vec<RecallNotice>>,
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
            },
        );
        Self {
            volume_id,
            next_session_id: 1,
            next_inode: 10,
            next_lease_epoch: 1,
            clock_ms: 100,
            sessions: HashMap::new(),
            inodes,
            file_leases: HashMap::new(),
            dir_leases: HashMap::new(),
            pending_recalls: HashMap::new(),
        }
    }

    pub(crate) fn next_time_ms(&mut self) -> u64 {
        self.clock_ms += 1;
        self.clock_ms
    }

    pub(crate) fn extent_version_at(extents: &BTreeMap<u64, Extent>, offset: u64) -> u64 {
        extents
            .range(..=offset)
            .next_back()
            .filter(|(_, e)| offset < e.file_offset + e.len)
            .map(|(_, e)| e.version)
            .unwrap_or(0)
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
}

pub(crate) struct SharedMockVolumeServer {
    pub(crate) state: Mutex<MockVolumeState>,
    pub(crate) publish_calls: AtomicUsize,
    pub(crate) publish_dir_batch_calls: AtomicUsize,
    pub(crate) enforce_recalls: AtomicBool,
}

impl SharedMockVolumeServer {
    pub(crate) fn new(volume_id: VolumeId) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(MockVolumeState::new(volume_id)),
            publish_calls: AtomicUsize::new(0),
            publish_dir_batch_calls: AtomicUsize::new(0),
            enforce_recalls: AtomicBool::new(false),
        })
    }

    pub(crate) fn enable_recall_enforcement(&self) {
        self.enforce_recalls.store(true, Ordering::Release);
    }

    pub(crate) fn check_dir_lease_conflict(
        st: &mut MockVolumeState,
        dir_inode: InodeId,
        caller: JobId,
        reason: RecallReason,
    ) -> Result<(), VolumeClientError> {
        if let Some(&(holder_job_id, epoch)) = st.dir_leases.get(&dir_inode)
            && holder_job_id != caller
        {
            let volume_id = st.volume_id;
            let notices = st.pending_recalls.entry(holder_job_id).or_default();
            let already_queued = notices.iter().any(|n| {
                matches!(
                    n,
                    RecallNotice::DirRecall {
                        dir_inode: d,
                        epoch: e,
                        ..
                    } if *d == dir_inode && *e == epoch
                )
            });
            if !already_queued {
                notices.push(RecallNotice::DirRecall {
                    volume_id,
                    dir_inode,
                    epoch,
                    reason,
                });
            }
            return Err(VolumeClientError::DirLeasePendingRecall {
                dir_inode,
                holder_job_id,
            });
        }
        Ok(())
    }

    pub(crate) fn check_file_lease_conflict(
        st: &mut MockVolumeState,
        inode: InodeId,
        caller: JobId,
        reason: RecallReason,
    ) -> Result<(), VolumeClientError> {
        let conflicting = st.file_leases.get(&inode).and_then(|holders| {
            holders
                .iter()
                .find(|(j, l)| **j != caller && l.mode == LeaseMode::Exclusive)
                .map(|(j, l)| (*j, l.epoch))
        });
        if let Some((holder_job_id, epoch)) = conflicting {
            let volume_id = st.volume_id;
            let notices = st.pending_recalls.entry(holder_job_id).or_default();
            let already_queued = notices.iter().any(|n| {
                matches!(
                    n,
                    RecallNotice::FileRecall {
                        inode: i,
                        epoch: e,
                        ..
                    } if *i == inode && *e == epoch
                )
            });
            if !already_queued {
                notices.push(RecallNotice::FileRecall {
                    volume_id,
                    inode,
                    epoch,
                    reason,
                });
            }
            return Err(VolumeClientError::LeasePendingRecall {
                inode,
                holder_job_id,
            });
        }
        Ok(())
    }

    pub(crate) fn publish_count(&self) -> usize {
        self.publish_calls.load(Ordering::Acquire)
    }

    pub(crate) fn publish_dir_batch_count(&self) -> usize {
        self.publish_dir_batch_calls.load(Ordering::Acquire)
    }

    pub(crate) fn enqueue_dir_recall(
        &self,
        target_job: JobId,
        dir_inode: InodeId,
        epoch: DirLeaseEpoch,
    ) {
        let mut st = self.state.lock().unwrap();
        let volume_id = st.volume_id;
        st.pending_recalls
            .entry(target_job)
            .or_default()
            .push(RecallNotice::DirRecall {
                volume_id,
                dir_inode,
                epoch,
                reason: RecallReason::DirLookup,
            });
    }

    pub(crate) fn revoke_dir_lease(&self, dir_inode: InodeId) {
        self.state.lock().unwrap().dir_leases.remove(&dir_inode);
    }

    pub(crate) fn handle(
        &self,
        env: VolumeRequestEnvelope,
    ) -> Result<VolumeResponse, VolumeClientError> {
        let mut st = self.state.lock().unwrap();

        if let VolumeRequest::OpenSession {
            volume_id, job_id, ..
        } = env.request
        {
            if volume_id != st.volume_id {
                return Err(VolumeClientError::NoSuchVolume(volume_id));
            }
            let sid = st.next_session_id;
            st.next_session_id += 1;
            st.sessions.insert(sid, job_id);
            return Ok(VolumeResponse::SessionOpened {
                session_id: sid,
                leader_term: LeaderTerm(1),
                revoked_leases: Vec::new(),
            });
        }

        let job_id = *st
            .sessions
            .get(&env.session_id)
            .ok_or(VolumeClientError::StaleSession(env.session_id))?;

        let enforce_recalls = self.enforce_recalls.load(Ordering::Acquire);
        let target = match &env.request {
            VolumeRequest::Symlink { target, .. } => Some(target.clone()),
            _ => None,
        };
        match env.request {
            VolumeRequest::Lookup { parent, name } => {
                if enforce_recalls {
                    Self::check_dir_lease_conflict(
                        &mut st,
                        parent,
                        job_id,
                        RecallReason::DirLookup,
                    )?;
                }
                let dir = st
                    .inodes
                    .get(&parent)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("parent {parent}")))?;
                if dir.attr.kind != FileKind::Directory {
                    return Err(VolumeClientError::NotDir(parent));
                }
                let child_ino = *dir
                    .children
                    .get(&name)
                    .ok_or_else(|| VolumeClientError::NotFound(name.clone()))?;
                let child = st
                    .inodes
                    .get(&child_ino)
                    .ok_or(VolumeClientError::NotFound(name))?;
                Ok(VolumeResponse::Attr {
                    attr: child.attr.clone(),
                })
            }

            VolumeRequest::Readdir { dir } => {
                if enforce_recalls {
                    Self::check_dir_lease_conflict(&mut st, dir, job_id, RecallReason::DirLookup)?;
                }
                let node = st
                    .inodes
                    .get(&dir)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("dir {dir}")))?;
                if node.attr.kind != FileKind::Directory {
                    return Err(VolumeClientError::NotDir(dir));
                }
                let entries = node
                    .children
                    .iter()
                    .filter_map(|(name, ino)| {
                        st.inodes.get(ino).map(|c| DirEntry {
                            name: name.clone(),
                            inode: *ino,
                            kind: c.attr.kind,
                        })
                    })
                    .collect();
                Ok(VolumeResponse::Readdir { entries })
            }

            VolumeRequest::Getattr { inode } => {
                let node = st
                    .inodes
                    .get(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {inode}")))?;
                Ok(VolumeResponse::Getattr {
                    attr: node.attr.clone(),
                    extents: node.extents.values().cloned().collect(),
                    has_more_extents: false,
                })
            }
            VolumeRequest::GetExtents {
                inode,
                after_offset,
                ..
            } => {
                let node = st
                    .inodes
                    .get(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {inode}")))?;
                let extents = node
                    .extents
                    .values()
                    .filter(|e| after_offset.is_none_or(|off| e.file_offset > off))
                    .cloned()
                    .collect();
                Ok(VolumeResponse::Extents {
                    size: node.attr.size,
                    extents,
                    has_more: false,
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
                let node = st
                    .inodes
                    .get_mut(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {inode}")))?;
                if let Some(m) = mode {
                    node.attr.mode = m;
                }
                if let Some(u) = uid {
                    node.attr.uid = u;
                }
                if let Some(g) = gid {
                    node.attr.gid = g;
                }
                if let Some(sz) = size {
                    node.attr.size = sz;
                    node.extents.retain(|&off, ext| {
                        if off >= sz {
                            return false;
                        }
                        if off + ext.len > sz {
                            let keep = sz - off;
                            ext.len = keep;
                            ext.version = ext.version.saturating_add(1);
                            if let rvisor_warden_volume::ExtentBacking::Blob(ref mut slice) =
                                ext.backing
                            {
                                slice.len = keep as u32;
                            }
                        }
                        true
                    });
                }
                if let Some(mt) = mtime_unix_ms {
                    node.attr.mtime_unix_ms = mt;
                }
                if let Some(at) = atime_unix_ms {
                    node.attr.atime_unix_ms = at;
                }
                Ok(VolumeResponse::Attr {
                    attr: node.attr.clone(),
                })
            }

            VolumeRequest::Create {
                parent,
                name,
                mode,
                uid,
                gid,
                exclusive,
            } => {
                if enforce_recalls {
                    Self::check_dir_lease_conflict(
                        &mut st,
                        parent,
                        job_id,
                        RecallReason::DirMutation,
                    )?;
                }
                let now = st.next_time_ms();
                let parent_node = st
                    .inodes
                    .get(&parent)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("parent {parent}")))?;
                if parent_node.attr.kind != FileKind::Directory {
                    return Err(VolumeClientError::NotDir(parent));
                }
                if parent_node.children.contains_key(&name) {
                    if exclusive {
                        return Err(VolumeClientError::AlreadyExists(name));
                    }
                    let existing_ino = parent_node.children[&name];
                    return Ok(VolumeResponse::Attr {
                        attr: st.inodes[&existing_ino].attr.clone(),
                    });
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
                    mtime_unix_ms: now,
                    atime_unix_ms: now,
                    nlink: 1,
                };
                st.inodes.insert(
                    ino,
                    ServerInode {
                        attr: attr.clone(),
                        extents: BTreeMap::new(),
                        children: BTreeMap::new(),
                    },
                );
                let p = st.inodes.get_mut(&parent).unwrap();
                p.children.insert(name, ino);
                p.attr.mtime_unix_ms = now;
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
                if enforce_recalls {
                    Self::check_dir_lease_conflict(
                        &mut st,
                        parent,
                        job_id,
                        RecallReason::DirMutation,
                    )?;
                }
                let now = st.next_time_ms();
                let parent_node = st
                    .inodes
                    .get(&parent)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("parent {parent}")))?;
                if parent_node.attr.kind != FileKind::Directory {
                    return Err(VolumeClientError::NotDir(parent));
                }
                if parent_node.children.contains_key(&name) {
                    return Err(VolumeClientError::AlreadyExists(name));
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
                    mtime_unix_ms: now,
                    atime_unix_ms: now,
                    nlink: if target.is_some() { 1 } else { 2 },
                };
                st.inodes.insert(
                    ino,
                    ServerInode {
                        attr: attr.clone(),
                        extents: BTreeMap::new(),
                        children: BTreeMap::new(),
                    },
                );
                let p = st.inodes.get_mut(&parent).unwrap();
                p.children.insert(name, ino);
                if target.is_none() {
                    p.attr.nlink += 1;
                }
                p.attr.mtime_unix_ms = now;
                Ok(VolumeResponse::Attr { attr })
            }

            VolumeRequest::Unlink {
                parent,
                name,
                is_dir,
            } => {
                if enforce_recalls {
                    Self::check_dir_lease_conflict(
                        &mut st,
                        parent,
                        job_id,
                        RecallReason::DirMutation,
                    )?;
                }
                let child_ino = *st
                    .inodes
                    .get(&parent)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("parent {parent}")))?
                    .children
                    .get(&name)
                    .ok_or_else(|| VolumeClientError::NotFound(name.clone()))?;
                if enforce_recalls {
                    Self::check_file_lease_conflict(
                        &mut st,
                        child_ino,
                        job_id,
                        RecallReason::ExclusiveConflict,
                    )?;
                }
                let child = st
                    .inodes
                    .get(&child_ino)
                    .ok_or_else(|| VolumeClientError::NotFound(name.clone()))?;
                if is_dir {
                    if child.attr.kind != FileKind::Directory {
                        return Err(VolumeClientError::NotDir(child_ino));
                    }
                    if !child.children.is_empty() {
                        return Err(VolumeClientError::NotEmpty(child_ino));
                    }
                } else if child.attr.kind == FileKind::Directory {
                    return Err(VolumeClientError::IsDir(child_ino));
                }
                let now = st.next_time_ms();
                let p = st.inodes.get_mut(&parent).unwrap();
                p.children.remove(&name);
                if is_dir {
                    p.attr.nlink = p.attr.nlink.saturating_sub(1);
                }
                p.attr.mtime_unix_ms = now;
                st.inodes.remove(&child_ino);
                st.file_leases.remove(&child_ino);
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
                if enforce_recalls {
                    Self::check_dir_lease_conflict(
                        &mut st,
                        old_parent,
                        job_id,
                        RecallReason::RenameConflict,
                    )?;
                    Self::check_dir_lease_conflict(
                        &mut st,
                        new_parent,
                        job_id,
                        RecallReason::RenameConflict,
                    )?;
                }
                let src_ino = *st
                    .inodes
                    .get(&old_parent)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("parent {old_parent}")))?
                    .children
                    .get(&old_name)
                    .ok_or_else(|| VolumeClientError::NotFound(old_name.clone()))?;
                let replaced = st
                    .inodes
                    .get(&new_parent)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("parent {new_parent}")))?
                    .children
                    .get(&new_name)
                    .copied();
                if enforce_recalls {
                    Self::check_file_lease_conflict(
                        &mut st,
                        src_ino,
                        job_id,
                        RecallReason::RenameConflict,
                    )?;
                    if let Some(r_ino) = replaced
                        && r_ino != src_ino
                    {
                        Self::check_file_lease_conflict(
                            &mut st,
                            r_ino,
                            job_id,
                            RecallReason::RenameConflict,
                        )?;
                    }
                }
                if let Some(r_ino) = replaced
                    && r_ino != src_ino
                    && let Some(r_node) = st.inodes.get(&r_ino)
                    && r_node.attr.kind == FileKind::Directory
                    && !r_node.children.is_empty()
                {
                    return Err(VolumeClientError::NotEmpty(r_ino));
                }
                let now = st.next_time_ms();
                let moves_dir = old_parent != new_parent
                    && st.inodes[&src_ino].attr.kind == FileKind::Directory;
                let op = st.inodes.get_mut(&old_parent).unwrap();
                op.children.remove(&old_name);
                if moves_dir {
                    op.attr.nlink = op.attr.nlink.saturating_sub(1);
                }
                op.attr.mtime_unix_ms = now;
                if let Some(r_ino) = replaced
                    && r_ino != src_ino
                {
                    st.inodes.remove(&r_ino);
                    st.file_leases.remove(&r_ino);
                }
                let np = st.inodes.get_mut(&new_parent).unwrap();
                np.children.insert(new_name, src_ino);
                if moves_dir && replaced.is_none() {
                    np.attr.nlink += 1;
                }
                np.attr.mtime_unix_ms = now;
                let src = st.inodes.get_mut(&src_ino).unwrap();
                src.attr.parent = new_parent;
                Ok(VolumeResponse::Renamed {
                    attr: src.attr.clone(),
                    replaced_inode: replaced.filter(|&r| r != src_ino),
                })
            }

            VolumeRequest::Truncate {
                inode,
                new_size,
                lease_epoch,
                mtime_unix_ms,
            } => {
                if enforce_recalls {
                    Self::check_file_lease_conflict(
                        &mut st,
                        inode,
                        job_id,
                        RecallReason::TruncateConflict,
                    )?;
                }
                if let Some(ep) = lease_epoch {
                    let held = st
                        .file_leases
                        .get(&inode)
                        .and_then(|m| m.get(&job_id))
                        .copied();
                    if held.is_none_or(|l| l.epoch != ep) {
                        return Err(VolumeClientError::StaleLeaseEpoch {
                            inode,
                            expected: held.map(|l| l.epoch),
                            provided: ep,
                        });
                    }
                }
                let node = st
                    .inodes
                    .get_mut(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {inode}")))?;
                node.attr.size = new_size;
                node.attr.mtime_unix_ms = mtime_unix_ms;
                node.extents.retain(|&off, ext| {
                    if off >= new_size {
                        return false;
                    }
                    if off + ext.len > new_size {
                        let keep = new_size - off;
                        ext.len = keep;
                        ext.version = ext.version.saturating_add(1);
                        if let rvisor_warden_volume::ExtentBacking::Blob(ref mut slice) =
                            ext.backing
                        {
                            slice.len = keep as u32;
                        }
                    }
                    true
                });
                Ok(VolumeResponse::Attr {
                    attr: node.attr.clone(),
                })
            }

            VolumeRequest::AcquireLease { inode, mode } => {
                let (size, extents): (u64, Vec<Extent>) = {
                    let node = st
                        .inodes
                        .get(&inode)
                        .ok_or_else(|| VolumeClientError::NotFound(format!("inode {inode}")))?;
                    (node.attr.size, node.extents.values().cloned().collect())
                };
                let holders = st.file_leases.entry(inode).or_default();
                let other_exclusive = holders
                    .iter()
                    .find(|(j, l)| **j != job_id && l.mode == LeaseMode::Exclusive)
                    .map(|(j, l)| (*j, l.epoch));
                if let Some((holder_job_id, holder_epoch)) = other_exclusive {
                    if enforce_recalls {
                        let volume_id = st.volume_id;
                        let notices = st.pending_recalls.entry(holder_job_id).or_default();
                        let already_queued = notices.iter().any(|n| {
                            matches!(
                                n,
                                RecallNotice::FileRecall {
                                    inode: i,
                                    epoch: e,
                                    ..
                                } if *i == inode && *e == holder_epoch
                            )
                        });
                        if !already_queued {
                            notices.push(RecallNotice::FileRecall {
                                volume_id,
                                inode,
                                epoch: holder_epoch,
                                reason: RecallReason::WriteConflict,
                            });
                        }
                    }
                    return Ok(VolumeResponse::LeasePendingRecall { holder_job_id });
                }
                let granted_mode =
                    if mode == LeaseMode::Exclusive && holders.keys().any(|&j| j != job_id) {
                        LeaseMode::SharedWrite
                    } else {
                        mode
                    };
                let epoch = st.next_lease_epoch;
                st.next_lease_epoch += 1;
                st.file_leases.entry(inode).or_default().insert(
                    job_id,
                    ServerFileLease {
                        mode: granted_mode,
                        epoch,
                    },
                );
                Ok(VolumeResponse::LeaseGranted {
                    epoch,
                    size,
                    extents,
                    has_more_extents: false,
                })
            }

            VolumeRequest::ReleaseLease { inode, epoch } => {
                if let Some(holders) = st.file_leases.get_mut(&inode)
                    && holders.get(&job_id).is_some_and(|l| l.epoch == epoch)
                {
                    holders.remove(&job_id);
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
                self.publish_calls.fetch_add(1, Ordering::AcqRel);
                let held = st
                    .file_leases
                    .get(&inode)
                    .and_then(|m| m.get(&job_id))
                    .copied();
                if held.is_none_or(|l| l.epoch != lease_epoch) {
                    return Err(VolumeClientError::StaleLeaseEpoch {
                        inode,
                        expected: held.map(|l| l.epoch),
                        provided: lease_epoch,
                    });
                }
                let node = st
                    .inodes
                    .get_mut(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {inode}")))?;
                if let Some(expected) = expected_base_versions {
                    for (off, exp_ver) in expected {
                        let actual = MockVolumeState::extent_version_at(&node.extents, off);
                        if actual != exp_ver {
                            return Err(VolumeClientError::ExtentVersionConflict {
                                inode,
                                file_offset: off,
                                expected: exp_ver,
                                actual,
                            });
                        }
                    }
                }
                let mut new_versions = Vec::with_capacity(deltas.len());
                let mut max_end = node.attr.size;
                for delta in deltas {
                    max_end = max_end.max(delta.file_offset + delta.len);
                    new_versions.push(MockVolumeState::apply_extent_delta(
                        &mut node.extents,
                        delta,
                    ));
                }
                node.attr.size = max_end;
                node.attr.mtime_unix_ms = mtime_unix_ms;
                Ok(VolumeResponse::Publish {
                    new_size: node.attr.size,
                    committed_versions: new_versions,
                })
            }

            VolumeRequest::AcquireDirLease {
                dir_inode,
                reserved_ino_count,
            } => {
                let count = reserved_ino_count.max(1);
                let epoch = st.next_lease_epoch;
                st.next_lease_epoch += 1;
                let ino_start = st.next_inode;
                st.next_inode += u64::from(count);
                st.dir_leases.insert(dir_inode, (job_id, epoch));
                Ok(VolumeResponse::DirLeaseGranted {
                    ownership: Default::default(),
                    epoch,
                    ino_start,
                    ino_count: count,
                })
            }

            VolumeRequest::PublishDirBatch {
                dir_inode,
                epoch,
                ops,
            } => {
                self.publish_dir_batch_calls.fetch_add(1, Ordering::AcqRel);
                let held = st.dir_leases.get(&dir_inode).copied();
                if held != Some((job_id, epoch)) {
                    return Err(VolumeClientError::StaleLeaseEpoch {
                        inode: dir_inode,
                        expected: held.map(|(_, e)| e),
                        provided: epoch,
                    });
                }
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
                            let mut max_end = size;
                            let mut ext_map = BTreeMap::new();
                            for delta in extents {
                                max_end = max_end.max(delta.file_offset + delta.len);
                                MockVolumeState::apply_extent_delta(&mut ext_map, delta);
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
                                },
                            );
                            if let Some(p) = st.inodes.get_mut(&parent) {
                                p.children.insert(name, inode);
                            }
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
                                },
                            );
                            if let Some(p) = st.inodes.get_mut(&parent) {
                                p.children.insert(name, inode);
                                if target.is_none() {
                                    p.attr.nlink += 1;
                                }
                            }
                            applied += 1;
                        }
                        DirBatchOp::Unlink {
                            parent,
                            name,
                            is_dir,
                        } => {
                            let child = st
                                .inodes
                                .get_mut(&parent)
                                .and_then(|p| p.children.remove(&name));
                            if let Some(cid) = child {
                                st.inodes.remove(&cid);
                                if is_dir && let Some(p) = st.inodes.get_mut(&parent) {
                                    p.attr.nlink = p.attr.nlink.saturating_sub(1);
                                }
                            }
                            applied += 1;
                        }
                        DirBatchOp::Setattr { .. } => {
                            applied += 1;
                        }
                    }
                }
                Ok(VolumeResponse::PublishDirBatch { applied })
            }

            VolumeRequest::ReleaseDirLease { dir_inode, epoch } => {
                if st.dir_leases.get(&dir_inode) == Some(&(job_id, epoch)) {
                    st.dir_leases.remove(&dir_inode);
                }
                Ok(VolumeResponse::Unit)
            }

            VolumeRequest::PollRecalls { .. } => {
                let notices = st.pending_recalls.remove(&job_id).unwrap_or_default();
                Ok(VolumeResponse::Recalls { notices })
            }

            other => Err(VolumeClientError::InvalidArgument(format!(
                "unsupported mock request: {other:?}"
            ))),
        }
    }
}

pub(crate) struct MockTransport {
    pub(crate) server: Arc<SharedMockVolumeServer>,
}

impl VolumeTransport for MockTransport {
    fn send_request(
        &self,
        envelope: VolumeRequestEnvelope,
    ) -> Result<VolumeResponse, VolumeClientError> {
        self.server.handle(envelope)
    }

    fn drain_recalls(&self) -> Result<Vec<RecallNotice>, VolumeClientError> {
        Ok(Vec::new())
    }
}

// ---------------------------------------------------------------------------
// Sandbox VFS test harness
// ---------------------------------------------------------------------------

pub(crate) struct SandboxVfs {
    pub(crate) domain: Arc<QuiescenceDomain>,
    pub(crate) vfs: Arc<Vfs>,
    pub(crate) _root_mem: MemFs,
    pub(crate) thread: RegisteredThread,
    pub(crate) ctx: Handle<FsContext>,
    pub(crate) fds: Arc<FdTable>,
}

impl SandboxVfs {
    pub(crate) fn new() -> Self {
        ensure_test_host();
        let domain = QuiescenceDomain::new();
        let thread = domain.register();
        let vfs = Vfs::new(Arc::clone(&domain)).unwrap();
        let root_mem =
            MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
        vfs.mount_root(&thread, root_mem.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
        let fds = FdTable::with_default_limit();
        Self {
            domain,
            vfs,
            _root_mem: root_mem,
            thread,
            ctx,
            fds,
        }
    }

    pub(crate) fn mount_volume(
        &self,
        mount_path: &[u8],
        server: &Arc<SharedMockVolumeServer>,
        blobs: &Arc<MockBlobStore>,
        volume_id: VolumeId,
        job_id: JobId,
    ) -> VolumeFsHandle {
        self.vfs
            .mkdir(&self.thread, self.ctx, mount_path, 0o755)
            .unwrap();
        let mount = SharedVolumeMount::mount(
            MountConfig::new(volume_id, job_id, PlacementEpoch(1)),
            MockTransport {
                server: Arc::clone(server),
            },
            Arc::clone(blobs),
            Arc::clone(blobs),
        )
        .unwrap();
        VolumeFs::mount_at(
            &self.vfs,
            &self.thread,
            self.ctx,
            mount_path,
            mount,
            MountFlags::EMPTY,
        )
        .unwrap()
    }

    pub(crate) fn read_all(&self, fd: u32) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = [0u8; 256];
        loop {
            let n = self
                .vfs
                .read(&self.thread, &self.fds, fd, &mut buf)
                .unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        out
    }

    pub(crate) fn list_names(&self, path: &[u8]) -> Vec<String> {
        let fd = self
            .vfs
            .open(
                &self.thread,
                self.ctx,
                &self.fds,
                path,
                OpenFlags::RDONLY | OpenFlags::DIRECTORY,
                0,
            )
            .unwrap();
        let entries = self.vfs.readdir(&self.thread, &self.fds, fd, 128).unwrap();
        self.vfs.close(&self.thread, &self.fds, fd).unwrap();
        let mut names: Vec<String> = entries
            .into_iter()
            .map(|e| String::from_utf8(e.name).unwrap())
            .collect();
        names.sort();
        names
    }
}

// ---------------------------------------------------------------------------
// Lock-free assertion + RPC recording + fault-injecting transport wrapper
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum RpcTag {
    OpenSession,
    Create,
    Mkdir,
    Symlink,
    Unlink,
    Rename,
    Setattr,
    Truncate,
    AcquireLease,
    ReleaseLease,
    Publish,
    PublishDirBatch,
    PollRecalls,
    Other,
}

pub(crate) fn classify_request(req: &VolumeRequest) -> RpcTag {
    match req {
        VolumeRequest::OpenSession { .. } => RpcTag::OpenSession,
        VolumeRequest::Create { .. } => RpcTag::Create,
        VolumeRequest::Mkdir { .. } => RpcTag::Mkdir,
        VolumeRequest::Symlink { .. } => RpcTag::Symlink,
        VolumeRequest::Unlink { .. } => RpcTag::Unlink,
        VolumeRequest::Rename { .. } => RpcTag::Rename,
        VolumeRequest::Setattr { .. } => RpcTag::Setattr,
        VolumeRequest::Truncate { .. } => RpcTag::Truncate,
        VolumeRequest::AcquireLease { .. } => RpcTag::AcquireLease,
        VolumeRequest::ReleaseLease { .. } => RpcTag::ReleaseLease,
        VolumeRequest::Publish { .. } => RpcTag::Publish,
        VolumeRequest::PublishDirBatch { .. } => RpcTag::PublishDirBatch,
        VolumeRequest::PollRecalls { .. } => RpcTag::PollRecalls,
        _ => RpcTag::Other,
    }
}

pub(crate) type RequestHook =
    Arc<dyn Fn(&VolumeRequest) -> Option<Result<VolumeResponse, VolumeClientError>> + Send + Sync>;

pub(crate) struct CheckedTransport {
    pub(crate) server: Arc<SharedMockVolumeServer>,
    pub(crate) rpcs: Mutex<Vec<RpcTag>>,
    pub(crate) published_inodes: Mutex<Vec<InodeId>>,
    pub(crate) next_fault: Mutex<Option<(RpcTag, VolumeClientError)>>,
    pub(crate) unreachable: AtomicBool,
    pub(crate) next_open_session_revoked: Mutex<Vec<HeldLease>>,
    pub(crate) hook: Mutex<Option<RequestHook>>,
}

impl CheckedTransport {
    pub(crate) fn new(server: Arc<SharedMockVolumeServer>) -> Arc<Self> {
        Arc::new(Self {
            server,
            rpcs: Mutex::new(Vec::new()),
            published_inodes: Mutex::new(Vec::new()),
            next_fault: Mutex::new(None),
            unreachable: AtomicBool::new(false),
            next_open_session_revoked: Mutex::new(Vec::new()),
            hook: Mutex::new(None),
        })
    }

    pub(crate) fn inject_fault(&self, tag: RpcTag, err: VolumeClientError) {
        *self.next_fault.lock().unwrap() = Some((tag, err));
    }

    pub(crate) fn set_unreachable(&self, unreachable: bool) {
        self.unreachable.store(unreachable, Ordering::Release);
    }

    pub(crate) fn set_next_open_session_revoked(&self, revoked: Vec<HeldLease>) {
        *self.next_open_session_revoked.lock().unwrap() = revoked;
    }

    pub(crate) fn set_hook(&self, hook: Option<RequestHook>) {
        *self.hook.lock().unwrap() = hook;
    }

    pub(crate) fn take_rpcs(&self) -> Vec<RpcTag> {
        core::mem::take(&mut *self.rpcs.lock().unwrap())
    }

    pub(crate) fn take_published_inodes(&self) -> Vec<InodeId> {
        core::mem::take(&mut *self.published_inodes.lock().unwrap())
    }
}

pub(crate) struct SharedCheckedTransport(pub(crate) Arc<CheckedTransport>);

impl VolumeTransport for SharedCheckedTransport {
    fn send_request(
        &self,
        envelope: VolumeRequestEnvelope,
    ) -> Result<VolumeResponse, VolumeClientError> {
        assert_eq!(
            held_lock_count(),
            0,
            "VolumeFs must never hold VFS/table locks across volume RPC {:?}",
            classify_request(&envelope.request)
        );
        let tag = classify_request(&envelope.request);
        self.0.rpcs.lock().unwrap().push(tag);
        if let VolumeRequest::Publish { inode, .. } = &envelope.request {
            self.0.published_inodes.lock().unwrap().push(*inode);
        }
        let hook = self.0.hook.lock().unwrap().clone();
        if let Some(hook) = hook
            && let Some(res) = hook(&envelope.request)
        {
            return res;
        }
        if self.0.unreachable.load(Ordering::Acquire) {
            return Err(VolumeClientError::Disconnected(
                "service unreachable".into(),
            ));
        }
        {
            let mut fault = self.0.next_fault.lock().unwrap();
            if fault
                .as_ref()
                .is_some_and(|(fault_tag, _)| *fault_tag == tag)
            {
                let (_, err) = fault.take().unwrap();
                return Err(err);
            }
        }
        let mut resp = self.0.server.handle(envelope)?;
        if tag == RpcTag::OpenSession
            && let VolumeResponse::SessionOpened {
                ref mut revoked_leases,
                ..
            } = resp
        {
            let injected = core::mem::take(&mut *self.0.next_open_session_revoked.lock().unwrap());
            if !injected.is_empty() {
                *revoked_leases = injected;
            }
        }
        Ok(resp)
    }

    fn drain_recalls(&self) -> Result<Vec<RecallNotice>, VolumeClientError> {
        assert_eq!(
            held_lock_count(),
            0,
            "VolumeFs must never hold VFS/table locks during drain_recalls"
        );
        Ok(Vec::new())
    }
}

pub(crate) fn mount_checked_volume(
    sb: &SandboxVfs,
    mount_path: &[u8],
    transport: Arc<CheckedTransport>,
    blobs: &Arc<MockBlobStore>,
    volume_id: VolumeId,
    job_id: JobId,
    acquire_root_dir_lease: bool,
) -> VolumeFsHandle {
    sb.vfs.mkdir(&sb.thread, sb.ctx, mount_path, 0o755).unwrap();
    let mount = SharedVolumeMount::mount(
        MountConfig::new(volume_id, job_id, PlacementEpoch(1)),
        SharedCheckedTransport(transport),
        Arc::clone(blobs),
        Arc::clone(blobs),
    )
    .unwrap();
    if acquire_root_dir_lease {
        mount.acquire_dir_lease(ROOT_INODE).unwrap();
    }
    VolumeFs::mount_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        mount_path,
        mount,
        MountFlags::EMPTY,
    )
    .unwrap()
}

pub(crate) const TEST_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

pub(crate) struct BoundedLatch {
    pub(crate) state: Mutex<bool>,
    pub(crate) cv: std::sync::Condvar,
}

impl BoundedLatch {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(false),
            cv: std::sync::Condvar::new(),
        })
    }

    pub(crate) fn signal(&self) {
        let mut ready = self.state.lock().unwrap_or_else(|e| e.into_inner());
        *ready = true;
        self.cv.notify_all();
    }

    pub(crate) fn wait(&self, what: &str) {
        let deadline = std::time::Instant::now() + TEST_WAIT_TIMEOUT;
        let mut ready = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !*ready {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                panic!("timed out after {TEST_WAIT_TIMEOUT:?} waiting for {what}");
            }
            let (guard, res) = self
                .cv
                .wait_timeout(ready, remaining)
                .unwrap_or_else(|e| e.into_inner());
            ready = guard;
            if res.timed_out() && !*ready {
                panic!("timed out after {TEST_WAIT_TIMEOUT:?} waiting for {what}");
            }
        }
    }
}

pub(crate) struct BoundedBarrier {
    pub(crate) target: usize,
    pub(crate) state: Mutex<(usize, bool)>,
    pub(crate) cv: std::sync::Condvar,
}

impl BoundedBarrier {
    pub(crate) fn new(target: usize) -> Arc<Self> {
        Arc::new(Self {
            target,
            state: Mutex::new((0, false)),
            cv: std::sync::Condvar::new(),
        })
    }

    pub(crate) fn abort(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.1 = true;
        self.cv.notify_all();
    }

    pub(crate) fn wait(&self, what: &str) {
        let deadline = std::time::Instant::now() + TEST_WAIT_TIMEOUT;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.0 += 1;
        if st.0 >= self.target {
            self.cv.notify_all();
            return;
        }
        while st.0 < self.target && !st.1 {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                panic!(
                    "timed out after {TEST_WAIT_TIMEOUT:?} waiting for {what} ({}/{} arrived)",
                    st.0, self.target
                );
            }
            let (guard, res) = self
                .cv
                .wait_timeout(st, remaining)
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
            if res.timed_out() && st.0 < self.target && !st.1 {
                panic!(
                    "timed out after {TEST_WAIT_TIMEOUT:?} waiting for {what} ({}/{} arrived)",
                    st.0, self.target
                );
            }
        }
        if st.1 && st.0 < self.target {
            panic!(
                "aborted while waiting for {what} ({}/{} arrived)",
                st.0, self.target
            );
        }
    }
}

pub(crate) struct BoundedSlot<T> {
    pub(crate) state: Mutex<(Option<T>, bool)>,
    pub(crate) cv: std::sync::Condvar,
}

impl<T: Copy> BoundedSlot<T> {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new((None, false)),
            cv: std::sync::Condvar::new(),
        })
    }

    pub(crate) fn set(&self, val: T) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.0 = Some(val);
        self.cv.notify_all();
    }

    pub(crate) fn abort(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.1 = true;
        self.cv.notify_all();
    }

    pub(crate) fn wait(&self, what: &str) -> T {
        let deadline = std::time::Instant::now() + TEST_WAIT_TIMEOUT;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while st.0.is_none() && !st.1 {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                panic!("timed out after {TEST_WAIT_TIMEOUT:?} waiting for {what}");
            }
            let (guard, res) = self
                .cv
                .wait_timeout(st, remaining)
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
            if res.timed_out() && st.0.is_none() && !st.1 {
                panic!("timed out after {TEST_WAIT_TIMEOUT:?} waiting for {what}");
            }
        }
        st.0.unwrap_or_else(|| panic!("aborted while waiting for {what}"))
    }
}

pub(crate) struct ReleaseOnDrop<F: FnOnce()> {
    pub(crate) f: Option<F>,
}

impl<F: FnOnce()> ReleaseOnDrop<F> {
    pub(crate) fn new(f: F) -> Self {
        Self { f: Some(f) }
    }

    pub(crate) fn fire(&mut self) {
        if let Some(f) = self.f.take() {
            f();
        }
    }

    pub(crate) fn disarm(&mut self) {
        self.f = None;
    }
}

impl<F: FnOnce()> Drop for ReleaseOnDrop<F> {
    fn drop(&mut self) {
        self.fire();
    }
}

// ---------------------------------------------------------------------------
// Issue #1790: VolumeFs truncate-only and write+truncate sequences under dir lease vs non-dir-lease
// ---------------------------------------------------------------------------

pub(crate) fn vfs_verify_second_mount(
    sb_b: &SandboxVfs,
    path: &[u8],
    expected: &[u8],
    context: &str,
) {
    let st = sb_b
        .vfs
        .stat(&sb_b.thread, sb_b.ctx, path)
        .unwrap_or_else(|e| panic!("{context}: sb_b stat failed: {e:?}"));
    assert_eq!(
        st.size,
        expected.len() as u64,
        "{context}: sb_b stat saw wrong size"
    );
    let fd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            path,
            OpenFlags::RDONLY,
            0,
        )
        .unwrap_or_else(|e| panic!("{context}: sb_b open failed: {e:?}"));
    let fstat = sb_b.vfs.fstat(&sb_b.thread, &sb_b.fds, fd).unwrap();
    assert_eq!(
        fstat.size,
        expected.len() as u64,
        "{context}: sb_b fstat saw wrong size"
    );
    let data = sb_b.read_all(fd);
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, fd).unwrap();
    assert_eq!(
        data,
        expected,
        "{context}: sb_b read wrong bytes (len {} vs expected {})",
        data.len(),
        expected.len()
    );
}

pub(crate) type SharedMockMount =
    SharedVolumeMount<MockTransport, Arc<MockBlobStore>, Arc<MockBlobStore>>;

pub(crate) fn vfs_mount_shared_with_handle(
    sb: &SandboxVfs,
    mount_path: &[u8],
    server: &Arc<SharedMockVolumeServer>,
    blobs: &Arc<MockBlobStore>,
    volume_id: VolumeId,
    job_id: JobId,
) -> (Arc<SharedMockMount>, VolumeFsHandle) {
    sb.vfs.mkdir(&sb.thread, sb.ctx, mount_path, 0o755).unwrap();
    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(volume_id, job_id, PlacementEpoch(1)),
            MockTransport {
                server: Arc::clone(server),
            },
            Arc::clone(blobs),
            Arc::clone(blobs),
        )
        .unwrap(),
    );
    let handle = VolumeFs::mount_shared_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        mount_path,
        Arc::clone(&mount),
        MountFlags::EMPTY,
        VolumeFsConfig::compact(),
        VolumeFsRegistry::global(),
    )
    .unwrap();
    (mount, handle)
}

pub(crate) struct RecallPollerGuard {
    pub(crate) stop: Arc<AtomicBool>,
    pub(crate) handle: Option<std::thread::JoinHandle<()>>,
}

impl RecallPollerGuard {
    pub(crate) fn spawn(
        vol_fs: Arc<VolumeFs>,
        initial_delay: Duration,
        interval: Duration,
        handled_count: Arc<AtomicUsize>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            if !initial_delay.is_zero() {
                std::thread::sleep(initial_delay);
            }
            while !stop_bg.load(Ordering::Acquire) {
                if let Ok(outcomes) = vol_fs.poll_and_handle_recalls(true)
                    && !outcomes.is_empty()
                {
                    handled_count.fetch_add(outcomes.len(), Ordering::AcqRel);
                }
                std::thread::sleep(interval);
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for RecallPollerGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}
