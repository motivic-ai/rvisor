#![forbid(unsafe_code)]

//! Integration tests for [`VolumeFs`] — mounting [`SharedVolumeMount`] inside
//! [`rvisor_kernel_fs::Vfs`] and exercising guest VFS syscalls end-to-end.

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
use rvisor_kernel_fs::{
    FdTable, MemFs, MountFlags, OpenFlags, RENAME_EXCHANGE, RENAME_NOREPLACE, S_IFDIR, S_IFIFO,
    S_IFLNK, S_IFMT, S_IFREG, SeekFrom, UtimeSpec, Vfs,
};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread, held_lock_count};
use rvisor_protocol::{
    BlobClass, BlobId, BlobTag, HashAlgorithm, JobId, LeaderTerm, PlacementEpoch,
};
use rvisor_warden_volume::{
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
struct AlignedPage([u8; 4096]);

struct TestHost {
    next_id: AtomicU64,
    monotonic_ns: AtomicU64,
    regions: Mutex<HashMap<RegionId, Box<[AlignedPage]>>>,
}

impl TestHost {
    fn new() -> Self {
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

fn ensure_test_host() {
    static HOST: OnceLock<TestHost> = OnceLock::new();
    let h = HOST.get_or_init(TestHost::new);
    let _ = init_host(h);
}

// ---------------------------------------------------------------------------
// In-process shared mock blob store + mock volume metadata service
// ---------------------------------------------------------------------------

#[derive(Default)]
struct MockBlobStore {
    blobs: Mutex<HashMap<BlobId, Vec<u8>>>,
    next_id: AtomicUsize,
    sync_durable_calls: AtomicUsize,
    fail_uploads: AtomicBool,
    upload_attempts: AtomicUsize,
}

impl MockBlobStore {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn sync_durable_count(&self) -> usize {
        self.sync_durable_calls.load(Ordering::Acquire)
    }

    fn set_fail_uploads(&self, fail: bool) {
        self.fail_uploads.store(fail, Ordering::Release);
    }

    fn take_upload_attempts(&self) -> usize {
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
struct ServerInode {
    attr: InodeAttr,
    extents: BTreeMap<u64, Extent>,
    children: BTreeMap<String, InodeId>,
}

#[derive(Copy, Clone, Debug)]
struct ServerFileLease {
    mode: LeaseMode,
    epoch: LeaseEpoch,
}

struct MockVolumeState {
    volume_id: VolumeId,
    next_session_id: SessionId,
    next_inode: InodeId,
    next_lease_epoch: LeaseEpoch,
    clock_ms: u64,
    sessions: HashMap<SessionId, JobId>,
    inodes: HashMap<InodeId, ServerInode>,
    file_leases: HashMap<InodeId, HashMap<JobId, ServerFileLease>>,
    dir_leases: HashMap<InodeId, (JobId, DirLeaseEpoch)>,
    pending_recalls: HashMap<JobId, Vec<RecallNotice>>,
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

    fn next_time_ms(&mut self) -> u64 {
        self.clock_ms += 1;
        self.clock_ms
    }

    fn extent_version_at(extents: &BTreeMap<u64, Extent>, offset: u64) -> u64 {
        extents
            .range(..=offset)
            .next_back()
            .filter(|(_, e)| offset < e.file_offset + e.len)
            .map(|(_, e)| e.version)
            .unwrap_or(0)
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
}

struct SharedMockVolumeServer {
    state: Mutex<MockVolumeState>,
    publish_calls: AtomicUsize,
    publish_dir_batch_calls: AtomicUsize,
    enforce_recalls: AtomicBool,
}

impl SharedMockVolumeServer {
    fn new(volume_id: VolumeId) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(MockVolumeState::new(volume_id)),
            publish_calls: AtomicUsize::new(0),
            publish_dir_batch_calls: AtomicUsize::new(0),
            enforce_recalls: AtomicBool::new(false),
        })
    }

    fn enable_recall_enforcement(&self) {
        self.enforce_recalls.store(true, Ordering::Release);
    }

    fn check_dir_lease_conflict(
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

    fn check_file_lease_conflict(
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

    fn publish_count(&self) -> usize {
        self.publish_calls.load(Ordering::Acquire)
    }

    fn publish_dir_batch_count(&self) -> usize {
        self.publish_dir_batch_calls.load(Ordering::Acquire)
    }

    fn enqueue_dir_recall(&self, target_job: JobId, dir_inode: InodeId, epoch: DirLeaseEpoch) {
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

    fn revoke_dir_lease(&self, dir_inode: InodeId) {
        self.state.lock().unwrap().dir_leases.remove(&dir_inode);
    }

    fn handle(&self, env: VolumeRequestEnvelope) -> Result<VolumeResponse, VolumeClientError> {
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

struct MockTransport {
    server: Arc<SharedMockVolumeServer>,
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

struct SandboxVfs {
    domain: Arc<QuiescenceDomain>,
    vfs: Arc<Vfs>,
    _root_mem: MemFs,
    thread: RegisteredThread,
    ctx: Handle<FsContext>,
    fds: Arc<FdTable>,
}

impl SandboxVfs {
    fn new() -> Self {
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

    fn mount_volume(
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

    fn read_all(&self, fd: u32) -> Vec<u8> {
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

    fn list_names(&self, path: &[u8]) -> Vec<String> {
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
// Test 1: Single-sandbox full VFS lifecycle on mounted VolumeFs
// ---------------------------------------------------------------------------

#[test]
fn single_sandbox_full_vfs_lifecycle() {
    let server = SharedMockVolumeServer::new(101);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let handle = sb.mount_volume(b"/vol", &server, &blobs, 101, JobId::new(1, 1));

    // Verify VOLUME_FILE_KIND constant is non-colliding.
    assert_eq!(
        VOLUME_FILE_KIND.raw(),
        rvisor_kernel_fs::FileKind::CUSTOM_BASE + 20
    );

    // open(O_CREAT | O_RDWR) + write + pwrite + lseek + read + pread + fstat + stat
    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/alpha.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    assert_eq!(
        sb.vfs
            .write(&sb.thread, &sb.fds, fd, b"hello world")
            .unwrap(),
        11
    );
    assert_eq!(
        sb.vfs
            .pwrite(&sb.thread, &sb.fds, fd, 6, b"rvisor")
            .unwrap(),
        6
    );

    // lseek to Start(0) and read
    assert_eq!(
        sb.vfs
            .lseek(&sb.thread, &sb.fds, fd, SeekFrom::Start(0))
            .unwrap(),
        0
    );
    assert_eq!(sb.read_all(fd), b"hello rvisor");

    // pread does not disturb current offset (which is at EOF = 12)
    let mut pread_buf = [0u8; 6];
    assert_eq!(
        sb.vfs
            .pread(&sb.thread, &sb.fds, fd, 6, &mut pread_buf)
            .unwrap(),
        6
    );
    assert_eq!(&pread_buf, b"rvisor");
    assert_eq!(
        sb.vfs
            .lseek(&sb.thread, &sb.fds, fd, SeekFrom::Current(0))
            .unwrap(),
        12
    );
    assert_eq!(
        sb.vfs
            .lseek(&sb.thread, &sb.fds, fd, SeekFrom::End(-6))
            .unwrap(),
        6
    );

    // fstat & stat report live size, mode, and matching inode numbers for locally-created files
    let fst = sb.vfs.fstat(&sb.thread, &sb.fds, fd).unwrap();
    assert_eq!(fst.size, 12);
    assert_eq!(fst.mode & S_IFMT, S_IFREG);
    let st = sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/alpha.txt").unwrap();
    assert_eq!(st.size, 12);
    assert_eq!(
        st.ino, fst.ino,
        "stat(path).ino must match fstat(fd).ino for locally-created files"
    );

    // ftruncate shrinks file to 5 bytes
    sb.vfs.ftruncate(&sb.thread, &sb.fds, fd, 5).unwrap();
    assert_eq!(sb.vfs.fstat(&sb.thread, &sb.fds, fd).unwrap().size, 5);

    // close publishes close-to-open state
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();

    // Reopen read-only and verify truncated content persisted
    let rfd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/alpha.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb.read_all(rfd), b"hello");
    sb.vfs.close(&sb.thread, &sb.fds, rfd).unwrap();

    // chmod / chown / utimens propagate to volume
    sb.vfs
        .chmod(&sb.thread, sb.ctx, b"/vol/alpha.txt", 0o600)
        .unwrap();
    sb.vfs
        .chown(
            &sb.thread,
            sb.ctx,
            b"/vol/alpha.txt",
            Some(1000),
            Some(1000),
            true,
        )
        .unwrap();
    sb.vfs
        .utimens(
            &sb.thread,
            sb.ctx,
            b"/vol/alpha.txt",
            UtimeSpec::Set(2_000_000_000),
            UtimeSpec::Set(3_000_000_000),
            true,
        )
        .unwrap();
    let st2 = sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/alpha.txt").unwrap();
    assert_eq!(st2.mode & 0o777, 0o600);
    assert_eq!(st2.uid, 1000);
    assert_eq!(st2.gid, 1000);
    assert_eq!(st2.mtime_ns, 3_000_000_000);

    // mkdir + readdir + rename + symlink/readlink + unlink + rmdir
    sb.vfs
        .mkdir(&sb.thread, sb.ctx, b"/vol/sub", 0o755)
        .unwrap();
    let st_dir = sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/sub").unwrap();
    assert_eq!(st_dir.mode & S_IFMT, S_IFDIR);

    sb.vfs
        .rename(
            &sb.thread,
            sb.ctx,
            b"/vol/alpha.txt",
            b"/vol/sub/beta.txt",
            0,
        )
        .unwrap();
    assert_eq!(
        sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/alpha.txt"),
        Err(Errno::ENOENT)
    );
    assert_eq!(
        sb.vfs
            .stat(&sb.thread, sb.ctx, b"/vol/sub/beta.txt")
            .unwrap()
            .size,
        5
    );

    // Symlink & readlink
    sb.vfs
        .symlink(&sb.thread, sb.ctx, b"beta.txt", b"/vol/sub/link_beta")
        .unwrap();
    assert_eq!(
        sb.vfs
            .readlink(&sb.thread, sb.ctx, b"/vol/sub/link_beta")
            .unwrap(),
        b"beta.txt"
    );
    let lst = sb
        .vfs
        .lstat(&sb.thread, sb.ctx, b"/vol/sub/link_beta")
        .unwrap();
    assert_eq!(lst.mode & S_IFMT, S_IFLNK);

    assert_eq!(
        sb.list_names(b"/vol/sub"),
        vec![".", "..", "beta.txt", "link_beta"]
    );

    // Unlink symlink + regular file, then rmdir
    sb.vfs
        .unlink(&sb.thread, sb.ctx, b"/vol/sub/link_beta")
        .unwrap();
    sb.vfs
        .unlink(&sb.thread, sb.ctx, b"/vol/sub/beta.txt")
        .unwrap();
    sb.vfs.rmdir(&sb.thread, sb.ctx, b"/vol/sub").unwrap();
    assert_eq!(
        sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/sub"),
        Err(Errno::ENOENT)
    );

    // Snapshot export & clean unmount
    let snap = handle.export_mount_state();
    assert_eq!(snap.volume_id, 101);
    assert!(handle.take_last_error().is_none());
    handle.unmount(&sb.vfs, &sb.thread, sb.ctx).unwrap();
}

// ---------------------------------------------------------------------------
// Test 2: Two-sandbox close-to-open visibility across independent Vfs instances
// ---------------------------------------------------------------------------

#[test]
fn two_sandbox_close_to_open_visibility() {
    let server = SharedMockVolumeServer::new(202);
    let blobs = MockBlobStore::new();

    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let _ha = sb_a.mount_volume(b"/shared", &server, &blobs, 202, JobId::new(1, 10));
    let _hb = sb_b.mount_volume(b"/shared", &server, &blobs, 202, JobId::new(1, 20));

    // Sandbox A creates /shared/hello.txt, writes, and closes (publishes!)
    let fd_a = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/shared/hello.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd_a, b"from-sandbox-a")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_a).unwrap();

    // Sandbox B opens /shared/hello.txt, reads, verifies fstat, overwrites + truncates, closes
    let fd_b = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/shared/hello.txt",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    assert_eq!(
        sb_b.vfs.fstat(&sb_b.thread, &sb_b.fds, fd_b).unwrap().size,
        14
    );
    assert_eq!(sb_b.read_all(fd_b), b"from-sandbox-a");

    sb_b.vfs
        .lseek(&sb_b.thread, &sb_b.fds, fd_b, SeekFrom::Start(0))
        .unwrap();
    sb_b.vfs
        .write(&sb_b.thread, &sb_b.fds, fd_b, b"from-b!")
        .unwrap();
    sb_b.vfs
        .ftruncate(&sb_b.thread, &sb_b.fds, fd_b, 7)
        .unwrap();
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, fd_b).unwrap();

    // Sandbox A reopens /shared/hello.txt and observes Sandbox B's updated bytes & size!
    let st_a = sb_a
        .vfs
        .stat(&sb_a.thread, sb_a.ctx, b"/shared/hello.txt")
        .unwrap();
    assert_eq!(st_a.size, 7);
    let fd_a2 = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/shared/hello.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_a.read_all(fd_a2), b"from-b!");
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_a2).unwrap();

    // Sandbox A creates /shared/sub/nested.dat; Sandbox B observes via readdir & open
    sb_a.vfs
        .mkdir(&sb_a.thread, sb_a.ctx, b"/shared/sub", 0o755)
        .unwrap();
    let fd_nested = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/shared/sub/nested.dat",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd_nested, b"nested-payload")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_nested).unwrap();

    assert_eq!(
        sb_b.list_names(b"/shared/sub"),
        vec![".", "..", "nested.dat"]
    );
    let fd_b_nested = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/shared/sub/nested.dat",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(fd_b_nested), b"nested-payload");
    sb_b.vfs
        .close(&sb_b.thread, &sb_b.fds, fd_b_nested)
        .unwrap();

    // Sandbox A renames nested.dat -> moved.dat, then unlinks moved.dat; Sandbox B sees ENOENT!
    sb_a.vfs
        .rename(
            &sb_a.thread,
            sb_a.ctx,
            b"/shared/sub/nested.dat",
            b"/shared/sub/moved.dat",
            0,
        )
        .unwrap();
    assert_eq!(
        sb_b.vfs.open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/shared/sub/nested.dat",
            OpenFlags::RDONLY,
            0,
        ),
        Err(Errno::ENOENT)
    );
    let fd_b_moved = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/shared/sub/moved.dat",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(fd_b_moved), b"nested-payload");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, fd_b_moved).unwrap();

    sb_a.vfs
        .unlink(&sb_a.thread, sb_a.ctx, b"/shared/sub/moved.dat")
        .unwrap();
    assert_eq!(
        sb_b.vfs.open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/shared/sub/moved.dat",
            OpenFlags::RDONLY,
            0,
        ),
        Err(Errno::ENOENT)
    );
}

// ---------------------------------------------------------------------------
// Test 3: Multiple independent VolumeFs mounts in one Vfs
// ---------------------------------------------------------------------------

#[test]
fn multiple_volume_fs_mounts_in_same_vfs() {
    let server1 = SharedMockVolumeServer::new(301);
    let server2 = SharedMockVolumeServer::new(302);
    let blobs1 = MockBlobStore::new();
    let blobs2 = MockBlobStore::new();

    let sb = SandboxVfs::new();
    let registry = VolumeFsRegistry::new();

    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol1", 0o755).unwrap();
    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol2", 0o755).unwrap();

    let mount1 = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(301, JobId::new(2, 1), PlacementEpoch(1)),
            MockTransport {
                server: Arc::clone(&server1),
            },
            Arc::clone(&blobs1),
            Arc::clone(&blobs1),
        )
        .unwrap(),
    );
    let mount2 = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(302, JobId::new(2, 1), PlacementEpoch(1)),
            MockTransport {
                server: Arc::clone(&server2),
            },
            Arc::clone(&blobs2),
            Arc::clone(&blobs2),
        )
        .unwrap(),
    );

    let _h1 = VolumeFs::mount_shared_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        b"/vol1",
        Arc::clone(&mount1),
        MountFlags::EMPTY,
        VolumeFsConfig::compact(),
        Arc::clone(&registry),
    )
    .unwrap();
    let _h2 = VolumeFs::mount_shared_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        b"/vol2",
        Arc::clone(&mount2),
        MountFlags::EMPTY,
        VolumeFsConfig::compact(),
        Arc::clone(&registry),
    )
    .unwrap();

    // Write distinct files with the same relative path on /vol1 and /vol2
    let fd1 = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol1/data",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    let fd2 = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol2/data",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, fd1, b"volume-one-bytes")
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, fd2, b"volume-two-different-payload")
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd1).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd2).unwrap();

    // Verify complete isolation via VFS and directly via each SharedVolumeMount
    let r1 = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol1/data",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let r2 = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol2/data",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb.read_all(r1), b"volume-one-bytes");
    assert_eq!(sb.read_all(r2), b"volume-two-different-payload");
    assert_eq!(sb.vfs.fstat(&sb.thread, &sb.fds, r1).unwrap().size, 16);
    assert_eq!(sb.vfs.fstat(&sb.thread, &sb.fds, r2).unwrap().size, 28);
    sb.vfs.close(&sb.thread, &sb.fds, r1).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, r2).unwrap();

    assert_eq!(mount1.lookup(ROOT_INODE, "data").unwrap().size, 16);
    assert_eq!(mount2.lookup(ROOT_INODE, "data").unwrap().size, 28);
}

// ---------------------------------------------------------------------------
// Test 4: Error handling, negative cases, O_APPEND, and O_TRUNC
// ---------------------------------------------------------------------------

#[test]
fn error_handling_and_open_flags() {
    let server = SharedMockVolumeServer::new(404);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let _h = sb.mount_volume(b"/vol", &server, &blobs, 404, JobId::new(3, 1));

    // Non-existent file -> ENOENT
    assert_eq!(
        sb.vfs.open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/does-not-exist",
            OpenFlags::RDONLY,
            0,
        ),
        Err(Errno::ENOENT)
    );

    // Create file and test O_APPEND + negative lseek + read-only write -> EBADF
    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/log.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs.write(&sb.thread, &sb.fds, fd, b"first-").unwrap();
    assert_eq!(
        sb.vfs
            .lseek(&sb.thread, &sb.fds, fd, SeekFrom::Current(-100)),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        sb.vfs.lseek(&sb.thread, &sb.fds, fd, SeekFrom::End(-100)),
        Err(Errno::EINVAL)
    );
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();

    // O_APPEND appends at end even after lseek(Start(0))
    let afd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/log.txt",
            OpenFlags::WRONLY | OpenFlags::APPEND,
            0,
        )
        .unwrap();
    sb.vfs
        .lseek(&sb.thread, &sb.fds, afd, SeekFrom::Start(0))
        .unwrap();
    sb.vfs.write(&sb.thread, &sb.fds, afd, b"second").unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, afd).unwrap();

    // Read-only open rejects write with EBADF
    let rfd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/log.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(
        sb.vfs.write(&sb.thread, &sb.fds, rfd, b"nope"),
        Err(Errno::EBADF)
    );
    assert_eq!(sb.read_all(rfd), b"first-second");
    sb.vfs.close(&sb.thread, &sb.fds, rfd).unwrap();

    // O_TRUNC truncates existing file on open
    let tfd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/log.txt",
            OpenFlags::RDWR | OpenFlags::TRUNC,
            0,
        )
        .unwrap();
    assert_eq!(sb.vfs.fstat(&sb.thread, &sb.fds, tfd).unwrap().size, 0);
    sb.vfs.write(&sb.thread, &sb.fds, tfd, b"fresh").unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, tfd).unwrap();

    let rfd2 = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/log.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb.read_all(rfd2), b"fresh");
    sb.vfs.close(&sb.thread, &sb.fds, rfd2).unwrap();

    // rmdir on non-empty volume directory (even created by another sandbox!) -> ENOTEMPTY
    let sb2 = SandboxVfs::new();
    let _h2 = sb2.mount_volume(b"/vol", &server, &blobs, 404, JobId::new(3, 2));
    sb2.vfs
        .mkdir(&sb2.thread, sb2.ctx, b"/vol/nonempty", 0o755)
        .unwrap();
    let f2 = sb2
        .vfs
        .open(
            &sb2.thread,
            sb2.ctx,
            &sb2.fds,
            b"/vol/nonempty/child",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb2.vfs.close(&sb2.thread, &sb2.fds, f2).unwrap();

    assert_eq!(
        sb.vfs.rmdir(&sb.thread, sb.ctx, b"/vol/nonempty"),
        Err(Errno::ENOTEMPTY)
    );
}

// ---------------------------------------------------------------------------
// Test 5: dup()ed FDs — flush publishes without closing OpenHandle until final release
// ---------------------------------------------------------------------------

#[test]
fn duped_fd_flush_and_release_lifecycle() {
    let server = SharedMockVolumeServer::new(505);
    let blobs = MockBlobStore::new();

    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let _ha = sb_a.mount_volume(b"/shared", &server, &blobs, 505, JobId::new(5, 1));
    let _hb = sb_b.mount_volume(b"/shared", &server, &blobs, 505, JobId::new(5, 2));

    let fd1 = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/shared/duped.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    let fd2 = sb_a.vfs.dup(&sb_a.thread, &sb_a.fds, fd1).unwrap();
    assert_ne!(fd1, fd2);

    // Write via fd1, then close fd1: `flush` must publish dirty data without closing the
    // underlying `OpenHandle` since fd2 still references the same open file description.
    assert_eq!(
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, fd1, b"part1-")
            .unwrap(),
        6
    );
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd1).unwrap();

    // Sandbox B can already observe the flushed bytes published when fd1 closed.
    let fd_b1 = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/shared/duped.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(fd_b1), b"part1-");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, fd_b1).unwrap();

    // Continue writing and reading on fd2 (underlying OpenHandle is still live!).
    assert_eq!(
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, fd2, b"part2")
            .unwrap(),
        5
    );
    assert_eq!(
        sb_a.vfs.fstat(&sb_a.thread, &sb_a.fds, fd2).unwrap().size,
        11
    );
    assert_eq!(
        sb_a.vfs
            .lseek(&sb_a.thread, &sb_a.fds, fd2, SeekFrom::Start(0))
            .unwrap(),
        0
    );
    assert_eq!(sb_a.read_all(fd2), b"part1-part2");

    // Closing fd2 triggers final `flush` + `release`, publishing part2 and closing OpenHandle.
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd2).unwrap();

    let fd_b2 = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/shared/duped.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(fd_b2), b"part1-part2");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, fd_b2).unwrap();
}

// ---------------------------------------------------------------------------
// Test 6: Concurrent O_APPEND writers on one VolumeFs mount are atomic
// ---------------------------------------------------------------------------

#[test]
fn concurrent_o_append_writers_are_atomic() {
    const THREADS: usize = 4;
    const RECORDS_PER_THREAD: usize = 25;
    const RECORD_LEN: usize = 16;

    let server = SharedMockVolumeServer::new(606);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let _h = sb.mount_volume(b"/vol", &server, &blobs, 606, JobId::new(6, 1));

    // Create the target log file first.
    let init_fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/append.log",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, init_fd).unwrap();

    let barrier = Arc::new(std::sync::Barrier::new(THREADS));
    let mut handles = Vec::with_capacity(THREADS);
    for tid in 0..THREADS {
        let domain = Arc::clone(&sb.domain);
        let vfs = Arc::clone(&sb.vfs);
        let ctx = sb.ctx;
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let thread = domain.register();
            let fds = FdTable::with_default_limit();
            let fd = vfs
                .open(
                    &thread,
                    ctx,
                    &fds,
                    b"/vol/append.log",
                    OpenFlags::WRONLY | OpenFlags::APPEND,
                    0,
                )
                .unwrap();
            barrier.wait();
            for seq in 0..RECORDS_PER_THREAD {
                let rec = format!("T{tid:02}-SEQ{seq:04}-END\n");
                assert_eq!(rec.len(), RECORD_LEN);
                let n = vfs.write(&thread, &fds, fd, rec.as_bytes()).unwrap();
                assert_eq!(n, RECORD_LEN);
            }
            vfs.close(&thread, &fds, fd).unwrap();
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let expected_total = THREADS * RECORDS_PER_THREAD * RECORD_LEN;
    let rfd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/append.log",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(
        sb.vfs.fstat(&sb.thread, &sb.fds, rfd).unwrap().size as usize,
        expected_total
    );
    let data = sb.read_all(rfd);
    sb.vfs.close(&sb.thread, &sb.fds, rfd).unwrap();

    assert_eq!(data.len(), expected_total);
    let (chunks, remainder) = data.as_chunks::<RECORD_LEN>();
    assert!(remainder.is_empty());
    let mut actual_records: Vec<String> = chunks
        .iter()
        .map(|chunk| String::from_utf8(chunk.to_vec()).unwrap())
        .collect();
    actual_records.sort();

    let mut expected_records = Vec::with_capacity(THREADS * RECORDS_PER_THREAD);
    for tid in 0..THREADS {
        for seq in 0..RECORDS_PER_THREAD {
            expected_records.push(format!("T{tid:02}-SEQ{seq:04}-END\n"));
        }
    }
    expected_records.sort();
    assert_eq!(
        actual_records, expected_records,
        "concurrent O_APPEND must not lose or overwrite any record"
    );
}

// ---------------------------------------------------------------------------
// Test 7: revalidate with an open FD does not clobber re-materialized entry_meta
// ---------------------------------------------------------------------------

#[test]
fn revalidate_with_open_fd_does_not_clobber_rematerialized_entry() {
    let server = SharedMockVolumeServer::new(707);
    let blobs = MockBlobStore::new();

    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let _ha = sb_a.mount_volume(b"/shared", &server, &blobs, 707, JobId::new(7, 1));
    let _hb = sb_b.mount_volume(b"/shared", &server, &blobs, 707, JobId::new(7, 2));

    // Sandbox A creates /shared/f, writes initial bytes, closes, then keeps `fd_old` open.
    let init_fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/shared/f",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, init_fd, b"old-v1-data")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, init_fd).unwrap();

    let fd_old = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/shared/f",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();

    // Case 1: Sandbox B unlinks & recreates /shared/f (new vol_ino) with new content.
    sb_b.vfs
        .unlink(&sb_b.thread, sb_b.ctx, b"/shared/f")
        .unwrap();
    let fd_b = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/shared/f",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_b.vfs
        .write(&sb_b.thread, &sb_b.fds, fd_b, b"new-content-from-b")
        .unwrap();
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, fd_b).unwrap();

    // Sandbox A triggers lookup/revalidate while `fd_old` is still open.
    let st_new = sb_a.vfs.stat(&sb_a.thread, sb_a.ctx, b"/shared/f").unwrap();
    assert_eq!(st_new.size, 18);
    let fd_new = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/shared/f",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_a.read_all(fd_new), b"new-content-from-b");

    // Closing `fd_old` frees the purged old inode; it MUST NOT clobber the new /shared/f.
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_old).unwrap();

    let st_after = sb_a.vfs.stat(&sb_a.thread, sb_a.ctx, b"/shared/f").unwrap();
    assert_eq!(st_after.size, 18);
    assert_eq!(st_after.ino, st_new.ino);

    // Case 2: Sandbox B modifies the SAME vol_ino in place while Sandbox A holds `fd_new`.
    let fd_b2 = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/shared/f",
            OpenFlags::RDWR | OpenFlags::TRUNC,
            0,
        )
        .unwrap();
    sb_b.vfs
        .write(&sb_b.thread, &sb_b.fds, fd_b2, b"in-place-update-v3!!")
        .unwrap();
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, fd_b2).unwrap();

    // Sandbox A revalidates (same `vol_ino`, new VFS `Handle<Inode>`) while `fd_new` is open.
    let st_v3 = sb_a.vfs.stat(&sb_a.thread, sb_a.ctx, b"/shared/f").unwrap();
    assert_eq!(st_v3.size, 20);
    // Close the stale `fd_new` -> must NOT clobber the newly re-materialized inode's entry_meta
    // or backend_to_vol mapping for the same `vol_ino`!
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_new).unwrap();

    let fd_v3 = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/shared/f",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_a.read_all(fd_v3), b"in-place-update-v3!!");
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_v3).unwrap();
}

// ---------------------------------------------------------------------------
// Test 8: Vfs::link is refused with EPERM and leaves the existing inode alone
// ---------------------------------------------------------------------------

#[test]
fn link_is_refused_with_eperm_and_records_nothing() {
    let server = SharedMockVolumeServer::new(808);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let handle = sb.mount_volume(b"/vol", &server, &blobs, 808, JobId::new(8, 1));

    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/orig.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, fd, b"original-payload")
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();

    let listing_before = sb.list_names(b"/vol");
    assert_eq!(listing_before, vec![".", "..", "orig.txt"]);

    // Linking a regular file onto a new name is refused by `!b.allows_hard_links()` -> EPERM;
    // linking onto an existing name hits `exists_in_backing` -> EEXIST.
    assert_eq!(
        sb.vfs
            .link(&sb.thread, sb.ctx, b"/vol/orig.txt", b"/vol/hardlink.txt"),
        Err(Errno::EPERM)
    );
    assert_eq!(
        sb.vfs
            .link(&sb.thread, sb.ctx, b"/vol/orig.txt", b"/vol/orig.txt"),
        Err(Errno::EEXIST)
    );
    assert_eq!(
        sb.vfs
            .lstat(&sb.thread, sb.ctx, b"/vol/hardlink.txt")
            .map(|_| ()),
        Err(Errno::ENOENT)
    );
    assert_eq!(
        sb.vfs
            .stat(&sb.thread, sb.ctx, b"/vol/orig.txt")
            .unwrap()
            .nlink,
        1
    );
    assert_eq!(sb.list_names(b"/vol"), listing_before);

    // Linking a symlink (not a directory -> hits `!b.allows_hard_links()` -> EPERM) and
    // linking a directory (`is_dir(tmode)` check in `Filesystem::link_inode` -> EPERM).
    sb.vfs
        .symlink(&sb.thread, sb.ctx, b"orig.txt", b"/vol/sym")
        .unwrap();
    sb.vfs
        .mkdir(&sb.thread, sb.ctx, b"/vol/sub", 0o755)
        .unwrap();
    let listing_with_sym_and_dir = sb.list_names(b"/vol");
    assert_eq!(
        listing_with_sym_and_dir,
        vec![".", "..", "orig.txt", "sub", "sym"]
    );

    assert_eq!(
        sb.vfs
            .link(&sb.thread, sb.ctx, b"/vol/sym", b"/vol/sym_link"),
        Err(Errno::EPERM)
    );
    assert_eq!(
        sb.vfs
            .lstat(&sb.thread, sb.ctx, b"/vol/sym_link")
            .map(|_| ()),
        Err(Errno::ENOENT)
    );
    assert_eq!(
        sb.vfs
            .link(&sb.thread, sb.ctx, b"/vol/sub", b"/vol/sub_link"),
        Err(Errno::EPERM)
    );
    assert_eq!(
        sb.vfs
            .lstat(&sb.thread, sb.ctx, b"/vol/sub_link")
            .map(|_| ()),
        Err(Errno::ENOENT)
    );

    // Cross-filesystem links with the root MemFs mounted at `/` fail with EXDEV in both
    // directions (`Vfs::link_at` checks `target.mount != rp.parent.mount` before `link_inode`).
    let outside_fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/outside.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, outside_fd).unwrap();

    assert_eq!(
        sb.vfs
            .link(&sb.thread, sb.ctx, b"/vol/orig.txt", b"/cross_out.txt"),
        Err(Errno::EXDEV)
    );
    assert_eq!(
        sb.vfs
            .lstat(&sb.thread, sb.ctx, b"/cross_out.txt")
            .map(|_| ()),
        Err(Errno::ENOENT)
    );
    assert_eq!(
        sb.vfs
            .link(&sb.thread, sb.ctx, b"/outside.txt", b"/vol/cross_in.txt"),
        Err(Errno::EXDEV)
    );
    assert_eq!(
        sb.vfs
            .lstat(&sb.thread, sb.ctx, b"/vol/cross_in.txt")
            .map(|_| ()),
        Err(Errno::ENOENT)
    );

    assert_eq!(sb.list_names(b"/vol"), listing_with_sym_and_dir);
    assert_eq!(
        sb.vfs
            .stat(&sb.thread, sb.ctx, b"/vol/orig.txt")
            .unwrap()
            .nlink,
        1
    );
    let err = handle.take_last_error();
    assert!(err.is_none(), "a refused link records nothing, got {err:?}");

    // Original file must remain intact and readable with its original payload.
    let rfd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/orig.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb.read_all(rfd), b"original-payload");
    sb.vfs.close(&sb.thread, &sb.fds, rfd).unwrap();
}

// ---------------------------------------------------------------------------
// Test 9: Distinct VolumeFsRegistry on same Vfs returns EEXIST cleanly
// ---------------------------------------------------------------------------

#[test]
fn distinct_registry_on_same_vfs_returns_eexist() {
    let server_a = SharedMockVolumeServer::new(901);
    let server_b = SharedMockVolumeServer::new(902);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol_a", 0o755).unwrap();
    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol_b", 0o755).unwrap();

    let reg_a = VolumeFsRegistry::new();
    let reg_b = VolumeFsRegistry::new();

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(901, JobId::new(9, 1), PlacementEpoch(1)),
            MockTransport { server: server_a },
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let mount_b = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(902, JobId::new(9, 2), PlacementEpoch(1)),
            MockTransport { server: server_b },
            Arc::clone(&blobs),
            blobs,
        )
        .unwrap(),
    );

    let _h_a = VolumeFs::mount_shared_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        b"/vol_a",
        mount_a,
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        Arc::clone(&reg_a),
    )
    .expect("first mount with reg_a must succeed");

    // Re-mounting with a different VolumeFsRegistry on the same Vfs must fail with EEXIST
    // rather than panicking or silently dispatching to the wrong registry.
    let err = VolumeFs::mount_shared_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        b"/vol_b",
        Arc::clone(&mount_b),
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        reg_b,
    )
    .err()
    .expect("distinct registry on same Vfs must fail");
    assert_eq!(err, Errno::EEXIST);

    // Mounting the second volume with the SAME registry succeeds cleanly.
    let _h_b = VolumeFs::mount_shared_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        b"/vol_b",
        mount_b,
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        reg_a,
    )
    .expect("second mount sharing reg_a must succeed");
}

// ---------------------------------------------------------------------------
// Test 10: Dir-lease batching on close(2) + sync_mount / sync_file / recall
// ---------------------------------------------------------------------------

#[test]
fn dir_lease_close_batches_without_per_file_rpc_and_publishes_on_sync_or_recall() {
    let server = SharedMockVolumeServer::new(1001);
    let blobs = MockBlobStore::new();
    let job_a = JobId::new(10, 1);
    let job_b = JobId::new(10, 2);

    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    sb_a.vfs
        .mkdir(&sb_a.thread, sb_a.ctx, b"/vol", 0o755)
        .unwrap();

    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(1001, job_a, PlacementEpoch(1)),
            MockTransport {
                server: Arc::clone(&server),
            },
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let dir_epoch = mount_a.acquire_dir_lease(ROOT_INODE).unwrap();

    let reg_a = VolumeFsRegistry::new();
    let handle_a = VolumeFs::mount_shared_at(
        &sb_a.vfs,
        &sb_a.thread,
        sb_a.ctx,
        b"/vol",
        Arc::clone(&mount_a),
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        reg_a,
    )
    .unwrap();
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 1001, job_b);

    // 1. Create a subdir and 3 files, write and close them under the active dir lease.
    sb_a.vfs
        .mkdir(&sb_a.thread, sb_a.ctx, b"/vol/batch", 0o755)
        .unwrap();
    let files: [(&[u8], &[u8]); 3] = [
        (b"/vol/batch/a.txt", b"alpha-payload"),
        (b"/vol/batch/b.txt", b"bravo-payload-0123456789"),
        (b"/vol/batch/c.txt", b"charlie-payload"),
    ];
    for (path, payload) in files {
        let fd = sb_a
            .vfs
            .open(
                &sb_a.thread,
                sb_a.ctx,
                &sb_a.fds,
                path,
                OpenFlags::CREAT | OpenFlags::WRONLY,
                0o644,
            )
            .unwrap();
        assert_eq!(
            sb_a.vfs
                .write(&sb_a.thread, &sb_a.fds, fd, payload)
                .unwrap(),
            payload.len()
        );
        sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
    }

    // Plain close(2) on unpublished dir-lease files must emit ZERO Publish / PublishDirBatch
    // RPCs and ZERO uploader.sync_durable() calls.
    assert_eq!(server.publish_count(), 0);
    assert_eq!(server.publish_dir_batch_count(), 0);
    assert_eq!(blobs.sync_durable_count(), 0);

    // Files remain locally readable with exact bytes via Sandbox A's VolumeFs.
    for (path, payload) in files {
        let rfd = sb_a
            .vfs
            .open(
                &sb_a.thread,
                sb_a.ctx,
                &sb_a.fds,
                path,
                OpenFlags::RDONLY,
                0,
            )
            .unwrap();
        assert_eq!(sb_a.read_all(rfd), payload);
        sb_a.vfs.close(&sb_a.thread, &sb_a.fds, rfd).unwrap();
    }

    // Sandbox B cannot see the still-batched files yet.
    assert_eq!(
        sb_b.vfs
            .open(
                &sb_b.thread,
                sb_b.ctx,
                &sb_b.fds,
                b"/vol/batch/a.txt",
                OpenFlags::RDONLY,
                0,
            )
            .unwrap_err(),
        Errno::ENOENT
    );

    // Explicit sync_mount() flushes the entire directory batch in ONE PublishDirBatch RPC
    // and invokes uploader.sync_durable() once.
    let applied = handle_a.volume_fs().sync_mount().unwrap();
    assert_eq!(applied, 4); // 1 mkdir + 3 files
    assert_eq!(server.publish_dir_batch_count(), 1);
    assert_eq!(server.publish_count(), 0);
    assert_eq!(blobs.sync_durable_count(), 1);

    // Sandbox B now reads all 3 files with exact bytes.
    for (path, payload) in files {
        let rfd = sb_b
            .vfs
            .open(
                &sb_b.thread,
                sb_b.ctx,
                &sb_b.fds,
                path,
                OpenFlags::RDONLY,
                0,
            )
            .unwrap();
        assert_eq!(sb_b.read_all(rfd), payload);
        sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
    }

    // 2. B:F15.2 sync_file() on an unpublished dir-lease file flushes its parent dir batch
    //    and syncs durably, making it visible to Sandbox B.
    let jfd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/batch/journal.dat",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    let j_payload = b"sqlite-rollback-journal-page";
    assert_eq!(
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, jfd, j_payload)
            .unwrap(),
        j_payload.len()
    );
    let j_st = sb_a.vfs.fstat(&sb_a.thread, &sb_a.fds, jfd).unwrap();
    let j_vol_ino = handle_a.resolve_vol_ino(j_st.ino).unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, jfd).unwrap();

    // Still batched after close(2).
    assert_eq!(server.publish_dir_batch_count(), 1);
    assert_eq!(blobs.sync_durable_count(), 1);

    handle_a.sync_file(j_vol_ino).unwrap();
    assert_eq!(server.publish_dir_batch_count(), 2);
    assert_eq!(blobs.sync_durable_count(), 2);

    let rfd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/batch/journal.dat",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd), j_payload);
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();

    // 3. Dir-lease recall via poll_and_handle_recalls(true) flushes pending batched files
    //    so Sandbox B observes them with exact bytes.
    let rec_fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/batch/recalled.dat",
            OpenFlags::CREAT | OpenFlags::WRONLY,
            0o644,
        )
        .unwrap();
    let rec_payload = b"flushed-on-dir-lease-recall";
    assert_eq!(
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, rec_fd, rec_payload)
            .unwrap(),
        rec_payload.len()
    );
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, rec_fd).unwrap();
    assert_eq!(server.publish_dir_batch_count(), 2);

    server.enqueue_dir_recall(job_a, ROOT_INODE, dir_epoch);
    let outcomes = handle_a.poll_and_handle_recalls(true).unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(server.publish_dir_batch_count(), 3);

    let rfd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/batch/recalled.dat",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd), rec_payload);
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
    assert!(handle_a.take_last_error().is_none());
}

// ---------------------------------------------------------------------------
// Test 11: Regular close(2) publishes without sync_durable; sync_file calls sync_durable
// ---------------------------------------------------------------------------

#[test]
fn plain_close_publishes_without_sync_durable_whereas_sync_file_calls_sync_durable() {
    let server = SharedMockVolumeServer::new(1101);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();

    let handle_a = sb_a.mount_volume(b"/vol", &server, &blobs, 1101, JobId::new(11, 1));
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 1101, JobId::new(11, 2));

    // Plain create + write + close(2) on a non-dir-lease file:
    // MUST publish dirty extents for close-to-open visibility WITHOUT calling sync_durable().
    let fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/regular.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    assert_eq!(
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, fd, b"close-to-open-v1")
            .unwrap(),
        16
    );
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();

    assert_eq!(server.publish_count(), 1);
    assert_eq!(
        blobs.sync_durable_count(),
        0,
        "plain close(2) must not force uploader.sync_durable()"
    );

    // Sandbox B immediately observes the published bytes (close-to-open visibility).
    let rfd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/regular.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd), b"close-to-open-v1");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();

    // Explicit sync_file() under RemoteDurable MUST publish AND invoke uploader.sync_durable().
    let wfd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/regular.txt",
            OpenFlags::RDWR | OpenFlags::TRUNC,
            0o644,
        )
        .unwrap();
    assert_eq!(
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, wfd, b"durable-fsync-v2")
            .unwrap(),
        16
    );
    let st = sb_a.vfs.fstat(&sb_a.thread, &sb_a.fds, wfd).unwrap();
    let vol_ino = handle_a.resolve_vol_ino(st.ino).unwrap();
    handle_a.sync_file(vol_ino).unwrap();

    assert_eq!(server.publish_count(), 2);
    assert_eq!(
        blobs.sync_durable_count(),
        1,
        "explicit sync_file() under RemoteDurable must call uploader.sync_durable()"
    );
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, wfd).unwrap();
    // Close after already-synced file must not re-publish or re-sync.
    assert_eq!(server.publish_count(), 2);
    assert_eq!(blobs.sync_durable_count(), 1);

    // Sandbox B observes the durable v2 bytes.
    let rfd2 = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/regular.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd2), b"durable-fsync-v2");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd2).unwrap();
    assert!(handle_a.take_last_error().is_none());
}

// ---------------------------------------------------------------------------
// Lock-free assertion + RPC recording + fault-injecting transport wrapper
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum RpcTag {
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

fn classify_request(req: &VolumeRequest) -> RpcTag {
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

type RequestHook =
    Arc<dyn Fn(&VolumeRequest) -> Option<Result<VolumeResponse, VolumeClientError>> + Send + Sync>;

struct CheckedTransport {
    server: Arc<SharedMockVolumeServer>,
    rpcs: Mutex<Vec<RpcTag>>,
    published_inodes: Mutex<Vec<InodeId>>,
    next_fault: Mutex<Option<(RpcTag, VolumeClientError)>>,
    unreachable: AtomicBool,
    next_open_session_revoked: Mutex<Vec<HeldLease>>,
    hook: Mutex<Option<RequestHook>>,
}

impl CheckedTransport {
    fn new(server: Arc<SharedMockVolumeServer>) -> Arc<Self> {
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

    fn inject_fault(&self, tag: RpcTag, err: VolumeClientError) {
        *self.next_fault.lock().unwrap() = Some((tag, err));
    }

    fn set_unreachable(&self, unreachable: bool) {
        self.unreachable.store(unreachable, Ordering::Release);
    }

    fn set_next_open_session_revoked(&self, revoked: Vec<HeldLease>) {
        *self.next_open_session_revoked.lock().unwrap() = revoked;
    }

    fn set_hook(&self, hook: Option<RequestHook>) {
        *self.hook.lock().unwrap() = hook;
    }

    fn take_rpcs(&self) -> Vec<RpcTag> {
        core::mem::take(&mut *self.rpcs.lock().unwrap())
    }

    fn take_published_inodes(&self) -> Vec<InodeId> {
        core::mem::take(&mut *self.published_inodes.lock().unwrap())
    }
}

struct SharedCheckedTransport(Arc<CheckedTransport>);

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

fn mount_checked_volume(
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

// ---------------------------------------------------------------------------
// Test 12: Vfs::fsync and Vfs::fdatasync (Issue #884)
// ---------------------------------------------------------------------------

#[test]
fn vfs_fsync_and_fdatasync_flush_dirty_writes_and_propagate_errors() {
    let server = SharedMockVolumeServer::new(1201);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();

    let transport_a = CheckedTransport::new(Arc::clone(&server));
    let handle_a = mount_checked_volume(
        &sb_a,
        b"/vol",
        Arc::clone(&transport_a),
        &blobs,
        1201,
        JobId::new(12, 1),
        true,
    );
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 1201, JobId::new(12, 2));

    // 1. Create file under dir-lease, write dirty bytes, call Vfs::fsync(datasync=false).
    // Must flush dir-lease batch, publish dirty bytes, call sync_durable(), and make data
    // immediately visible to sandbox B BEFORE close().
    let fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/wal.log",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    assert_eq!(
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, fd, b"frame-1-durable")
            .unwrap(),
        15
    );
    assert_eq!(server.publish_dir_batch_count(), 0);
    assert_eq!(blobs.sync_durable_count(), 0);

    let _ = transport_a.take_rpcs();
    sb_a.vfs
        .fsync(&sb_a.thread, &sb_a.fds, fd as i32, false)
        .unwrap();
    let rpcs = transport_a.take_rpcs();
    assert!(
        rpcs.contains(&RpcTag::PublishDirBatch),
        "fsync on unpublished dir-lease file must flush dir batch: {rpcs:?}"
    );
    assert_eq!(blobs.sync_durable_count(), 1);
    assert_eq!(
        sb_a.vfs.fstat(&sb_a.thread, &sb_a.fds, fd).unwrap().size,
        15
    );

    // Sandbox B sees frame-1-durable while Sandbox A still holds fd open.
    let rfd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/wal.log",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd), b"frame-1-durable");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();

    // 2. Append more bytes and call Vfs::fsync(datasync=true) (fdatasync).
    assert_eq!(
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, fd, b"+frame-2")
            .unwrap(),
        8
    );
    let _ = transport_a.take_rpcs();
    sb_a.vfs
        .fsync(&sb_a.thread, &sb_a.fds, fd as i32, true)
        .unwrap();
    let rpcs = transport_a.take_rpcs();
    assert!(
        rpcs.contains(&RpcTag::Publish),
        "fdatasync on published file with dirty bytes must issue Publish RPC: {rpcs:?}"
    );
    assert_eq!(blobs.sync_durable_count(), 2);
    assert_eq!(
        sb_a.vfs.fstat(&sb_a.thread, &sb_a.fds, fd).unwrap().size,
        23
    );

    let rfd2 = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/wal.log",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd2), b"frame-1-durable+frame-2");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd2).unwrap();

    // 3. Error propagation from Vfs::fsync: QuotaExceeded -> ENOSPC, Disconnected -> EIO.
    assert_eq!(
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, fd, b"+err1")
            .unwrap(),
        5
    );
    transport_a.inject_fault(
        RpcTag::Publish,
        VolumeClientError::QuotaExceeded("quota full".into()),
    );
    assert_eq!(
        sb_a.vfs.fsync(&sb_a.thread, &sb_a.fds, fd as i32, false),
        Err(Errno::ENOSPC)
    );

    transport_a.inject_fault(
        RpcTag::Publish,
        VolumeClientError::BlobIo("backing I/O error".into()),
    );
    assert_eq!(
        sb_a.vfs.fsync(&sb_a.thread, &sb_a.fds, fd as i32, true),
        Err(Errno::EIO)
    );

    // Recovery: subsequent fsync succeeds and flushes the dirty bytes.
    sb_a.vfs
        .fsync(&sb_a.thread, &sb_a.fds, fd as i32, false)
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();

    // 4. O_PATH fd on VolumeFs rejected with EBADF.
    let opath_fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/wal.log",
            OpenFlags::PATH,
            0,
        )
        .unwrap();
    assert_eq!(
        sb_a.vfs
            .fsync(&sb_a.thread, &sb_a.fds, opath_fd as i32, false),
        Err(Errno::EBADF)
    );
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, opath_fd).unwrap();
    assert!(handle_a.take_last_error().is_none());
}

// ---------------------------------------------------------------------------
// Test 13: Lock-free fallible FsBacking mutation hooks (Issue #719)
// ---------------------------------------------------------------------------

#[test]
fn backing_mutation_hooks_run_lock_free_and_propagate_errors_without_phantom_dentries() {
    let server = SharedMockVolumeServer::new(1301);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        1301,
        JobId::new(13, 1),
        false,
    );

    // 1. Create failure (QuotaExceeded -> ENOSPC): no phantom dentry left in VFS.
    transport.inject_fault(
        RpcTag::Create,
        VolumeClientError::QuotaExceeded("volume full".into()),
    );
    assert_eq!(
        sb.vfs.open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/no_space.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        ),
        Err(Errno::ENOSPC)
    );
    assert_eq!(
        sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/no_space.txt"),
        Err(Errno::ENOENT)
    );

    // 2. Mkdir failure (QuotaExceeded -> ENOSPC): no phantom directory left in VFS.
    transport.inject_fault(
        RpcTag::Mkdir,
        VolumeClientError::QuotaExceeded("inode quota".into()),
    );
    assert_eq!(
        sb.vfs
            .mkdir(&sb.thread, sb.ctx, b"/vol/no_space_dir", 0o755),
        Err(Errno::ENOSPC)
    );
    assert_eq!(
        sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/no_space_dir"),
        Err(Errno::ENOENT)
    );

    // 3. Special file mknod (FIFO) rejected with EOPNOTSUPP without phantom dentry.
    assert_eq!(
        sb.vfs
            .mknod(&sb.thread, sb.ctx, b"/vol/my_fifo", S_IFIFO | 0o644, 0),
        Err(Errno::EOPNOTSUPP)
    );
    assert_eq!(
        sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/my_fifo"),
        Err(Errno::ENOENT)
    );

    // 4. Create valid file + directory (CheckedTransport asserts held_lock_count() == 0 on every RPC).
    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/a.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, fd, b"0123456789")
        .unwrap();
    sb.vfs.fsync(&sb.thread, &sb.fds, fd as i32, false).unwrap();
    sb.vfs
        .mkdir(&sb.thread, sb.ctx, b"/vol/dir", 0o755)
        .unwrap();

    // 5. Unlink / rmdir / rename failures (PermissionDenied -> EACCES): entries stay intact.
    transport.inject_fault(
        RpcTag::Unlink,
        VolumeClientError::PermissionDenied("denied".into()),
    );
    assert_eq!(
        sb.vfs.unlink(&sb.thread, sb.ctx, b"/vol/a.txt"),
        Err(Errno::EACCES)
    );
    assert!(sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/a.txt").is_ok());

    transport.inject_fault(
        RpcTag::Unlink,
        VolumeClientError::PermissionDenied("denied".into()),
    );
    assert_eq!(
        sb.vfs.rmdir(&sb.thread, sb.ctx, b"/vol/dir"),
        Err(Errno::EACCES)
    );
    assert!(sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/dir").is_ok());

    transport.inject_fault(
        RpcTag::Rename,
        VolumeClientError::PermissionDenied("denied".into()),
    );
    assert_eq!(
        sb.vfs
            .rename(&sb.thread, sb.ctx, b"/vol/a.txt", b"/vol/b.txt", 0),
        Err(Errno::EACCES)
    );
    assert!(sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/a.txt").is_ok());
    assert_eq!(
        sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/b.txt"),
        Err(Errno::ENOENT)
    );

    // 6. Metadata mutation failures (chmod, chown, utimens, truncate, ftruncate, O_TRUNC):
    // exact EACCES returned and local VFS inode metadata stays untouched.
    let before = sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/a.txt").unwrap();

    transport.inject_fault(
        RpcTag::Setattr,
        VolumeClientError::PermissionDenied("denied".into()),
    );
    assert_eq!(
        sb.vfs.chmod(&sb.thread, sb.ctx, b"/vol/a.txt", 0o600),
        Err(Errno::EACCES)
    );
    assert_eq!(
        sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/a.txt").unwrap().mode,
        before.mode
    );

    transport.inject_fault(
        RpcTag::Setattr,
        VolumeClientError::PermissionDenied("denied".into()),
    );
    assert_eq!(
        sb.vfs
            .chown(&sb.thread, sb.ctx, b"/vol/a.txt", Some(1234), None, true),
        Err(Errno::EACCES)
    );
    assert_eq!(
        sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/a.txt").unwrap().uid,
        before.uid
    );

    transport.inject_fault(
        RpcTag::Setattr,
        VolumeClientError::PermissionDenied("denied".into()),
    );
    assert_eq!(
        sb.vfs.utimens(
            &sb.thread,
            sb.ctx,
            b"/vol/a.txt",
            UtimeSpec::Set(999_000_000),
            UtimeSpec::Set(999_000_000),
            true,
        ),
        Err(Errno::EACCES)
    );
    assert_eq!(
        sb.vfs
            .stat(&sb.thread, sb.ctx, b"/vol/a.txt")
            .unwrap()
            .mtime_ns,
        before.mtime_ns
    );

    transport.inject_fault(
        RpcTag::Truncate,
        VolumeClientError::PermissionDenied("denied".into()),
    );
    assert_eq!(
        sb.vfs.truncate(&sb.thread, sb.ctx, b"/vol/a.txt", 4),
        Err(Errno::EACCES)
    );
    assert_eq!(
        sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/a.txt").unwrap().size,
        10
    );

    transport.inject_fault(
        RpcTag::Truncate,
        VolumeClientError::PermissionDenied("denied".into()),
    );
    assert_eq!(
        sb.vfs.ftruncate(&sb.thread, &sb.fds, fd, 2),
        Err(Errno::EACCES)
    );
    assert_eq!(sb.vfs.fstat(&sb.thread, &sb.fds, fd).unwrap().size, 10);

    transport.inject_fault(
        RpcTag::Truncate,
        VolumeClientError::PermissionDenied("denied".into()),
    );
    assert_eq!(
        sb.vfs.open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/a.txt",
            OpenFlags::WRONLY | OpenFlags::TRUNC,
            0,
        ),
        Err(Errno::EACCES)
    );
    assert_eq!(
        sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/a.txt").unwrap().size,
        10
    );

    // 7. Happy-path mutations succeed lock-free across all hooks.
    sb.vfs
        .chmod(&sb.thread, sb.ctx, b"/vol/a.txt", 0o600)
        .unwrap();
    sb.vfs
        .chown(
            &sb.thread,
            sb.ctx,
            b"/vol/a.txt",
            Some(1000),
            Some(1001),
            true,
        )
        .unwrap();
    sb.vfs
        .utimens(
            &sb.thread,
            sb.ctx,
            b"/vol/a.txt",
            UtimeSpec::Set(500_000_000),
            UtimeSpec::Set(600_000_000),
            true,
        )
        .unwrap();
    sb.vfs.ftruncate(&sb.thread, &sb.fds, fd, 5).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    sb.vfs
        .rename(&sb.thread, sb.ctx, b"/vol/a.txt", b"/vol/b.txt", 0)
        .unwrap();
    sb.vfs.unlink(&sb.thread, sb.ctx, b"/vol/b.txt").unwrap();
    sb.vfs.rmdir(&sb.thread, sb.ctx, b"/vol/dir").unwrap();

    assert!(handle.take_last_error().is_none());
}

// ---------------------------------------------------------------------------
// Test 14: RENAME_EXCHANGE unsupported & RENAME_NOREPLACE checks backing
// ---------------------------------------------------------------------------

#[test]
fn rename_flags_exchange_unsupported_and_noreplace_checks_backing() {
    let server = SharedMockVolumeServer::new(1401);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();

    let transport_a = CheckedTransport::new(Arc::clone(&server));
    let handle_a = mount_checked_volume(
        &sb_a,
        b"/vol",
        Arc::clone(&transport_a),
        &blobs,
        1401,
        JobId::new(14, 1),
        false,
    );
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 1401, JobId::new(14, 2));

    let fd1 = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/one.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd1, b"one")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd1).unwrap();

    let fd2 = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/two.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd2, b"two")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd2).unwrap();

    // RENAME_EXCHANGE -> rejected by VFS on lookup-backed filesystems with EINVAL (0 RPCs),
    // and both files remain intact.
    let _ = transport_a.take_rpcs();
    assert_eq!(
        sb_a.vfs.rename(
            &sb_a.thread,
            sb_a.ctx,
            b"/vol/one.txt",
            b"/vol/two.txt",
            RENAME_EXCHANGE,
        ),
        Err(Errno::EINVAL)
    );
    assert!(
        !transport_a.take_rpcs().contains(&RpcTag::Rename),
        "RENAME_EXCHANGE must not issue a Rename RPC"
    );
    let r1 = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/one.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_a.read_all(r1), b"one");
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, r1).unwrap();

    // Sandbox B creates a remote-only target `/vol/remote_target.txt` uncached in Sandbox A.
    let fdb = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/remote_target.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_b.vfs
        .write(&sb_b.thread, &sb_b.fds, fdb, b"remote-dst")
        .unwrap();
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, fdb).unwrap();

    // RENAME_NOREPLACE in Sandbox A must detect the remote-only target and return EEXIST.
    assert_eq!(
        sb_a.vfs.rename(
            &sb_a.thread,
            sb_a.ctx,
            b"/vol/one.txt",
            b"/vol/remote_target.txt",
            RENAME_NOREPLACE,
        ),
        Err(Errno::EEXIST)
    );

    // Source and remote target both remain intact.
    let r_src = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/one.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_a.read_all(r_src), b"one");
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, r_src).unwrap();

    let r_dst = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/remote_target.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_a.read_all(r_dst), b"remote-dst");
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, r_dst).unwrap();
    assert!(handle_a.take_last_error().is_none());
}

// ---------------------------------------------------------------------------
// Test 15: truncate / ftruncate / open(O_TRUNC) issue exactly 1 RPC each
// ---------------------------------------------------------------------------

#[test]
fn truncate_ftruncate_and_o_trunc_issue_single_rpc_each() {
    let server = SharedMockVolumeServer::new(1501);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        1501,
        JobId::new(15, 1),
        false,
    );

    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/trunc.bin",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs.write(&sb.thread, &sb.fds, fd, &[0xAB; 64]).unwrap();
    sb.vfs.fsync(&sb.thread, &sb.fds, fd as i32, false).unwrap();

    // 1. Vfs::truncate -> exactly 1 Truncate RPC (0 Setattr RPCs).
    let _ = transport.take_rpcs();
    sb.vfs
        .truncate(&sb.thread, sb.ctx, b"/vol/trunc.bin", 32)
        .unwrap();
    let rpcs = transport.take_rpcs();
    let trunc_count = rpcs.iter().filter(|&&t| t == RpcTag::Truncate).count();
    let setattr_count = rpcs.iter().filter(|&&t| t == RpcTag::Setattr).count();
    assert_eq!(
        trunc_count, 1,
        "Vfs::truncate must issue 1 Truncate RPC: {rpcs:?}"
    );
    assert_eq!(
        setattr_count, 0,
        "Vfs::truncate must not issue Setattr RPC: {rpcs:?}"
    );
    assert_eq!(
        sb.vfs
            .stat(&sb.thread, sb.ctx, b"/vol/trunc.bin")
            .unwrap()
            .size,
        32
    );

    // 2. Vfs::ftruncate -> exactly 1 Truncate RPC (0 Setattr RPCs).
    let _ = transport.take_rpcs();
    sb.vfs.ftruncate(&sb.thread, &sb.fds, fd, 16).unwrap();
    let rpcs = transport.take_rpcs();
    let trunc_count = rpcs.iter().filter(|&&t| t == RpcTag::Truncate).count();
    let setattr_count = rpcs.iter().filter(|&&t| t == RpcTag::Setattr).count();
    assert_eq!(
        trunc_count, 1,
        "Vfs::ftruncate must issue 1 Truncate RPC: {rpcs:?}"
    );
    assert_eq!(
        setattr_count, 0,
        "Vfs::ftruncate must not issue Setattr RPC: {rpcs:?}"
    );
    assert_eq!(sb.vfs.fstat(&sb.thread, &sb.fds, fd).unwrap().size, 16);
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();

    // 3. Vfs::open(O_TRUNC) -> exactly 1 Truncate RPC (0 Setattr RPCs).
    let _ = transport.take_rpcs();
    let fd2 = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/trunc.bin",
            OpenFlags::WRONLY | OpenFlags::TRUNC,
            0,
        )
        .unwrap();
    let rpcs = transport.take_rpcs();
    let trunc_count = rpcs.iter().filter(|&&t| t == RpcTag::Truncate).count();
    let setattr_count = rpcs.iter().filter(|&&t| t == RpcTag::Setattr).count();
    assert_eq!(
        trunc_count, 1,
        "open(O_TRUNC) must issue 1 Truncate RPC: {rpcs:?}"
    );
    assert_eq!(
        setattr_count, 0,
        "open(O_TRUNC) must not issue Setattr RPC: {rpcs:?}"
    );
    assert_eq!(sb.vfs.fstat(&sb.thread, &sb.fds, fd2).unwrap().size, 0);
    sb.vfs.close(&sb.thread, &sb.fds, fd2).unwrap();
    assert!(handle.take_last_error().is_none());
}

// ---------------------------------------------------------------------------
// Test 16: Symlink lifecycle through the shared namespace
// ---------------------------------------------------------------------------

#[test]
fn symlink_lifecycle_uses_volume_namespace() {
    let server = SharedMockVolumeServer::new(1601);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        1601,
        JobId::new(16, 1),
        false,
    );

    let reader = SandboxVfs::new();
    let _reader_mount = reader.mount_volume(b"/vol", &server, &blobs, 1601, JobId::new(16, 2));
    let target = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/target.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, target, b"shared data")
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, target).unwrap();

    let _ = transport.take_rpcs();
    sb.vfs
        .symlink(&sb.thread, sb.ctx, b"target.txt", b"/vol/sym_a")
        .unwrap();
    assert_eq!(
        sb.vfs.readlink(&sb.thread, sb.ctx, b"/vol/sym_a").unwrap(),
        b"target.txt"
    );
    assert_eq!(
        sb.vfs.symlink(&sb.thread, sb.ctx, b"other", b"/vol/sym_a"),
        Err(Errno::EEXIST)
    );
    assert_eq!(
        reader
            .vfs
            .readlink(&reader.thread, reader.ctx, b"/vol/sym_a")
            .unwrap(),
        b"target.txt"
    );
    let fd = reader
        .vfs
        .open(
            &reader.thread,
            reader.ctx,
            &reader.fds,
            b"/vol/sym_a",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(reader.read_all(fd), b"shared data");
    reader.vfs.close(&reader.thread, &reader.fds, fd).unwrap();
    let dir = reader
        .vfs
        .open(
            &reader.thread,
            reader.ctx,
            &reader.fds,
            b"/vol",
            OpenFlags::RDONLY | OpenFlags::DIRECTORY,
            0,
        )
        .unwrap();
    let entries = reader
        .vfs
        .readdir(&reader.thread, &reader.fds, dir, 128)
        .unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e.name == b"sym_a" && e.d_type == rvisor_kernel_fs::DT_LNK)
    );
    reader.vfs.close(&reader.thread, &reader.fds, dir).unwrap();
    sb.vfs
        .rename(&sb.thread, sb.ctx, b"/vol/sym_a", b"/vol/sym_b", 0)
        .unwrap();
    assert_eq!(
        sb.vfs.readlink(&sb.thread, sb.ctx, b"/vol/sym_b").unwrap(),
        b"target.txt"
    );
    assert_eq!(
        reader
            .vfs
            .readlink(&reader.thread, reader.ctx, b"/vol/sym_b")
            .unwrap(),
        b"target.txt"
    );
    sb.vfs.unlink(&sb.thread, sb.ctx, b"/vol/sym_b").unwrap();
    assert_eq!(
        sb.vfs.lstat(&sb.thread, sb.ctx, b"/vol/sym_b"),
        Err(Errno::ENOENT)
    );

    assert_eq!(
        reader.vfs.lstat(&reader.thread, reader.ctx, b"/vol/sym_b"),
        Err(Errno::ENOENT)
    );
    let rpcs = transport.take_rpcs();
    for op in [RpcTag::Symlink, RpcTag::Rename, RpcTag::Unlink] {
        assert!(rpcs.contains(&op), "missing {op:?} in {rpcs:?}");
    }
    assert!(handle.take_last_error().is_none());
}

#[test]
fn symlink_survives_the_mounts_own_changes_in_its_directory() {
    let server = SharedMockVolumeServer::new(1652);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let _handle = sb.mount_volume(b"/vol", &server, &blobs, 1652, JobId::new(16, 53));

    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol/d", 0o755).unwrap();
    sb.vfs
        .symlink(&sb.thread, sb.ctx, b"target.txt", b"/vol/d/sym")
        .unwrap();
    let sym_is_there = |after: &str| {
        assert_eq!(
            sb.vfs
                .readlink(&sb.thread, sb.ctx, b"/vol/d/sym")
                .unwrap_or_else(|e| panic!("symlink lost after {after}: {e:?}")),
            b"target.txt"
        );
    };

    // Each of these changes the directory's link count or mtime at the service.
    sb.vfs
        .mkdir(&sb.thread, sb.ctx, b"/vol/d/x", 0o755)
        .unwrap();
    sym_is_there("mkdir");

    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/d/f",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sym_is_there("create");
    sb.vfs.write(&sb.thread, &sb.fds, fd, b"data").unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    sym_is_there("write and close");

    sb.vfs
        .rename(&sb.thread, sb.ctx, b"/vol/d/f", b"/vol/d/g", 0)
        .unwrap();
    sym_is_there("rename");
    sb.vfs.unlink(&sb.thread, sb.ctx, b"/vol/d/g").unwrap();
    sym_is_there("unlink");
    sb.vfs.rmdir(&sb.thread, sb.ctx, b"/vol/d/x").unwrap();
    sym_is_there("rmdir");
}

#[test]
fn working_directory_survives_changes_under_it_by_this_mount_and_another() {
    let server = SharedMockVolumeServer::new(1654);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let _handle = sb.mount_volume(b"/vol", &server, &blobs, 1654, JobId::new(16, 56));
    let other = SharedVolumeMount::mount(
        MountConfig::new(1654, JobId::new(16, 57), PlacementEpoch(1)),
        MockTransport {
            server: Arc::clone(&server),
        },
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();
    let lstat = |path: &[u8]| sb.vfs.lstat(&sb.thread, sb.ctx, path);
    let mkdir = |path: &[u8]| sb.vfs.mkdir(&sb.thread, sb.ctx, path, 0o755);
    // `stat` of the directory by path shows the link count and mtime the service has.
    let stat_is_the_services = |path: &[u8], name: &str, nlink: u32| {
        let stat = lstat(path).unwrap();
        let attr = other.lookup(ROOT_INODE, name).unwrap();
        assert_eq!(attr.nlink, nlink, "{name} at the service");
        assert_eq!(
            (stat.nlink, stat.mtime_ns),
            (attr.nlink, attr.mtime_unix_ms * 1_000_000),
            "stat of {name}"
        );
    };

    // The mount's own change, then a walk through the directory by its absolute path.
    mkdir(b"/vol/d").unwrap();
    sb.vfs.chdir(&sb.thread, sb.ctx, b"/vol/d").unwrap();
    mkdir(b"x").unwrap();
    lstat(b"/vol/d/x").unwrap();
    lstat(b"x").expect("working directory lost after the mount's own mkdir");
    mkdir(b"y").expect("working directory lost after the mount's own mkdir");
    stat_is_the_services(b"/vol/d", "d", 4);

    // Another mount's change, with entries cached under the directory.
    let d = other.lookup(ROOT_INODE, "d").unwrap();
    other.mkdir(d.inode, "remote", 0o755, 0, 0).unwrap();
    stat_is_the_services(b"/vol/d", "d", 5);
    lstat(b"remote").expect("working directory lost after another mount's mkdir");
    mkdir(b"z").expect("working directory lost after another mount's mkdir");
    stat_is_the_services(b"/vol/d", "d", 6);

    // The same with nothing cached under the directory.
    mkdir(b"/vol/e").unwrap();
    sb.vfs.chdir(&sb.thread, sb.ctx, b"/vol/e").unwrap();
    let e = other.lookup(ROOT_INODE, "e").unwrap();
    other.mkdir(e.inode, "remote", 0o755, 0, 0).unwrap();
    stat_is_the_services(b"/vol/e", "e", 3);
    lstat(b"remote").expect("working directory with nothing cached lost");
    mkdir(b"z").expect("working directory with nothing cached lost");
    stat_is_the_services(b"/vol/e", "e", 4);
}

#[test]
fn directory_takes_another_mounts_chmod_in_place_and_is_replaced_when_its_name_is_another_inode() {
    let server = SharedMockVolumeServer::new(1653);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let _handle = sb.mount_volume(b"/vol", &server, &blobs, 1653, JobId::new(16, 54));
    let other = SharedVolumeMount::mount(
        MountConfig::new(1653, JobId::new(16, 55), PlacementEpoch(1)),
        MockTransport {
            server: Arc::clone(&server),
        },
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol/d", 0o755).unwrap();
    sb.vfs
        .symlink(&sb.thread, sb.ctx, b"target.txt", b"/vol/d/sym")
        .unwrap();
    let first = sb.vfs.lstat(&sb.thread, sb.ctx, b"/vol/d").unwrap();

    // Another mount changes the mode: the directory is kept, with the new permission bits.
    let d = other.lookup(ROOT_INODE, "d").unwrap();
    other
        .setattr(d.inode, Some(0o700), None, None, None, None, None)
        .unwrap();
    let chmodded = sb.vfs.lstat(&sb.thread, sb.ctx, b"/vol/d").unwrap();
    assert_eq!(chmodded.ino, first.ino);
    assert_eq!(chmodded.mode & 0o777, 0o700);
    assert_eq!(
        sb.vfs
            .readlink(&sb.thread, sb.ctx, b"/vol/d/sym")
            .expect("a chmod by another mount dropped what was cached under the directory"),
        b"target.txt"
    );
    // Nothing stays cached under the directory: until #1984 the kernel does not detach a
    // stale directory that has a cached child.
    sb.vfs.unlink(&sb.thread, sb.ctx, b"/vol/d/sym").unwrap();

    // Another mount replaces the directory with a new one under the same name.
    other.unlink(ROOT_INODE, "d", true).unwrap();
    let replacement = other.mkdir(ROOT_INODE, "d", 0o755, 0, 0).unwrap();
    let replaced = sb.vfs.lstat(&sb.thread, sb.ctx, b"/vol/d").unwrap();
    assert_eq!(replaced.ino, replacement.inode);
    assert_ne!(replaced.ino, first.ino);
}

#[test]
fn kept_directory_revalidates_again_after_its_attributes_change() {
    let server = SharedMockVolumeServer::new(1651);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let _handle = sb.mount_volume(b"/vol", &server, &blobs, 1651, JobId::new(16, 51));
    let other = SharedVolumeMount::mount(
        MountConfig::new(1651, JobId::new(16, 52), PlacementEpoch(1)),
        MockTransport {
            server: Arc::clone(&server),
        },
        Arc::clone(&blobs),
        Arc::clone(&blobs),
    )
    .unwrap();

    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol/d", 0o755).unwrap();
    sb.vfs
        .mkdir(&sb.thread, sb.ctx, b"/vol/d/child", 0o755)
        .unwrap();

    // Another mount changes the directory's attributes while it has a cached child here.
    let d = other.lookup(ROOT_INODE, "d").unwrap();
    other
        .setattr(d.inode, Some(0o750), None, None, None, None, None)
        .unwrap();

    // The first walk sees the change. Whether or not the kernel detaches the directory, the
    // record must describe the entry again afterwards.
    sb.vfs.lstat(&sb.thread, sb.ctx, b"/vol/d/child").unwrap();

    // So a symlink made under it now survives later walks through the directory.
    sb.vfs
        .symlink(&sb.thread, sb.ctx, b"target.txt", b"/vol/d/sym")
        .unwrap();
    for _ in 0..3 {
        sb.vfs.lstat(&sb.thread, sb.ctx, b"/vol/d/child").unwrap();
        assert_eq!(
            sb.vfs.readlink(&sb.thread, sb.ctx, b"/vol/d/sym").unwrap(),
            b"target.txt"
        );
    }
    sb.vfs.unlink(&sb.thread, sb.ctx, b"/vol/d/sym").unwrap();
}

// ---------------------------------------------------------------------------
// Test 17: Cross-mount visibility when a rename replaces a regular file or symlink
// ---------------------------------------------------------------------------

#[test]
fn symlink_and_real_file_cross_overwrites_stay_consistent() {
    let server = SharedMockVolumeServer::new(1701);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();

    let transport_a = CheckedTransport::new(Arc::clone(&server));
    let handle_a = mount_checked_volume(
        &sb_a,
        b"/vol",
        Arc::clone(&transport_a),
        &blobs,
        1701,
        JobId::new(17, 1),
        false,
    );
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 1701, JobId::new(17, 2));

    // Replace a regular file with a dangling symlink.
    let fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/real_victim.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd, b"victim-bytes")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();

    sb_a.vfs
        .symlink(&sb_a.thread, sb_a.ctx, b"new-target", b"/vol/sym_src")
        .unwrap();
    sb_a.vfs
        .rename(
            &sb_a.thread,
            sb_a.ctx,
            b"/vol/sym_src",
            b"/vol/real_victim.txt",
            0,
        )
        .unwrap();

    assert_eq!(
        sb_a.vfs
            .readlink(&sb_a.thread, sb_a.ctx, b"/vol/real_victim.txt")
            .unwrap(),
        b"new-target"
    );
    assert_eq!(
        sb_b.vfs
            .stat(&sb_b.thread, sb_b.ctx, b"/vol/real_victim.txt"),
        Err(Errno::ENOENT),
        "following the dangling replacement fails"
    );

    assert_eq!(
        sb_b.vfs
            .readlink(&sb_b.thread, sb_b.ctx, b"/vol/real_victim.txt")
            .unwrap(),
        b"new-target"
    );

    // Replace the symlink with a different symlink.
    sb_a.vfs
        .symlink(&sb_a.thread, sb_a.ctx, b"sym2-target", b"/vol/sym_2")
        .unwrap();
    sb_a.vfs
        .rename(
            &sb_a.thread,
            sb_a.ctx,
            b"/vol/sym_2",
            b"/vol/real_victim.txt",
            0,
        )
        .unwrap();
    assert_eq!(
        sb_a.vfs
            .readlink(&sb_a.thread, sb_a.ctx, b"/vol/real_victim.txt")
            .unwrap(),
        b"sym2-target"
    );

    assert_eq!(
        sb_b.vfs
            .readlink(&sb_b.thread, sb_b.ctx, b"/vol/real_victim.txt")
            .unwrap(),
        b"sym2-target"
    );
    // Replace that symlink with a regular file.
    let fd2 = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/real_mover.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd2, b"mover-payload")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd2).unwrap();

    sb_a.vfs
        .rename(
            &sb_a.thread,
            sb_a.ctx,
            b"/vol/real_mover.txt",
            b"/vol/real_victim.txt",
            0,
        )
        .unwrap();
    let rfd_a = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/real_victim.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_a.read_all(rfd_a), b"mover-payload");
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, rfd_a).unwrap();

    let rfd_b = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/real_victim.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd_b), b"mover-payload");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd_b).unwrap();
    assert!(handle_a.take_last_error().is_none());
}

// ---------------------------------------------------------------------------
// Test 18: Concurrent renames to the same destination never cross-wire inode mappings
// ---------------------------------------------------------------------------

#[test]
fn concurrent_renames_to_same_destination_do_not_cross_wire_inodes() {
    let server = SharedMockVolumeServer::new(1801);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        1801,
        JobId::new(18, 1),
        false,
    );

    for round in 0..16u32 {
        let path_a = format!("/vol/src_a_{round}.txt");
        let path_b = format!("/vol/src_b_{round}.txt");
        let path_dst = format!("/vol/dst_{round}.txt");
        let payload_a = format!("payload-A-round-{round:02}");
        let payload_b = format!("payload-B-round-{round:02}!!");

        for (p, data) in [(&path_a, &payload_a), (&path_b, &payload_b)] {
            let fd = sb
                .vfs
                .open(
                    &sb.thread,
                    sb.ctx,
                    &sb.fds,
                    p.as_bytes(),
                    OpenFlags::CREAT | OpenFlags::RDWR,
                    0o644,
                )
                .unwrap();
            sb.vfs
                .write(&sb.thread, &sb.fds, fd, data.as_bytes())
                .unwrap();
            sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
        }
        let st_a = sb.vfs.stat(&sb.thread, sb.ctx, path_a.as_bytes()).unwrap();
        let st_b = sb.vfs.stat(&sb.thread, sb.ctx, path_b.as_bytes()).unwrap();
        assert_ne!(st_a.ino, st_b.ino);

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let mut threads = Vec::with_capacity(2);
        for src in [path_a.clone(), path_b.clone()] {
            let domain = Arc::clone(&sb.domain);
            let vfs = Arc::clone(&sb.vfs);
            let ctx = sb.ctx;
            let dst = path_dst.clone();
            let barrier = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                let thread = domain.register();
                barrier.wait();
                vfs.rename(&thread, ctx, src.as_bytes(), dst.as_bytes(), 0)
            }));
        }
        for t in threads {
            t.join().unwrap().unwrap();
        }

        let dst_st = sb
            .vfs
            .stat(&sb.thread, sb.ctx, path_dst.as_bytes())
            .unwrap();
        let rfd = sb
            .vfs
            .open(
                &sb.thread,
                sb.ctx,
                &sb.fds,
                path_dst.as_bytes(),
                OpenFlags::RDONLY,
                0,
            )
            .unwrap();
        let bytes = sb.read_all(rfd);
        sb.vfs.close(&sb.thread, &sb.fds, rfd).unwrap();

        if dst_st.ino == st_a.ino {
            assert_eq!(bytes, payload_a.as_bytes());
            assert_eq!(handle.resolve_vol_ino(st_a.ino), Some(st_a.ino));
        } else {
            assert_eq!(dst_st.ino, st_b.ino);
            assert_eq!(bytes, payload_b.as_bytes());
            assert_eq!(handle.resolve_vol_ino(st_b.ino), Some(st_b.ino));
        }
    }
    assert!(handle.take_last_error().is_none());
}

// ---------------------------------------------------------------------------
// Test 19: Exit reporting tracks unpublished / discarded data, not last close failure (#1694)
// ---------------------------------------------------------------------------

#[test]
fn close_publish_failure_repaired_later_leaves_no_exit_error() {
    let server = SharedMockVolumeServer::new(1901);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb_a,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        1901,
        JobId::new(19, 1),
        false,
    );
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 1901, JobId::new(19, 2));

    let fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/repaired.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd, b"first-attempt")
        .unwrap();

    // Service goes unreachable during close: guest sees EIO.
    transport.set_unreachable(true);
    assert_eq!(sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd), Err(Errno::EIO));

    // Service returns; guest re-opens, writes final bytes, and closes cleanly.
    transport.set_unreachable(false);
    let fd2 = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/repaired.txt",
            OpenFlags::RDWR | OpenFlags::TRUNC,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd2, b"final-repaired-bytes")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd2).unwrap();

    assert!(
        handle.take_last_error().is_none(),
        "repaired close failure must not leave a sticky exit error"
    );
    assert!(handle.volume_fs().sync_mount().is_ok());

    let rfd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/repaired.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd), b"final-repaired-bytes");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
}

#[test]
fn unrepaired_close_failure_publishes_on_sync_mount_once_service_returns() {
    let server = SharedMockVolumeServer::new(1902);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb_a,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        1902,
        JobId::new(19, 3),
        false,
    );
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 1902, JobId::new(19, 4));

    let fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/unrepaired.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd, b"unrepaired-payload")
        .unwrap();

    transport.set_unreachable(true);
    assert_eq!(sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd), Err(Errno::EIO));

    // Guest does nothing more; service returns before exit sync_mount().
    transport.set_unreachable(false);
    assert!(
        handle.take_last_error().is_none(),
        "still-dirty close failure is reported by sync_mount, not last_error"
    );
    handle
        .volume_fs()
        .sync_mount()
        .expect("sync_mount must publish remaining dirty inode once service is back");

    let rfd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/unrepaired.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd), b"unrepaired-payload");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
}

#[test]
fn unrepaired_close_failure_still_unreachable_at_exit_reports_and_retries_cleanly() {
    let server = SharedMockVolumeServer::new(1903);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb_a,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        1903,
        JobId::new(19, 5),
        false,
    );
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 1903, JobId::new(19, 6));

    let fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/still_down.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd, b"survives-failed-sync-mount")
        .unwrap();

    transport.set_unreachable(true);
    assert_eq!(sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd), Err(Errno::EIO));
    assert!(handle.take_last_error().is_none());

    // Service still unreachable at exit: sync_mount must fail naming what remains.
    let err = handle
        .volume_fs()
        .sync_mount()
        .expect_err("sync_mount must fail when dirty inode cannot be published");
    let msg = err.to_string();
    assert!(
        msg.contains("1 dirty inode") && msg.contains("unpublished"),
        "expected sync_mount error to count remaining unpublished dirty inode, got: {msg}"
    );

    // Service returns: a second sync_mount succeeds and nothing was dropped.
    transport.set_unreachable(false);
    handle
        .volume_fs()
        .sync_mount()
        .expect("second sync_mount must succeed once service returns");

    let rfd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/still_down.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd), b"survives-failed-sync-mount");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
}

#[test]
fn close_idle_lease_release_failure_with_no_dirty_data_records_no_error() {
    let server = SharedMockVolumeServer::new(1904);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        1904,
        JobId::new(19, 7),
        false,
    );

    // Create an initial file cleanly.
    let fd_init = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/no_write.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, fd_init, b"existing")
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd_init).unwrap();

    // Re-open for write, write nothing, then fail ReleaseLease at close.
    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/no_write.txt",
            OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    transport.set_unreachable(true);
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();

    assert!(
        handle.take_last_error().is_none(),
        "failed idle lease release with nothing dirty must not record an exit error"
    );
    assert!(
        handle.volume_fs().sync_mount().is_ok(),
        "sync_mount with nothing dirty must succeed even while service is unreachable"
    );
}

#[test]
fn two_files_one_repaired_one_unrepaired_sync_mount_counts_one() {
    let server = SharedMockVolumeServer::new(1905);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb_a,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        1905,
        JobId::new(19, 8),
        false,
    );
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 1905, JobId::new(19, 9));

    let fd_a = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/file_a.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    let fd_b = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/file_b.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd_a, b"a-initial")
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd_b, b"b-unrepaired")
        .unwrap();

    // Both closes fail during a short outage.
    transport.set_unreachable(true);
    assert_eq!(
        sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_a),
        Err(Errno::EIO)
    );
    assert_eq!(
        sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_b),
        Err(Errno::EIO)
    );

    // Service returns briefly; guest repairs only file_a.
    transport.set_unreachable(false);
    let fd_a2 = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/file_a.txt",
            OpenFlags::RDWR | OpenFlags::TRUNC,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd_a2, b"a-repaired")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_a2).unwrap();

    // Service unreachable again at exit: only file_b remains unpublished (count == 1).
    transport.set_unreachable(true);
    assert!(handle.take_last_error().is_none());
    let err = handle
        .volume_fs()
        .sync_mount()
        .expect_err("sync_mount must fail while file_b remains unpublished");
    let msg = err.to_string();
    assert!(
        msg.contains("1 dirty inode") && !msg.contains("2 dirty inode"),
        "expected sync_mount error to count exactly 1 remaining dirty inode, got: {msg}"
    );

    // Service returns: sync_mount publishes file_b, and both files have expected bytes.
    transport.set_unreachable(false);
    handle.volume_fs().sync_mount().unwrap();
    for (path, expected) in [
        (&b"/vol/file_a.txt"[..], &b"a-repaired"[..]),
        (&b"/vol/file_b.txt"[..], &b"b-unrepaired"[..]),
    ] {
        let rfd = sb_b
            .vfs
            .open(
                &sb_b.thread,
                sb_b.ctx,
                &sb_b.fds,
                path,
                OpenFlags::RDONLY,
                0,
            )
            .unwrap();
        assert_eq!(sb_b.read_all(rfd), expected);
        sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
    }
}

#[test]
fn discarded_dir_batch_on_stale_epoch_stays_recorded_after_later_publish() {
    let server = SharedMockVolumeServer::new(1906);
    let blobs = MockBlobStore::new();
    let job_a = JobId::new(19, 10);
    let sb = SandboxVfs::new();
    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol", 0o755).unwrap();

    let transport = CheckedTransport::new(Arc::clone(&server));
    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(1906, job_a, PlacementEpoch(1)),
            SharedCheckedTransport(Arc::clone(&transport)),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let dir_epoch = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let reg = VolumeFsRegistry::new();
    let handle = VolumeFs::mount_shared_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        b"/vol",
        mount,
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        reg,
    )
    .unwrap();

    // Queue 2 batched directory operations (no file dirty pages, so only the dir batch holds them).
    sb.vfs
        .mkdir(&sb.thread, sb.ctx, b"/vol/lost_dir", 0o755)
        .unwrap();
    let empty_fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/lost_empty.txt",
            OpenFlags::CREAT | OpenFlags::WRONLY,
            0o644,
        )
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, empty_fd).unwrap();

    // Server revokes the dir lease and sends a recall; handle_dir_recall gets StaleLeaseEpoch
    // and discards the 2 pending ops while returning Ok(Revoked).
    server.revoke_dir_lease(ROOT_INODE);
    server.enqueue_dir_recall(job_a, ROOT_INODE, dir_epoch);
    let outcomes = handle.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes,
        vec![RecallOutcome::Dir(DirRecallOutcome::Revoked {
            dir_inode: ROOT_INODE,
            epoch: dir_epoch,
        })]
    );

    // Later successful create/write/close of another file must NOT clear the sticky loss record.
    let ok_fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/later_ok.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, ok_fd, b"later-ok-bytes")
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, ok_fd).unwrap();

    let err = handle
        .take_last_error()
        .expect("discarded dir batch ops must stay recorded in take_last_error()");
    let msg = err.to_string();
    assert!(
        msg.contains("discarded") && msg.contains('2') && msg.contains("directory"),
        "expected error naming 2 discarded directory ops, got: {msg}"
    );
}

#[test]
fn discarded_dir_batch_on_reconnect_revocation_stays_recorded_after_later_publish() {
    let server = SharedMockVolumeServer::new(1907);
    let blobs = MockBlobStore::new();
    let job_a = JobId::new(19, 11);
    let sb = SandboxVfs::new();
    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol", 0o755).unwrap();

    let transport = CheckedTransport::new(Arc::clone(&server));
    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(1907, job_a, PlacementEpoch(1)),
            SharedCheckedTransport(Arc::clone(&transport)),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let dir_epoch = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let reg = VolumeFsRegistry::new();
    let handle = VolumeFs::mount_shared_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        b"/vol",
        mount,
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        reg,
    )
    .unwrap();

    // Queue 1 batched mkdir under the root dir lease.
    sb.vfs
        .mkdir(&sb.thread, sb.ctx, b"/vol/lost_on_reconnect", 0o755)
        .unwrap();

    // Simulate a transient disconnect on the next non-OpenSession RPC (lookup) whose automatic
    // OpenSession reconnect reports the root dir lease as revoked.
    server.revoke_dir_lease(ROOT_INODE);
    transport.inject_fault(
        RpcTag::Other,
        VolumeClientError::Disconnected("transient relay drop".into()),
    );
    transport.set_next_open_session_revoked(vec![HeldLease::Dir {
        dir_inode: ROOT_INODE,
        epoch: dir_epoch,
    }]);

    // An unrelated stat triggers reconnect + apply_revoked_leases, silently dropping the batch.
    assert_eq!(
        sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/nonexistent"),
        Err(Errno::ENOENT)
    );

    // Later successful publish of another file must NOT clear the sticky loss record.
    let ok_fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/after_reconnect.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, ok_fd, b"after-reconnect-ok")
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, ok_fd).unwrap();

    let err = handle
        .take_last_error()
        .expect("dir batch dropped by reconnect revocation must stay recorded");
    let msg = err.to_string();
    assert!(
        msg.contains("discarded") && msg.contains('1') && msg.contains("directory"),
        "expected error naming 1 discarded directory op, got: {msg}"
    );
}

#[test]
fn sync_mount_flushes_non_root_dir_lease_batch() {
    let server = SharedMockVolumeServer::new(1908);
    let blobs = MockBlobStore::new();
    let job_a = JobId::new(19, 12);
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    sb_a.vfs
        .mkdir(&sb_a.thread, sb_a.ctx, b"/vol", 0o755)
        .unwrap();

    let transport = CheckedTransport::new(Arc::clone(&server));
    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(1908, job_a, PlacementEpoch(1)),
            SharedCheckedTransport(Arc::clone(&transport)),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let reg = VolumeFsRegistry::new();
    let handle_a = VolumeFs::mount_shared_at(
        &sb_a.vfs,
        &sb_a.thread,
        sb_a.ctx,
        b"/vol",
        Arc::clone(&mount),
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        reg,
    )
    .unwrap();
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 1908, JobId::new(19, 13));

    // Create a subdirectory without a root dir lease, then acquire a dir lease on that subdir.
    sb_a.vfs
        .mkdir(&sb_a.thread, sb_a.ctx, b"/vol/sub", 0o755)
        .unwrap();
    let sub_st = sb_a.vfs.stat(&sb_a.thread, sb_a.ctx, b"/vol/sub").unwrap();
    let sub_ino = handle_a.resolve_vol_ino(sub_st.ino).unwrap();
    assert_ne!(sub_ino, ROOT_INODE);
    mount.acquire_dir_lease(sub_ino).unwrap();

    let fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/sub/nested.txt",
            OpenFlags::CREAT | OpenFlags::WRONLY,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd, b"non-root-dir-lease-payload")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
    assert_eq!(server.publish_dir_batch_count(), 0);

    // sync_mount() must flush non-root directory leases as well as ROOT_INODE.
    let applied = handle_a.volume_fs().sync_mount().unwrap();
    assert_eq!(applied, 1);
    assert!(handle_a.take_last_error().is_none());

    let rfd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/sub/nested.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd), b"non-root-dir-lease-payload");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
}

#[test]
fn sync_mount_with_nothing_unpublished_sends_no_publish_or_lease_acquire() {
    let server = SharedMockVolumeServer::new(1909);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        1909,
        JobId::new(19, 14),
        true,
    );

    // Create, write, close a file, then flush it so nothing remains unpublished.
    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/clean.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, fd, b"already-published")
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    assert_eq!(handle.volume_fs().sync_mount().unwrap(), 1);

    // Clear RPC log and call sync_mount() again with nothing unpublished (and with the recall
    // thread never having run, even while this mount still holds its directory lease).
    transport.take_rpcs();
    assert_eq!(handle.volume_fs().sync_mount().unwrap(), 0);

    let rpcs = transport.take_rpcs();
    assert!(
        rpcs.is_empty(),
        "sync_mount with nothing unpublished and no deferred/pushed recalls must send no RPCs (and never PollRecalls), got: {rpcs:?}"
    );
    assert!(handle.take_last_error().is_none());
}

// ---------------------------------------------------------------------------
// Test 20: Review fixes for #1723 (unlinked dirty inodes, transport short-circuit,
//          idle lease release on repair, dir-lease install/in-flight accounting)
// ---------------------------------------------------------------------------

#[test]
fn close_failure_repaired_by_unlink_and_recreate_clears_exit_error() {
    let server = SharedMockVolumeServer::new(2001);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb_a,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        2001,
        JobId::new(20, 1),
        false,
    );
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 2001, JobId::new(20, 2));

    let fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/out.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd, b"stale-draft")
        .unwrap();

    transport.set_unreachable(true);
    assert_eq!(sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd), Err(Errno::EIO));

    // Service returns; guest repairs by unlinking and recreating the file.
    transport.set_unreachable(false);
    sb_a.vfs
        .unlink(&sb_a.thread, sb_a.ctx, b"/vol/out.txt")
        .unwrap();
    let fd2 = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/out.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd2, b"fresh-after-unlink")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd2).unwrap();

    assert!(
        handle.take_last_error().is_none(),
        "repair via unlink + recreate must leave no exit error"
    );
    handle
        .volume_fs()
        .sync_mount()
        .expect("sync_mount must succeed after unlink + recreate repair");

    let rfd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/out.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd), b"fresh-after-unlink");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
}

#[test]
fn close_failure_repaired_by_temp_file_rename_clears_exit_error() {
    let server = SharedMockVolumeServer::new(2002);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb_a,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        2002,
        JobId::new(20, 3),
        false,
    );
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 2002, JobId::new(20, 4));

    let fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/out.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd, b"stale-draft")
        .unwrap();

    transport.set_unreachable(true);
    assert_eq!(sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd), Err(Errno::EIO));

    // Service returns; guest repairs by writing a temp file and renaming over the failed one.
    transport.set_unreachable(false);
    let tmp_fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/out.txt.tmp",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, tmp_fd, b"fresh-via-rename")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, tmp_fd).unwrap();
    sb_a.vfs
        .rename(
            &sb_a.thread,
            sb_a.ctx,
            b"/vol/out.txt.tmp",
            b"/vol/out.txt",
            0,
        )
        .unwrap();

    assert!(
        handle.take_last_error().is_none(),
        "repair via temp-file rename must leave no exit error"
    );
    handle
        .volume_fs()
        .sync_mount()
        .expect("sync_mount must succeed after rename-over repair");

    let rfd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/out.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd), b"fresh-via-rename");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
}

#[test]
fn unlinked_never_published_dir_lease_file_not_counted_after_revocation() {
    let server = SharedMockVolumeServer::new(2003);
    let blobs = MockBlobStore::new();
    let job_a = JobId::new(20, 5);
    let sb = SandboxVfs::new();
    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol", 0o755).unwrap();

    let transport = CheckedTransport::new(Arc::clone(&server));
    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(2003, job_a, PlacementEpoch(1)),
            SharedCheckedTransport(Arc::clone(&transport)),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let dir_epoch = mount.acquire_dir_lease(ROOT_INODE).unwrap();
    let reg = VolumeFsRegistry::new();
    let handle = VolumeFs::mount_shared_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        b"/vol",
        mount,
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        reg,
    )
    .unwrap();

    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/scratch.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, fd, b"never-published-bytes")
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    assert_eq!(server.publish_dir_batch_count(), 0);

    // Unlink locally under the directory lease, then revoke the directory lease.
    sb.vfs
        .unlink(&sb.thread, sb.ctx, b"/vol/scratch.txt")
        .unwrap();
    server.revoke_dir_lease(ROOT_INODE);
    server.enqueue_dir_recall(job_a, ROOT_INODE, dir_epoch);
    let outcomes = handle.poll_and_handle_recalls(true).unwrap();
    assert_eq!(
        outcomes,
        vec![RecallOutcome::Dir(DirRecallOutcome::Revoked {
            dir_inode: ROOT_INODE,
            epoch: dir_epoch,
        })]
    );

    // sync_mount() must not count the unlinked local inode as an unpublished dirty inode.
    assert_eq!(
        handle
            .volume_fs()
            .sync_mount()
            .expect("sync_mount must skip locally unlinked dir-lease inode"),
        0
    );
}

#[test]
fn open_fd_on_unlinked_dirty_file_does_not_fail_sync_mount() {
    let server = SharedMockVolumeServer::new(2004);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        2004,
        JobId::new(20, 6),
        false,
    );

    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/open_unlinked.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, fd, b"still-readable-after-unlink")
        .unwrap();

    // Unlink while the descriptor stays open.
    sb.vfs
        .unlink(&sb.thread, sb.ctx, b"/vol/open_unlinked.txt")
        .unwrap();

    // Dirty pages must stay readable through the open descriptor.
    let mut buf = vec![0u8; 64];
    let n = sb.vfs.pread(&sb.thread, &sb.fds, fd, 0, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"still-readable-after-unlink");

    // sync_mount() at exit must succeed despite the open unlinked dirty file.
    assert_eq!(
        handle
            .volume_fs()
            .sync_mount()
            .expect("sync_mount must not fail for an open descriptor on an unlinked dirty file"),
        0
    );
    assert!(handle.take_last_error().is_none());

    // Dirty pages remain readable through the open descriptor after sync_mount().
    let n2 = sb.vfs.pread(&sb.thread, &sb.fds, fd, 0, &mut buf).unwrap();
    assert_eq!(&buf[..n2], b"still-readable-after-unlink");
}

#[test]
fn sync_mount_short_circuits_after_transport_failure_and_reports_all_five() {
    let server = SharedMockVolumeServer::new(2005);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb_a,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        2005,
        JobId::new(20, 7),
        false,
    );
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 2005, JobId::new(20, 8));

    let mut fds = Vec::new();
    for i in 0..5usize {
        let path = format!("/vol/dirty_{i}.txt");
        let payload = format!("dirty-payload-{i}");
        let fd = sb_a
            .vfs
            .open(
                &sb_a.thread,
                sb_a.ctx,
                &sb_a.fds,
                path.as_bytes(),
                OpenFlags::CREAT | OpenFlags::RDWR,
                0o644,
            )
            .unwrap();
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, fd, payload.as_bytes())
            .unwrap();
        fds.push(fd);
    }

    transport.set_unreachable(true);
    for fd in fds {
        assert_eq!(sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd), Err(Errno::EIO));
    }

    transport.take_rpcs();
    transport.take_published_inodes();

    let err = handle
        .volume_fs()
        .sync_mount()
        .expect_err("sync_mount must fail while service is unreachable");
    let msg = err.to_string();
    assert!(
        msg.contains("5 dirty inode") && msg.contains("unpublished"),
        "expected sync_mount error to report all 5 dirty inodes, got: {msg}"
    );

    let attempted_inodes = transport.take_published_inodes();
    let distinct: std::collections::BTreeSet<InodeId> = attempted_inodes.iter().copied().collect();
    assert_eq!(
        distinct.len(),
        1,
        "sync_mount must stop after the first transport-wide failure and make zero publish attempts for the other four inodes, attempted: {attempted_inodes:?}"
    );

    // Once the service returns, a second sync_mount publishes all five inodes.
    transport.set_unreachable(false);
    handle
        .volume_fs()
        .sync_mount()
        .expect("second sync_mount must publish all five inodes once service returns");
    assert!(handle.take_last_error().is_none());

    for i in 0..5usize {
        let path = format!("/vol/dirty_{i}.txt");
        let expected = format!("dirty-payload-{i}");
        let rfd = sb_b
            .vfs
            .open(
                &sb_b.thread,
                sb_b.ctx,
                &sb_b.fds,
                path.as_bytes(),
                OpenFlags::RDONLY,
                0,
            )
            .unwrap();
        assert_eq!(sb_b.read_all(rfd), expected.as_bytes());
        sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
    }
}

#[test]
fn sync_mount_short_circuits_after_blob_io_failure_and_reports_all_five() {
    let server = SharedMockVolumeServer::new(2012);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb_a,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        2012,
        JobId::new(20, 16),
        false,
    );
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 2012, JobId::new(20, 17));

    let mut fds = Vec::new();
    for i in 0..5usize {
        let path = format!("/vol/blob_dirty_{i}.txt");
        let payload = format!("blob-dirty-payload-{i}");
        let fd = sb_a
            .vfs
            .open(
                &sb_a.thread,
                sb_a.ctx,
                &sb_a.fds,
                path.as_bytes(),
                OpenFlags::CREAT | OpenFlags::RDWR,
                0o644,
            )
            .unwrap();
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, fd, payload.as_bytes())
            .unwrap();
        fds.push(fd);
    }

    blobs.set_fail_uploads(true);
    for fd in fds {
        assert_eq!(sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd), Err(Errno::EIO));
    }

    blobs.take_upload_attempts();
    transport.take_published_inodes();

    let err = handle
        .volume_fs()
        .sync_mount()
        .expect_err("sync_mount must fail while blob uploader returns BlobIo");
    assert!(
        matches!(err, VolumeClientError::BlobIo(_)),
        "expected BlobIo error, got: {err:?}"
    );
    let msg = err.to_string();
    assert!(
        msg.contains("5 dirty inode") && msg.contains("unpublished"),
        "expected sync_mount error to report all 5 dirty inodes, got: {msg}"
    );

    let upload_attempts = blobs.take_upload_attempts();
    assert_eq!(
        upload_attempts, 1,
        "sync_mount must stop after the first BlobIo failure and make only one upload attempt, got: {upload_attempts}"
    );
    let published = transport.take_published_inodes();
    assert!(
        published.is_empty(),
        "failed blob upload must not issue Publish RPCs, got: {published:?}"
    );

    // Once the blob uploader recovers, a second sync_mount publishes all five inodes.
    blobs.set_fail_uploads(false);
    handle
        .volume_fs()
        .sync_mount()
        .expect("second sync_mount must publish all five inodes once uploader recovers");
    assert!(handle.take_last_error().is_none());

    for i in 0..5usize {
        let path = format!("/vol/blob_dirty_{i}.txt");
        let expected = format!("blob-dirty-payload-{i}");
        let rfd = sb_b
            .vfs
            .open(
                &sb_b.thread,
                sb_b.ctx,
                &sb_b.fds,
                path.as_bytes(),
                OpenFlags::RDONLY,
                0,
            )
            .unwrap();
        assert_eq!(sb_b.read_all(rfd), expected.as_bytes());
        sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
    }
}

#[test]
fn sync_mount_continues_past_per_inode_version_conflict() {
    let server = SharedMockVolumeServer::new(2006);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    sb_a.vfs
        .mkdir(&sb_a.thread, sb_a.ctx, b"/vol", 0o755)
        .unwrap();

    let transport = CheckedTransport::new(Arc::clone(&server));
    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(2006, JobId::new(20, 9), PlacementEpoch(1))
                .with_extent_conflict_policy(ExtentConflictPolicy::FailClosed),
            SharedCheckedTransport(Arc::clone(&transport)),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let reg = VolumeFsRegistry::new();
    let handle_a = VolumeFs::mount_shared_at(
        &sb_a.vfs,
        &sb_a.thread,
        sb_a.ctx,
        b"/vol",
        mount,
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        reg,
    )
    .unwrap();
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 2006, JobId::new(20, 10));

    let mut fds = Vec::new();
    for i in 0..3usize {
        let path = format!("/vol/c{i}.txt");
        let payload = format!("conflict-test-{i}");
        let fd = sb_a
            .vfs
            .open(
                &sb_a.thread,
                sb_a.ctx,
                &sb_a.fds,
                path.as_bytes(),
                OpenFlags::CREAT | OpenFlags::RDWR,
                0o644,
            )
            .unwrap();
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, fd, payload.as_bytes())
            .unwrap();
        fds.push(fd);
    }

    let c0_st = sb_a
        .vfs
        .stat(&sb_a.thread, sb_a.ctx, b"/vol/c0.txt")
        .unwrap();
    let c0_vol_ino = handle_a.resolve_vol_ino(c0_st.ino).unwrap();

    transport.set_unreachable(true);
    for fd in fds {
        assert_eq!(sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd), Err(Errno::EIO));
    }
    transport.set_unreachable(false);

    transport.set_hook(Some(Arc::new(move |req| {
        if let VolumeRequest::Publish { inode, .. } = *req
            && inode == c0_vol_ino
        {
            return Some(Err(VolumeClientError::ExtentVersionConflict {
                inode,
                file_offset: 0,
                expected: 0,
                actual: 1,
            }));
        }
        None
    })));

    let err = handle_a
        .volume_fs()
        .sync_mount()
        .expect_err("sync_mount must fail for the conflicting inode");
    let msg = err.to_string();
    assert!(
        msg.contains("1 dirty inode") && !msg.contains("3 dirty inode"),
        "expected sync_mount to report 1 remaining dirty inode after publishing the other two, got: {msg}"
    );

    // The other two inodes must have published cleanly despite the conflict on c0.
    for i in 1..3usize {
        let path = format!("/vol/c{i}.txt");
        let expected = format!("conflict-test-{i}");
        let rfd = sb_b
            .vfs
            .open(
                &sb_b.thread,
                sb_b.ctx,
                &sb_b.fds,
                path.as_bytes(),
                OpenFlags::RDONLY,
                0,
            )
            .unwrap();
        assert_eq!(sb_b.read_all(rfd), expected.as_bytes());
        sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
    }
}

#[test]
fn sync_mount_releases_idle_lease_after_repairing_failed_close() {
    let server = SharedMockVolumeServer::new(2007);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    sb_a.vfs
        .mkdir(&sb_a.thread, sb_a.ctx, b"/vol", 0o755)
        .unwrap();

    let transport_a = CheckedTransport::new(Arc::clone(&server));
    let mount_a = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(2007, JobId::new(20, 11), PlacementEpoch(1)),
            SharedCheckedTransport(Arc::clone(&transport_a)),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let reg_a = VolumeFsRegistry::new();
    let handle_a = VolumeFs::mount_shared_at(
        &sb_a.vfs,
        &sb_a.thread,
        sb_a.ctx,
        b"/vol",
        Arc::clone(&mount_a),
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        reg_a,
    )
    .unwrap();
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 2007, JobId::new(20, 12));

    let fd_a = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/lease_release.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    let st = sb_a
        .vfs
        .stat(&sb_a.thread, sb_a.ctx, b"/vol/lease_release.txt")
        .unwrap();
    let vol_ino = handle_a.resolve_vol_ino(st.ino).unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd_a, b"repaired-by-sync-mount")
        .unwrap();

    transport_a.set_unreachable(true);
    assert_eq!(
        sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_a),
        Err(Errno::EIO)
    );
    assert!(
        mount_a.file_lease(vol_ino).is_some(),
        "failed close leaves exclusive file lease held locally"
    );

    transport_a.set_unreachable(false);
    transport_a.take_rpcs();
    handle_a
        .volume_fs()
        .sync_mount()
        .expect("sync_mount must publish dirty inode after outage");

    let rpcs = transport_a.take_rpcs();
    assert!(
        rpcs.contains(&RpcTag::ReleaseLease),
        "sync_mount must send ReleaseLease after publishing an idle repaired inode, got: {rpcs:?}"
    );
    assert!(
        mount_a.file_lease(vol_ino).is_none(),
        "mount must hold no file lease after sync_mount repairs an idle inode"
    );

    // Second mount can open the file for write at once without LeasePendingRecall (EAGAIN).
    let fd_b = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/lease_release.txt",
            OpenFlags::RDWR | OpenFlags::TRUNC,
            0,
        )
        .expect("second mount must open repaired file for write immediately");
    sb_b.vfs
        .write(&sb_b.thread, &sb_b.fds, fd_b, b"written-by-b")
        .unwrap();
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, fd_b).unwrap();
}

const TEST_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

struct BoundedLatch {
    state: Mutex<bool>,
    cv: std::sync::Condvar,
}

impl BoundedLatch {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(false),
            cv: std::sync::Condvar::new(),
        })
    }

    fn signal(&self) {
        let mut ready = self.state.lock().unwrap_or_else(|e| e.into_inner());
        *ready = true;
        self.cv.notify_all();
    }

    fn wait(&self, what: &str) {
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

struct BoundedBarrier {
    target: usize,
    state: Mutex<(usize, bool)>,
    cv: std::sync::Condvar,
}

impl BoundedBarrier {
    fn new(target: usize) -> Arc<Self> {
        Arc::new(Self {
            target,
            state: Mutex::new((0, false)),
            cv: std::sync::Condvar::new(),
        })
    }

    fn abort(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.1 = true;
        self.cv.notify_all();
    }

    fn wait(&self, what: &str) {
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

struct BoundedSlot<T> {
    state: Mutex<(Option<T>, bool)>,
    cv: std::sync::Condvar,
}

impl<T: Copy> BoundedSlot<T> {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new((None, false)),
            cv: std::sync::Condvar::new(),
        })
    }

    fn set(&self, val: T) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.0 = Some(val);
        self.cv.notify_all();
    }

    fn abort(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.1 = true;
        self.cv.notify_all();
    }

    fn wait(&self, what: &str) -> T {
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

struct ReleaseOnDrop<F: FnOnce()> {
    f: Option<F>,
}

impl<F: FnOnce()> ReleaseOnDrop<F> {
    fn new(f: F) -> Self {
        Self { f: Some(f) }
    }

    fn fire(&mut self) {
        if let Some(f) = self.f.take() {
            f();
        }
    }

    fn disarm(&mut self) {
        self.f = None;
    }
}

impl<F: FnOnce()> Drop for ReleaseOnDrop<F> {
    fn drop(&mut self) {
        self.fire();
    }
}

#[test]
fn dir_lease_install_same_epoch_preserves_pending_batch() {
    // Two concurrent acquires answered with the SAME epoch, with a create buffered between the
    // two installs -> create remains in the batch and reaches the service.
    let server = SharedMockVolumeServer::new(2008);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    sb_a.vfs
        .mkdir(&sb_a.thread, sb_a.ctx, b"/vol", 0o755)
        .unwrap();

    let transport = CheckedTransport::new(Arc::clone(&server));
    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(2008, JobId::new(20, 13), PlacementEpoch(1)),
            SharedCheckedTransport(Arc::clone(&transport)),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let reg = VolumeFsRegistry::new();
    let handle_a = VolumeFs::mount_shared_at(
        &sb_a.vfs,
        &sb_a.thread,
        sb_a.ctx,
        b"/vol",
        Arc::clone(&mount),
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        reg,
    )
    .unwrap();
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 2008, JobId::new(20, 14));

    let both_entered = BoundedBarrier::new(2);
    let call_idx = Arc::new(AtomicUsize::new(0));
    let first_grant = BoundedSlot::<(DirLeaseEpoch, InodeId, u32)>::new();
    let release_second = BoundedLatch::new();
    let mut release_guard = ReleaseOnDrop::new({
        let b = Arc::clone(&both_entered);
        let g = Arc::clone(&first_grant);
        let r = Arc::clone(&release_second);
        move || {
            r.signal();
            g.abort();
            b.abort();
        }
    });

    let server_hook = Arc::clone(&server);
    let barrier_hook = Arc::clone(&both_entered);
    let idx_hook = Arc::clone(&call_idx);
    let grant_hook = Arc::clone(&first_grant);
    let release_hook = Arc::clone(&release_second);
    let session_id = mount.session_info().session_id;
    transport.set_hook(Some(Arc::new(move |req| {
        if let VolumeRequest::AcquireDirLease {
            dir_inode,
            reserved_ino_count,
        } = *req
        {
            let my_idx = idx_hook.fetch_add(1, Ordering::AcqRel);
            barrier_hook.wait("both concurrent AcquireDirLease RPCs to enter transport hook");
            if my_idx == 0 {
                let resp = server_hook
                    .handle(VolumeRequestEnvelope {
                        session_id,
                        seq: 9999,
                        request: VolumeRequest::AcquireDirLease {
                            dir_inode,
                            reserved_ino_count,
                        },
                    })
                    .unwrap();
                if let VolumeResponse::DirLeaseGranted {
                    epoch,
                    ino_start,
                    ino_count,
                    ..
                } = resp
                {
                    grant_hook.set((epoch, ino_start, ino_count));
                    return Some(Ok(VolumeResponse::DirLeaseGranted {
                        ownership: Default::default(),
                        epoch,
                        ino_start,
                        ino_count,
                    }));
                }
                unreachable!();
            } else {
                let (epoch, ino_start, ino_count) =
                    grant_hook.wait("first AcquireDirLease grant from server");
                release_hook.wait("main thread to release second AcquireDirLease response");
                return Some(Ok(VolumeResponse::DirLeaseGranted {
                    ownership: Default::default(),
                    epoch,
                    ino_start,
                    ino_count,
                }));
            }
        }
        None
    })));

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let m1 = Arc::clone(&mount);
    let tx1 = done_tx.clone();
    let b1 = Arc::clone(&both_entered);
    let g1 = Arc::clone(&first_grant);
    let r1 = Arc::clone(&release_second);
    let t1 = std::thread::spawn(move || {
        let mut on_abort = ReleaseOnDrop::new(move || {
            r1.signal();
            g1.abort();
            b1.abort();
        });
        let res = m1.acquire_dir_lease(ROOT_INODE).map_err(|e| e.to_string());
        if res.is_ok() {
            on_abort.disarm();
        }
        let _ = tx1.send(res.clone());
        res
    });
    let m2 = Arc::clone(&mount);
    let tx2 = done_tx;
    let b2 = Arc::clone(&both_entered);
    let g2 = Arc::clone(&first_grant);
    let r2 = Arc::clone(&release_second);
    let t2 = std::thread::spawn(move || {
        let mut on_abort = ReleaseOnDrop::new(move || {
            r2.signal();
            g2.abort();
            b2.abort();
        });
        let res = m2.acquire_dir_lease(ROOT_INODE).map_err(|e| e.to_string());
        if res.is_ok() {
            on_abort.disarm();
        }
        let _ = tx2.send(res.clone());
        res
    });

    // Wait for whichever thread won the first acquire to finish installing the lease.
    let epoch_1 = done_rx
        .recv_timeout(TEST_WAIT_TIMEOUT)
        .unwrap_or_else(|e| {
            panic!("timed out waiting for first acquire_dir_lease thread to complete: {e}")
        })
        .unwrap_or_else(|e| panic!("first acquire_dir_lease failed: {e}"));
    assert_eq!(mount.dir_lease(ROOT_INODE), Some(epoch_1));

    // Buffer a create + write under that dir lease BEFORE the second install arrives.
    let fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/buffered_between_installs.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd, b"must-not-be-dropped")
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();

    // Release the second acquire (answered with the SAME epoch).
    release_guard.fire();
    let epoch_2 = done_rx
        .recv_timeout(TEST_WAIT_TIMEOUT)
        .unwrap_or_else(|e| {
            panic!("timed out waiting for second acquire_dir_lease thread to complete: {e}")
        })
        .unwrap_or_else(|e| panic!("second acquire_dir_lease failed: {e}"));
    assert_eq!(t1.join().unwrap().unwrap(), epoch_1);
    assert_eq!(t2.join().unwrap().unwrap(), epoch_1);
    assert_eq!(epoch_2, epoch_1);
    transport.set_hook(None);

    let applied = handle_a.volume_fs().sync_mount().unwrap();
    assert_eq!(
        applied, 1,
        "same-epoch install_lease must preserve the buffered create in the batch"
    );
    assert!(handle_a.take_last_error().is_none());

    let rfd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/buffered_between_installs.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd), b"must-not-be-dropped");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
}

#[test]
fn dir_lease_install_newer_epoch_over_pending_op_records_discard() {
    // A NEWER epoch installed over an older epoch that still has a pending op ->
    // the discarded op is reported by take_last_error().
    let server = SharedMockVolumeServer::new(2009);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol", 0o755).unwrap();

    let transport = CheckedTransport::new(Arc::clone(&server));
    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(2009, JobId::new(20, 15), PlacementEpoch(1)),
            SharedCheckedTransport(Arc::clone(&transport)),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let reg = VolumeFsRegistry::new();
    let handle = VolumeFs::mount_shared_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        b"/vol",
        Arc::clone(&mount),
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        reg,
    )
    .unwrap();

    let both_entered = BoundedBarrier::new(2);
    let call_idx = Arc::new(AtomicUsize::new(0));
    let release_second = BoundedLatch::new();
    let mut release_guard = ReleaseOnDrop::new({
        let b = Arc::clone(&both_entered);
        let r = Arc::clone(&release_second);
        move || {
            r.signal();
            b.abort();
        }
    });

    let barrier_hook = Arc::clone(&both_entered);
    let idx_hook = Arc::clone(&call_idx);
    let release_hook = Arc::clone(&release_second);
    transport.set_hook(Some(Arc::new(move |req| {
        if let VolumeRequest::AcquireDirLease { .. } = *req {
            let my_idx = idx_hook.fetch_add(1, Ordering::AcqRel);
            barrier_hook.wait("both concurrent AcquireDirLease RPCs to enter transport hook");
            if my_idx != 0 {
                release_hook.wait("main thread to release second AcquireDirLease RPC");
            }
            return None;
        }
        None
    })));

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let m1 = Arc::clone(&mount);
    let tx1 = done_tx.clone();
    let b1 = Arc::clone(&both_entered);
    let r1 = Arc::clone(&release_second);
    let t1 = std::thread::spawn(move || {
        let mut on_abort = ReleaseOnDrop::new(move || {
            r1.signal();
            b1.abort();
        });
        let res = m1.acquire_dir_lease(ROOT_INODE).map_err(|e| e.to_string());
        if res.is_ok() {
            on_abort.disarm();
        }
        let _ = tx1.send(res.clone());
        res
    });
    let m2 = Arc::clone(&mount);
    let tx2 = done_tx;
    let b2 = Arc::clone(&both_entered);
    let r2 = Arc::clone(&release_second);
    let t2 = std::thread::spawn(move || {
        let mut on_abort = ReleaseOnDrop::new(move || {
            r2.signal();
            b2.abort();
        });
        let res = m2.acquire_dir_lease(ROOT_INODE).map_err(|e| e.to_string());
        if res.is_ok() {
            on_abort.disarm();
        }
        let _ = tx2.send(res.clone());
        res
    });

    let epoch_1 = done_rx
        .recv_timeout(TEST_WAIT_TIMEOUT)
        .unwrap_or_else(|e| {
            panic!("timed out waiting for first acquire_dir_lease thread to complete: {e}")
        })
        .unwrap_or_else(|e| panic!("first acquire_dir_lease failed: {e}"));
    assert_eq!(mount.dir_lease(ROOT_INODE), Some(epoch_1));

    // Buffer a pending mkdir under the older epoch.
    sb.vfs
        .mkdir(&sb.thread, sb.ctx, b"/vol/lost_by_newer_epoch", 0o755)
        .unwrap();

    // Release the second acquire, which receives a strictly newer epoch from the server.
    release_guard.fire();
    let epoch_2 = done_rx
        .recv_timeout(TEST_WAIT_TIMEOUT)
        .unwrap_or_else(|e| {
            panic!("timed out waiting for second acquire_dir_lease thread to complete: {e}")
        })
        .unwrap_or_else(|e| panic!("second acquire_dir_lease failed: {e}"));
    let _ = t1.join().unwrap().unwrap();
    let _ = t2.join().unwrap().unwrap();
    assert!(epoch_2 > epoch_1);
    transport.set_hook(None);

    let err = handle
        .take_last_error()
        .expect("installing a newer epoch over a pending op must report it in take_last_error()");
    let msg = err.to_string();
    assert!(
        msg.contains("discarded") && msg.contains('1'),
        "expected discarded error naming 1 op, got: {msg}"
    );
}

#[test]
fn sync_mount_waits_for_in_flight_dir_batch_flush_and_reports_failure() {
    // Test both transient disconnect failure and stale-epoch revocation while a batch flush
    // is in flight on another thread.
    for fail_with_stale_epoch in [false, true] {
        let vol_id = if fail_with_stale_epoch { 2011 } else { 2010 };
        let server = SharedMockVolumeServer::new(vol_id);
        let blobs = MockBlobStore::new();
        let sb = SandboxVfs::new();
        sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol", 0o755).unwrap();

        let transport = CheckedTransport::new(Arc::clone(&server));
        let mount = Arc::new(
            SharedVolumeMount::mount(
                MountConfig::new(vol_id, JobId::new(20, vol_id), PlacementEpoch(1)),
                SharedCheckedTransport(Arc::clone(&transport)),
                Arc::clone(&blobs),
                Arc::clone(&blobs),
            )
            .unwrap(),
        );
        let reg = VolumeFsRegistry::new();
        let handle = VolumeFs::mount_shared_at(
            &sb.vfs,
            &sb.thread,
            sb.ctx,
            b"/vol",
            Arc::clone(&mount),
            MountFlags::EMPTY,
            VolumeFsConfig::default(),
            reg,
        )
        .unwrap();

        // Create /vol/sub before acquiring dir leases so ROOT_INODE (1) < sub_ino.
        sb.vfs
            .mkdir(&sb.thread, sb.ctx, b"/vol/sub", 0o755)
            .unwrap();
        let sub_st = sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/sub").unwrap();
        let sub_ino = handle.resolve_vol_ino(sub_st.ino).unwrap();
        assert!(sub_ino > ROOT_INODE);

        mount.acquire_dir_lease(ROOT_INODE).unwrap();
        mount.acquire_dir_lease(sub_ino).unwrap();

        // Queue one op under ROOT_INODE and one op under sub_ino.
        sb.vfs
            .mkdir(&sb.thread, sb.ctx, b"/vol/root_op", 0o755)
            .unwrap();
        sb.vfs
            .mkdir(&sb.thread, sb.ctx, b"/vol/sub/sub_op", 0o755)
            .unwrap();

        let t1_entered = BoundedLatch::new();
        let release_t1 = BoundedLatch::new();
        let t2_flushed_root = BoundedLatch::new();
        let mut release_t1_guard = ReleaseOnDrop::new({
            let rel = Arc::clone(&release_t1);
            move || rel.signal()
        });
        let t1_hook_returning = Arc::new(AtomicBool::new(false));
        let first_sub_flush = Arc::new(AtomicBool::new(true));

        let t1_entered_h = Arc::clone(&t1_entered);
        let release_t1_h = Arc::clone(&release_t1);
        let t2_root_h = Arc::clone(&t2_flushed_root);
        let t1_ret_h = Arc::clone(&t1_hook_returning);
        let first_sub_h = Arc::clone(&first_sub_flush);
        transport.set_hook(Some(Arc::new(move |req| {
            if let VolumeRequest::PublishDirBatch { dir_inode, .. } = *req {
                if dir_inode == sub_ino {
                    if first_sub_h.swap(false, Ordering::AcqRel) {
                        t1_entered_h.signal();
                        release_t1_h
                            .wait("main thread to release in-flight PublishDirBatch(sub_ino)");
                        t1_ret_h.store(true, Ordering::Release);
                    }
                    if fail_with_stale_epoch {
                        return None; // server had lease revoked -> returns StaleLeaseEpoch
                    }
                    return Some(Err(VolumeClientError::Disconnected(
                        "in-flight batch flush failed".into(),
                    )));
                }
                if dir_inode == ROOT_INODE {
                    t2_root_h.signal();
                    return None;
                }
            }
            None
        })));

        // Thread 1 starts flushing sub_ino and pauses inside PublishDirBatch(sub_ino).
        let (t1_tx, t1_rx) = std::sync::mpsc::channel();
        let m1 = Arc::clone(&mount);
        let t1 = std::thread::spawn(move || {
            let res = m1.fsync_dir(sub_ino);
            let _ = t1_tx.send(res);
        });
        t1_entered.wait("thread 1 to enter PublishDirBatch(sub_ino)");

        // Thread 2 calls sync_mount() while Thread 1 is paused inside PublishDirBatch(sub_ino).
        // Because ROOT_INODE < sub_ino, Thread 2 flushes ROOT_INODE first (signaling
        // t2_flushed_root), which proves pending_batch_roots() already ran while Thread 1 was
        // paused, and then Thread 2 must block on sub_ino until Thread 1 finishes.
        let (t2_tx, t2_rx) = std::sync::mpsc::channel();
        let vfs_handle = Arc::clone(handle.volume_fs());
        let t1_ret_obs = Arc::clone(&t1_hook_returning);
        let t2 = std::thread::spawn(move || {
            let res = vfs_handle.sync_mount();
            let saw_t1_finished = t1_ret_obs.load(Ordering::Acquire);
            let _ = t2_tx.send((res, saw_t1_finished));
        });

        t2_flushed_root
            .wait("thread 2 sync_mount() to flush ROOT_INODE before blocking on sub_ino");

        if fail_with_stale_epoch {
            server.revoke_dir_lease(sub_ino);
        }
        release_t1_guard.fire();

        let t1_res = t1_rx.recv_timeout(TEST_WAIT_TIMEOUT).unwrap_or_else(|e| {
            panic!(
                "timed out waiting for thread 1 fsync_dir(sub_ino) to finish (stale={fail_with_stale_epoch}): {e}"
            )
        });
        t1.join().unwrap();
        assert!(
            t1_res.is_err(),
            "in-flight fsync_dir must fail (stale={fail_with_stale_epoch}), got: {t1_res:?}"
        );

        let (t2_res, saw_t1_finished) =
            t2_rx.recv_timeout(TEST_WAIT_TIMEOUT).unwrap_or_else(|e| {
                panic!(
                    "timed out waiting for thread 2 sync_mount() to finish (stale={fail_with_stale_epoch}): {e}"
                )
            });
        t2.join().unwrap();
        transport.set_hook(None);
        assert!(
            saw_t1_finished,
            "sync_mount() must not return before the in-flight batch flush finishes (stale={fail_with_stale_epoch})"
        );
        let err =
            t2_res.expect_err("sync_mount() must return the failure of the in-flight batch flush");
        let msg = err.to_string();
        if fail_with_stale_epoch {
            assert!(
                msg.contains("discarded"),
                "expected discarded op report on stale-epoch failure, got: {msg}"
            );
        } else {
            assert!(
                msg.contains("1 batched dir op") && msg.contains("unpublished"),
                "expected unpublished batched dir op report on disconnect failure, got: {msg}"
            );
        }
    }
}

#[test]
fn volume_fs_flush_all_and_release_idle_and_has_local_symlinks() {
    let server = SharedMockVolumeServer::new(1802);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        1802,
        JobId::new(18, 2),
        false,
    );

    assert!(!handle.has_local_symlinks());
    assert!(!handle.volume_fs().has_local_symlinks());

    sb.vfs
        .mkdir(&sb.thread, sb.ctx, b"/vol/dir", 0o755)
        .unwrap();
    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/dir/data.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, fd, b"payload-for-flush")
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();

    sb.vfs
        .symlink(&sb.thread, sb.ctx, b"data.txt", b"/vol/dir/link")
        .unwrap();
    assert!(!handle.has_local_symlinks());
    assert!(!handle.volume_fs().has_local_symlinks());

    sb.vfs.unlink(&sb.thread, sb.ctx, b"/vol/dir/link").unwrap();
    assert!(!handle.has_local_symlinks());
    assert!(!handle.volume_fs().has_local_symlinks());

    handle.flush_all_and_release_idle().unwrap();
    let snap = handle.export_mount_state();
    assert!(snap.held_dir_leases.is_empty(), "{snap:?}");
    assert!(snap.held_file_leases.is_empty(), "{snap:?}");
    assert!(snap.dirty_inodes.is_empty(), "{snap:?}");
    assert!(snap.open_handles.is_empty(), "{snap:?}");
    assert!(handle.take_last_error().is_none());
}

#[test]
fn no_such_volume_maps_to_typed_error_and_enoent_in_volume_fs() {
    use rvisor_warden_volume::{WireVolumeError, volume_err_to_errno, wire_code};

    // Wire NO_SUCH_VOLUME must map to the typed VolumeClientError::NoSuchVolume, not Remote.
    let typed = VolumeClientError::from_wire_error(WireVolumeError {
        code: wire_code::NO_SUCH_VOLUME,
        message: "no such volume: 700".into(),
    });
    assert_eq!(typed, VolumeClientError::NoSuchVolume(700));
    assert_eq!(volume_err_to_errno(typed), Errno::ENOENT);
    assert_eq!(
        volume_err_to_errno(VolumeClientError::Remote {
            code: wire_code::NO_SUCH_VOLUME,
            message: "no such volume: 700".into(),
        }),
        Errno::ENOENT
    );

    // Also verify end-to-end through a mounted VolumeFs when a transport RPC returns NoSuchVolume.
    struct FailingVolumeTransport {
        inner: Arc<SharedMockVolumeServer>,
        fail_lookups: AtomicUsize,
    }

    impl VolumeTransport for FailingVolumeTransport {
        fn send_request(
            &self,
            env: VolumeRequestEnvelope,
        ) -> Result<VolumeResponse, VolumeClientError> {
            if self.fail_lookups.load(Ordering::Relaxed) > 0
                && matches!(env.request, VolumeRequest::Lookup { .. })
            {
                return Err(VolumeClientError::NoSuchVolume(77));
            }
            self.inner.handle(env)
        }
    }

    let server = SharedMockVolumeServer::new(77);
    let blobs = MockBlobStore::new();
    let transport = Arc::new(FailingVolumeTransport {
        inner: Arc::clone(&server),
        fail_lookups: AtomicUsize::new(0),
    });
    let sb = SandboxVfs::new();
    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol", 0o755).unwrap();
    let mount = SharedVolumeMount::mount(
        MountConfig::new(77, JobId::new(1, 77), PlacementEpoch(1)),
        Arc::clone(&transport),
        Arc::clone(&blobs),
        blobs,
    )
    .expect("mount volume");
    let _handle = VolumeFs::mount_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        b"/vol",
        mount,
        MountFlags::EMPTY,
    )
    .unwrap();

    transport.fail_lookups.store(1, Ordering::Relaxed);
    let err = sb
        .vfs
        .stat(&sb.thread, sb.ctx, b"/vol/blocked")
        .expect_err("NoSuchVolume during lookup must fail stat");
    assert_eq!(err, Errno::ENOENT);
}

#[test]
fn cold_lookup_new_name_racing_rename_cleans_up_after_unlink() {
    let server = SharedMockVolumeServer::new(1863);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    sb.vfs.mkdir(&sb.thread, sb.ctx, b"/vol", 0o755).unwrap();
    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(1863, JobId::new(18, 63), PlacementEpoch(1)),
            SharedCheckedTransport(Arc::clone(&transport)),
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let session_id = mount.session_info().session_id;
    let handle = VolumeFs::mount_shared_at(
        &sb.vfs,
        &sb.thread,
        sb.ctx,
        b"/vol",
        Arc::clone(&mount),
        MountFlags::EMPTY,
        VolumeFsConfig::default(),
        VolumeFsRegistry::new(),
    )
    .unwrap();

    // Helper: create a file, write payload, close, and return its VFS inode number.
    let create_file = |path: &[u8], payload: &[u8]| -> u64 {
        let fd = sb
            .vfs
            .open(
                &sb.thread,
                sb.ctx,
                &sb.fds,
                path,
                OpenFlags::CREAT | OpenFlags::RDWR,
                0o644,
            )
            .unwrap();
        assert_eq!(
            sb.vfs.write(&sb.thread, &sb.fds, fd, payload).unwrap(),
            payload.len()
        );
        let st = sb.vfs.fstat(&sb.thread, &sb.fds, fd).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
        st.ino
    };

    struct ThreadJoinGuard<T, F: FnOnce()> {
        handle: Option<std::thread::JoinHandle<T>>,
        on_drop: Option<F>,
    }

    impl<T, F: FnOnce()> ThreadJoinGuard<T, F> {
        fn new(handle: std::thread::JoinHandle<T>, on_drop: F) -> Self {
            Self {
                handle: Some(handle),
                on_drop: Some(on_drop),
            }
        }

        fn join(mut self) -> T {
            if let Some(f) = self.on_drop.take() {
                f();
            }
            self.handle
                .take()
                .expect("thread handle present")
                .join()
                .expect("thread B must not panic")
        }
    }

    impl<T, F: FnOnce()> Drop for ThreadJoinGuard<T, F> {
        fn drop(&mut self) {
            if let Some(f) = self.on_drop.take() {
                f();
            }
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    // Interleaving 1: pause B's cold Lookup("new_a.txt") before the service answers, run
    // A's rename("old_a.txt" -> "new_a.txt") to completion, then release B's Lookup.
    // On `main`, A's rename has already inserted "new_a.txt" in the local dentry cache, so
    // `lookup_child_pinned` finds the moved dentry under `parent_guard` and discards B's
    // lookup without calling `on_inode_materialized`.
    {
        let payload = b"rename-race-payload-interleaving-1";
        let ino = create_file(b"/vol/old_a.txt", payload);

        let b_in_lookup = BoundedLatch::new();
        let release_b = BoundedLatch::new();
        let paused_once = Arc::new(AtomicBool::new(false));

        let b_in_lookup_h = Arc::clone(&b_in_lookup);
        let release_b_h = Arc::clone(&release_b);
        let paused_once_h = Arc::clone(&paused_once);
        transport.set_hook(Some(Arc::new(move |req| {
            if let VolumeRequest::Lookup { name, .. } = req
                && name == "new_a.txt"
                && !paused_once_h.swap(true, Ordering::AcqRel)
            {
                b_in_lookup_h.signal();
                release_b_h.wait("main thread to release B's Lookup(new_a.txt)");
            }
            None
        })));

        let domain_b = Arc::clone(&sb.domain);
        let vfs_b = Arc::clone(&sb.vfs);
        let ctx_b = sb.ctx;
        let t_b = ThreadJoinGuard::new(
            std::thread::spawn(move || {
                let thread = domain_b.register();
                vfs_b.stat(&thread, ctx_b, b"/vol/new_a.txt")
            }),
            {
                let release_b = Arc::clone(&release_b);
                move || release_b.signal()
            },
        );

        b_in_lookup.wait("thread B to enter Lookup(new_a.txt)");
        sb.vfs
            .rename(&sb.thread, sb.ctx, b"/vol/old_a.txt", b"/vol/new_a.txt", 0)
            .unwrap();
        let b_res = t_b.join();
        transport.set_hook(None);

        let st_b = b_res.expect("thread B stat after completed rename must see moved entry");
        assert_eq!(st_b.ino, ino);

        assert_eq!(
            sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/old_a.txt"),
            Err(Errno::ENOENT)
        );
        let st_new = sb
            .vfs
            .stat(&sb.thread, sb.ctx, b"/vol/new_a.txt")
            .expect("moved file reachable under new name");
        assert_eq!(st_new.ino, ino);

        let rfd = sb
            .vfs
            .open(
                &sb.thread,
                sb.ctx,
                &sb.fds,
                b"/vol/new_a.txt",
                OpenFlags::RDONLY,
                0,
            )
            .unwrap();
        assert_eq!(sb.read_all(rfd), payload);
        sb.vfs.close(&sb.thread, &sb.fds, rfd).unwrap();

        sb.vfs
            .unlink(&sb.thread, sb.ctx, b"/vol/new_a.txt")
            .unwrap();
        assert!(
            !handle.volume_fs().debug_has_inode_bookkeeping(ino),
            "backing tables leaked inode {ino}: {:?}",
            handle.volume_fs().debug_table_counts()
        );
        assert_eq!(handle.volume_fs().debug_table_counts(), (0, 1, 1, 0, 0, 0));
        assert_eq!(handle.volume_fs().debug_pending_lookup_count(), 0);
    }

    // Interleaving 2: pause B's cold Lookup("new_b.txt") before the service answers; let A's
    // Rename RPC commit on the service and pause before returning from `rename_entry_in_backing`
    // (so `entry_meta` still says "old_b.txt"); release B's Lookup and let B finish before A
    // runs `rename_inner` + `on_entry_renamed`. With #1845 on `main`, A holds the pending name
    // mark for "new_b.txt" across `rename_entry_in_backing`, so B's lookup is discarded with
    // ENOENT under `parent_guard` without materializing a second dentry.
    {
        let payload = b"rename-race-payload-interleaving-2";
        let ino = create_file(b"/vol/old_b.txt", payload);

        let b_in_lookup = BoundedLatch::new();
        let release_b = BoundedLatch::new();
        let b_finished = BoundedLatch::new();
        let lookup_paused = Arc::new(AtomicBool::new(false));
        let rename_paused = Arc::new(AtomicBool::new(false));

        let server_h = Arc::clone(&server);
        let b_in_lookup_h = Arc::clone(&b_in_lookup);
        let release_b_h = Arc::clone(&release_b);
        let b_finished_h = Arc::clone(&b_finished);
        let lookup_paused_h = Arc::clone(&lookup_paused);
        let rename_paused_h = Arc::clone(&rename_paused);
        transport.set_hook(Some(Arc::new(move |req| match req {
            VolumeRequest::Lookup { name, .. }
                if name == "new_b.txt" && !lookup_paused_h.swap(true, Ordering::AcqRel) =>
            {
                b_in_lookup_h.signal();
                release_b_h.wait("thread A to finish service Rename before B Lookup");
                None
            }
            VolumeRequest::Rename {
                old_parent,
                old_name,
                new_parent,
                new_name,
            } if old_name == "old_b.txt"
                && new_name == "new_b.txt"
                && !rename_paused_h.swap(true, Ordering::AcqRel) =>
            {
                let res = server_h.handle(VolumeRequestEnvelope {
                    session_id,
                    seq: 9999,
                    request: VolumeRequest::Rename {
                        old_parent: *old_parent,
                        old_name: old_name.clone(),
                        new_parent: *new_parent,
                        new_name: new_name.clone(),
                    },
                });
                release_b_h.signal();
                b_finished_h.wait("thread B to finish lookup before A commits rename locally");
                Some(res)
            }
            _ => None,
        })));

        let domain_b = Arc::clone(&sb.domain);
        let vfs_b = Arc::clone(&sb.vfs);
        let ctx_b = sb.ctx;
        let b_finished_t = Arc::clone(&b_finished);
        let t_b = ThreadJoinGuard::new(
            std::thread::spawn(move || {
                let _done = ReleaseOnDrop::new(move || b_finished_t.signal());
                let thread = domain_b.register();
                vfs_b.stat(&thread, ctx_b, b"/vol/new_b.txt")
            }),
            {
                let release_b = Arc::clone(&release_b);
                let b_finished = Arc::clone(&b_finished);
                move || {
                    release_b.signal();
                    b_finished.signal();
                }
            },
        );

        b_in_lookup.wait("thread B to enter Lookup(new_b.txt)");
        sb.vfs
            .rename(&sb.thread, sb.ctx, b"/vol/old_b.txt", b"/vol/new_b.txt", 0)
            .unwrap();
        let b_res = t_b.join();
        transport.set_hook(None);

        assert_eq!(
            b_res,
            Err(Errno::ENOENT),
            "thread B stat while rename holds the pending name mark must return ENOENT"
        );

        assert_eq!(
            sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/old_b.txt"),
            Err(Errno::ENOENT)
        );
        let st_new = sb
            .vfs
            .stat(&sb.thread, sb.ctx, b"/vol/new_b.txt")
            .expect("moved file reachable under new name");
        assert_eq!(st_new.ino, ino);

        let rfd = sb
            .vfs
            .open(
                &sb.thread,
                sb.ctx,
                &sb.fds,
                b"/vol/new_b.txt",
                OpenFlags::RDONLY,
                0,
            )
            .unwrap();
        assert_eq!(sb.read_all(rfd), payload);
        sb.vfs.close(&sb.thread, &sb.fds, rfd).unwrap();

        sb.vfs
            .unlink(&sb.thread, sb.ctx, b"/vol/new_b.txt")
            .unwrap();
        assert!(
            !handle.volume_fs().debug_has_inode_bookkeeping(ino),
            "backing tables leaked inode {ino}: {:?}",
            handle.volume_fs().debug_table_counts()
        );
        assert_eq!(handle.volume_fs().debug_table_counts(), (0, 1, 1, 0, 0, 0));
        assert_eq!(handle.volume_fs().debug_pending_lookup_count(), 0);
    }

    // Interleaving 3: pause B's cold Lookup("new_c.txt"), run A's rename, let a second mount
    // update attributes of "new_c.txt", then release B. `lookup_child_pinned` discards B's
    // lookup via `find_child_under_parent_lock` without `on_inode_materialized`. Because B's
    // discarded lookup must NOT overwrite `entry_meta`, the next `stat("/vol/new_c.txt")`
    // still revalidates false and refreshes the inode's size to `updated_payload.len()`.
    // When the second mount then unlinks "new_c.txt" and `sb` purges the stale dentry (freeing
    // the inode via `on_inode_free_with_thread` without `on_entry_removed`), nothing may leak.
    {
        let sb_remote = SandboxVfs::new();
        let _remote_handle =
            sb_remote.mount_volume(b"/vol", &server, &blobs, 1863, JobId::new(18, 64));

        let ino = create_file(b"/vol/old_c.txt", b"v1");

        let b_in_lookup = BoundedLatch::new();
        let release_b = BoundedLatch::new();
        let paused_once = Arc::new(AtomicBool::new(false));

        let b_in_lookup_h = Arc::clone(&b_in_lookup);
        let release_b_h = Arc::clone(&release_b);
        let paused_once_h = Arc::clone(&paused_once);
        transport.set_hook(Some(Arc::new(move |req| {
            if let VolumeRequest::Lookup { name, .. } = req
                && name == "new_c.txt"
                && !paused_once_h.swap(true, Ordering::AcqRel)
            {
                b_in_lookup_h.signal();
                release_b_h.wait("main thread to release B's Lookup(new_c.txt)");
            }
            None
        })));

        let domain_b = Arc::clone(&sb.domain);
        let vfs_b = Arc::clone(&sb.vfs);
        let ctx_b = sb.ctx;
        let t_b = ThreadJoinGuard::new(
            std::thread::spawn(move || {
                let thread = domain_b.register();
                vfs_b.stat(&thread, ctx_b, b"/vol/new_c.txt")
            }),
            {
                let release_b = Arc::clone(&release_b);
                move || release_b.signal()
            },
        );

        b_in_lookup.wait("thread B to enter Lookup(new_c.txt)");
        sb.vfs
            .rename(&sb.thread, sb.ctx, b"/vol/old_c.txt", b"/vol/new_c.txt", 0)
            .unwrap();

        // Second mount modifies the moved file so B's Lookup returns updated attributes.
        let r_fd = sb_remote
            .vfs
            .open(
                &sb_remote.thread,
                sb_remote.ctx,
                &sb_remote.fds,
                b"/vol/new_c.txt",
                OpenFlags::RDWR | OpenFlags::TRUNC,
                0,
            )
            .unwrap();
        let updated_payload = b"v2-updated-by-remote";
        assert_eq!(
            sb_remote
                .vfs
                .write(&sb_remote.thread, &sb_remote.fds, r_fd, updated_payload)
                .unwrap(),
            updated_payload.len()
        );
        sb_remote
            .vfs
            .close(&sb_remote.thread, &sb_remote.fds, r_fd)
            .unwrap();

        let b_res = t_b.join();
        transport.set_hook(None);

        let st_b = b_res.expect("thread B stat after completed rename must see moved entry");
        assert_eq!(st_b.ino, ino);

        assert_eq!(
            sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/old_c.txt"),
            Err(Errno::ENOENT)
        );
        let st_refreshed = sb
            .vfs
            .stat(&sb.thread, sb.ctx, b"/vol/new_c.txt")
            .expect("moved file stat must succeed");
        assert_eq!(st_refreshed.ino, ino);
        assert_eq!(
            st_refreshed.size,
            updated_payload.len() as u64,
            "stat after discarded lookup must revalidate false and refresh remote size"
        );
        let rfd = sb
            .vfs
            .open(
                &sb.thread,
                sb.ctx,
                &sb.fds,
                b"/vol/new_c.txt",
                OpenFlags::RDONLY,
                0,
            )
            .unwrap();
        assert_eq!(sb.read_all(rfd), updated_payload);
        sb.vfs.close(&sb.thread, &sb.fds, rfd).unwrap();

        // Remote unlink + local stat purges the stale dentry and frees the inode via
        // `on_inode_free_with_thread` without `on_entry_removed`.
        sb_remote
            .vfs
            .unlink(&sb_remote.thread, sb_remote.ctx, b"/vol/new_c.txt")
            .unwrap();
        assert_eq!(
            sb.vfs.stat(&sb.thread, sb.ctx, b"/vol/new_c.txt"),
            Err(Errno::ENOENT)
        );
        assert!(
            !handle.volume_fs().debug_has_inode_bookkeeping(ino),
            "backing tables leaked inode {ino} after remote-unlink purge: {:?}",
            handle.volume_fs().debug_table_counts()
        );
        assert_eq!(handle.volume_fs().debug_table_counts(), (0, 1, 1, 0, 0, 0));
        assert_eq!(handle.volume_fs().debug_pending_lookup_count(), 0);
    }

    assert!(handle.take_last_error().is_none());
}

// ---------------------------------------------------------------------------
// Issue #1790: VolumeFs truncate-only and write+truncate sequences under dir lease vs non-dir-lease
// ---------------------------------------------------------------------------

fn vfs_verify_second_mount(sb_b: &SandboxVfs, path: &[u8], expected: &[u8], context: &str) {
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

type SharedMockMount = SharedVolumeMount<MockTransport, Arc<MockBlobStore>, Arc<MockBlobStore>>;

fn vfs_mount_shared_with_handle(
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

#[test]
fn vfs_dir_lease_truncate_only_publishes_size() {
    for use_sync_mount in [false, true] {
        for close_before_flush in [true, false] {
            for target_size in [4096u64, 5000u64, 16384u64] {
                let server = SharedMockVolumeServer::new(501);
                let blobs = MockBlobStore::new();
                let sb_a = SandboxVfs::new();
                let sb_b = SandboxVfs::new();

                let (mount_a, handle_a) = vfs_mount_shared_with_handle(
                    &sb_a,
                    b"/vol",
                    &server,
                    &blobs,
                    501,
                    JobId::new(1, 1),
                );
                let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 501, JobId::new(1, 2));

                mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
                let path_str = format!("/vol/trunc_only_{target_size}.bin");
                let path = path_str.as_bytes();
                let fd = sb_a
                    .vfs
                    .open(
                        &sb_a.thread,
                        sb_a.ctx,
                        &sb_a.fds,
                        path,
                        OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                        0o644,
                    )
                    .unwrap();
                sb_a.vfs
                    .ftruncate(&sb_a.thread, &sb_a.fds, fd, target_size)
                    .unwrap();
                assert_eq!(
                    sb_a.vfs.fstat(&sb_a.thread, &sb_a.fds, fd).unwrap().size,
                    target_size
                );
                assert_eq!(
                    sb_a.vfs.stat(&sb_a.thread, sb_a.ctx, path).unwrap().size,
                    target_size
                );
                let expected = vec![0u8; target_size as usize];
                sb_a.vfs
                    .lseek(&sb_a.thread, &sb_a.fds, fd, SeekFrom::Start(0))
                    .unwrap();
                assert_eq!(sb_a.read_all(fd), expected);

                if close_before_flush {
                    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
                }

                if use_sync_mount {
                    handle_a.volume_fs().sync_mount().unwrap();
                } else {
                    handle_a.sync_root().unwrap();
                }

                let ctx = format!(
                    "vfs dir_lease truncate-only (sync_mount={use_sync_mount}, close={close_before_flush}, size={target_size})"
                );
                vfs_verify_second_mount(&sb_b, path, &expected, &ctx);

                if !close_before_flush {
                    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
                }
            }
        }
    }
}

#[test]
fn vfs_dir_lease_write_extend_shrink_and_reextend() {
    for use_sync_mount in [false, true] {
        for close_before_flush in [true, false] {
            let server = SharedMockVolumeServer::new(502);
            let blobs = MockBlobStore::new();
            let sb_a = SandboxVfs::new();
            let sb_b = SandboxVfs::new();

            let (mount_a, handle_a) = vfs_mount_shared_with_handle(
                &sb_a,
                b"/vol",
                &server,
                &blobs,
                502,
                JobId::new(1, 1),
            );
            let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 502, JobId::new(1, 2));

            mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
            let flush = || {
                if use_sync_mount {
                    handle_a.volume_fs().sync_mount().unwrap();
                } else {
                    handle_a.sync_root().unwrap();
                }
            };

            // 1. Write 100 bytes then extend to 10000.
            {
                let path = b"/vol/w_ext.bin";
                let fd = sb_a
                    .vfs
                    .open(
                        &sb_a.thread,
                        sb_a.ctx,
                        &sb_a.fds,
                        path,
                        OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                        0o644,
                    )
                    .unwrap();
                assert_eq!(
                    sb_a.vfs
                        .write(&sb_a.thread, &sb_a.fds, fd, &[0xABu8; 100])
                        .unwrap(),
                    100
                );
                sb_a.vfs
                    .ftruncate(&sb_a.thread, &sb_a.fds, fd, 10000)
                    .unwrap();
                if close_before_flush {
                    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
                }
                flush();
                let mut expected = vec![0u8; 10000];
                expected[..100].fill(0xAB);
                vfs_verify_second_mount(
                    &sb_b,
                    path,
                    &expected,
                    &format!(
                        "vfs dir_lease write+extend (sync_mount={use_sync_mount}, close={close_before_flush})"
                    ),
                );
                if !close_before_flush {
                    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
                }
            }

            // 2. Write 10000 bytes then shrink to 100, and separately shrink to 0.
            for target_size in [100u64, 0u64] {
                let path_str = format!("/vol/w_shrink_{target_size}.bin");
                let path = path_str.as_bytes();
                let fd = sb_a
                    .vfs
                    .open(
                        &sb_a.thread,
                        sb_a.ctx,
                        &sb_a.fds,
                        path,
                        OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                        0o644,
                    )
                    .unwrap();
                let payload: Vec<u8> = (0..10000).map(|i| (i % 251) as u8).collect();
                assert_eq!(
                    sb_a.vfs
                        .write(&sb_a.thread, &sb_a.fds, fd, &payload)
                        .unwrap(),
                    10000
                );
                sb_a.vfs
                    .ftruncate(&sb_a.thread, &sb_a.fds, fd, target_size)
                    .unwrap();
                if close_before_flush {
                    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
                }
                flush();
                vfs_verify_second_mount(
                    &sb_b,
                    path,
                    &payload[..target_size as usize],
                    &format!(
                        "vfs dir_lease write+shrink {target_size} (sync_mount={use_sync_mount}, close={close_before_flush})"
                    ),
                );
                if !close_before_flush {
                    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
                }
            }

            // 3. Write 10000 -> shrink 100 -> extend 8192 (no stale bytes).
            {
                let path = b"/vol/shrink_ext.bin";
                let fd = sb_a
                    .vfs
                    .open(
                        &sb_a.thread,
                        sb_a.ctx,
                        &sb_a.fds,
                        path,
                        OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                        0o644,
                    )
                    .unwrap();
                assert_eq!(
                    sb_a.vfs
                        .write(&sb_a.thread, &sb_a.fds, fd, &vec![0xEFu8; 10000])
                        .unwrap(),
                    10000
                );
                sb_a.vfs
                    .ftruncate(&sb_a.thread, &sb_a.fds, fd, 100)
                    .unwrap();
                sb_a.vfs
                    .ftruncate(&sb_a.thread, &sb_a.fds, fd, 8192)
                    .unwrap();
                if close_before_flush {
                    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
                }
                flush();
                let mut expected = vec![0u8; 8192];
                expected[..100].fill(0xEF);
                vfs_verify_second_mount(
                    &sb_b,
                    path,
                    &expected,
                    &format!(
                        "vfs dir_lease shrink(100)+extend(8192) (sync_mount={use_sync_mount}, close={close_before_flush})"
                    ),
                );
                if !close_before_flush {
                    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
                }
            }

            // 4. Write 100 -> shrink 0 -> extend 4096 (dirty_pages cleared, then size-only extend).
            {
                let path = b"/vol/shrink0_ext.bin";
                let fd = sb_a
                    .vfs
                    .open(
                        &sb_a.thread,
                        sb_a.ctx,
                        &sb_a.fds,
                        path,
                        OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                        0o644,
                    )
                    .unwrap();
                assert_eq!(
                    sb_a.vfs
                        .write(&sb_a.thread, &sb_a.fds, fd, &[0xCCu8; 100])
                        .unwrap(),
                    100
                );
                sb_a.vfs.ftruncate(&sb_a.thread, &sb_a.fds, fd, 0).unwrap();
                sb_a.vfs
                    .ftruncate(&sb_a.thread, &sb_a.fds, fd, 4096)
                    .unwrap();
                if close_before_flush {
                    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
                }
                flush();
                vfs_verify_second_mount(
                    &sb_b,
                    path,
                    &vec![0u8; 4096],
                    &format!(
                        "vfs dir_lease shrink(0)+extend(4096) (sync_mount={use_sync_mount}, close={close_before_flush})"
                    ),
                );
                if !close_before_flush {
                    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
                }
            }
        }
    }
}

#[test]
fn vfs_no_dir_lease_truncate_sequences_comparison() {
    for close_before_flush in [true, false] {
        let server = SharedMockVolumeServer::new(503);
        let blobs = MockBlobStore::new();
        let sb_a = SandboxVfs::new();
        let sb_b = SandboxVfs::new();

        let (_mount_a, handle_a) =
            vfs_mount_shared_with_handle(&sb_a, b"/vol", &server, &blobs, 503, JobId::new(1, 1));
        let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 503, JobId::new(1, 2));

        // 1. Truncate-only: 4096, 5000, 16384.
        for sz in [4096u64, 5000u64, 16384u64] {
            let path_str = format!("/vol/plain_trunc_{sz}.bin");
            let path = path_str.as_bytes();
            let fd = sb_a
                .vfs
                .open(
                    &sb_a.thread,
                    sb_a.ctx,
                    &sb_a.fds,
                    path,
                    OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                    0o644,
                )
                .unwrap();
            sb_a.vfs.ftruncate(&sb_a.thread, &sb_a.fds, fd, sz).unwrap();
            if close_before_flush {
                sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
            }
            handle_a.volume_fs().sync_mount().unwrap();
            vfs_verify_second_mount(
                &sb_b,
                path,
                &vec![0u8; sz as usize],
                &format!("vfs no-dir-lease truncate-only {sz} (close={close_before_flush})"),
            );
            if !close_before_flush {
                sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
            }
        }

        // 2. Write 100 then extend to 10000.
        {
            let path = b"/vol/plain_w_ext.bin";
            let fd = sb_a
                .vfs
                .open(
                    &sb_a.thread,
                    sb_a.ctx,
                    &sb_a.fds,
                    path,
                    OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                    0o644,
                )
                .unwrap();
            sb_a.vfs
                .write(&sb_a.thread, &sb_a.fds, fd, &[0xABu8; 100])
                .unwrap();
            sb_a.vfs
                .ftruncate(&sb_a.thread, &sb_a.fds, fd, 10000)
                .unwrap();
            if close_before_flush {
                sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
            }
            handle_a.volume_fs().sync_mount().unwrap();
            let mut expected = vec![0u8; 10000];
            expected[..100].fill(0xAB);
            vfs_verify_second_mount(
                &sb_b,
                path,
                &expected,
                &format!("vfs no-dir-lease write+extend (close={close_before_flush})"),
            );
            if !close_before_flush {
                sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
            }
        }

        // 3. Write 10000 then shrink to 100 and to 0.
        for sz in [100u64, 0u64] {
            let path_str = format!("/vol/plain_w_shrink_{sz}.bin");
            let path = path_str.as_bytes();
            let fd = sb_a
                .vfs
                .open(
                    &sb_a.thread,
                    sb_a.ctx,
                    &sb_a.fds,
                    path,
                    OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                    0o644,
                )
                .unwrap();
            let payload: Vec<u8> = (0..10000).map(|i| (i % 251) as u8).collect();
            sb_a.vfs
                .write(&sb_a.thread, &sb_a.fds, fd, &payload)
                .unwrap();
            sb_a.vfs.ftruncate(&sb_a.thread, &sb_a.fds, fd, sz).unwrap();
            if close_before_flush {
                sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
            }
            handle_a.volume_fs().sync_mount().unwrap();
            vfs_verify_second_mount(
                &sb_b,
                path,
                &payload[..sz as usize],
                &format!("vfs no-dir-lease write+shrink {sz} (close={close_before_flush})"),
            );
            if !close_before_flush {
                sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
            }
        }

        // 4. Write 10000 -> shrink 100 -> extend 8192 (both before fsync and after fsync).
        for intermediate_fsync in [false, true] {
            let path_str = format!("/vol/plain_shrink_ext_{intermediate_fsync}.bin");
            let path = path_str.as_bytes();
            let fd = sb_a
                .vfs
                .open(
                    &sb_a.thread,
                    sb_a.ctx,
                    &sb_a.fds,
                    path,
                    OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                    0o644,
                )
                .unwrap();
            sb_a.vfs
                .write(&sb_a.thread, &sb_a.fds, fd, &vec![0xEFu8; 10000])
                .unwrap();
            if intermediate_fsync {
                sb_a.vfs
                    .fsync(&sb_a.thread, &sb_a.fds, fd as i32, false)
                    .unwrap();
            }
            sb_a.vfs
                .ftruncate(&sb_a.thread, &sb_a.fds, fd, 100)
                .unwrap();
            sb_a.vfs
                .ftruncate(&sb_a.thread, &sb_a.fds, fd, 8192)
                .unwrap();
            if close_before_flush {
                sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
            }
            handle_a.volume_fs().sync_mount().unwrap();
            let mut expected = vec![0u8; 8192];
            expected[..100].fill(0xEF);
            vfs_verify_second_mount(
                &sb_b,
                path,
                &expected,
                &format!(
                    "vfs no-dir-lease shrink+extend (fsync={intermediate_fsync}, close={close_before_flush})"
                ),
            );
            if !close_before_flush {
                sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
            }
        }

        // 5. Write 100 -> shrink 0 -> extend 4096.
        {
            let path = b"/vol/plain_shrink0_ext.bin";
            let fd = sb_a
                .vfs
                .open(
                    &sb_a.thread,
                    sb_a.ctx,
                    &sb_a.fds,
                    path,
                    OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                    0o644,
                )
                .unwrap();
            sb_a.vfs
                .write(&sb_a.thread, &sb_a.fds, fd, &[0xCCu8; 100])
                .unwrap();
            sb_a.vfs.ftruncate(&sb_a.thread, &sb_a.fds, fd, 0).unwrap();
            sb_a.vfs
                .ftruncate(&sb_a.thread, &sb_a.fds, fd, 4096)
                .unwrap();
            if close_before_flush {
                sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
            }
            handle_a.volume_fs().sync_mount().unwrap();
            vfs_verify_second_mount(
                &sb_b,
                path,
                &vec![0u8; 4096],
                &format!("vfs no-dir-lease shrink0+extend (close={close_before_flush})"),
            );
            if !close_before_flush {
                sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
            }
        }
    }
}

#[test]
fn vfs_finding5_stat_fstat_lseek_reflect_local_size_for_shared_write_dirty_inode() {
    let server = SharedMockVolumeServer::new(504);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();

    let (mount_a, handle_a) =
        vfs_mount_shared_with_handle(&sb_a, b"/vol", &server, &blobs, 504, JobId::new(1, 1));

    let path = b"/vol/shared_dirty_vfs.bin";
    let fd_a = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            path,
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
            0o644,
        )
        .unwrap();
    let st = sb_a.vfs.stat(&sb_a.thread, sb_a.ctx, path).unwrap();
    let vol_ino = handle_a.resolve_vol_ino(st.ino).unwrap();

    // Downgrade mount_a's lease to SharedWrite so getattr takes the fetch_getattr path.
    let h_shared = mount_a
        .open(vol_ino, rvisor_warden_volume::OpenFlags::SHARED_WRITE)
        .unwrap();
    assert_eq!(
        mount_a.file_lease(vol_ino).map(|(m, _)| m),
        Some(LeaseMode::SharedWrite)
    );

    // sb_a writes 5000 bytes locally (unpublished).
    assert_eq!(
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, fd_a, &[0xABu8; 5000])
            .unwrap(),
        5000
    );

    assert_eq!(
        sb_a.vfs.fstat(&sb_a.thread, &sb_a.fds, fd_a).unwrap().size,
        5000,
        "finding5 VFS: fstat under SharedWrite must report local_size"
    );
    assert_eq!(
        sb_a.vfs.stat(&sb_a.thread, sb_a.ctx, path).unwrap().size,
        5000,
        "finding5 VFS: stat under SharedWrite must report local_size"
    );
    assert_eq!(
        sb_a.vfs
            .lseek(&sb_a.thread, &sb_a.fds, fd_a, SeekFrom::End(0))
            .unwrap(),
        5000,
        "finding5 VFS: lseek(SEEK_END) under SharedWrite must report local_size"
    );

    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_a).unwrap();
    mount_a.close(h_shared).unwrap();
}

#[test]
fn vfs_dir_lease_truncate_only_lseek_and_append_before_flush() {
    let server = SharedMockVolumeServer::new(505);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();

    let (mount_a, handle_a) =
        vfs_mount_shared_with_handle(&sb_a, b"/vol", &server, &blobs, 505, JobId::new(1, 1));
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 505, JobId::new(1, 2));

    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let path = b"/vol/trunc_seek_append.bin";
    let fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            path,
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .ftruncate(&sb_a.thread, &sb_a.fds, fd, 4096)
        .unwrap();
    assert_eq!(
        sb_a.vfs
            .lseek(&sb_a.thread, &sb_a.fds, fd, SeekFrom::End(0))
            .unwrap(),
        4096
    );
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();

    // Open O_APPEND before flush and append 16 bytes -> must land at offset 4096..4112.
    let fd_app = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            path,
            OpenFlags::WRONLY | OpenFlags::APPEND,
            0,
        )
        .unwrap();
    assert_eq!(
        sb_a.vfs
            .write(&sb_a.thread, &sb_a.fds, fd_app, &[0x7Eu8; 16])
            .unwrap(),
        16
    );
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_app).unwrap();

    handle_a.volume_fs().sync_mount().unwrap();
    let mut expected = vec![0u8; 4112];
    expected[4096..4112].fill(0x7E);
    vfs_verify_second_mount(
        &sb_b,
        path,
        &expected,
        "vfs dir_lease truncate-only lseek(SEEK_END) + O_APPEND before flush",
    );
}

#[test]
fn vfs_review2_unlinked_open_size_only_dir_lease_file_fsync_before_flush() {
    let server = SharedMockVolumeServer::new(506);
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();

    let (mount_a, handle_a) =
        vfs_mount_shared_with_handle(&sb_a, b"/vol", &server, &blobs, 506, JobId::new(1, 1));
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 506, JobId::new(1, 2));

    mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
    let path = b"/vol/unlinked_size_only_fsync.bin";
    let fd = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            path,
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .ftruncate(&sb_a.thread, &sb_a.fds, fd, 4096)
        .unwrap();
    sb_a.vfs.unlink(&sb_a.thread, sb_a.ctx, path).unwrap();

    sb_a.vfs
        .fsync(&sb_a.thread, &sb_a.fds, fd as i32, false)
        .expect("vfs fsync on open unlinked size-only dir-lease file must succeed");

    assert_eq!(handle_a.volume_fs().sync_mount().unwrap(), 2);
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd).unwrap();
    assert_eq!(
        sb_b.vfs.stat(&sb_b.thread, sb_b.ctx, path).unwrap_err(),
        Errno::ENOENT
    );
}

#[test]
fn vfs_close_reports_lost_dir_lease_size_only_but_succeeds_for_intact_and_unlinked() {
    // 1. Revoked dir lease on a size-only dir-lease file: guest `close(2)` MUST fail with EIO
    //    (matching lost dirty pages and `SharedVolumeMount::close`), and `sync_mount()` still
    //    reports the lost inode at exit.
    {
        let server = SharedMockVolumeServer::new(507);
        let blobs = MockBlobStore::new();
        let sb_a = SandboxVfs::new();
        let (mount_a, handle_a) =
            vfs_mount_shared_with_handle(&sb_a, b"/vol", &server, &blobs, 507, JobId::new(1, 1));

        let dir_epoch = mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let path = b"/vol/lost_size_only_close.bin";
        let fd = sb_a
            .vfs
            .open(
                &sb_a.thread,
                sb_a.ctx,
                &sb_a.fds,
                path,
                OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                0o644,
            )
            .unwrap();
        sb_a.vfs
            .ftruncate(&sb_a.thread, &sb_a.fds, fd, 4096)
            .unwrap();

        server.revoke_dir_lease(ROOT_INODE);
        server.enqueue_dir_recall(JobId::new(1, 1), ROOT_INODE, dir_epoch);
        let _ = handle_a.poll_and_handle_recalls(true).unwrap();

        assert_eq!(
            sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd),
            Err(Errno::EIO),
            "close(2) of size-only file whose dir lease was revoked must report EIO"
        );
        let sync_err = handle_a
            .volume_fs()
            .sync_mount()
            .expect_err("sync_mount must still report the lost size-only inode");
        assert!(
            sync_err
                .to_string()
                .contains("1 dirty inode(s) still unpublished"),
            "unexpected sync_mount error: {sync_err}"
        );
    }

    // 2. Intact dir lease on a size-only dir-lease file: guest `close(2)` MUST succeed with zero
    //    per-file publish RPCs, and `sync_mount()` publishes size 4096.
    {
        let server = SharedMockVolumeServer::new(508);
        let blobs = MockBlobStore::new();
        let sb_a = SandboxVfs::new();
        let sb_b = SandboxVfs::new();
        let (mount_a, handle_a) =
            vfs_mount_shared_with_handle(&sb_a, b"/vol", &server, &blobs, 508, JobId::new(1, 1));
        let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 508, JobId::new(1, 2));

        mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let path = b"/vol/intact_size_only_close.bin";
        let fd = sb_a
            .vfs
            .open(
                &sb_a.thread,
                sb_a.ctx,
                &sb_a.fds,
                path,
                OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                0o644,
            )
            .unwrap();
        sb_a.vfs
            .ftruncate(&sb_a.thread, &sb_a.fds, fd, 4096)
            .unwrap();

        let batches_before = server.publish_dir_batch_count();
        sb_a.vfs
            .close(&sb_a.thread, &sb_a.fds, fd)
            .expect("close(2) of size-only file under intact dir lease must succeed");
        assert_eq!(server.publish_dir_batch_count(), batches_before);

        handle_a.volume_fs().sync_mount().unwrap();
        vfs_verify_second_mount(
            &sb_b,
            path,
            &vec![0u8; 4096],
            "intact dir lease size-only close + sync_mount",
        );
    }

    // 3. Unlinked size-only dir-lease file (both intact batch AND revoked dir lease): guest
    //    `close(2)` MUST succeed, and `flush_all_and_release_idle()` succeeds with empty export.
    for revoke_before_close in [false, true] {
        let vol_id = if revoke_before_close { 510 } else { 509 };
        let server = SharedMockVolumeServer::new(vol_id);
        let blobs = MockBlobStore::new();
        let sb_a = SandboxVfs::new();
        let (mount_a, handle_a) =
            vfs_mount_shared_with_handle(&sb_a, b"/vol", &server, &blobs, vol_id, JobId::new(1, 1));

        let dir_epoch = mount_a.acquire_dir_lease(ROOT_INODE).unwrap();
        let path = b"/vol/unlinked_size_only_close.bin";
        let fd = sb_a
            .vfs
            .open(
                &sb_a.thread,
                sb_a.ctx,
                &sb_a.fds,
                path,
                OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
                0o644,
            )
            .unwrap();
        sb_a.vfs
            .ftruncate(&sb_a.thread, &sb_a.fds, fd, 4096)
            .unwrap();
        sb_a.vfs.unlink(&sb_a.thread, sb_a.ctx, path).unwrap();

        if revoke_before_close {
            server.revoke_dir_lease(ROOT_INODE);
            server.enqueue_dir_recall(JobId::new(1, 1), ROOT_INODE, dir_epoch);
            let _ = handle_a.poll_and_handle_recalls(true).unwrap();
        }

        sb_a.vfs
            .close(&sb_a.thread, &sb_a.fds, fd)
            .expect("close(2) of unlinked size-only file must succeed");
        handle_a
            .flush_all_and_release_idle()
            .expect("stop path must succeed after closing unlinked size-only file");
        let snap = handle_a.export_mount_state();
        assert!(snap.dirty_inodes.is_empty(), "{snap:?}");
        assert!(snap.held_file_leases.is_empty(), "{snap:?}");
        assert!(snap.held_dir_leases.is_empty(), "{snap:?}");
        assert!(snap.open_handles.is_empty(), "{snap:?}");
    }
}

#[test]
fn volume_fs_release_idle_leases_forwards_through_handle_and_fs() {
    let server = SharedMockVolumeServer::new(1820);
    let blobs = MockBlobStore::new();
    let sb = SandboxVfs::new();
    let transport = CheckedTransport::new(Arc::clone(&server));
    let handle = mount_checked_volume(
        &sb,
        b"/vol",
        Arc::clone(&transport),
        &blobs,
        1820,
        JobId::new(18, 20),
        true,
    );

    sb.vfs
        .mkdir(&sb.thread, sb.ctx, b"/vol/sub", 0o755)
        .unwrap();
    let fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.ctx,
            &sb.fds,
            b"/vol/sub/file.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &sb.fds, fd, b"via-vfs-release")
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();

    // Pending dir batch keeps dir lease held across release_idle_leases alone.
    handle.release_idle_leases().unwrap();
    assert!(!handle.export_mount_state().held_dir_leases.is_empty());

    // After sync_mount flushes the batch, VolumeFs::release_idle_leases releases the empty lease.
    handle.volume_fs().sync_mount().unwrap();
    handle.volume_fs().release_idle_leases().unwrap();
    let snap = handle.export_mount_state();
    assert!(snap.held_dir_leases.is_empty(), "{snap:?}");
    assert!(snap.held_file_leases.is_empty(), "{snap:?}");
    assert!(snap.dirty_inodes.is_empty(), "{snap:?}");
    assert!(snap.open_handles.is_empty(), "{snap:?}");
}

struct RecallPollerGuard {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl RecallPollerGuard {
    fn spawn(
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

#[test]
fn volume_fs_file_lease_recall_transparent_retry() {
    let server = SharedMockVolumeServer::new(1901);
    server.enable_recall_enforcement();
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let job_a = JobId::new(19, 1);
    let job_b = JobId::new(19, 2);

    let (mount_a, handle_a) =
        vfs_mount_shared_with_handle(&sb_a, b"/vol", &server, &blobs, 1901, job_a);
    let handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 1901, job_b);
    assert_eq!(
        handle_b.volume_fs().recall_wait_timeout(),
        DEFAULT_RECALL_WAIT_TIMEOUT
    );

    // Mount A creates `/vol/f`, writes bytes while keeping the FD open (holding Exclusive lease).
    let fd_a = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/f",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd_a, b"from-mount-a")
        .unwrap();
    let f_ino = handle_a
        .resolve_vol_ino(
            sb_a.vfs
                .stat(&sb_a.thread, sb_a.ctx, b"/vol/f")
                .unwrap()
                .ino,
        )
        .unwrap();
    assert!(
        mount_a.file_lease(f_ino).is_some(),
        "Mount A must hold an exclusive file lease before contention"
    );

    // Background thread delays ~35 ms, then polls recalls on Mount A every 10 ms.
    let handled = Arc::new(AtomicUsize::new(0));
    let _poller = RecallPollerGuard::spawn(
        Arc::clone(handle_a.volume_fs()),
        Duration::from_millis(35),
        Duration::from_millis(10),
        Arc::clone(&handled),
    );

    // Mount B opens `/vol/f` for RDWR: must wait transparently across LeasePendingRecall
    // without surfacing EAGAIN, and must observe Mount A's published bytes.
    let fd_b = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/f",
            OpenFlags::RDWR,
            0,
        )
        .expect("VolumeFs open(RDWR) must retry transparently on LeasePendingRecall");
    assert_eq!(sb_b.read_all(fd_b), b"from-mount-a");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, fd_b).unwrap();
    assert!(
        handled.load(Ordering::Acquire) >= 1,
        "Mount A recall poller must have handled at least one file recall"
    );

    // Mount A acquires an exclusive lease on `/vol/g`; Mount B truncates, renames, and unlinks it
    // while the recall poller releases Mount A's lease.
    let fd_g = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/g",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd_g, b"0123456789")
        .unwrap();
    sb_b.vfs
        .truncate(&sb_b.thread, sb_b.ctx, b"/vol/g", 4)
        .expect("VolumeFs truncate must retry transparently on LeasePendingRecall");
    assert_eq!(
        sb_b.vfs
            .stat(&sb_b.thread, sb_b.ctx, b"/vol/g")
            .unwrap()
            .size,
        4
    );

    // Re-acquire exclusive lease on `/vol/g` from Mount A, then Mount B renames and unlinks it.
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd_g, b"xy")
        .unwrap();
    sb_b.vfs
        .rename(&sb_b.thread, sb_b.ctx, b"/vol/g", b"/vol/g_renamed", 0)
        .expect("VolumeFs rename must retry transparently on LeasePendingRecall");
    sb_b.vfs
        .unlink(&sb_b.thread, sb_b.ctx, b"/vol/g_renamed")
        .expect("VolumeFs unlink must retry transparently on LeasePendingRecall");
    assert_eq!(
        sb_b.vfs.stat(&sb_b.thread, sb_b.ctx, b"/vol/g_renamed"),
        Err(Errno::ENOENT)
    );

    let _ = sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_a);
    let _ = sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_g);
}

#[test]
fn volume_fs_dir_lease_recall_transparent_retry() {
    let server = SharedMockVolumeServer::new(1902);
    server.enable_recall_enforcement();
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let job_a = JobId::new(19, 11);
    let job_b = JobId::new(19, 12);

    let (mount_a, handle_a) =
        vfs_mount_shared_with_handle(&sb_a, b"/vol", &server, &blobs, 1902, job_a);
    let _handle_b = sb_b.mount_volume(b"/vol", &server, &blobs, 1902, job_b);

    // Mount A creates `/vol/dir`, acquires a directory lease on it, and buffers a child file.
    sb_a.vfs
        .mkdir(&sb_a.thread, sb_a.ctx, b"/vol/dir", 0o755)
        .unwrap();
    let dir_ino = handle_a
        .resolve_vol_ino(
            sb_a.vfs
                .stat(&sb_a.thread, sb_a.ctx, b"/vol/dir")
                .unwrap()
                .ino,
        )
        .unwrap();
    mount_a.acquire_dir_lease(dir_ino).unwrap();

    let fd_batched = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/dir/batched.txt",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(
            &sb_a.thread,
            &sb_a.fds,
            fd_batched,
            b"buffered-in-dir-lease",
        )
        .unwrap();
    sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_batched).unwrap();
    assert!(
        mount_a.dir_lease(dir_ino).is_some(),
        "Mount A must hold dir lease on /vol/dir"
    );

    // Background poller delays ~35 ms and then polls recalls on Mount A.
    let handled = Arc::new(AtomicUsize::new(0));
    let _poller = RecallPollerGuard::spawn(
        Arc::clone(handle_a.volume_fs()),
        Duration::from_millis(35),
        Duration::from_millis(10),
        Arc::clone(&handled),
    );

    // Mount B performs mkdir, create, rename, and unlink inside `/vol/dir`: all must succeed
    // transparently without surfacing EAGAIN.
    sb_b.vfs
        .mkdir(&sb_b.thread, sb_b.ctx, b"/vol/dir/sub", 0o755)
        .expect("VolumeFs mkdir must retry transparently on DirLeasePendingRecall");
    assert!(
        handled.load(Ordering::Acquire) >= 1,
        "Mount A recall poller must have handled the dir recall"
    );

    // Re-acquire dir lease on `/vol/dir` from Mount A before each contending mutation from B.
    mount_a.acquire_dir_lease(dir_ino).unwrap();
    let fd_b = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/dir/from_b.txt",
            OpenFlags::CREAT | OpenFlags::WRONLY,
            0o644,
        )
        .expect("VolumeFs create must retry transparently on DirLeasePendingRecall");
    sb_b.vfs
        .write(&sb_b.thread, &sb_b.fds, fd_b, b"created-by-b")
        .unwrap();
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, fd_b).unwrap();

    mount_a.acquire_dir_lease(dir_ino).unwrap();
    sb_b.vfs
        .rename(
            &sb_b.thread,
            sb_b.ctx,
            b"/vol/dir/from_b.txt",
            b"/vol/dir/moved_by_b.txt",
            0,
        )
        .expect("VolumeFs rename must retry transparently on DirLeasePendingRecall");

    mount_a.acquire_dir_lease(dir_ino).unwrap();
    sb_b.vfs
        .unlink(&sb_b.thread, sb_b.ctx, b"/vol/dir/moved_by_b.txt")
        .expect("VolumeFs unlink must retry transparently on DirLeasePendingRecall");

    // Mount B also sees Mount A's flushed batched file contents.
    let rfd = sb_b
        .vfs
        .open(
            &sb_b.thread,
            sb_b.ctx,
            &sb_b.fds,
            b"/vol/dir/batched.txt",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(sb_b.read_all(rfd), b"buffered-in-dir-lease");
    sb_b.vfs.close(&sb_b.thread, &sb_b.fds, rfd).unwrap();
}

#[test]
fn volume_fs_recall_wait_timeout_bounded_when_holder_silent() {
    let server = SharedMockVolumeServer::new(1903);
    server.enable_recall_enforcement();
    let blobs = MockBlobStore::new();
    let sb_a = SandboxVfs::new();
    let sb_b = SandboxVfs::new();
    let sb_c = SandboxVfs::new();
    let job_a = JobId::new(19, 21);
    let job_b = JobId::new(19, 22);
    let job_c = JobId::new(19, 23);

    let (_mount_a, handle_a) =
        vfs_mount_shared_with_handle(&sb_a, b"/vol", &server, &blobs, 1903, job_a);

    // Mount A creates `/vol/stuck` and keeps an exclusive file lease with NO recall poller.
    let fd_a = sb_a
        .vfs
        .open(
            &sb_a.thread,
            sb_a.ctx,
            &sb_a.fds,
            b"/vol/stuck",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .unwrap();
    sb_a.vfs
        .write(&sb_a.thread, &sb_a.fds, fd_a, b"held-forever")
        .unwrap();
    let stuck_ino = handle_a
        .resolve_vol_ino(
            sb_a.vfs
                .stat(&sb_a.thread, sb_a.ctx, b"/vol/stuck")
                .unwrap()
                .ino,
        )
        .unwrap();

    // Mount B has a bounded 80 ms recall wait timeout.
    sb_b.vfs
        .mkdir(&sb_b.thread, sb_b.ctx, b"/vol", 0o755)
        .unwrap();
    let mount_b = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(1903, job_b, PlacementEpoch(1)),
            MockTransport {
                server: Arc::clone(&server),
            },
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let handle_b = VolumeFs::mount_shared_at(
        &sb_b.vfs,
        &sb_b.thread,
        sb_b.ctx,
        b"/vol",
        Arc::clone(&mount_b),
        MountFlags::EMPTY,
        VolumeFsConfig::default().with_recall_wait_timeout(Duration::from_millis(80)),
        VolumeFsRegistry::global(),
    )
    .unwrap();
    assert_eq!(
        handle_b.volume_fs().recall_wait_timeout(),
        Duration::from_millis(80)
    );

    // Direct SharedVolumeMount::open still surfaces typed LeasePendingRecall (not swallowed).
    assert!(matches!(
        mount_b.open(
            stuck_ino,
            rvisor_warden_volume::OpenFlags {
                read: false,
                write: true,
                truncate: false,
                append: false,
                requested_lease: None,
            },
        ),
        Err(VolumeClientError::LeasePendingRecall { inode, holder_job_id })
            if inode == stuck_ino && holder_job_id == job_a
    ));

    // Through VolumeFs, open(WRONLY) waits up to ~80 ms and then returns Errno::EAGAIN.
    let start = Instant::now();
    let res = sb_b.vfs.open(
        &sb_b.thread,
        sb_b.ctx,
        &sb_b.fds,
        b"/vol/stuck",
        OpenFlags::WRONLY,
        0,
    );
    let elapsed = start.elapsed();
    assert_eq!(res, Err(Errno::EAGAIN));
    assert!(
        elapsed >= Duration::from_millis(60),
        "expected VolumeFs to wait near the 80 ms timeout, elapsed={elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "expected bounded timeout without hanging, elapsed={elapsed:?}"
    );

    // Mount C with Duration::ZERO fails immediately with Errno::EAGAIN.
    sb_c.vfs
        .mkdir(&sb_c.thread, sb_c.ctx, b"/vol", 0o755)
        .unwrap();
    let mount_c = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(1903, job_c, PlacementEpoch(1)),
            MockTransport {
                server: Arc::clone(&server),
            },
            Arc::clone(&blobs),
            Arc::clone(&blobs),
        )
        .unwrap(),
    );
    let _handle_c = VolumeFs::mount_shared_at(
        &sb_c.vfs,
        &sb_c.thread,
        sb_c.ctx,
        b"/vol",
        mount_c,
        MountFlags::EMPTY,
        VolumeFsConfig::default().with_recall_wait_timeout(Duration::ZERO),
        VolumeFsRegistry::global(),
    )
    .unwrap();
    let start_zero = Instant::now();
    let res_zero = sb_c.vfs.open(
        &sb_c.thread,
        sb_c.ctx,
        &sb_c.fds,
        b"/vol/stuck",
        OpenFlags::WRONLY,
        0,
    );
    assert_eq!(res_zero, Err(Errno::EAGAIN));
    assert!(
        start_zero.elapsed() < Duration::from_millis(100),
        "Duration::ZERO must return EAGAIN immediately"
    );

    let _ = sb_a.vfs.close(&sb_a.thread, &sb_a.fds, fd_a);
}
