#![forbid(unsafe_code)]

//! M9 V7 Guest-VFS `VolumeFs` vs `ExtentFs` Workload Benchmark & Smoke Suite.
//!
//! Compares guest POSIX VFS syscalls (`open`, `write`, `pwrite`, `read`, `pread`,
//! `fstat`, `stat`, `mkdir`, `readdir`, `unlink`, `close`) through `rvisor_kernel_fs::Vfs`
//! side-by-side in the same invocation across 3 interleaved trials:
//!
//! - **Column A (`ExtentFs`):** Local ephemeral in-memory overlay (`ExtentFs::new_standalone`
//!   over an empty `MemoryImageSource`) mounted at `/mnt` inside `rvisor_kernel_fs::Vfs`.
//! - **Column B (`VolumeFs` Exclusive + dir-lease, `revalidate=false`):** `VolumeFs` backed by
//!   `SharedVolumeMount` (`VolumeFsyncMode::RemoteDurable`, root dir-lease) ->
//!   `RingVolumeTransport` (`RingPair`) -> `RingVolumePeer` (in-process metadata service) +
//!   durable content-addressed `LocalDirStore` (`rvisor-blob`).
//! - **Column C (`VolumeFs` Exclusive + dir-lease, `revalidate=true`):** Same stack with
//!   default `VolumeFsConfig` (`revalidate_dentries = true` for multi-client coherence).
//! - **Column D (`VolumeFs` unbatched, `revalidate=true`):** Same stack without a directory
//!   lease (per-op metadata RPCs + dentry revalidation).
//!
//! Run the 3-trial `--release` benchmark with:
//! ```sh
//! cargo test --release -p rvisor-warden-volume --test vfs_workload_bench -- --ignored --nocapture --test-threads=1
//! ```

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobId, BlobStore, LocalDirStore};
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_fs::{
    ExtentFs, ExtentFsConfig, FdTable, MemFs, MemoryImageSource, MountFlags, OpenFlags, S_IFDIR,
    S_IFMT, S_IFREG, Vfs,
};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use rvisor_protocol::{JobId, LeaderTerm, PlacementEpoch};
use rvisor_ring::{RingConfig, RingPair, RingPairConfig};
use rvisor_warden_volume::{
    BlobReader, BlobSlice, BlobUploader, DirBatchOp, DirEntry, DirLeaseConfig, DirLeaseEpoch,
    Extent, ExtentBacking, ExtentDelta, ExternalExtentRef, FileKind, InodeAttr, InodeId,
    LeaseEpoch, LeaseMode, LocalLockTable, MountConfig, ROOT_INODE, RingVolumePeer,
    RingVolumeTransport, SessionId, SharedVolumeMount, VolumeClientError, VolumeFs, VolumeFsConfig,
    VolumeFsHandle, VolumeFsRegistry, VolumeFsyncMode, VolumeId, VolumeRequest,
    VolumeRequestEnvelope, VolumeResponse,
};

const PAGE_SIZE: usize = 4096;
const DB_PAGES: usize = 16;
const DB_SIZE: u64 = (DB_PAGES * PAGE_SIZE) as u64;
const JOURNAL_HDR_LEN: usize = 512;

const UNPACK_FILE_SIZES: [usize; 5] = [512, 1024, 2048, 3072, 4096];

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
// RAII TempDir, LocalDirStore Bridge & RingVolumePeer Metadata Service
// ---------------------------------------------------------------------------

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-vfs-bench-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create unique temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct LocalDirBlobBridge {
    store: Arc<LocalDirStore>,
}

impl BlobUploader for LocalDirBlobBridge {
    fn upload_extent_data(&self, bytes: &[u8]) -> Result<(BlobId, u32, u32), VolumeClientError> {
        let (blob_id, _meta) = self
            .store
            .put_data(bytes)
            .map_err(|e| VolumeClientError::BlobIo(e.to_string()))?;
        Ok((blob_id, 0, bytes.len() as u32))
    }
}

impl BlobReader for LocalDirBlobBridge {
    fn read_extent(
        &self,
        blob: &BlobId,
        offset: u32,
        len: u32,
    ) -> Result<Vec<u8>, VolumeClientError> {
        self.store
            .get_range(blob, u64::from(offset), len as usize)
            .map_err(|e| VolumeClientError::BlobIo(e.to_string()))
    }
}

struct BenchInode {
    attr: InodeAttr,
    extents: BTreeMap<u64, Extent>,
    children: BTreeMap<String, InodeId>,
    locks: LocalLockTable,
}

struct BenchServiceState {
    volume_id: VolumeId,
    next_sid: SessionId,
    next_ino: InodeId,
    next_epoch: LeaseEpoch,
    clock_ms: u64,
    sessions: HashMap<SessionId, JobId>,
    inodes: HashMap<InodeId, BenchInode>,
    file_leases: HashMap<InodeId, HashMap<JobId, (LeaseMode, LeaseEpoch)>>,
    dir_leases: HashMap<InodeId, (JobId, DirLeaseEpoch, BTreeSet<InodeId>)>,
}

impl BenchServiceState {
    fn new(volume_id: VolumeId) -> Self {
        let mut inodes = HashMap::new();
        inodes.insert(
            ROOT_INODE,
            BenchInode {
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
            next_sid: 1,
            next_ino: 10,
            next_epoch: 1,
            clock_ms: 100,
            sessions: HashMap::new(),
            inodes,
            file_leases: HashMap::new(),
            dir_leases: HashMap::new(),
        }
    }

    fn next_time_ms(&mut self) -> u64 {
        self.clock_ms += 1;
        self.clock_ms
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

struct BenchVolumeService {
    state: Mutex<BenchServiceState>,
    rpcs: AtomicUsize,
}

impl BenchVolumeService {
    fn new(volume_id: VolumeId) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(BenchServiceState::new(volume_id)),
            rpcs: AtomicUsize::new(0),
        })
    }

    fn rpc_count(&self) -> usize {
        self.rpcs.load(Ordering::Acquire)
    }

    fn handle(&self, env: VolumeRequestEnvelope) -> Result<VolumeResponse, VolumeClientError> {
        self.rpcs.fetch_add(1, Ordering::Relaxed);
        let mut st = self.state.lock().unwrap();

        if let VolumeRequest::OpenSession {
            volume_id, job_id, ..
        } = env.request
        {
            if volume_id != st.volume_id {
                return Err(VolumeClientError::NoSuchVolume(volume_id));
            }
            let sid = st.next_sid;
            st.next_sid += 1;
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

        match env.request {
            VolumeRequest::Lookup { parent, name } => {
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
                    node.extents.retain(|&off, _| off < sz);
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
                let now = st.next_time_ms();
                let parent_node = st
                    .inodes
                    .get(&parent)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("parent {parent}")))?;
                if parent_node.attr.kind != FileKind::Directory {
                    return Err(VolumeClientError::NotDir(parent));
                }
                if let Some(&existing_ino) = parent_node.children.get(&name) {
                    if exclusive {
                        return Err(VolumeClientError::AlreadyExists(name));
                    }
                    return Ok(VolumeResponse::Attr {
                        attr: st.inodes[&existing_ino].attr.clone(),
                    });
                }
                let ino = st.next_ino;
                st.next_ino += 1;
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
                    BenchInode {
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
            } => {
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
                let ino = st.next_ino;
                st.next_ino += 1;
                let attr = InodeAttr {
                    symlink_target: None,
                    inode: ino,
                    parent,
                    kind: FileKind::Directory,
                    mode,
                    uid,
                    gid,
                    size: 0,
                    mtime_unix_ms: now,
                    atime_unix_ms: now,
                    nlink: 2,
                };
                st.inodes.insert(
                    ino,
                    BenchInode {
                        attr: attr.clone(),
                        extents: BTreeMap::new(),
                        children: BTreeMap::new(),
                        locks: LocalLockTable::new(),
                    },
                );
                let p = st.inodes.get_mut(&parent).unwrap();
                p.children.insert(name, ino);
                p.attr.nlink += 1;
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
                    .ok_or_else(|| VolumeClientError::NotFound(format!("parent {parent}")))?
                    .children
                    .get(&name)
                    .ok_or_else(|| VolumeClientError::NotFound(name.clone()))?;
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
                st.inodes.get_mut(&parent).unwrap().children.remove(&name);
                if is_dir {
                    let p = st.inodes.get_mut(&parent).unwrap();
                    p.attr.nlink = p.attr.nlink.saturating_sub(1);
                }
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
                st.inodes
                    .get_mut(&old_parent)
                    .unwrap()
                    .children
                    .remove(&old_name);
                if let Some(r_ino) = replaced
                    && r_ino != src_ino
                {
                    st.inodes.remove(&r_ino);
                }
                st.inodes
                    .get_mut(&new_parent)
                    .unwrap()
                    .children
                    .insert(new_name, src_ino);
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
                mtime_unix_ms,
                ..
            } => {
                let node = st
                    .inodes
                    .get_mut(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {inode}")))?;
                node.attr.size = new_size;
                node.attr.mtime_unix_ms = mtime_unix_ms;
                node.extents.retain(|&off, _| off < new_size);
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
                let epoch = st.next_epoch;
                st.next_epoch += 1;
                st.file_leases
                    .entry(inode)
                    .or_default()
                    .insert(job_id, (mode, epoch));
                Ok(VolumeResponse::LeaseGranted {
                    epoch,
                    size,
                    extents,
                    has_more_extents: false,
                })
            }

            VolumeRequest::ReleaseLease { inode, .. } => {
                if let Some(m) = st.file_leases.get_mut(&inode) {
                    m.remove(&job_id);
                }
                Ok(VolumeResponse::Unit)
            }

            VolumeRequest::Publish {
                inode,
                deltas,
                mtime_unix_ms,
                ..
            } => {
                let node = st
                    .inodes
                    .get_mut(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {inode}")))?;
                let mut new_versions = Vec::with_capacity(deltas.len());
                let mut max_end = node.attr.size;
                for delta in deltas {
                    max_end = max_end.max(delta.file_offset + delta.len);
                    new_versions.push(BenchServiceState::apply_extent_delta(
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
                let vers = node
                    .extents
                    .values()
                    .map(|e| (e.file_offset, e.version))
                    .collect();
                Ok(VolumeResponse::Lock {
                    result,
                    revalidated_size: node.attr.size,
                    extent_versions: vers,
                    extent_versions_truncated: false,
                })
            }

            VolumeRequest::AcquireDirLease {
                dir_inode,
                reserved_ino_count,
            } => {
                let epoch = st.next_epoch;
                st.next_epoch += 1;
                let ino_start = st.next_ino;
                st.next_ino += u64::from(reserved_ino_count);
                st.dir_leases
                    .insert(dir_inode, (job_id, epoch, BTreeSet::new()));
                Ok(VolumeResponse::DirLeaseGranted {
                    ownership: Default::default(),
                    epoch,
                    ino_start,
                    ino_count: reserved_ino_count,
                })
            }

            VolumeRequest::ReleaseDirLease { dir_inode, .. } => {
                st.dir_leases.remove(&dir_inode);
                Ok(VolumeResponse::Unit)
            }

            VolumeRequest::PublishDirBatch { dir_inode, ops, .. } => {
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
                            let mut extent_map = BTreeMap::new();
                            for delta in extents {
                                BenchServiceState::apply_extent_delta(&mut extent_map, delta);
                            }
                            st.inodes.insert(
                                inode,
                                BenchInode {
                                    attr: InodeAttr {
                                        symlink_target: None,
                                        inode,
                                        parent,
                                        kind: FileKind::Regular,
                                        mode,
                                        uid,
                                        gid,
                                        size,
                                        mtime_unix_ms,
                                        atime_unix_ms: mtime_unix_ms,
                                        nlink: 1,
                                    },
                                    extents: extent_map,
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
                        } => {
                            st.inodes.insert(
                                inode,
                                BenchInode {
                                    attr: InodeAttr {
                                        symlink_target: None,
                                        inode,
                                        parent,
                                        kind: FileKind::Directory,
                                        mode,
                                        uid,
                                        gid,
                                        size: 0,
                                        mtime_unix_ms,
                                        atime_unix_ms: mtime_unix_ms,
                                        nlink: 2,
                                    },
                                    extents: BTreeMap::new(),
                                    children: BTreeMap::new(),
                                    locks: LocalLockTable::new(),
                                },
                            );
                            let p = st.inodes.get_mut(&parent).unwrap();
                            p.children.insert(name, inode);
                            p.attr.nlink += 1;
                            if let Some((_, _, nested)) = st.dir_leases.get_mut(&dir_inode) {
                                nested.insert(inode);
                            }
                            applied += 1;
                        }
                        DirBatchOp::Symlink { .. } => {
                            unreachable!("benchmark does not create symlinks")
                        }
                        DirBatchOp::Unlink { parent, name, .. } => {
                            if let Some(ino) = st
                                .inodes
                                .get_mut(&parent)
                                .and_then(|p| p.children.remove(&name))
                            {
                                st.inodes.remove(&ino);
                                st.file_leases.remove(&ino);
                            }
                            applied += 1;
                        }
                        DirBatchOp::Setattr {
                            inode,
                            mode,
                            uid,
                            gid,
                            mtime_unix_ms,
                            ..
                        } => {
                            if let Some(node) = st.inodes.get_mut(&inode) {
                                if let Some(m) = mode {
                                    node.attr.mode = m;
                                }
                                if let Some(u) = uid {
                                    node.attr.uid = u;
                                }
                                if let Some(g) = gid {
                                    node.attr.gid = g;
                                }
                                if let Some(mt) = mtime_unix_ms {
                                    node.attr.mtime_unix_ms = mt;
                                }
                            }
                            applied += 1;
                        }
                    }
                }
                Ok(VolumeResponse::PublishDirBatch { applied })
            }

            VolumeRequest::PollRecalls { .. } => Ok(VolumeResponse::Recalls {
                notices: Vec::new(),
            }),

            other => Err(VolumeClientError::InvalidArgument(format!(
                "unsupported bench request: {other:?}"
            ))),
        }
    }
}

struct VolumeBackendHarness {
    _tmp: TempDir,
    service: Arc<BenchVolumeService>,
    transport: Arc<RingVolumeTransport>,
    peer_thread: Option<JoinHandle<()>>,
    mount: Arc<
        SharedVolumeMount<
            Arc<RingVolumeTransport>,
            Arc<LocalDirBlobBridge>,
            Arc<LocalDirBlobBridge>,
        >,
    >,
}

impl VolumeBackendHarness {
    fn new(label: &str, volume_id: VolumeId, use_dir_lease: bool) -> Self {
        let tmp = TempDir::new(label);
        let blob_dir = tmp.path().join("blobs");
        fs::create_dir_all(&blob_dir).expect("create blob dir");
        let store = Arc::new(LocalDirStore::open(&blob_dir).expect("open LocalDirStore"));

        let service = BenchVolumeService::new(volume_id);
        let ring_cfg = RingPairConfig::symmetric(
            RingConfig::new(512 * 1024, 128 * 1024)
                .expect("valid ring config")
                .with_spin_iters(2048),
        );
        let (client_ep, peer_ep) = RingPair::create(ring_cfg).expect("create RingPair");
        let transport = Arc::new(RingVolumeTransport::with_timeout(
            client_ep,
            Some(Duration::from_secs(30)),
        ));
        let srv_bg = Arc::clone(&service);
        let peer_thread = thread::Builder::new()
            .name(format!("vfs-bench-peer-{volume_id}"))
            .spawn(move || {
                let mut peer = RingVolumePeer::new(peer_ep);
                while let Ok(true) =
                    peer.serve_one(Some(Duration::from_secs(30)), |env| srv_bg.handle(env))
                {
                }
            })
            .expect("spawn RingVolumePeer thread");

        assert_eq!(
            transport.handshake().expect("RVVM handshake"),
            rvisor_warden_volume::VOLUME_PROTO_VERSION,
            "expected current RVVM protocol version"
        );

        let blobs = Arc::new(LocalDirBlobBridge { store });
        let dir_lease_cfg = DirLeaseConfig {
            reserved_ino_count: 2048,
            max_batch_ops: 256,
            max_batch_age: Duration::from_secs(60),
        };
        let cfg = MountConfig::new(volume_id, JobId::new(1, volume_id), PlacementEpoch(1))
            .with_fsync_mode(VolumeFsyncMode::RemoteDurable)
            .with_dir_lease_config(dir_lease_cfg);
        let mount = Arc::new(
            SharedVolumeMount::mount(cfg, Arc::clone(&transport), Arc::clone(&blobs), blobs)
                .expect("mount SharedVolumeMount"),
        );

        if use_dir_lease {
            mount
                .acquire_dir_lease(ROOT_INODE)
                .expect("acquire root dir lease");
        }

        Self {
            _tmp: tmp,
            service,
            transport,
            peer_thread: Some(peer_thread),
            mount,
        }
    }

    fn rpc_count(&self) -> usize {
        self.service.rpc_count()
    }
}

impl Drop for VolumeBackendHarness {
    fn drop(&mut self) {
        self.transport.close();
        if let Some(handle) = self.peer_thread.take() {
            let _ = handle.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Unified Guest-VFS Sandbox Harness (`ExtentFs` and `VolumeFs` mounted at `/mnt`)
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum BenchColumn {
    ExtentFs,
    VolumeFsDirLeaseNoReval,
    VolumeFsDirLeaseReval,
    VolumeFsUnbatchedReval,
}

impl BenchColumn {
    const ALL: [Self; 4] = [
        Self::ExtentFs,
        Self::VolumeFsDirLeaseNoReval,
        Self::VolumeFsDirLeaseReval,
        Self::VolumeFsUnbatchedReval,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::ExtentFs => "ExtentFs (local overlay)",
            Self::VolumeFsDirLeaseNoReval => "VolumeFs (dir-lease, reval=off)",
            Self::VolumeFsDirLeaseReval => "VolumeFs (dir-lease, reval=on)",
            Self::VolumeFsUnbatchedReval => "VolumeFs (unbatched, reval=on)",
        }
    }

    fn is_volume(self) -> bool {
        !matches!(self, Self::ExtentFs)
    }
}

enum MountedTarget {
    Extent(ExtentFs),
    Volume {
        handle: VolumeFsHandle,
        backend: VolumeBackendHarness,
    },
}

struct GuestVfsEnv {
    _domain: Arc<QuiescenceDomain>,
    vfs: Arc<Vfs>,
    _root_mem: MemFs,
    thread: RegisteredThread,
    ctx: Handle<FsContext>,
    fds: Arc<FdTable>,
    target: Option<MountedTarget>,
}

impl GuestVfsEnv {
    fn new(col: BenchColumn, volume_id: VolumeId) -> Self {
        ensure_test_host();
        let domain = QuiescenceDomain::new();
        let thread = domain.register();
        let vfs = Vfs::new(Arc::clone(&domain)).expect("Vfs::new");
        let root_mem = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store()))
            .expect("MemFs::new");
        vfs.mount_root(&thread, root_mem.filesystem(), MountFlags::EMPTY)
            .expect("mount root MemFs");
        let ctx = vfs
            .create_root_fs_context(&thread, 0o022)
            .expect("create_root_fs_context");
        let fds = FdTable::with_default_limit();
        vfs.mkdir(&thread, ctx, b"/mnt", 0o755).expect("mkdir /mnt");

        let target = match col {
            BenchColumn::ExtentFs => {
                let image = MemoryImageSource::builder().build();
                let pool = Arc::new(ExtentPool::new());
                let extent_fs = ExtentFs::new_standalone(
                    Arc::clone(&domain),
                    &thread,
                    image,
                    Arc::clone(vfs.extent_store()),
                    pool,
                    ExtentFsConfig::default(),
                )
                .expect("ExtentFs::new_standalone");
                vfs.mount_at(
                    &thread,
                    ctx,
                    b"/mnt",
                    extent_fs.filesystem(),
                    MountFlags::EMPTY,
                )
                .expect("mount ExtentFs at /mnt");
                MountedTarget::Extent(extent_fs)
            }
            BenchColumn::VolumeFsDirLeaseNoReval => {
                let backend = VolumeBackendHarness::new("dl-noreval", volume_id, true);
                let cfg = VolumeFsConfig::default().with_revalidate_dentries(false);
                let handle = VolumeFs::mount_shared_at(
                    &vfs,
                    &thread,
                    ctx,
                    b"/mnt",
                    Arc::clone(&backend.mount),
                    MountFlags::EMPTY,
                    cfg,
                    VolumeFsRegistry::global(),
                )
                .expect("mount VolumeFs (dir-lease, reval=off)");
                MountedTarget::Volume { handle, backend }
            }
            BenchColumn::VolumeFsDirLeaseReval => {
                let backend = VolumeBackendHarness::new("dl-reval", volume_id, true);
                let cfg = VolumeFsConfig::default();
                let handle = VolumeFs::mount_shared_at(
                    &vfs,
                    &thread,
                    ctx,
                    b"/mnt",
                    Arc::clone(&backend.mount),
                    MountFlags::EMPTY,
                    cfg,
                    VolumeFsRegistry::global(),
                )
                .expect("mount VolumeFs (dir-lease, reval=on)");
                MountedTarget::Volume { handle, backend }
            }
            BenchColumn::VolumeFsUnbatchedReval => {
                let backend = VolumeBackendHarness::new("unbatched", volume_id, false);
                let cfg = VolumeFsConfig::default();
                let handle = VolumeFs::mount_shared_at(
                    &vfs,
                    &thread,
                    ctx,
                    b"/mnt",
                    Arc::clone(&backend.mount),
                    MountFlags::EMPTY,
                    cfg,
                    VolumeFsRegistry::global(),
                )
                .expect("mount VolumeFs (unbatched, reval=on)");
                MountedTarget::Volume { handle, backend }
            }
        };

        Self {
            _domain: domain,
            vfs,
            _root_mem: root_mem,
            thread,
            ctx,
            fds,
            target: Some(target),
        }
    }

    fn rpc_count(&self) -> usize {
        match self.target.as_ref() {
            Some(MountedTarget::Volume { backend, .. }) => backend.rpc_count(),
            _ => 0,
        }
    }

    fn sync_mount(&self) {
        if let Some(MountedTarget::Volume { handle, .. }) = self.target.as_ref() {
            handle
                .volume_fs()
                .sync_mount()
                .expect("VolumeFs::sync_mount");
        }
    }

    fn assert_no_volume_errors(&self) {
        if let Some(MountedTarget::Volume { handle, .. }) = self.target.as_ref() {
            let err = handle.take_last_error();
            assert!(
                err.is_none(),
                "unexpected VolumeFs void-hook error: {err:?}"
            );
        }
    }

    fn write_all(&self, fd: u32, mut data: &[u8]) {
        while !data.is_empty() {
            let n = self
                .vfs
                .write(&self.thread, &self.fds, fd, data)
                .expect("vfs.write");
            assert!(n > 0, "short zero write");
            data = &data[n..];
        }
    }

    fn pwrite_all(&self, fd: u32, mut offset: u64, mut data: &[u8]) {
        while !data.is_empty() {
            let n = self
                .vfs
                .pwrite(&self.thread, &self.fds, fd, offset, data)
                .expect("vfs.pwrite");
            assert!(n > 0, "short zero pwrite");
            offset += n as u64;
            data = &data[n..];
        }
    }

    fn pread_exact(&self, fd: u32, mut offset: u64, mut dst: &mut [u8]) {
        while !dst.is_empty() {
            let n = self
                .vfs
                .pread(&self.thread, &self.fds, fd, offset, dst)
                .expect("vfs.pread");
            assert!(n > 0, "unexpected EOF in pread_exact at offset {offset}");
            offset += n as u64;
            dst = &mut dst[n..];
        }
    }

    fn read_all(&self, fd: u32, buf: &mut Vec<u8>) {
        buf.clear();
        let mut chunk = [0u8; 4096];
        loop {
            let n = self
                .vfs
                .read(&self.thread, &self.fds, fd, &mut chunk)
                .expect("vfs.read");
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    }
}

impl Drop for GuestVfsEnv {
    fn drop(&mut self) {
        if let Some(target) = self.target.take() {
            match target {
                MountedTarget::Extent(extent_fs) => {
                    let _ = self.vfs.umount_at(&self.thread, self.ctx, b"/mnt");
                    let _ = extent_fs.unmount(&self.thread);
                }
                MountedTarget::Volume { handle, backend } => {
                    let _ = handle.unmount(&self.vfs, &self.thread, self.ctx);
                    drop(backend);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Workload 1: SQLite Rollback-Journal Transactions (`DELETE` journal mode)
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug)]
struct SqliteTrialResult {
    elapsed: Duration,
    rpcs: usize,
}

fn fill_db_header(buf: &mut [u8; PAGE_SIZE], tx: u64) {
    buf.fill(0);
    buf[..16].copy_from_slice(b"SQLite format 3\0");
    buf[16..18].copy_from_slice(&(PAGE_SIZE as u16).to_be_bytes());
    buf[24..32].copy_from_slice(&tx.to_le_bytes());
}

fn fill_db_page(buf: &mut [u8; PAGE_SIZE], page_idx: usize, tx: u64) {
    let seed = ((tx as u8).wrapping_mul(37)).wrapping_add(page_idx as u8);
    buf.fill(seed);
    buf[0..8].copy_from_slice(&tx.to_le_bytes());
    buf[8..16].copy_from_slice(&(page_idx as u64).to_le_bytes());
}

fn run_sqlite_rollback_journal(env: &GuestVfsEnv, tx_count: usize) -> SqliteTrialResult {
    let db_path = b"/mnt/app.db";
    let journal_path = b"/mnt/app.db-journal";

    // Seed initial 16-page (64 KiB) database before timing the transaction loop.
    let init_fd = env
        .vfs
        .open(
            &env.thread,
            env.ctx,
            &env.fds,
            db_path,
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o644,
        )
        .expect("create app.db");
    let mut page_buf = [0u8; PAGE_SIZE];
    fill_db_header(&mut page_buf, 0);
    env.write_all(init_fd, &page_buf);
    for p in 1..DB_PAGES {
        fill_db_page(&mut page_buf, p, 0);
        env.write_all(init_fd, &page_buf);
    }
    env.vfs
        .close(&env.thread, &env.fds, init_fd)
        .expect("close initial app.db");
    env.sync_mount();

    let mut hdr_read = [0u8; PAGE_SIZE];
    let mut orig_page = [0u8; PAGE_SIZE];
    let mut journal_buf = vec![0u8; JOURNAL_HDR_LEN + PAGE_SIZE];
    let mut new_hdr = [0u8; PAGE_SIZE];
    let mut new_page = [0u8; PAGE_SIZE];

    let rpcs_before = env.rpc_count();
    let start = Instant::now();

    for tx in 1..=tx_count {
        let page_idx = 1 + ((tx - 1) % (DB_PAGES - 1));
        let page_off = (page_idx * PAGE_SIZE) as u64;

        // 1. Open DB and read header + target page.
        let db_fd = env
            .vfs
            .open(&env.thread, env.ctx, &env.fds, db_path, OpenFlags::RDWR, 0)
            .expect("open app.db");
        env.pread_exact(db_fd, 0, &mut hdr_read);
        env.pread_exact(db_fd, page_off, &mut orig_page);
        let prev_tx = u64::from_le_bytes(hdr_read[24..32].try_into().unwrap());
        assert_eq!(prev_tx, (tx - 1) as u64, "DB header tx counter mismatch");

        // 2. Create rollback journal, write header + original page, fsync(journal), close.
        let j_fd = env
            .vfs
            .open(
                &env.thread,
                env.ctx,
                &env.fds,
                journal_path,
                OpenFlags::CREAT | OpenFlags::RDWR,
                0o644,
            )
            .expect("create app.db-journal");
        journal_buf[..8].copy_from_slice(&0xd9d5_05f9_20a1_63d7u64.to_be_bytes());
        journal_buf[8..16].copy_from_slice(&(tx as u64).to_le_bytes());
        journal_buf[16..24].copy_from_slice(&(page_idx as u64).to_le_bytes());
        journal_buf[JOURNAL_HDR_LEN..].copy_from_slice(&orig_page);
        env.write_all(j_fd, &journal_buf);
        env.vfs
            .fsync(&env.thread, &env.fds, j_fd as i32, false)
            .expect("fsync app.db-journal");
        env.vfs
            .close(&env.thread, &env.fds, j_fd)
            .expect("close app.db-journal");

        // 3. pwrite modified page + updated header into DB, verify fstat, fsync(db), close.
        fill_db_page(&mut new_page, page_idx, tx as u64);
        fill_db_header(&mut new_hdr, tx as u64);
        env.pwrite_all(db_fd, page_off, &new_page);
        env.pwrite_all(db_fd, 0, &new_hdr);
        let st = env
            .vfs
            .fstat(&env.thread, &env.fds, db_fd)
            .expect("fstat app.db");
        assert_eq!(st.size, DB_SIZE);
        env.vfs
            .fsync(&env.thread, &env.fds, db_fd as i32, false)
            .expect("fsync app.db");
        env.vfs
            .close(&env.thread, &env.fds, db_fd)
            .expect("close app.db");

        // 4. Commit by unlinking rollback journal (SQLite DELETE journal mode).
        env.vfs
            .unlink(&env.thread, env.ctx, journal_path)
            .expect("unlink app.db-journal");
    }

    let elapsed = start.elapsed();
    let rpcs = env.rpc_count().saturating_sub(rpcs_before);

    // Post-loop durability & integrity verification.
    let verify_fd = env
        .vfs
        .open(
            &env.thread,
            env.ctx,
            &env.fds,
            db_path,
            OpenFlags::RDONLY,
            0,
        )
        .expect("reopen app.db for verify");
    env.pread_exact(verify_fd, 0, &mut hdr_read);
    assert_eq!(
        u64::from_le_bytes(hdr_read[24..32].try_into().unwrap()),
        tx_count as u64
    );
    let last_page_idx = 1 + ((tx_count - 1) % (DB_PAGES - 1));
    env.pread_exact(
        verify_fd,
        (last_page_idx * PAGE_SIZE) as u64,
        &mut orig_page,
    );
    let mut expected_last = [0u8; PAGE_SIZE];
    fill_db_page(&mut expected_last, last_page_idx, tx_count as u64);
    assert_eq!(orig_page, expected_last, "last modified DB page mismatch");
    env.vfs
        .close(&env.thread, &env.fds, verify_fd)
        .expect("close verify fd");
    env.assert_no_volume_errors();

    SqliteTrialResult { elapsed, rpcs }
}

// ---------------------------------------------------------------------------
// Workload 2: Small-File Unpack + Recursive readdir / stat / readback
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug)]
struct UnpackTrialResult {
    unpack_elapsed: Duration,
    unpack_rpcs: usize,
    verify_elapsed: Duration,
    verify_rpcs: usize,
}

fn expected_small_file_payload(file_idx: usize) -> Vec<u8> {
    let size = UNPACK_FILE_SIZES[file_idx % UNPACK_FILE_SIZES.len()];
    let mut out = vec![0u8; size];
    let tag = (file_idx as u32).to_le_bytes();
    for (i, b) in out.iter_mut().enumerate() {
        *b = tag[i % 4].wrapping_add((i & 0xff) as u8);
    }
    out
}

fn run_small_file_unpack(
    env: &GuestVfsEnv,
    top_dirs: usize,
    sub_dirs_per_top: usize,
    file_count: usize,
) -> UnpackTrialResult {
    let leaf_dir_count = top_dirs * sub_dirs_per_top;
    let payloads: Vec<Vec<u8>> = (0..file_count).map(expected_small_file_payload).collect();

    // Phase 1: Unpack nested directories and small files.
    let unpack_rpcs_before = env.rpc_count();
    let unpack_start = Instant::now();

    env.vfs
        .mkdir(&env.thread, env.ctx, b"/mnt/pkg", 0o755)
        .expect("mkdir /mnt/pkg");

    let mut leaf_paths = Vec::with_capacity(leaf_dir_count);
    for t in 0..top_dirs {
        let top = format!("/mnt/pkg/mod_{t:02}");
        env.vfs
            .mkdir(&env.thread, env.ctx, top.as_bytes(), 0o755)
            .expect("mkdir top dir");
        for s in 0..sub_dirs_per_top {
            let leaf = format!("{top}/sub_{s:02}");
            env.vfs
                .mkdir(&env.thread, env.ctx, leaf.as_bytes(), 0o755)
                .expect("mkdir leaf dir");
            leaf_paths.push(leaf);
        }
    }

    for (i, payload) in payloads.iter().enumerate() {
        let dir = &leaf_paths[i % leaf_dir_count];
        let path = format!("{dir}/f_{i:04}.dat");
        let fd = env
            .vfs
            .open(
                &env.thread,
                env.ctx,
                &env.fds,
                path.as_bytes(),
                OpenFlags::CREAT | OpenFlags::WRONLY,
                0o644,
            )
            .expect("create unpacked file");
        env.write_all(fd, payload);
        env.vfs
            .close(&env.thread, &env.fds, fd)
            .expect("close unpacked file");
    }
    env.sync_mount();

    let unpack_elapsed = unpack_start.elapsed();
    let unpack_rpcs = env.rpc_count().saturating_sub(unpack_rpcs_before);

    // Phase 2: Recursive readdir + stat + full readback verification.
    let verify_rpcs_before = env.rpc_count();
    let verify_start = Instant::now();

    let mut dirs_seen = 0usize;
    let mut files_seen = 0usize;
    let mut stack = vec![String::from("/mnt/pkg")];
    let mut read_buf = Vec::with_capacity(PAGE_SIZE);

    while let Some(dir_path) = stack.pop() {
        let dfd = env
            .vfs
            .open(
                &env.thread,
                env.ctx,
                &env.fds,
                dir_path.as_bytes(),
                OpenFlags::RDONLY | OpenFlags::DIRECTORY,
                0,
            )
            .expect("open dir for readdir");

        let mut names = Vec::new();
        loop {
            let batch = env
                .vfs
                .readdir(&env.thread, &env.fds, dfd, 128)
                .expect("readdir");
            if batch.is_empty() {
                break;
            }
            for e in batch {
                if e.name != b"." && e.name != b".." {
                    names.push(String::from_utf8(e.name).expect("utf8 dirent name"));
                }
            }
        }
        env.vfs
            .close(&env.thread, &env.fds, dfd)
            .expect("close dir fd");

        for name in names {
            let child_path = format!("{dir_path}/{name}");
            let st = env
                .vfs
                .stat(&env.thread, env.ctx, child_path.as_bytes())
                .expect("stat unpacked entry");
            match st.mode & S_IFMT {
                S_IFDIR => {
                    dirs_seen += 1;
                    stack.push(child_path);
                }
                S_IFREG => {
                    let idx_str = name
                        .strip_prefix("f_")
                        .and_then(|s| s.strip_suffix(".dat"))
                        .expect("expected f_XXXX.dat");
                    let idx: usize = idx_str.parse().expect("parse file index");
                    let expected = &payloads[idx];
                    assert_eq!(
                        st.size,
                        expected.len() as u64,
                        "stat size mismatch for {child_path}"
                    );

                    let rfd = env
                        .vfs
                        .open(
                            &env.thread,
                            env.ctx,
                            &env.fds,
                            child_path.as_bytes(),
                            OpenFlags::RDONLY,
                            0,
                        )
                        .expect("open file for verify");
                    env.read_all(rfd, &mut read_buf);
                    env.vfs
                        .close(&env.thread, &env.fds, rfd)
                        .expect("close verify file fd");
                    assert_eq!(
                        read_buf.as_slice(),
                        expected.as_slice(),
                        "content mismatch for {child_path}"
                    );
                    files_seen += 1;
                }
                other => panic!("unexpected file type {other:#o} at {child_path}"),
            }
        }
    }

    let verify_elapsed = verify_start.elapsed();
    let verify_rpcs = env.rpc_count().saturating_sub(verify_rpcs_before);

    assert_eq!(dirs_seen, top_dirs + leaf_dir_count);
    assert_eq!(files_seen, file_count);
    env.assert_no_volume_errors();

    UnpackTrialResult {
        unpack_elapsed,
        unpack_rpcs,
        verify_elapsed,
        verify_rpcs,
    }
}

// ---------------------------------------------------------------------------
// Statistics Helpers
// ---------------------------------------------------------------------------

fn min_med_max_secs(samples: &[Duration]) -> (f64, f64, f64) {
    let mut vals: Vec<f64> = samples.iter().map(Duration::as_secs_f64).collect();
    vals.sort_by(|a, b| a.total_cmp(b));
    (vals[0], vals[vals.len() / 2], vals[vals.len() - 1])
}

fn median_usize(samples: &[usize]) -> usize {
    let mut vals = samples.to_vec();
    vals.sort_unstable();
    vals[vals.len() / 2]
}

// ---------------------------------------------------------------------------
// Fast Default Smoke Test (always runs in `cargo test -p rvisor-warden-volume`)
// ---------------------------------------------------------------------------

#[test]
fn vfs_workload_smoke_sqlite_journal_and_unpack() {
    let mut next_vol_id: VolumeId = 5000;
    for col in BenchColumn::ALL {
        let env_sql = GuestVfsEnv::new(col, next_vol_id);
        next_vol_id += 1;
        let sql_res = run_sqlite_rollback_journal(&env_sql, 5);
        if col.is_volume() {
            assert!(sql_res.rpcs > 0, "expected volume RPCs for {}", col.label());
        } else {
            assert_eq!(sql_res.rpcs, 0);
        }
        drop(env_sql);

        let env_unpack = GuestVfsEnv::new(col, next_vol_id);
        next_vol_id += 1;
        let unpack_res = run_small_file_unpack(&env_unpack, 2, 2, 20);
        if col.is_volume() {
            assert!(
                unpack_res.unpack_rpcs > 0,
                "expected volume unpack RPCs for {}",
                col.label()
            );
        } else {
            assert_eq!(unpack_res.unpack_rpcs, 0);
            assert_eq!(unpack_res.verify_rpcs, 0);
        }
    }
}

// ---------------------------------------------------------------------------
// Full 3-Trial Interleaved Release Benchmark
// ---------------------------------------------------------------------------

#[test]
#[ignore = "benchmark: run with cargo test --release -p rvisor-warden-volume --test vfs_workload_bench -- --ignored --nocapture --test-threads=1"]
fn bench_vfs_volumefs_vs_extentfs() {
    const TRIALS: usize = 3;
    const SQLITE_TXS: usize = 100;
    const TOP_DIRS: usize = 5;
    const SUB_DIRS_PER_TOP: usize = 5;
    const UNPACK_FILES: usize = 500;

    let mut sqlite_times: [Vec<Duration>; 4] = Default::default();
    let mut sqlite_rpcs: [Vec<usize>; 4] = Default::default();
    let mut unpack_times: [Vec<Duration>; 4] = Default::default();
    let mut unpack_rpcs: [Vec<usize>; 4] = Default::default();
    let mut verify_times: [Vec<Duration>; 4] = Default::default();
    let mut verify_rpcs: [Vec<usize>; 4] = Default::default();

    let mut next_vol_id: VolumeId = 9000;

    // Interleave trials across all columns on the same machine in one invocation.
    for _trial in 0..TRIALS {
        for (idx, &col) in BenchColumn::ALL.iter().enumerate() {
            let env_sql = GuestVfsEnv::new(col, next_vol_id);
            next_vol_id += 1;
            let res = run_sqlite_rollback_journal(&env_sql, SQLITE_TXS);
            sqlite_times[idx].push(res.elapsed);
            sqlite_rpcs[idx].push(res.rpcs);
            drop(env_sql);

            let env_unpack = GuestVfsEnv::new(col, next_vol_id);
            next_vol_id += 1;
            let ures = run_small_file_unpack(&env_unpack, TOP_DIRS, SUB_DIRS_PER_TOP, UNPACK_FILES);
            unpack_times[idx].push(ures.unpack_elapsed);
            unpack_rpcs[idx].push(ures.unpack_rpcs);
            verify_times[idx].push(ures.verify_elapsed);
            verify_rpcs[idx].push(ures.verify_rpcs);
        }
    }

    println!();
    println!(
        "=================================================================================================="
    );
    println!("M9 V7 Guest-VFS Comparator: ExtentFs vs VolumeFs ({TRIALS} interleaved trials)");
    println!(
        "VolumeFs stack: Vfs -> VolumeFs -> SharedVolumeMount(RemoteDurable) -> RingVolumeTransport(RingPair) -> RingVolumePeer + LocalDirStore"
    );
    println!(
        "=================================================================================================="
    );

    println!(
        "\n--- Workload 1: SQLite Rollback-Journal Transactions (n={SQLITE_TXS} txs, {DB_PAGES}x4 KiB DB, DELETE journal) ---"
    );
    for (idx, &col) in BenchColumn::ALL.iter().enumerate() {
        let (min_s, med_s, max_s) = min_med_max_secs(&sqlite_times[idx]);
        let us_per_tx = (med_s * 1_000_000.0) / SQLITE_TXS as f64;
        let txs_per_s = SQLITE_TXS as f64 / med_s;
        if col.is_volume() {
            let rpcs = median_usize(&sqlite_rpcs[idx]);
            let rpcs_per_tx = rpcs as f64 / SQLITE_TXS as f64;
            println!(
                "  {:<33} | med={med_s:7.4}s [{min_s:.4}..{max_s:.4}s] | {us_per_tx:8.1} us/tx | {txs_per_s:9.1} tx/s | rpcs={rpcs:5} ({rpcs_per_tx:.1}/tx)",
                col.label()
            );
        } else {
            println!(
                "  {:<33} | med={med_s:7.4}s [{min_s:.4}..{max_s:.4}s] | {us_per_tx:8.1} us/tx | {txs_per_s:9.1} tx/s | rpcs=    -",
                col.label()
            );
        }
    }

    let leaf_dirs = TOP_DIRS * SUB_DIRS_PER_TOP;
    println!(
        "\n--- Workload 2a: Small-File Unpack ({UNPACK_FILES} files x 512B..4KiB across {leaf_dirs} nested subdirs + sync_mount) ---"
    );
    for (idx, &col) in BenchColumn::ALL.iter().enumerate() {
        let (min_s, med_s, max_s) = min_med_max_secs(&unpack_times[idx]);
        let med_ms = med_s * 1_000.0;
        let min_ms = min_s * 1_000.0;
        let max_ms = max_s * 1_000.0;
        let files_per_s = UNPACK_FILES as f64 / med_s;
        if col.is_volume() {
            let rpcs = median_usize(&unpack_rpcs[idx]);
            let rpcs_per_file = rpcs as f64 / UNPACK_FILES as f64;
            println!(
                "  {:<33} | med={med_ms:8.2}ms [{min_ms:6.2}..{max_ms:6.2}ms] | {files_per_s:9.1} files/s | rpcs={rpcs:5} ({rpcs_per_file:.2}/file)",
                col.label()
            );
        } else {
            println!(
                "  {:<33} | med={med_ms:8.2}ms [{min_ms:6.2}..{max_ms:6.2}ms] | {files_per_s:9.1} files/s | rpcs=    -",
                col.label()
            );
        }
    }

    println!(
        "\n--- Workload 2b: Recursive readdir + stat + Full Readback Verify ({UNPACK_FILES} files, {leaf_dirs} nested subdirs) ---"
    );
    for (idx, &col) in BenchColumn::ALL.iter().enumerate() {
        let (min_s, med_s, max_s) = min_med_max_secs(&verify_times[idx]);
        let med_ms = med_s * 1_000.0;
        let min_ms = min_s * 1_000.0;
        let max_ms = max_s * 1_000.0;
        let files_per_s = UNPACK_FILES as f64 / med_s;
        if col.is_volume() {
            let rpcs = median_usize(&verify_rpcs[idx]);
            let rpcs_per_file = rpcs as f64 / UNPACK_FILES as f64;
            println!(
                "  {:<33} | med={med_ms:8.2}ms [{min_ms:6.2}..{max_ms:6.2}ms] | {files_per_s:9.1} files/s | rpcs={rpcs:5} ({rpcs_per_file:.2}/file)",
                col.label()
            );
        } else {
            println!(
                "  {:<33} | med={med_ms:8.2}ms [{min_ms:6.2}..{max_ms:6.2}ms] | {files_per_s:9.1} files/s | rpcs=    -",
                col.label()
            );
        }
    }
}
