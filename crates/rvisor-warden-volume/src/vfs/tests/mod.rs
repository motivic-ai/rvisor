use core::sync::atomic::{AtomicBool, AtomicU64};
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use rvisor_kernel_core::kind::{FsContext, Inode};
use rvisor_kernel_core::{Host, HostRegion, RegionId, init_host};
use rvisor_kernel_fs::abi::is_symlink;
use rvisor_kernel_fs::{BackingEntry, CreateInodeSpec, OpenFlags as FsOpenFlags, Revalidated};
use rvisor_protocol::{BlobId, JobId, LeaderTerm, PlacementEpoch};

use crate::mount::MountConfig;
use crate::proto::{
    DirEntry, OpenFlags as VolOpenFlags, RecallNotice, VolumeRequest, VolumeRequestEnvelope,
    VolumeResponse,
};

use super::*;

mod lifecycle;
mod revalidate_races;

#[repr(C, align(4096))]
#[derive(Clone)]
struct AlignedPage([u8; 4096]);

struct UnitTestHost {
    next_id: AtomicU64,
    monotonic_ns: AtomicU64,
    regions: Mutex<HashMap<RegionId, Box<[AlignedPage]>>>,
}

impl UnitTestHost {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            monotonic_ns: AtomicU64::new(1_000_000_000),
            regions: Mutex::new(HashMap::new()),
        }
    }
}

impl Host for UnitTestHost {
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
        buf.fill(0x5a);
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

fn ensure_unit_host() {
    static HOST: OnceLock<UnitTestHost> = OnceLock::new();
    let h = HOST.get_or_init(UnitTestHost::new);
    let _ = init_host(h);
}

struct StubDirRevokeTransport;

impl VolumeTransport for StubDirRevokeTransport {
    fn send_request(
        &self,
        envelope: VolumeRequestEnvelope,
    ) -> Result<VolumeResponse, VolumeClientError> {
        match envelope.request {
            VolumeRequest::OpenSession { .. } => Ok(VolumeResponse::SessionOpened {
                session_id: 1,
                leader_term: LeaderTerm(1),
                revoked_leases: Vec::new(),
            }),
            VolumeRequest::AcquireDirLease {
                reserved_ino_count, ..
            } => Ok(VolumeResponse::DirLeaseGranted {
                ownership: Default::default(),
                epoch: 1,
                ino_start: 100,
                ino_count: reserved_ino_count.max(1),
            }),
            VolumeRequest::PublishDirBatch {
                dir_inode, epoch, ..
            } => Err(VolumeClientError::StaleLeaseEpoch {
                inode: dir_inode,
                expected: None,
                provided: epoch,
            }),
            other => Err(VolumeClientError::Unsupported(format!(
                "unexpected request in unit test: {other:?}"
            ))),
        }
    }

    fn drain_recalls(&self) -> Result<Vec<RecallNotice>, VolumeClientError> {
        Ok(Vec::new())
    }
}

struct StubBlobs;

impl BlobUploader for StubBlobs {
    fn upload_extent_data(&self, _bytes: &[u8]) -> Result<(BlobId, u32, u32), VolumeClientError> {
        Err(VolumeClientError::Unsupported("no blob upload".into()))
    }

    fn sync_durable(&self) -> Result<(), VolumeClientError> {
        Ok(())
    }
}

impl BlobReader for StubBlobs {
    fn read_extent(
        &self,
        _blob: &BlobId,
        _offset: u32,
        _len: u32,
    ) -> Result<Vec<u8>, VolumeClientError> {
        Err(VolumeClientError::Unsupported("no blob read".into()))
    }
}

struct UnitServerInode {
    attr: InodeAttr,
    children: HashMap<String, InodeId>,
    extents: Vec<crate::proto::Extent>,
}

struct UnitMockServerState {
    next_ino: InodeId,
    next_epoch: u64,
    clock_ms: u64,
    publish_dir_batch_calls: usize,
    inodes: HashMap<InodeId, UnitServerInode>,
    fail_lookup_once: HashSet<InodeId>,
}

struct UnitMockTransport {
    state: Mutex<UnitMockServerState>,
    after_lookup: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl UnitMockTransport {
    fn new() -> Arc<Self> {
        let mut inodes = HashMap::new();
        inodes.insert(
            ROOT_INODE,
            UnitServerInode {
                attr: InodeAttr {
                    symlink_target: None,
                    inode: ROOT_INODE,
                    parent: ROOT_INODE,
                    kind: VolFileKind::Directory,
                    mode: 0o755,
                    uid: 0,
                    gid: 0,
                    size: 0,
                    mtime_unix_ms: 1,
                    atime_unix_ms: 1,
                    nlink: 2,
                },
                children: HashMap::new(),
                extents: Vec::new(),
            },
        );
        Arc::new(Self {
            state: Mutex::new(UnitMockServerState {
                next_ino: 10,
                next_epoch: 1,
                clock_ms: 100,
                publish_dir_batch_calls: 0,
                fail_lookup_once: HashSet::new(),
                inodes,
            }),
            after_lookup: Mutex::new(None),
        })
    }

    fn publish_dir_batch_calls(&self) -> usize {
        self.state.lock().unwrap().publish_dir_batch_calls
    }

    fn mutate_attr(&self, ino: InodeId, f: impl FnOnce(&mut InodeAttr)) {
        let mut st = self.state.lock().unwrap();
        let node = st.inodes.get_mut(&ino).expect("inode exists on server");
        f(&mut node.attr);
    }

    /// The next lookup that resolves to `ino` fails, as one does when the service cannot
    /// be reached: the only way a directory that is still the same one goes stale.
    fn fail_next_lookup_of(&self, ino: InodeId) {
        self.state.lock().unwrap().fail_lookup_once.insert(ino);
    }

    /// Runs `f` once, after the next lookup has its answer and before the caller sees it.
    fn after_next_lookup(&self, f: impl FnOnce() + Send + 'static) {
        *self.after_lookup.lock().unwrap() = Some(Box::new(f));
    }
}

impl VolumeTransport for UnitMockTransport {
    fn send_request(
        &self,
        envelope: VolumeRequestEnvelope,
    ) -> Result<VolumeResponse, VolumeClientError> {
        let mut st = self.state.lock().unwrap();
        let target = match &envelope.request {
            VolumeRequest::Symlink { target, .. } => Some(target.clone()),
            _ => None,
        };
        match envelope.request {
            VolumeRequest::OpenSession { .. } => Ok(VolumeResponse::SessionOpened {
                session_id: 1,
                leader_term: LeaderTerm(1),
                revoked_leases: Vec::new(),
            }),
            VolumeRequest::Create {
                parent,
                name,
                mode,
                uid,
                gid,
                ..
            } => {
                st.clock_ms += 1;
                let now = st.clock_ms;
                let ino = st.next_ino;
                st.next_ino += 1;
                let attr = InodeAttr {
                    symlink_target: None,
                    inode: ino,
                    parent,
                    kind: VolFileKind::Regular,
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
                    UnitServerInode {
                        attr: attr.clone(),
                        children: HashMap::new(),
                        extents: Vec::new(),
                    },
                );
                if let Some(p) = st.inodes.get_mut(&parent) {
                    p.children.insert(name, ino);
                    p.attr.mtime_unix_ms = now;
                }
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
                st.clock_ms += 1;
                let now = st.clock_ms;
                let ino = st.next_ino;
                st.next_ino += 1;
                let attr = InodeAttr {
                    symlink_target: target.clone(),
                    inode: ino,
                    parent,
                    kind: if target.is_some() {
                        VolFileKind::Symlink
                    } else {
                        VolFileKind::Directory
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
                    UnitServerInode {
                        attr: attr.clone(),
                        children: HashMap::new(),
                        extents: Vec::new(),
                    },
                );
                if let Some(p) = st.inodes.get_mut(&parent) {
                    p.children.insert(name, ino);
                    if target.is_none() {
                        p.attr.nlink += 1;
                    }
                    p.attr.mtime_unix_ms = now;
                }
                Ok(VolumeResponse::Attr { attr })
            }
            VolumeRequest::Unlink { parent, name, .. } => {
                st.clock_ms += 1;
                let now = st.clock_ms;
                let child_ino = st
                    .inodes
                    .get_mut(&parent)
                    .and_then(|d| {
                        d.attr.mtime_unix_ms = now;
                        d.children.remove(&name)
                    })
                    .ok_or(VolumeClientError::NotFound(name))?;
                st.inodes.remove(&child_ino);
                Ok(VolumeResponse::Unlinked {
                    deleted_inode: child_ino,
                })
            }
            VolumeRequest::Getattr { inode } => {
                let node = st
                    .inodes
                    .get(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(inode.to_string()))?;
                Ok(VolumeResponse::Getattr {
                    attr: node.attr.clone(),
                    extents: node.extents.clone(),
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
                    .ok_or_else(|| VolumeClientError::NotFound(inode.to_string()))?;
                let extents = node
                    .extents
                    .iter()
                    .filter(|e| after_offset.is_none_or(|off| e.file_offset > off))
                    .cloned()
                    .collect();
                Ok(VolumeResponse::Extents {
                    size: node.attr.size,
                    extents,
                    has_more: false,
                })
            }
            VolumeRequest::Readdir { dir } => {
                let child_ids: Vec<(String, InodeId)> = st
                    .inodes
                    .get(&dir)
                    .ok_or_else(|| VolumeClientError::NotFound(dir.to_string()))?
                    .children
                    .iter()
                    .map(|(n, &id)| (n.clone(), id))
                    .collect();
                let entries = child_ids
                    .into_iter()
                    .filter_map(|(name, inode)| {
                        st.inodes.get(&inode).map(|n| DirEntry {
                            name,
                            inode,
                            kind: n.attr.kind,
                        })
                    })
                    .collect();
                Ok(VolumeResponse::Readdir { entries })
            }
            VolumeRequest::AcquireLease { inode, .. } => {
                let epoch = st.next_epoch;
                st.next_epoch += 1;
                let node = st
                    .inodes
                    .get(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(inode.to_string()))?;
                Ok(VolumeResponse::LeaseGranted {
                    epoch,
                    size: node.attr.size,
                    extents: node.extents.clone(),
                    has_more_extents: false,
                })
            }
            VolumeRequest::ReleaseLease { .. } => Ok(VolumeResponse::Unit),
            VolumeRequest::Publish {
                inode,
                deltas,
                mtime_unix_ms,
                ..
            } => {
                let node = st
                    .inodes
                    .get_mut(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(inode.to_string()))?;
                let mut committed_versions = Vec::new();
                for delta in deltas {
                    let d_start = delta.file_offset;
                    let d_end = d_start.saturating_add(delta.len);
                    if d_end > node.attr.size {
                        node.attr.size = d_end;
                    }
                    let mut max_prev_ver = 0u64;
                    let mut next_extents = Vec::with_capacity(node.extents.len() + 2);
                    for existing in node.extents.drain(..) {
                        let e_start = existing.file_offset;
                        let e_end = e_start.saturating_add(existing.len);
                        if e_end <= d_start || e_start >= d_end {
                            next_extents.push(existing);
                            continue;
                        }
                        max_prev_ver = max_prev_ver.max(existing.version);
                        if e_start < d_start
                            && let crate::proto::ExtentBacking::Blob(slice) = &existing.backing
                        {
                            let left_len = d_start - e_start;
                            next_extents.push(crate::proto::Extent {
                                file_offset: e_start,
                                len: left_len,
                                backing: crate::proto::ExtentBacking::Blob(
                                    crate::proto::BlobSlice {
                                        blob_id: slice.blob_id,
                                        offset: slice.offset,
                                        len: left_len as u32,
                                    },
                                ),
                                version: existing.version,
                            });
                        }
                        if e_end > d_end
                            && let crate::proto::ExtentBacking::Blob(slice) = &existing.backing
                        {
                            let right_rel = (d_end - e_start) as u32;
                            let right_len = e_end - d_end;
                            next_extents.push(crate::proto::Extent {
                                file_offset: d_end,
                                len: right_len,
                                backing: crate::proto::ExtentBacking::Blob(
                                    crate::proto::BlobSlice {
                                        blob_id: slice.blob_id,
                                        offset: slice.offset + right_rel,
                                        len: right_len as u32,
                                    },
                                ),
                                version: existing.version,
                            });
                        }
                    }
                    let new_ver = max_prev_ver + 1;
                    next_extents.push(crate::proto::Extent {
                        file_offset: d_start,
                        len: delta.len,
                        backing: delta.backing,
                        version: new_ver,
                    });
                    next_extents.sort_by_key(|e| e.file_offset);
                    node.extents = next_extents;
                    committed_versions.push((d_start, new_ver));
                }
                node.attr.mtime_unix_ms = mtime_unix_ms.max(node.attr.mtime_unix_ms + 1);
                Ok(VolumeResponse::Publish {
                    new_size: node.attr.size,
                    committed_versions,
                })
            }
            VolumeRequest::Truncate {
                inode,
                new_size,
                mtime_unix_ms,
                ..
            } => {
                let node = st
                    .inodes
                    .get_mut(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(inode.to_string()))?;
                node.attr.size = new_size;
                node.attr.mtime_unix_ms = mtime_unix_ms.max(node.attr.mtime_unix_ms + 1);
                if new_size == 0 {
                    node.extents.clear();
                }
                Ok(VolumeResponse::Attr {
                    attr: node.attr.clone(),
                })
            }
            VolumeRequest::Lookup { parent, name } => {
                let child_ino = *st
                    .inodes
                    .get(&parent)
                    .and_then(|d| d.children.get(&name))
                    .ok_or_else(|| VolumeClientError::NotFound(name.clone()))?;
                if st.fail_lookup_once.remove(&child_ino) {
                    return Err(VolumeClientError::NotFound(name));
                }
                let attr = st
                    .inodes
                    .get(&child_ino)
                    .ok_or(VolumeClientError::NotFound(name))?
                    .attr
                    .clone();
                drop(st);
                if let Some(f) = self.after_lookup.lock().unwrap().take() {
                    f();
                }
                Ok(VolumeResponse::Attr { attr })
            }
            VolumeRequest::Rename {
                old_parent,
                old_name,
                new_parent,
                new_name,
            } => {
                let src_ino = st
                    .inodes
                    .get_mut(&old_parent)
                    .and_then(|d| d.children.remove(&old_name))
                    .ok_or(VolumeClientError::NotFound(old_name))?;
                let replaced = st
                    .inodes
                    .get_mut(&new_parent)
                    .unwrap()
                    .children
                    .insert(new_name, src_ino)
                    .filter(|&r| r != src_ino);
                if let Some(r_ino) = replaced {
                    st.inodes.remove(&r_ino);
                }
                let src = st.inodes.get_mut(&src_ino).unwrap();
                src.attr.parent = new_parent;
                Ok(VolumeResponse::Renamed {
                    attr: src.attr.clone(),
                    replaced_inode: replaced,
                })
            }
            VolumeRequest::AcquireDirLease {
                reserved_ino_count, ..
            } => {
                let count = reserved_ino_count.max(1);
                let epoch = st.next_epoch;
                st.next_epoch += 1;
                let ino_start = 100u64.max(st.next_ino);
                st.next_ino = ino_start + u64::from(count);
                Ok(VolumeResponse::DirLeaseGranted {
                    ownership: Default::default(),
                    epoch,
                    ino_start,
                    ino_count: count,
                })
            }
            VolumeRequest::ReleaseDirLease { .. } => Ok(VolumeResponse::Unit),
            VolumeRequest::PublishDirBatch { ops, .. } => {
                st.publish_dir_batch_calls += 1;
                let mut applied = 0u32;
                for op in ops {
                    let (parent, inode, name, mode, uid, gid, size, mtime_unix_ms, target) =
                        match op {
                            crate::proto::DirBatchOp::CreateFile {
                                parent,
                                inode,
                                name,
                                mode,
                                uid,
                                gid,
                                size,
                                mtime_unix_ms,
                                ..
                            } => (
                                parent,
                                inode,
                                name,
                                mode,
                                uid,
                                gid,
                                size,
                                mtime_unix_ms,
                                None,
                            ),
                            crate::proto::DirBatchOp::Symlink {
                                parent,
                                inode,
                                name,
                                mode,
                                uid,
                                gid,
                                target,
                                mtime_unix_ms,
                            } => (
                                parent,
                                inode,
                                name,
                                mode,
                                uid,
                                gid,
                                target.len() as u64,
                                mtime_unix_ms,
                                Some(target),
                            ),
                            _ => continue,
                        };
                    let attr = InodeAttr {
                        kind: if target.is_some() {
                            VolFileKind::Symlink
                        } else {
                            VolFileKind::Regular
                        },
                        symlink_target: target,
                        inode,
                        parent,
                        mode,
                        uid,
                        gid,
                        size,
                        mtime_unix_ms,
                        atime_unix_ms: mtime_unix_ms,
                        nlink: 1,
                    };
                    st.inodes.insert(
                        inode,
                        UnitServerInode {
                            attr,
                            children: HashMap::new(),
                            extents: Vec::new(),
                        },
                    );
                    st.inodes
                        .get_mut(&parent)
                        .unwrap()
                        .children
                        .insert(name, inode);
                    applied += 1;
                }
                Ok(VolumeResponse::PublishDirBatch { applied })
            }
            other => Err(VolumeClientError::Unsupported(format!(
                "unexpected request in unit test: {other:?}"
            ))),
        }
    }

    fn drain_recalls(&self) -> Result<Vec<RecallNotice>, VolumeClientError> {
        Ok(Vec::new())
    }
}

struct UnitBlobs {
    next_id: AtomicU64,
    blobs: Mutex<HashMap<BlobId, Vec<u8>>>,
}

impl UnitBlobs {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            next_id: AtomicU64::new(1),
            blobs: Mutex::new(HashMap::new()),
        })
    }
}

impl BlobUploader for UnitBlobs {
    fn upload_extent_data(&self, bytes: &[u8]) -> Result<(BlobId, u32, u32), VolumeClientError> {
        use rvisor_protocol::{BlobClass, BlobTag, HashAlgorithm};
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut digest = [0u8; 32];
        digest[0..8].copy_from_slice(&id.to_le_bytes());
        let blob_id = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
            digest,
        );
        self.blobs.lock().unwrap().insert(blob_id, bytes.to_vec());
        Ok((blob_id, 0, bytes.len() as u32))
    }

    fn sync_durable(&self) -> Result<(), VolumeClientError> {
        Ok(())
    }
}

impl BlobReader for UnitBlobs {
    fn read_extent(
        &self,
        blob: &BlobId,
        offset: u32,
        len: u32,
    ) -> Result<Vec<u8>, VolumeClientError> {
        let guard = self.blobs.lock().unwrap();
        let Some(data) = guard.get(blob) else {
            return Ok(Vec::new());
        };
        let start = (offset as usize).min(data.len());
        let end = start.saturating_add(len as usize).min(data.len());
        Ok(data[start..end].to_vec())
    }
}

type UnitMount = SharedVolumeMount<Arc<UnitMockTransport>, Arc<UnitBlobs>, Arc<UnitBlobs>>;

struct UnitBackingFixture {
    transport: Arc<UnitMockTransport>,
    mount: Arc<UnitMount>,
    state: Arc<VolumeFsState>,
    backing: VolumeFsBacking,
    quiescence: Arc<QuiescenceDomain>,
    fs: Arc<Filesystem>,
}

fn make_unit_backing() -> UnitBackingFixture {
    ensure_unit_host();
    let transport = UnitMockTransport::new();
    let blobs = UnitBlobs::new();
    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(500, JobId::new(1, 500), PlacementEpoch(1)),
            Arc::clone(&transport),
            Arc::clone(&blobs),
            blobs,
        )
        .unwrap(),
    );
    let registry = VolumeFsRegistry::new();
    let state = Arc::new(VolumeFsState::new(
        1,
        VolumeFsConfig::compact(),
        Arc::clone(&mount) as Arc<dyn VolumeMountOps>,
    ));
    registry.register_mount(Arc::clone(&state));
    let backing = VolumeFsBacking {
        state: Arc::clone(&state),
        registry,
    };
    let quiescence = QuiescenceDomain::new();
    let fs = {
        let init_thread = quiescence.register();
        Filesystem::new(
            Arc::clone(&quiescence),
            &init_thread,
            FilesystemConfig::compact("test"),
            None,
        )
        .unwrap()
    };
    UnitBackingFixture {
        transport,
        mount,
        state,
        backing,
        quiescence,
        fs,
    }
}

fn commit_lookup(
    backing: &VolumeFsBacking,
    thread: &RegisteredThread,
    fs: &Filesystem,
    looked: &BackingEntry,
) -> Handle<Inode> {
    let handle = alloc_inode_for_entry(fs, thread, looked);
    {
        let pin = thread.pin();
        assert!(
            backing
                .register_or_get_inode(&pin, fs, looked.ino, handle)
                .is_none()
        );
    }
    backing.on_lookup_complete(thread, looked.ino, looked.file_kind);
    backing.on_inode_materialized(looked.ino, handle);
    handle
}

fn create_live_regular(
    backing: &VolumeFsBacking,
    thread: &RegisteredThread,
    name: &[u8],
    handle: Handle<Inode>,
) -> BackingEntry {
    let (spec, _) = backing
        .prepare_regular_file(thread, 0o644)
        .unwrap()
        .unwrap();
    let entry = backing
        .create_entry_in_backing(thread, ROOT_INODE, name, &spec)
        .unwrap()
        .unwrap();
    backing.on_entry_created(
        ROOT_INODE,
        name,
        entry.ino,
        handle,
        entry.mode,
        entry.backend_id,
    );
    entry
}

fn assert_no_bookkeeping_for(
    state: &VolumeFsState,
    vfs_ino: u64,
    vol_ino: InodeId,
    backend_id: u64,
) {
    let guard = state.table.read().unwrap();
    assert!(
        !guard.entry_meta.contains_key(&vfs_ino),
        "entry_meta leaked vfs_ino={vfs_ino}: {:?}",
        guard.entry_meta.get(&vfs_ino)
    );
    assert!(
        !guard.entry_meta.contains_key(&vol_ino),
        "entry_meta leaked vol_ino={vol_ino}: {:?}",
        guard.entry_meta.get(&vol_ino)
    );
    assert!(
        !guard.vfs_to_vol.contains_key(&vfs_ino),
        "vfs_to_vol leaked vfs_ino={vfs_ino}"
    );
    assert!(
        !guard.vfs_to_vol.contains_key(&vol_ino),
        "vfs_to_vol leaked vol_ino={vol_ino}"
    );
    assert!(
        !guard.vol_to_vfs.contains_key(&vol_ino),
        "vol_to_vfs leaked vol_ino={vol_ino}: {:?}",
        guard.vol_to_vfs.get(&vol_ino)
    );
    assert!(
        !guard.live_vol_inodes.contains_key(&vol_ino),
        "live_vol_inodes leaked vol_ino={vol_ino}: {:?}",
        guard.live_vol_inodes.get(&vol_ino)
    );
    if backend_id != 0 {
        assert!(
            !guard.backend_to_vol.contains_key(&backend_id),
            "backend_to_vol leaked backend_id={backend_id}"
        );
    }
    assert!(
        !guard.vol_to_backend.contains_key(&vol_ino),
        "vol_to_backend leaked vol_ino={vol_ino}"
    );
    assert!(
        !guard.pending_lookups.contains_key(&vfs_ino),
        "pending_lookups leaked vfs_ino={vfs_ino}: {:?}",
        guard.pending_lookups.get(&vfs_ino)
    );
    assert!(
        !guard.pending_lookups.contains_key(&vol_ino),
        "pending_lookups leaked vol_ino={vol_ino}: {:?}",
        guard.pending_lookups.get(&vol_ino)
    );
}

fn create_live_dir(
    backing: &VolumeFsBacking,
    thread: &RegisteredThread,
    name: &[u8],
    handle: Handle<Inode>,
) -> BackingEntry {
    let spec = CreateInodeSpec {
        mode: S_IFDIR | 0o755,
        uid: 0,
        gid: 0,
        rdev: 0,
        file_kind: FsFileKind::DIRECTORY,
        backend_id: 0,
        size: 0,
        symlink_target: None,
        evictable: Some(true),
        explicit_ino: None,
        content: Handle::INVALID,
    };
    let entry = backing
        .create_entry_in_backing(thread, ROOT_INODE, name, &spec)
        .unwrap()
        .unwrap();
    backing.on_entry_created(ROOT_INODE, name, entry.ino, handle, entry.mode, 0);
    entry
}

fn alloc_inode_for_entry(
    fs: &Filesystem,
    thread: &RegisteredThread,
    entry: &BackingEntry,
) -> Handle<Inode> {
    let spec = CreateInodeSpec {
        mode: entry.mode,
        uid: entry.uid,
        gid: entry.gid,
        rdev: entry.rdev,
        file_kind: entry.file_kind,
        backend_id: entry.backend_id,
        size: entry.size,
        symlink_target: entry.symlink_target.clone(),
        evictable: Some(true),
        explicit_ino: Some(entry.ino),
        content: Handle::INVALID,
    };
    fs.alloc_inode(thread, &spec)
        .expect("alloc_inode for lookup candidate must succeed")
}
