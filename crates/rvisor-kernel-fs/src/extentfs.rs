//! Read-only image filesystem with writable extent-level copy-up overlay (`ExtentFs`, Package F2).
//!
//! # Architecture
//! - **Image-local inode IDs (Hazard A:F7.1):** [`ExtentImageSource`] uses image-local `u64`
//!   inode IDs (`1` = root). Each mounted [`ExtentFs`] owns its own per-FS [`Filesystem`]
//!   `TableSet`, so mounting multiple images side-by-side in one [`crate::Vfs`] never collides.
//! - **Lazy dentry materialization & eviction:** Integrates with [`Filesystem`] via [`FsBacking`].
//!   Clean base dentries are materialized lazily on cold cache misses with `DENTRY_FLAG_EVICTABLE`
//!   so `walk::lookup_path` walks lock-free once warm and `Filesystem::evict_to_budget` reclaims
//!   cold base entries safely.
//! - **Metadata-only copy-up:** `chmod`, `chown`, and `utimensat` mutate ONLY the overlay inode
//!   metadata — zero data extents and zero data bytes are copied.
//! - **Extent-level data copy-up:** Writing to a read-only base file copies up **only** the
//!   single touched logical extent (never the whole file!), keeping all untouched extents shared
//!   read-only from [`ExtentImageSource`].
//! - **F3 `FileContent` integration:** Every regular file exposes a real `Handle<FileContent>`
//!   attached via `InodeMeta::content` / `Filesystem::file_content_of`, bridged cleanly to
//!   `rvisor-kernel-mm`'s [`MmManager`] (via [`FileContentHost`]) for `MAP_SHARED`/`MAP_PRIVATE`
//!   `mmap`, `write` coherence, and synchronous `truncate` invalidation (`SIGBUS`).

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex, RwLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{Dentry, FileContent, Inode};
use rvisor_kernel_core::{Platform, host};
use rvisor_kernel_frames::{ExtentPool, ExtentSlice, PAGE_SIZE};
use rvisor_kernel_mm::{FileBacking, MmError, MmManager, PageInExtent, PageInOutcome};
use rvisor_kernel_table::{
    Handle, OnlinePin, QuiescenceDomain, RegisteredThread, TableConfig, held_lock_count,
};

use crate::abi::{
    Dirent, OpenFlags, PollEvents, S_IFDIR, S_IFLNK, S_IFREG, SeekFrom, Stat, is_dir, is_reg,
    is_symlink, mode_to_dtype,
};
use crate::fs::{
    BackingEntry, BackingMetaExtra, CreateInodeSpec, Filesystem, FilesystemConfig, FsBacking,
    FsBudget, InodeMeta,
};
use crate::name::host_to_errno;
use crate::ops::{FileKind, FileOpContext, FileOps};

/// Conventional root directory image-local inode ID (`1`).
pub const EXTENT_ROOT_INO: u64 = 1;

/// Default maximum extent copy-up unit size (`2 MiB`).
pub const DEFAULT_MAX_COPYUP_EXTENT_SIZE: u64 = 2 * 1024 * 1024;

/// Default lazy read-ahead page count per base-image page-in (`16` pages = `64 KiB`).
pub const DEFAULT_READAHEAD_PAGES: u32 = 16;

/// Base inode number for newly created overlay inodes (strictly disjoint from image-local IDs).
const OVERLAY_INO_BASE: u64 = 1u64 << 48;

/// Sub-range inside overlay inodes reserved for `prepare_regular_file` allocations.
const OVERLAY_PREPARED_INO_BASE: u64 = OVERLAY_INO_BASE + (1u64 << 32);

const PAGE_SIZE_U64: u64 = PAGE_SIZE as u64;

// ---------------------------------------------------------------------------
// Image source seam (`ExtentImageSource` + plain descriptors)
// ---------------------------------------------------------------------------

/// Opaque 32-byte blob identifier compatible with content-addressed `rvisor-blob` digests
/// or synthetic IDs in tests / in-memory images.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct ImageBlobId(pub [u8; 32]);

impl ImageBlobId {
    /// Construct from raw 32-byte digest.
    #[inline]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Construct a deterministic synthetic blob ID from a `u64` (useful for tests/memory images).
    #[inline]
    pub const fn from_u64(id: u64) -> Self {
        let b = id.to_le_bytes();
        let mut out = [0u8; 32];
        out[0] = b[0];
        out[1] = b[1];
        out[2] = b[2];
        out[3] = b[3];
        out[4] = b[4];
        out[5] = b[5];
        out[6] = b[6];
        out[7] = b[7];
        Self(out)
    }

    #[inline]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Immutable inode metadata from a read-only base image.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ImageInodeInfo {
    /// Image-local inode ID (root is `1`).
    pub id: u64,
    /// Full POSIX mode including `S_IFMT` (`S_IFREG`, `S_IFDIR`, `S_IFLNK`, `S_IFCHR`, ...).
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub mtime_ns: u64,
    pub nlink: u32,
    pub rdev: u64,
}

/// Single directory entry from a read-only base image.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageDirEntry {
    pub name: Vec<u8>,
    pub inode_id: u64,
    pub d_type: u8,
}

/// Single contiguous non-hole data extent inside a base image regular file.
///
/// Uncovered intervals within `[0, ImageInodeInfo::size)` are sparse holes that read as zeroes.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ImageExtentDesc {
    /// Starting byte offset inside the file (sorted, non-overlapping).
    pub file_offset: u64,
    /// Byte length of this extent (`> 0`).
    pub len: u64,
    /// Opaque blob identifier containing the backing bytes.
    pub blob_id: ImageBlobId,
    /// Starting byte offset inside `blob_id`.
    pub blob_offset: u64,
}

/// Clean trait seam decoupling `rvisor-kernel-fs` from `rvisor-image` and `rvisor-blob`
/// (Rule 1 strict kernel DAG). `rvisor-warden` implements this over `ImageReader` + `BlobStore`.
pub trait ExtentImageSource: Send + Sync + 'static {
    /// Root directory image-local inode ID (conventionally `1`).
    fn root_inode(&self) -> u64 {
        EXTENT_ROOT_INO
    }

    /// Look up direct child `name` inside directory `parent_id`.
    fn lookup_child(&self, parent_id: u64, name: &[u8]) -> Result<Option<u64>, Errno>;

    /// Enumerate direct children of directory `dir_id` (excluding `.` and `..`).
    fn readdir(&self, dir_id: u64) -> Result<Vec<ImageDirEntry>, Errno>;

    /// Fetch immutable metadata for image-local inode `id`.
    fn inode_info(&self, id: u64) -> Result<Option<ImageInodeInfo>, Errno>;

    /// Read target path bytes of symlink `id`.
    fn read_symlink(&self, id: u64) -> Result<Vec<u8>, Errno>;

    /// Return sorted, non-overlapping data extents for regular file `id`.
    fn file_extents(&self, id: u64) -> Result<Vec<ImageExtentDesc>, Errno>;

    /// Read bytes from `blob_id` at `offset` into `dst`, returning bytes read.
    fn read_blob_range(
        &self,
        blob_id: ImageBlobId,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<usize, Errno>;

    /// Whether [`Self::read_blob_range`] is cheap enough (a read of a local file) that guest
    /// `read`s of unmodified base files go straight to it instead of filling the page cache;
    /// `mmap` still pages in.
    fn direct_reads(&self) -> bool {
        false
    }
}

// ---------------------------------------------------------------------------
// In-memory `MemoryImageSource` & `MemoryImageBuilder`
// ---------------------------------------------------------------------------

struct MemoryInodeRecord {
    info: ImageInodeInfo,
    children: BTreeMap<Vec<u8>, u64>,
    symlink_target: Option<Vec<u8>>,
    extents: Vec<ImageExtentDesc>,
}

/// In-memory [`ExtentImageSource`] supporting multi-extent sparse/dense files,
/// directories, symlinks, and hardlinks without disk blobs.
pub struct MemoryImageSource {
    inodes: HashMap<u64, MemoryInodeRecord>,
    blobs: HashMap<ImageBlobId, Arc<[u8]>>,
}

impl MemoryImageSource {
    /// Start building a new [`MemoryImageSource`] with root directory inode `1`.
    pub fn builder() -> MemoryImageBuilder {
        MemoryImageBuilder::new()
    }
}

impl ExtentImageSource for MemoryImageSource {
    fn root_inode(&self) -> u64 {
        EXTENT_ROOT_INO
    }

    fn lookup_child(&self, parent_id: u64, name: &[u8]) -> Result<Option<u64>, Errno> {
        let Some(rec) = self.inodes.get(&parent_id) else {
            return Ok(None);
        };
        if !is_dir(rec.info.mode) {
            return Err(Errno::ENOTDIR);
        }
        Ok(rec.children.get(name).copied())
    }

    fn readdir(&self, dir_id: u64) -> Result<Vec<ImageDirEntry>, Errno> {
        let rec = self.inodes.get(&dir_id).ok_or(Errno::ENOENT)?;
        if !is_dir(rec.info.mode) {
            return Err(Errno::ENOTDIR);
        }
        let mut out = Vec::with_capacity(rec.children.len());
        for (name, &child_id) in &rec.children {
            let d_type = self
                .inodes
                .get(&child_id)
                .map_or(0, |c| mode_to_dtype(c.info.mode));
            out.push(ImageDirEntry {
                name: name.clone(),
                inode_id: child_id,
                d_type,
            });
        }
        Ok(out)
    }

    fn inode_info(&self, id: u64) -> Result<Option<ImageInodeInfo>, Errno> {
        Ok(self.inodes.get(&id).map(|r| r.info))
    }

    fn read_symlink(&self, id: u64) -> Result<Vec<u8>, Errno> {
        let rec = self.inodes.get(&id).ok_or(Errno::ENOENT)?;
        if !is_symlink(rec.info.mode) {
            return Err(Errno::EINVAL);
        }
        rec.symlink_target.clone().ok_or(Errno::EIO)
    }

    fn file_extents(&self, id: u64) -> Result<Vec<ImageExtentDesc>, Errno> {
        let rec = self.inodes.get(&id).ok_or(Errno::ENOENT)?;
        if !is_reg(rec.info.mode) {
            return Err(Errno::EINVAL);
        }
        Ok(rec.extents.clone())
    }

    fn read_blob_range(
        &self,
        blob_id: ImageBlobId,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<usize, Errno> {
        let blob = self.blobs.get(&blob_id).ok_or(Errno::EIO)?;
        let off = usize::try_from(offset).map_err(|_| Errno::EINVAL)?;
        if off >= blob.len() || dst.is_empty() {
            return Ok(0);
        }
        let n = (blob.len() - off).min(dst.len());
        dst[..n].copy_from_slice(&blob[off..off + n]);
        Ok(n)
    }
}

/// Builder for [`MemoryImageSource`].
pub struct MemoryImageBuilder {
    next_ino: u64,
    next_blob_id: u64,
    inodes: HashMap<u64, MemoryInodeRecord>,
    blobs: HashMap<ImageBlobId, Arc<[u8]>>,
}

impl MemoryImageBuilder {
    pub fn new() -> Self {
        let mut inodes = HashMap::new();
        inodes.insert(
            EXTENT_ROOT_INO,
            MemoryInodeRecord {
                info: ImageInodeInfo {
                    id: EXTENT_ROOT_INO,
                    mode: S_IFDIR | 0o755,
                    uid: 0,
                    gid: 0,
                    size: 0,
                    mtime_ns: 0,
                    nlink: 2,
                    rdev: 0,
                },
                children: BTreeMap::new(),
                symlink_target: None,
                extents: Vec::new(),
            },
        );
        Self {
            next_ino: EXTENT_ROOT_INO + 1,
            next_blob_id: 1,
            inodes,
            blobs: HashMap::new(),
        }
    }

    /// Store an immutable byte blob and return its [`ImageBlobId`].
    pub fn add_blob(&mut self, data: impl Into<Vec<u8>>) -> ImageBlobId {
        let id = ImageBlobId::from_u64(self.next_blob_id);
        self.next_blob_id += 1;
        let arc: Arc<[u8]> = data.into().into();
        self.blobs.insert(id, arc);
        id
    }

    /// Add a directory under `parent_id` and return its image-local inode ID.
    pub fn add_dir(&mut self, parent_id: u64, name: &[u8], mode_perms: u32) -> u64 {
        let id = self.next_ino;
        self.next_ino += 1;
        self.inodes.insert(
            id,
            MemoryInodeRecord {
                info: ImageInodeInfo {
                    id,
                    mode: S_IFDIR | (mode_perms & 0o7777),
                    uid: 0,
                    gid: 0,
                    size: 0,
                    mtime_ns: 0,
                    nlink: 2,
                    rdev: 0,
                },
                children: BTreeMap::new(),
                symlink_target: None,
                extents: Vec::new(),
            },
        );
        let parent = self
            .inodes
            .get_mut(&parent_id)
            .expect("parent_id must exist in MemoryImageBuilder");
        assert!(is_dir(parent.info.mode), "parent_id must be a directory");
        parent.children.insert(name.to_vec(), id);
        parent.info.nlink += 1;
        id
    }

    /// Add a regular file backed by a single blob (or empty if `data.is_empty()`).
    pub fn add_file(&mut self, parent_id: u64, name: &[u8], mode_perms: u32, data: &[u8]) -> u64 {
        let extents = if data.is_empty() {
            Vec::new()
        } else {
            let blob_id = self.add_blob(data.to_vec());
            vec![ImageExtentDesc {
                file_offset: 0,
                len: data.len() as u64,
                blob_id,
                blob_offset: 0,
            }]
        };
        self.add_file_with_extents(parent_id, name, mode_perms, data.len() as u64, extents)
    }

    /// Add a regular file chunked into multiple distinct extents of `chunk_size` bytes.
    pub fn add_file_chunked(
        &mut self,
        parent_id: u64,
        name: &[u8],
        mode_perms: u32,
        data: &[u8],
        chunk_size: usize,
    ) -> u64 {
        assert!(chunk_size > 0, "chunk_size must be > 0");
        let mut extents = Vec::new();
        let mut off = 0usize;
        while off < data.len() {
            let end = (off + chunk_size).min(data.len());
            let blob_id = self.add_blob(data[off..end].to_vec());
            extents.push(ImageExtentDesc {
                file_offset: off as u64,
                len: (end - off) as u64,
                blob_id,
                blob_offset: 0,
            });
            off = end;
        }
        self.add_file_with_extents(parent_id, name, mode_perms, data.len() as u64, extents)
    }

    /// Add a regular file with explicit total `size` and sparse/multi-extent descriptors.
    pub fn add_file_with_extents(
        &mut self,
        parent_id: u64,
        name: &[u8],
        mode_perms: u32,
        size: u64,
        mut extents: Vec<ImageExtentDesc>,
    ) -> u64 {
        extents.sort_by_key(|e| e.file_offset);
        let id = self.next_ino;
        self.next_ino += 1;
        self.inodes.insert(
            id,
            MemoryInodeRecord {
                info: ImageInodeInfo {
                    id,
                    mode: S_IFREG | (mode_perms & 0o7777),
                    uid: 0,
                    gid: 0,
                    size,
                    mtime_ns: 0,
                    nlink: 1,
                    rdev: 0,
                },
                children: BTreeMap::new(),
                symlink_target: None,
                extents,
            },
        );
        let parent = self
            .inodes
            .get_mut(&parent_id)
            .expect("parent_id must exist in MemoryImageBuilder");
        assert!(is_dir(parent.info.mode), "parent_id must be a directory");
        parent.children.insert(name.to_vec(), id);
        id
    }

    /// Add a symlink under `parent_id` pointing to `target`.
    pub fn add_symlink(&mut self, parent_id: u64, name: &[u8], target: &[u8]) -> u64 {
        let id = self.next_ino;
        self.next_ino += 1;
        self.inodes.insert(
            id,
            MemoryInodeRecord {
                info: ImageInodeInfo {
                    id,
                    mode: S_IFLNK | 0o777,
                    uid: 0,
                    gid: 0,
                    size: target.len() as u64,
                    mtime_ns: 0,
                    nlink: 1,
                    rdev: 0,
                },
                children: BTreeMap::new(),
                symlink_target: Some(target.to_vec()),
                extents: Vec::new(),
            },
        );
        let parent = self
            .inodes
            .get_mut(&parent_id)
            .expect("parent_id must exist in MemoryImageBuilder");
        assert!(is_dir(parent.info.mode), "parent_id must be a directory");
        parent.children.insert(name.to_vec(), id);
        id
    }

    /// Add a hard link `(parent_id, name)` pointing to an existing non-directory `target_id`.
    pub fn add_hardlink(&mut self, parent_id: u64, name: &[u8], target_id: u64) {
        {
            let target = self
                .inodes
                .get_mut(&target_id)
                .expect("target_id must exist in MemoryImageBuilder");
            assert!(!is_dir(target.info.mode), "cannot hardlink a directory");
            target.info.nlink += 1;
        }
        let parent = self
            .inodes
            .get_mut(&parent_id)
            .expect("parent_id must exist in MemoryImageBuilder");
        assert!(is_dir(parent.info.mode), "parent_id must be a directory");
        parent.children.insert(name.to_vec(), target_id);
    }

    /// Customize `uid`, `gid`, and `mtime_ns` on an existing inode in this builder.
    pub fn set_inode_attrs(&mut self, id: u64, uid: u32, gid: u32, mtime_ns: u64) {
        if let Some(rec) = self.inodes.get_mut(&id) {
            rec.info.uid = uid;
            rec.info.gid = gid;
            rec.info.mtime_ns = mtime_ns;
        }
    }

    /// Finalize into an immutable `Arc<MemoryImageSource>`.
    pub fn build(self) -> Arc<MemoryImageSource> {
        Arc::new(MemoryImageSource {
            inodes: self.inodes,
            blobs: self.blobs,
        })
    }
}

impl Default for MemoryImageBuilder {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Object-safe `FileContentHost` seam to `rvisor-kernel-mm::MmManager<P>`
// ---------------------------------------------------------------------------

fn mm_err_to_errno(e: MmError) -> Errno {
    match e {
        MmError::OutOfMemory => Errno::ENOMEM,
        MmError::InvalidArgument => Errno::EINVAL,
        MmError::Busy => Errno::EBUSY,
        MmError::InvalidFileContent => Errno::ENOENT,
        MmError::BackingIo => Errno::EIO,
        _ => Errno::EIO,
    }
}

/// Object-safe seam bridging [`ExtentFs`] to `rvisor-kernel-mm`'s `FileContent` page cache,
/// reverse map, and synchronous invalidation without making [`ExtentFs`] or [`crate::Vfs`]
/// generic over `Platform`.
///
/// Implemented automatically for [`MmManager<P>`] (any `P: Platform + 'static`) as well as
/// [`StandaloneFileContentHost`] (backed directly by `ExtentPool` for platform-free tests).
pub trait FileContentHost: Send + Sync + 'static {
    fn create_file_content(
        &self,
        thread: &RegisteredThread,
        size: u64,
        backing: Option<Arc<dyn FileBacking>>,
    ) -> Result<Handle<FileContent>, Errno>;

    fn read_file(
        &self,
        fc: Handle<FileContent>,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<usize, Errno>;

    fn write_file(&self, fc: Handle<FileContent>, offset: u64, src: &[u8]) -> Result<usize, Errno>;

    fn truncate_file(&self, fc: Handle<FileContent>, new_size: u64) -> Result<(), Errno>;

    fn file_size(&self, fc: Handle<FileContent>) -> Result<u64, Errno>;

    /// Returns `true` if `file_page` is currently resident in `fc`'s page cache as a writable
    /// (non-CoW) page (e.g. previously dirtied through a `MAP_SHARED` mapping).
    fn is_page_dirty_writable(&self, fc: Handle<FileContent>, file_page: u64) -> bool;

    /// Returns `true` if `fc` has ever been dirtied (via `write_file`, `truncate_file`,
    /// or a writable `MAP_SHARED` mapping/copy-up). Sticky across snapshot write-protection
    /// so modified base files are never evicted and discarded after `munmap`.
    fn has_dirty_pages(&self, fc: Handle<FileContent>) -> bool;

    /// Resident page runs of `fc` as `(first_page, page_count, writable)` in ascending order;
    /// a writable run is `fc`'s own copy, shared with neither the backing nor a snapshot.
    fn resident_page_runs(&self, fc: Handle<FileContent>) -> Result<Vec<(u64, u64, bool)>, Errno>;

    fn destroy_file_content(
        &self,
        thread: &RegisteredThread,
        fc: Handle<FileContent>,
    ) -> Result<(), Errno>;

    /// Drop the owner's reference to `fc`: destroy it now, or once nothing maps it.
    /// Required: falling back to `destroy_file_content` would leak a mapped file.
    ///
    /// ```compile_fail,E0046
    /// use std::sync::Arc;
    /// use rvisor_kernel_abi::errno::Errno;
    /// use rvisor_kernel_core::kind::FileContent;
    /// use rvisor_kernel_fs::FileContentHost;
    /// use rvisor_kernel_mm::FileBacking;
    /// use rvisor_kernel_table::{Handle, RegisteredThread};
    ///
    /// struct NoRelease;
    /// impl FileContentHost for NoRelease {
    ///     fn create_file_content(
    ///         &self,
    ///         _: &RegisteredThread,
    ///         _: u64,
    ///         _: Option<Arc<dyn FileBacking>>,
    ///     ) -> Result<Handle<FileContent>, Errno> {
    ///         unimplemented!()
    ///     }
    ///     fn read_file(&self, _: Handle<FileContent>, _: u64, _: &mut [u8]) -> Result<usize, Errno> {
    ///         unimplemented!()
    ///     }
    ///     fn write_file(&self, _: Handle<FileContent>, _: u64, _: &[u8]) -> Result<usize, Errno> {
    ///         unimplemented!()
    ///     }
    ///     fn truncate_file(&self, _: Handle<FileContent>, _: u64) -> Result<(), Errno> {
    ///         unimplemented!()
    ///     }
    ///     fn file_size(&self, _: Handle<FileContent>) -> Result<u64, Errno> {
    ///         unimplemented!()
    ///     }
    ///     fn is_page_dirty_writable(&self, _: Handle<FileContent>, _: u64) -> bool {
    ///         unimplemented!()
    ///     }
    ///     fn has_dirty_pages(&self, _: Handle<FileContent>) -> bool {
    ///         unimplemented!()
    ///     }
    ///     fn destroy_file_content(&self, _: &RegisteredThread, _: Handle<FileContent>) -> Result<(), Errno> {
    ///         unimplemented!()
    ///     }
    /// }
    /// ```
    fn release_file_content(&self, thread: &RegisteredThread, fc: Handle<FileContent>);
}

impl<P: Platform + 'static> FileContentHost for MmManager<P> {
    fn create_file_content(
        &self,
        thread: &RegisteredThread,
        size: u64,
        backing: Option<Arc<dyn FileBacking>>,
    ) -> Result<Handle<FileContent>, Errno> {
        match backing {
            Some(b) => self
                .create_file_content_with_backing(thread, size, b)
                .map_err(mm_err_to_errno),
            None => self
                .create_file_content_with_size(thread, size)
                .map_err(mm_err_to_errno),
        }
    }

    fn read_file(
        &self,
        fc: Handle<FileContent>,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<usize, Errno> {
        MmManager::read_file(self, fc, offset, dst).map_err(mm_err_to_errno)
    }

    fn write_file(&self, fc: Handle<FileContent>, offset: u64, src: &[u8]) -> Result<usize, Errno> {
        MmManager::write_file(self, fc, offset, src).map_err(mm_err_to_errno)
    }

    fn truncate_file(&self, fc: Handle<FileContent>, new_size: u64) -> Result<(), Errno> {
        MmManager::truncate_file(self, fc, new_size).map_err(mm_err_to_errno)
    }

    fn file_size(&self, fc: Handle<FileContent>) -> Result<u64, Errno> {
        self.file_content_size(fc).map_err(mm_err_to_errno)
    }

    fn is_page_dirty_writable(&self, fc: Handle<FileContent>, file_page: u64) -> bool {
        matches!(
            self.file_content_extent_for_page(fc, file_page),
            Ok(Some((_, false)))
        )
    }

    fn has_dirty_pages(&self, fc: Handle<FileContent>) -> bool {
        self.file_content_is_dirty(fc)
    }

    fn resident_page_runs(&self, fc: Handle<FileContent>) -> Result<Vec<(u64, u64, bool)>, Errno> {
        let runs = self
            .file_content_resident_extents(fc)
            .map_err(mm_err_to_errno)?;
        Ok(runs
            .into_iter()
            .map(|(page, slice, cow)| (page, u64::from(slice.page_count), !cow))
            .collect())
    }

    fn destroy_file_content(
        &self,
        thread: &RegisteredThread,
        fc: Handle<FileContent>,
    ) -> Result<(), Errno> {
        MmManager::destroy_file_content(self, thread, fc).map_err(mm_err_to_errno)
    }

    fn release_file_content(&self, thread: &RegisteredThread, fc: Handle<FileContent>) {
        let _ = MmManager::release_file_content(self, thread, fc);
    }
}

// ---------------------------------------------------------------------------
// Standalone `ExtentPool`-backed `FileContentHost` (no `Platform` required)
// ---------------------------------------------------------------------------

struct StandaloneFcSlot {
    backing: Option<Arc<dyn FileBacking>>,
    dirty: AtomicBool,
    state: RwLock<StandaloneFcState>,
}

struct StandaloneFcState {
    size: u64,
    backing_valid_bytes: u64,
    /// Per-page resident `(ExtentSlice (1 page), cow_on_write)` cache in `ExtentPool`.
    pages: BTreeMap<u64, (ExtentSlice, bool)>,
}

/// Lightweight [`FileContentHost`] backed directly by `rvisor-kernel-frames::ExtentPool`
/// for callers / tests that mount [`ExtentFs`] without an `MmManager<Platform>`.
pub struct StandaloneFileContentHost {
    pool: Arc<ExtentPool>,
    next_id: AtomicU64,
    slots: RwLock<HashMap<Handle<FileContent>, Arc<StandaloneFcSlot>>>,
}

impl StandaloneFileContentHost {
    pub fn new(pool: Arc<ExtentPool>) -> Arc<Self> {
        Arc::new(Self {
            pool,
            next_id: AtomicU64::new(1),
            slots: RwLock::new(HashMap::new()),
        })
    }

    pub fn pool(&self) -> &Arc<ExtentPool> {
        &self.pool
    }

    fn get_slot(&self, fc: Handle<FileContent>) -> Result<Arc<StandaloneFcSlot>, Errno> {
        self.slots
            .read()
            .unwrap()
            .get(&fc)
            .cloned()
            .ok_or(Errno::ENOENT)
    }

    fn page_in_unlocked(&self, slot: &StandaloneFcSlot, file_page: u64) -> Result<bool, Errno> {
        let Some(backing) = &slot.backing else {
            return Ok(false);
        };
        let PageInOutcome::Loaded(ext) = backing
            .page_in(file_page, &self.pool)
            .map_err(mm_err_to_errno)?
        else {
            return Ok(false);
        };

        let mut discarded = Vec::new();
        let mut partial_err: Option<Errno> = None;
        let loaded_requested = {
            let mut st = slot.state.write().unwrap();
            let valid_pages = st.backing_valid_bytes.div_ceil(PAGE_SIZE_U64);
            let partial_off = (st.backing_valid_bytes % PAGE_SIZE_U64) as usize;
            let partial_page = st.backing_valid_bytes / PAGE_SIZE_U64;
            for rel in 0..ext.slice.page_count {
                let p = ext.file_page_start + rel as u64;
                let sub = ext.slice.subrange(rel, 1).expect("page subrange in bounds");
                if p < valid_pages && !st.pages.contains_key(&p) {
                    if partial_off != 0 && p == partial_page {
                        // Mirror `MmManager::populate_backing_page_unlocked`: copy ONLY
                        // `0..partial_off` into a fresh zeroed page so pre-shrink backing
                        // bytes can never resurface after mid-page truncate + grow.
                        match self.pool.alloc_extent(1) {
                            Ok(fresh) => {
                                if self
                                    .pool
                                    .copy_extent(
                                        sub.extent,
                                        sub.byte_offset(),
                                        fresh.extent,
                                        0,
                                        partial_off,
                                    )
                                    .is_ok()
                                {
                                    st.pages.insert(p, (fresh, ext.cow_on_write));
                                } else {
                                    discarded.push(fresh);
                                    partial_err = Some(Errno::EIO);
                                }
                            }
                            Err(_) => {
                                partial_err = Some(Errno::ENOMEM);
                            }
                        }
                        discarded.push(sub);
                    } else {
                        st.pages.insert(p, (sub, ext.cow_on_write));
                    }
                } else {
                    discarded.push(sub);
                }
            }
            file_page < valid_pages
        };
        for s in discarded {
            let _ = self.pool.release_range(s);
        }
        if let Some(err) = partial_err {
            return Err(err);
        }
        Ok(loaded_requested)
    }
}

impl Drop for StandaloneFileContentHost {
    fn drop(&mut self) {
        let slots = core::mem::take(self.slots.get_mut().unwrap());
        for (_, slot) in slots {
            let pages = core::mem::take(&mut slot.state.write().unwrap().pages);
            for (_, (slice, _)) in pages {
                let _ = self.pool.release_range(slice);
            }
        }
    }
}

impl FileContentHost for StandaloneFileContentHost {
    fn create_file_content(
        &self,
        _thread: &RegisteredThread,
        size: u64,
        backing: Option<Arc<dyn FileBacking>>,
    ) -> Result<Handle<FileContent>, Errno> {
        let raw = self.next_id.fetch_add(1, Ordering::Relaxed);
        let handle = Handle::<FileContent>::from_u64((1u64 << 32) | (raw & 0xFFFF_FFFF));
        let backing_valid_bytes = if backing.is_some() { size } else { 0 };
        let slot = Arc::new(StandaloneFcSlot {
            backing,
            dirty: AtomicBool::new(false),
            state: RwLock::new(StandaloneFcState {
                size,
                backing_valid_bytes,
                pages: BTreeMap::new(),
            }),
        });
        self.slots.write().unwrap().insert(handle, slot);
        Ok(handle)
    }

    fn read_file(
        &self,
        fc: Handle<FileContent>,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<usize, Errno> {
        let slot = self.get_slot(fc)?;
        if dst.is_empty() {
            return Ok(0);
        }
        let mut done = 0usize;
        while done < dst.len() {
            let cur_off = offset.saturating_add(done as u64);
            let file_page = cur_off / PAGE_SIZE_U64;
            let page_off = cur_off % PAGE_SIZE_U64;

            enum Step {
                Eof,
                Copied(usize),
                PageIn,
            }

            let step = {
                let st = slot.state.read().unwrap();
                if cur_off >= st.size {
                    Step::Eof
                } else {
                    let avail = (st.size - cur_off)
                        .min((dst.len() - done) as u64)
                        .min(PAGE_SIZE_U64 - page_off) as usize;
                    if let Some(&(slice, _)) = st.pages.get(&file_page) {
                        self.pool
                            .copy_from_guest(
                                slice.extent,
                                slice.byte_offset() + page_off,
                                &mut dst[done..done + avail],
                            )
                            .map_err(|_| Errno::EIO)?;
                        Step::Copied(avail)
                    } else if slot.backing.is_some()
                        && file_page < st.backing_valid_bytes.div_ceil(PAGE_SIZE_U64)
                    {
                        Step::PageIn
                    } else {
                        dst[done..done + avail].fill(0);
                        Step::Copied(avail)
                    }
                }
            };

            match step {
                Step::Eof => break,
                Step::Copied(n) => done += n,
                Step::PageIn => {
                    if !self.page_in_unlocked(&slot, file_page)? {
                        let st = slot.state.read().unwrap();
                        if cur_off >= st.size {
                            break;
                        }
                        if !st.pages.contains_key(&file_page) {
                            let avail = (st.size - cur_off)
                                .min((dst.len() - done) as u64)
                                .min(PAGE_SIZE_U64 - page_off)
                                as usize;
                            dst[done..done + avail].fill(0);
                            done += avail;
                        }
                    }
                }
            }
        }
        Ok(done)
    }

    fn write_file(&self, fc: Handle<FileContent>, offset: u64, src: &[u8]) -> Result<usize, Errno> {
        let slot = self.get_slot(fc)?;
        if src.is_empty() {
            return Ok(0);
        }
        offset.checked_add(src.len() as u64).ok_or(Errno::EFBIG)?;

        let mut written = 0usize;
        while written < src.len() {
            let cur_off = offset + written as u64;
            let file_page = cur_off / PAGE_SIZE_U64;
            let page_off = (cur_off % PAGE_SIZE_U64) as usize;
            let n = (src.len() - written).min(PAGE_SIZE - page_off);

            let needs_page_in = {
                let st = slot.state.read().unwrap();
                let is_partial = page_off != 0 || n < PAGE_SIZE;
                !st.pages.contains_key(&file_page)
                    && is_partial
                    && slot.backing.is_some()
                    && file_page < st.backing_valid_bytes.div_ceil(PAGE_SIZE_U64)
            };
            if needs_page_in {
                let _ = self.page_in_unlocked(&slot, file_page)?;
            }

            let displaced = {
                let mut st = slot.state.write().unwrap();
                let (slice, displaced) = match st.pages.get(&file_page).copied() {
                    Some((existing, false)) => (existing, None),
                    Some((existing, true)) => {
                        let fresh = if page_off == 0 && n == PAGE_SIZE {
                            self.pool.alloc_extent(1).map_err(|_| Errno::ENOMEM)?
                        } else {
                            self.pool
                                .duplicate_slice(existing)
                                .map_err(|_| Errno::ENOMEM)?
                        };
                        st.pages.insert(file_page, (fresh, false));
                        (fresh, Some(existing))
                    }
                    None => {
                        let fresh = self.pool.alloc_extent(1).map_err(|_| Errno::ENOMEM)?;
                        st.pages.insert(file_page, (fresh, false));
                        (fresh, None)
                    }
                };
                self.pool
                    .copy_to_guest(
                        slice.extent,
                        slice.byte_offset() + page_off as u64,
                        &src[written..written + n],
                    )
                    .map_err(|_| Errno::EIO)?;
                slot.dirty.store(true, Ordering::Release);
                let new_end = cur_off + n as u64;
                if new_end > st.size {
                    st.size = new_end;
                }
                displaced
            };
            if let Some(old) = displaced {
                let _ = self.pool.release_range(old);
            }
            written += n;
        }
        Ok(written)
    }

    fn truncate_file(&self, fc: Handle<FileContent>, new_size: u64) -> Result<(), Errno> {
        let slot = self.get_slot(fc)?;
        let mut to_release = Vec::new();
        {
            let mut st = slot.state.write().unwrap();
            let old_size = st.size;
            if new_size < old_size {
                let keep_pages = new_size.div_ceil(PAGE_SIZE_U64);
                let tail: Vec<u64> = st.pages.range(keep_pages..).map(|(&k, _)| k).collect();
                for k in tail {
                    if let Some((s, _)) = st.pages.remove(&k) {
                        to_release.push(s);
                    }
                }
                if !new_size.is_multiple_of(PAGE_SIZE_U64) {
                    let last_p = new_size / PAGE_SIZE_U64;
                    let off = (new_size % PAGE_SIZE_U64) as usize;
                    if let Some((existing, cow)) = st.pages.get(&last_p).copied() {
                        let target = if cow {
                            let fresh = self
                                .pool
                                .duplicate_slice(existing)
                                .map_err(|_| Errno::ENOMEM)?;
                            st.pages.insert(last_p, (fresh, false));
                            to_release.push(existing);
                            fresh
                        } else {
                            existing
                        };
                        let zeros = vec![0u8; PAGE_SIZE - off];
                        let _ = self.pool.copy_to_guest(
                            target.extent,
                            target.byte_offset() + off as u64,
                            &zeros,
                        );
                    }
                }
                st.backing_valid_bytes = st.backing_valid_bytes.min(new_size);
            }
            if new_size != old_size {
                slot.dirty.store(true, Ordering::Release);
            }
            st.size = new_size;
        }
        for s in to_release {
            let _ = self.pool.release_range(s);
        }
        Ok(())
    }

    fn file_size(&self, fc: Handle<FileContent>) -> Result<u64, Errno> {
        let slot = self.get_slot(fc)?;
        Ok(slot.state.read().unwrap().size)
    }

    fn is_page_dirty_writable(&self, fc: Handle<FileContent>, file_page: u64) -> bool {
        let Ok(slot) = self.get_slot(fc) else {
            return false;
        };
        matches!(
            slot.state.read().unwrap().pages.get(&file_page),
            Some((_, false))
        )
    }

    fn has_dirty_pages(&self, fc: Handle<FileContent>) -> bool {
        let Ok(slot) = self.get_slot(fc) else {
            return false;
        };
        slot.dirty.load(Ordering::Acquire)
    }

    fn resident_page_runs(&self, fc: Handle<FileContent>) -> Result<Vec<(u64, u64, bool)>, Errno> {
        let slot = self.get_slot(fc)?;
        let st = slot.state.read().unwrap();
        let mut runs: Vec<(u64, u64, bool)> = Vec::new();
        for (&page, &(_, cow)) in &st.pages {
            match runs.last_mut() {
                Some((start, n, w)) if *start + *n == page && *w == !cow => *n += 1,
                _ => runs.push((page, 1, !cow)),
            }
        }
        Ok(runs)
    }

    fn destroy_file_content(
        &self,
        _thread: &RegisteredThread,
        fc: Handle<FileContent>,
    ) -> Result<(), Errno> {
        let Some(slot) = self.slots.write().unwrap().remove(&fc) else {
            return Ok(());
        };
        let pages = core::mem::take(&mut slot.state.write().unwrap().pages);
        for (_, (s, _)) in pages {
            let _ = self.pool.release_range(s);
        }
        Ok(())
    }

    fn release_file_content(&self, thread: &RegisteredThread, fc: Handle<FileContent>) {
        let _ = self.destroy_file_content(thread, fc);
    }
}

// ---------------------------------------------------------------------------
// Configuration, Stats, and Extent Copy-Up Engine
// ---------------------------------------------------------------------------

/// Configuration knobs for constructing an [`ExtentFs`].
#[derive(Clone, Debug)]
pub struct ExtentFsConfig {
    /// Maximum byte length of a single extent copy-up unit (default `2 MiB`).
    /// Base image extents longer than this are sliced along `max_copyup_extent_size`
    /// boundaries; shorter base extents are copied up at their exact native boundary.
    pub max_copyup_extent_size: u64,
    /// Maximum contiguous 4 KiB pages fetched per lazy read page-in (default `16` = 64 KiB).
    pub readahead_pages: u32,
    /// Per-FS dentry/memory cache budget for `Filesystem::evict_to_budget`.
    pub budget: FsBudget,
    /// Optional custom `TableConfig` for the per-FS columnar tables.
    pub table_config: Option<TableConfig>,
}

impl Default for ExtentFsConfig {
    fn default() -> Self {
        Self {
            max_copyup_extent_size: DEFAULT_MAX_COPYUP_EXTENT_SIZE,
            readahead_pages: DEFAULT_READAHEAD_PAGES,
            budget: FsBudget::default(),
            table_config: None,
        }
    }
}

/// Exact copy-up, read, and whiteout counters for an [`ExtentFs`] mount.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ExtentFsStats {
    /// Base inodes that underwent metadata-only copy-up (`chmod`/`chown`/`utimens`).
    pub metadata_copyups: u64,
    /// Base data extents copied up into writable overlay extents on first write.
    pub data_extents_copied_up: u64,
    /// Total bytes copied up from base extents into writable overlay extents.
    pub data_bytes_copied_up: u64,
    /// Total bytes read from the underlying read-only [`ExtentImageSource`].
    pub base_bytes_read: u64,
    /// Total whiteout entries created when unlinking/renaming base image entries.
    pub whiteouts_created: u64,
}

/// What [`ExtentFs::overlay_changes`] reports: every directory and inode the overlay changed.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExtentOverlayChanges {
    pub dirs: Vec<ExtentDirChange>,
    pub inodes: Vec<ExtentInodeChange>,
}

/// A directory whose entries differ from the base image. Its entries are the base image's,
/// less `removed`, with `entries` added (replacing a base entry of the same name).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExtentDirChange {
    pub ino: u64,
    /// Base entry names hidden by a whiteout, sorted.
    pub removed: Vec<Vec<u8>>,
    /// Entries held by the overlay (created, linked or renamed here) as `(name, child ino)`, sorted.
    pub entries: Vec<(Vec<u8>, u64)>,
}

/// An inode the overlay created, or a base inode whose metadata or data it changed, with the
/// attributes the guest sees now.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtentInodeChange {
    pub ino: u64,
    /// Full mode including `S_IFMT`.
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub mtime_ns: u64,
    pub rdev: u64,
    /// Target of a symlink the overlay created.
    pub symlink_target: Option<Vec<u8>>,
    /// Regular-file data held by the overlay; `None` leaves the base data as it is.
    pub data: Option<ExtentDataChange>,
}

/// The data of a regular file in the overlay: bytes in `runs` come from
/// [`ExtentFs::read_overlay_file`]; the rest reads as the base file below `base_valid_bytes`
/// and as zeros above it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExtentDataChange {
    pub base_valid_bytes: u64,
    /// Sorted, disjoint `[start, end)` byte ranges within the file size.
    pub runs: Vec<(u64, u64)>,
}

struct ExtentFsCounters {
    metadata_copyups: AtomicU64,
    data_extents_copied_up: AtomicU64,
    data_bytes_copied_up: AtomicU64,
    base_bytes_read: AtomicU64,
    whiteouts_created: AtomicU64,
}

impl ExtentFsCounters {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            metadata_copyups: AtomicU64::new(0),
            data_extents_copied_up: AtomicU64::new(0),
            data_bytes_copied_up: AtomicU64::new(0),
            base_bytes_read: AtomicU64::new(0),
            whiteouts_created: AtomicU64::new(0),
        })
    }

    fn snapshot(&self) -> ExtentFsStats {
        ExtentFsStats {
            metadata_copyups: self.metadata_copyups.load(Ordering::Acquire),
            data_extents_copied_up: self.data_extents_copied_up.load(Ordering::Acquire),
            data_bytes_copied_up: self.data_bytes_copied_up.load(Ordering::Acquire),
            base_bytes_read: self.base_bytes_read.load(Ordering::Acquire),
            whiteouts_created: self.whiteouts_created.load(Ordering::Acquire),
        }
    }
}

/// Normalized logical extent unit for extent-level copy-up.
#[derive(Copy, Clone, Debug)]
struct CopyUpUnit {
    unit_id: u64,
    file_offset: u64,
    len: u64,
    blob_id: ImageBlobId,
    blob_offset: u64,
}

/// Defensively validate, filter zero-length entries, sort by `file_offset`, and verify
/// non-overlap / non-overflow on extents returned by an [`ExtentImageSource`].
fn validate_and_sort_extents(
    mut extents: Vec<ImageExtentDesc>,
) -> Result<Vec<ImageExtentDesc>, Errno> {
    extents.retain(|e| e.len > 0);
    extents.sort_by_key(|e| e.file_offset);
    let mut prev_end = 0u64;
    for (idx, ext) in extents.iter().enumerate() {
        let end = ext.file_offset.checked_add(ext.len).ok_or(Errno::EIO)?;
        ext.blob_offset.checked_add(ext.len).ok_or(Errno::EIO)?;
        if idx > 0 && ext.file_offset < prev_end {
            return Err(Errno::EIO);
        }
        prev_end = end;
    }
    Ok(extents)
}

#[inline]
fn validate_base_ino(ino: u64) -> Result<u64, Errno> {
    if ino == 0 || ino >= OVERLAY_INO_BASE {
        return Err(Errno::EIO);
    }
    Ok(ino)
}

fn normalize_copyup_units(extents: &[ImageExtentDesc], max_unit_size: u64) -> Arc<[CopyUpUnit]> {
    let cap = max_unit_size.max(PAGE_SIZE_U64);
    let mut out = Vec::with_capacity(extents.len());
    let mut next_id = 0u64;
    for ext in extents {
        if ext.len == 0 {
            continue;
        }
        let mut cursor = 0u64;
        while cursor < ext.len {
            let chunk = (ext.len - cursor).min(cap);
            out.push(CopyUpUnit {
                unit_id: next_id,
                file_offset: ext.file_offset + cursor,
                len: chunk,
                blob_id: ext.blob_id,
                blob_offset: ext.blob_offset + cursor,
            });
            next_id += 1;
            cursor += chunk;
        }
    }
    out.into()
}

/// Lazy F3 [`FileBacking`] implementation reading untouched base image pages on demand
/// into `ExtentPool` with `cow_on_write = true` (zero copy-up on read!).
struct ExtentFileBacking {
    image: Arc<dyn ExtentImageSource>,
    counters: Arc<ExtentFsCounters>,
    base_size: u64,
    base_extents: Arc<[ImageExtentDesc]>,
    readahead_pages: u32,
}

impl ExtentFileBacking {
    fn page_overlaps_any_extent(&self, file_page: u64) -> bool {
        let p_start = file_page.saturating_mul(PAGE_SIZE_U64);
        let p_end = p_start.saturating_add(PAGE_SIZE_U64);
        let idx = self
            .base_extents
            .partition_point(|e| e.file_offset.saturating_add(e.len) <= p_start);
        self.base_extents
            .get(idx)
            .is_some_and(|e| e.file_offset < p_end)
    }
}

impl FileBacking for ExtentFileBacking {
    fn page_in(&self, file_page: u64, pool: &ExtentPool) -> Result<PageInOutcome, MmError> {
        debug_assert_eq!(
            held_lock_count(),
            0,
            "ExtentFileBacking::page_in must run with zero kernel locks held"
        );
        let total_pages = self.base_size.div_ceil(PAGE_SIZE_U64);
        if file_page >= total_pages || !self.page_overlaps_any_extent(file_page) {
            // Sparse zero hole: return ZeroRun so neither read() nor mmap allocates a frame unnecessarily.
            return Ok(PageInOutcome::ZeroRun {
                file_page_start: file_page,
                page_count: 1,
                direct_private: false,
            });
        }

        // Compute contiguous non-hole read-ahead window clamped to file size.
        let max_ra = self.readahead_pages.max(1) as u64;
        let max_pages = (total_pages - file_page).min(max_ra) as u32;
        let mut count = 1u32;
        while count < max_pages {
            if !self.page_overlaps_any_extent(file_page + count as u64) {
                break;
            }
            count += 1;
        }

        let slice = pool.alloc_extent(count)?;
        let win_start = file_page * PAGE_SIZE_U64;
        let win_end = (win_start + (count as u64) * PAGE_SIZE_U64).min(self.base_size);

        let first_idx = self
            .base_extents
            .partition_point(|e| e.file_offset.saturating_add(e.len) <= win_start);
        let mut scratch = Vec::new();
        for ext in &self.base_extents[first_idx..] {
            if ext.file_offset >= win_end {
                break;
            }
            let ext_end = ext.file_offset.saturating_add(ext.len);
            let ov_start = win_start.max(ext.file_offset);
            let ov_end = win_end.min(ext_end);
            if ov_start >= ov_end {
                continue;
            }
            let read_len = (ov_end - ov_start) as usize;
            scratch.resize(read_len, 0);
            let blob_off = ext.blob_offset + (ov_start - ext.file_offset);
            let n = match self
                .image
                .read_blob_range(ext.blob_id, blob_off, &mut scratch)
            {
                Ok(n) => n,
                Err(_) => {
                    let _ = pool.release_range(slice);
                    return Err(MmError::BackingIo);
                }
            };
            self.counters
                .base_bytes_read
                .fetch_add(n as u64, Ordering::Relaxed);
            if n < read_len {
                scratch[n..].fill(0);
            }
            let dst_off = ov_start - win_start;
            if pool.copy_to_guest(slice.extent, dst_off, &scratch).is_err() {
                let _ = pool.release_range(slice);
                return Err(MmError::BackingIo);
            }
        }

        Ok(PageInOutcome::Loaded(PageInExtent {
            file_page_start: file_page,
            slice,
            cow_on_write: true,
        }))
    }
}

struct ExtentFileWriteState {
    copied_up_units: BTreeSet<u64>,
    base_valid_bytes: u64,
    /// Page runs below `base_valid_bytes` seen writable by [`ExtentFileHandle::changed_data`],
    /// kept so a later write-protect (snapshot capture) does not hide them.
    seen_writable: Vec<(u64, u64)>,
}

fn merge_runs(mut runs: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    runs.retain(|&(a, b)| a < b);
    runs.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(runs.len());
    for (a, b) in runs {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

struct ExtentFileHandle {
    is_base_file: bool,
    fc: Handle<FileContent>,
    content_host: Arc<dyn FileContentHost>,
    image: Arc<dyn ExtentImageSource>,
    counters: Arc<ExtentFsCounters>,
    units: Arc<[CopyUpUnit]>,
    /// Wait-free dirty flag (never locks `write_state` under `overlay` lock).
    dirty: AtomicBool,
    write_state: Mutex<ExtentFileWriteState>,
}

impl ExtentFileHandle {
    #[inline]
    fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Acquire) || self.content_host.has_dirty_pages(self.fc)
    }

    fn read_at(&self, offset: u64, dst: &mut [u8]) -> Result<usize, Errno> {
        if self.is_base_file && self.image.direct_reads() && !self.is_dirty() {
            let n = self.read_base(offset, dst)?;
            if !self.is_dirty() {
                return Ok(n);
            }
        }
        self.content_host.read_file(self.fc, offset, dst)
    }

    /// [`Self::read_at`] of a file still equal to its base image, straight from the image.
    fn read_base(&self, offset: u64, dst: &mut [u8]) -> Result<usize, Errno> {
        let size = self.file_size()?;
        let len =
            usize::try_from(size.saturating_sub(offset)).map_or(dst.len(), |n| n.min(dst.len()));
        let (dst, end) = (&mut dst[..len], offset + len as u64);
        let mut pos = offset;
        let first = self
            .units
            .partition_point(|u| u.file_offset.saturating_add(u.len) <= offset);
        for u in self.units[first..]
            .iter()
            .take_while(|u| u.file_offset < end)
        {
            let start = u.file_offset.max(pos);
            let stop = u.file_offset.saturating_add(u.len).min(end);
            dst[(pos - offset) as usize..(start - offset) as usize].fill(0);
            let out = &mut dst[(start - offset) as usize..(stop - offset) as usize];
            let blob_off = u.blob_offset + (start - u.file_offset);
            let n = self
                .image
                .read_blob_range(u.blob_id, blob_off, out)?
                .min(out.len());
            out[n..].fill(0);
            self.counters
                .base_bytes_read
                .fetch_add(n as u64, Ordering::Relaxed);
            pos = stop;
        }
        dst[(pos - offset) as usize..].fill(0);
        Ok(len)
    }

    /// Byte ranges of this file that the overlay holds: copied-up units, pages written through
    /// a mapping, and everything resident past the base data.
    fn changed_data(&self) -> Result<ExtentDataChange, Errno> {
        let mut st = self.write_state.lock().unwrap();
        let size = self.content_host.file_size(self.fc)?;
        let resident = self.content_host.resident_page_runs(self.fc)?;
        let base_valid = if self.is_base_file {
            st.base_valid_bytes.min(size)
        } else {
            0
        };
        let valid_pages = base_valid.div_ceil(PAGE_SIZE_U64);
        let mut seen = core::mem::take(&mut st.seen_writable);
        seen.extend(
            resident
                .iter()
                .filter(|r| r.2)
                .map(|&(p, n, _)| (p, (p + n).min(valid_pages))),
        );
        st.seen_writable = merge_runs(seen);

        let mut ranges: Vec<(u64, u64)> = st
            .seen_writable
            .iter()
            .map(|&(a, b)| (a * PAGE_SIZE_U64, (b * PAGE_SIZE_U64).min(base_valid)))
            .collect();
        ranges.extend(st.copied_up_units.iter().map(|&u| {
            let unit = self.units[u as usize];
            let end = unit.file_offset.saturating_add(unit.len);
            (unit.file_offset, end.min(base_valid))
        }));
        let tail_page = base_valid / PAGE_SIZE_U64;
        ranges.extend(
            resident
                .iter()
                .filter(|r| r.0 + r.1 > tail_page)
                .map(|&(p, n, _)| (p.max(tail_page) * PAGE_SIZE_U64, (p + n) * PAGE_SIZE_U64)),
        );
        for r in &mut ranges {
            r.1 = r.1.min(size);
        }
        Ok(ExtentDataChange {
            base_valid_bytes: base_valid,
            runs: merge_runs(ranges),
        })
    }

    fn file_size(&self) -> Result<u64, Errno> {
        self.content_host.file_size(self.fc)
    }

    /// Perform extent-level copy-up for any untouched base [`CopyUpUnit`]s overlapping
    /// `[offset, offset + src.len())`, then apply the write into `self.fc` (synchronously
    /// invalidating any `MAP_SHARED` mappers when replacing a read-only extent).
    fn write_at(&self, offset: u64, src: &[u8]) -> Result<(usize, u64), Errno> {
        if src.is_empty() {
            return Ok((0, self.file_size()?));
        }
        let mut st = self.write_state.lock().unwrap();
        self.write_at_locked(&mut st, offset, src)
    }

    fn write_at_locked(
        &self,
        st: &mut ExtentFileWriteState,
        offset: u64,
        src: &[u8],
    ) -> Result<(usize, u64), Errno> {
        if src.is_empty() {
            return Ok((0, self.content_host.file_size(self.fc)?));
        }
        let write_end = offset.checked_add(src.len() as u64).ok_or(Errno::EFBIG)?;

        if !self.is_base_file || self.units.is_empty() {
            let n = self.content_host.write_file(self.fc, offset, src)?;
            self.dirty.store(true, Ordering::Release);
            let sz = self.content_host.file_size(self.fc)?;
            return Ok((n, sz));
        }

        let valid_base = st.base_valid_bytes;
        // Track sub-intervals of `[offset, write_end)` already applied while copying up base units.
        let mut applied_ranges: Vec<(u64, u64)> = Vec::new();

        if offset < valid_base {
            let first_idx = self
                .units
                .partition_point(|u| u.file_offset.saturating_add(u.len) <= offset);
            for unit in &self.units[first_idx..] {
                if unit.file_offset >= write_end || unit.file_offset >= valid_base {
                    break;
                }
                if st.copied_up_units.contains(&unit.unit_id) {
                    continue;
                }
                let unit_end = unit.file_offset.saturating_add(unit.len).min(valid_base);
                if unit_end <= unit.file_offset {
                    continue;
                }

                // Collect ONLY contiguous subranges of pages inside this unit that are NOT
                // already dirty/writable in `FileContent`. Never read back or rewrite pages
                // already dirtied via `MAP_SHARED` outside `[offset, write_end)` so concurrent
                // `MAP_SHARED` stores to untouched pages are never clobbered.
                let first_page = unit.file_offset / PAGE_SIZE_U64;
                let last_page = (unit_end - 1) / PAGE_SIZE_U64;
                let mut copyup_runs: Vec<(u64, u64)> = Vec::new();
                let mut run_start: Option<u64> = None;
                for p in first_page..=last_page {
                    let p_start = (p * PAGE_SIZE_U64).max(unit.file_offset);
                    let p_end = ((p + 1) * PAGE_SIZE_U64).min(unit_end);
                    if !self.content_host.is_page_dirty_writable(self.fc, p) {
                        run_start.get_or_insert(p_start);
                    } else if let Some(rs) = run_start.take() {
                        copyup_runs.push((rs, p_start));
                    }
                    if p == last_page
                        && let Some(rs) = run_start.take()
                    {
                        copyup_runs.push((rs, p_end));
                    }
                }

                let mut unit_copied_bytes = 0u64;
                for (r_start, r_end) in copyup_runs {
                    let r_len = usize::try_from(r_end - r_start).map_err(|_| Errno::EFBIG)?;
                    let mut buf = vec![0u8; r_len];
                    let blob_off = unit.blob_offset + (r_start - unit.file_offset);
                    let base_n = self
                        .image
                        .read_blob_range(unit.blob_id, blob_off, &mut buf)?;
                    self.counters
                        .base_bytes_read
                        .fetch_add(base_n as u64, Ordering::Relaxed);

                    // Splice any overlapping portion of caller's write `src` into this non-writable run.
                    let ov_start = offset.max(r_start);
                    let ov_end = write_end.min(r_end);
                    if ov_start < ov_end {
                        let dst_s = (ov_start - r_start) as usize;
                        let dst_e = (ov_end - r_start) as usize;
                        let src_s = (ov_start - offset) as usize;
                        let src_e = (ov_end - offset) as usize;
                        buf[dst_s..dst_e].copy_from_slice(&src[src_s..src_e]);
                        applied_ranges.push((ov_start, ov_end));
                    }

                    // Commit ONLY this non-writable run into FileContent (synchronously
                    // invalidating overlapping clean/shared PTEs in rvisor-kernel-mm!).
                    self.content_host.write_file(self.fc, r_start, &buf)?;
                    unit_copied_bytes = unit_copied_bytes.saturating_add(r_len as u64);
                }

                st.copied_up_units.insert(unit.unit_id);
                self.dirty.store(true, Ordering::Release);
                if unit_copied_bytes > 0 {
                    self.counters
                        .data_extents_copied_up
                        .fetch_add(1, Ordering::AcqRel);
                    self.counters
                        .data_bytes_copied_up
                        .fetch_add(unit_copied_bytes, Ordering::AcqRel);
                }
            }
        }

        // Apply any remaining portions of `src` (already-writable MAP_SHARED pages,
        // already-copied-up extents, sparse holes, or append).
        let mut cursor = offset;
        for (ap_start, ap_end) in applied_ranges {
            if cursor < ap_start {
                let s = (cursor - offset) as usize;
                let e = (ap_start - offset) as usize;
                self.content_host.write_file(self.fc, cursor, &src[s..e])?;
                self.dirty.store(true, Ordering::Release);
            }
            cursor = cursor.max(ap_end);
        }
        if cursor < write_end {
            let s = (cursor - offset) as usize;
            self.content_host.write_file(self.fc, cursor, &src[s..])?;
            self.dirty.store(true, Ordering::Release);
        }

        let new_size = self.content_host.file_size(self.fc)?;
        Ok((src.len(), new_size))
    }

    fn write_append(&self, src: &[u8]) -> Result<(u64, usize, u64), Errno> {
        let mut st = self.write_state.lock().unwrap();
        let append_off = self.content_host.file_size(self.fc)?;
        let (n, new_size) = self.write_at_locked(&mut st, append_off, src)?;
        Ok((append_off, n, new_size))
    }

    fn truncate(&self, new_len: u64) -> Result<(), Errno> {
        let mut st = self.write_state.lock().unwrap();
        self.content_host.truncate_file(self.fc, new_len)?;
        st.base_valid_bytes = st.base_valid_bytes.min(new_len);
        self.dirty.store(true, Ordering::Release);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Shared `ExtentFileStore` (`FileOps` for `FileKind::EXTENT_FILE`)
// ---------------------------------------------------------------------------

/// Shared file-operations dispatch store for all mounted [`ExtentFs`] instances in a [`crate::Vfs`],
/// registered under [`FileKind::EXTENT_FILE`].
pub struct ExtentFileStore {
    next_id: AtomicU64,
    files: RwLock<HashMap<u64, Arc<ExtentFileHandle>>>,
}

impl ExtentFileStore {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            next_id: AtomicU64::new(1),
            files: RwLock::new(HashMap::new()),
        })
    }

    fn register(&self, handle: Arc<ExtentFileHandle>) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.files.write().unwrap().insert(id, handle);
        id
    }

    fn unregister(&self, backend_id: u64) -> Option<Arc<ExtentFileHandle>> {
        if backend_id == 0 {
            return None;
        }
        self.files.write().unwrap().remove(&backend_id)
    }

    fn get(&self, backend_id: u64) -> Option<Arc<ExtentFileHandle>> {
        self.files.read().unwrap().get(&backend_id).cloned()
    }

    /// Number of currently registered extent-file handles (for leak diagnostics).
    pub fn active_file_count(&self) -> usize {
        self.files.read().unwrap().len()
    }
}

impl Default for ExtentFileStore {
    fn default() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            files: RwLock::new(HashMap::new()),
        }
    }
}

impl FileOps for ExtentFileStore {
    fn read(&self, ctx: &FileOpContext<'_>, dst: &mut [u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_readable() {
            return Err(Errno::EBADF);
        }
        let offset = ctx.offset.load(Ordering::Acquire);
        let n = self.pread(ctx, offset, dst)?;
        ctx.offset
            .store(offset.saturating_add(n as u64), Ordering::Release);
        Ok(n)
    }

    fn pread(&self, ctx: &FileOpContext<'_>, offset: u64, dst: &mut [u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_readable() {
            return Err(Errno::EBADF);
        }
        let fh = self.get(ctx.backend_id).ok_or(Errno::EIO)?;
        fh.read_at(offset, dst)
    }

    fn write(&self, ctx: &FileOpContext<'_>, src: &[u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_writable() {
            return Err(Errno::EBADF);
        }
        let fh = self.get(ctx.backend_id).ok_or(Errno::EIO)?;
        let (end_off, written, _write_size) = if ctx.flags.contains(OpenFlags::APPEND) {
            let (app_off, n, sz) = fh.write_append(src)?;
            (app_off.saturating_add(n as u64), n, sz)
        } else {
            let off = ctx.offset.load(Ordering::Acquire);
            let (n, sz) = fh.write_at(off, src)?;
            (off.saturating_add(n as u64), n, sz)
        };
        ctx.offset.store(end_off, Ordering::Release);
        if let Some(fs) = ctx.fs {
            let now = host().realtime_nanos();
            let _ = fs.update_inode_meta(ctx.inode, |m| {
                // Sample live `FileContent` size under `inode_lock` so concurrent writes
                // or truncates never publish a stale pre-unlock snapshot.
                if let Ok(cur_size) = fh.file_size() {
                    m.size = cur_size;
                }
                m.mtime_ns = now;
                m.ctime_ns = now;
            });
            fs.set_dentry_evictable(ctx.thread, ctx.dentry, false);
        }
        Ok(written)
    }

    fn pwrite(&self, ctx: &FileOpContext<'_>, offset: u64, src: &[u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_writable() {
            return Err(Errno::EBADF);
        }
        let fh = self.get(ctx.backend_id).ok_or(Errno::EIO)?;
        // Linux appends on `O_APPEND` regardless of the `pwrite` offset.
        let (written, _write_size) = if ctx.flags.contains(OpenFlags::APPEND) {
            let (_, n, sz) = fh.write_append(src)?;
            (n, sz)
        } else {
            fh.write_at(offset, src)?
        };
        if let Some(fs) = ctx.fs {
            let now = host().realtime_nanos();
            let _ = fs.update_inode_meta(ctx.inode, |m| {
                if let Ok(cur_size) = fh.file_size() {
                    m.size = cur_size;
                }
                m.mtime_ns = now;
                m.ctime_ns = now;
            });
            fs.set_dentry_evictable(ctx.thread, ctx.dentry, false);
        }
        Ok(written)
    }

    fn lseek(&self, ctx: &FileOpContext<'_>, whence: SeekFrom) -> Result<u64, Errno> {
        if ctx.flags.contains(OpenFlags::PATH) {
            return Err(Errno::EBADF);
        }
        let cur = ctx.offset.load(Ordering::Acquire);
        let next = match whence {
            SeekFrom::Start(pos) => pos,
            SeekFrom::Current(delta) => cur.checked_add_signed(delta).ok_or(Errno::EINVAL)?,
            SeekFrom::End(delta) => {
                let len = self
                    .get(ctx.backend_id)
                    .and_then(|fh| fh.file_size().ok())
                    .unwrap_or(0);
                len.checked_add_signed(delta).ok_or(Errno::EINVAL)?
            }
        };
        ctx.offset.store(next, Ordering::Release);
        Ok(next)
    }

    fn readdir(&self, ctx: &FileOpContext<'_>, _max_entries: usize) -> Result<Vec<Dirent>, Errno> {
        if ctx.flags.contains(OpenFlags::PATH) {
            return Err(Errno::EBADF);
        }
        Err(Errno::ENOTDIR)
    }

    fn poll_readiness(&self, _ctx: &FileOpContext<'_>) -> PollEvents {
        PollEvents::IN | PollEvents::RDNORM | PollEvents::OUT | PollEvents::WRNORM
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        let fs = ctx.fs.ok_or(Errno::EBADF)?;
        fs.stat_inode(ctx.inode)
    }
}

// ---------------------------------------------------------------------------
// Per-FS overlay state & `FsBacking` implementation
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug)]
struct OverlayInodeMeta {
    mode: u32,
    uid: u32,
    gid: u32,
    size: u64,
    atime_ns: u64,
    mtime_ns: u64,
    ctime_ns: u64,
    meta_copied_up: bool,
}

#[derive(Clone)]
struct LiveFileEntry {
    backend_id: u64,
    fh: Arc<ExtentFileHandle>,
    /// Currently materialized `Handle<Inode>` owning this live file entry, if any.
    active_inode: Option<Handle<Inode>>,
    /// Number of in-flight `lookup_child_pinned` calls currently holding `(backend_id, fc)`
    /// between `lookup_with_thread` and `on_lookup_complete`.
    in_flight_lookups: u32,
    /// Set when `on_inode_free_with_thread` observed `nlink == 0` while `in_flight_lookups > 0`,
    /// deferring teardown of a dirty unlinked base file until the final racing lookup exits.
    pending_unlink_reclaim: bool,
}

type DirOverlayEntries = HashMap<Vec<u8>, (u64, Handle<Inode>)>;

#[derive(Default)]
struct OverlayState {
    /// Whiteouts per directory `dir_ino`: child names hidden from the base image.
    whiteouts: HashMap<u64, HashSet<Vec<u8>>>,
    /// Entries the overlay holds per directory `dir_ino` (created, linked or renamed there):
    /// `name -> (child ino, child inode)`, for [`ExtentFs::overlay_changes`].
    entries: HashMap<u64, DirOverlayEntries>,
    /// Known base `(dir_ino, name)` entries discovered outside kernel locks so
    /// `on_entry_removed` / `on_entry_renamed` can check base presence with zero I/O.
    known_base_entries: HashSet<(u64, Vec<u8>)>,
    /// Cached base child names per base directory `dir_ino` (populated outside `DentryRow` lock).
    base_dir_names: HashMap<u64, Arc<Vec<Vec<u8>>>>,
    /// Live `Handle<Inode>` map for base inodes (preserves hardlink sharing).
    base_inode_handles: HashMap<u64, Handle<Inode>>,
    /// Copied-up overlay metadata keyed by `ino`.
    overlay_meta: HashMap<u64, OverlayInodeMeta>,
    /// Live regular-file handles keyed by `ino`.
    live_files: HashMap<u64, LiveFileEntry>,
    /// Inode numbers whose `FileContent` is currently undergoing lock-free teardown
    /// (`destroy_file_content`); concurrent lookups/teardowns wait on `overlay_cv`.
    tearing_down: HashSet<u64>,
    /// Unlinked (`nlink == 0`) or overlay `FileContent` handles that returned `EBUSY`
    /// because an active `mmap` still held a reverse-map reference; retried on subsequent
    /// teardowns and `ExtentFs::unmount`.
    orphaned_fcs: Vec<Handle<FileContent>>,
}

impl OverlayState {
    fn take_entry(&mut self, dir_ino: u64, name: &[u8]) -> Option<(u64, Handle<Inode>)> {
        let names = self.entries.get_mut(&dir_ino)?;
        let entry = names.remove(name);
        if names.is_empty() {
            self.entries.remove(&dir_ino);
        }
        entry
    }
}

struct ExtentFsBacking {
    image: Arc<dyn ExtentImageSource>,
    store: Arc<ExtentFileStore>,
    content_host: Arc<dyn FileContentHost>,
    counters: Arc<ExtentFsCounters>,
    config: ExtentFsConfig,
    next_prepared_ino: AtomicU64,
    overlay: Mutex<OverlayState>,
    overlay_cv: Condvar,
}

impl ExtentFsBacking {
    #[inline]
    fn is_base_ino(ino: u64) -> bool {
        ino < OVERLAY_INO_BASE
    }

    fn is_whiteout(&self, dir_ino: u64, name: &[u8]) -> bool {
        self.overlay
            .lock()
            .unwrap()
            .whiteouts
            .get(&dir_ino)
            .is_some_and(|s| s.contains(name))
    }

    fn ensure_base_dir_names(&self, dir_ino: u64) -> Result<Arc<Vec<Vec<u8>>>, Errno> {
        if !Self::is_base_ino(dir_ino) {
            return Ok(Arc::new(Vec::new()));
        }
        if let Some(cached) = self.overlay.lock().unwrap().base_dir_names.get(&dir_ino) {
            return Ok(Arc::clone(cached));
        }
        let entries = self.image.readdir(dir_ino)?;
        for e in &entries {
            let _ = validate_base_ino(e.inode_id)?;
        }
        let names: Vec<Vec<u8>> = entries.iter().map(|e| e.name.clone()).collect();
        let arc = Arc::new(names);
        let mut ov = self.overlay.lock().unwrap();
        for e in &entries {
            ov.known_base_entries.insert((dir_ino, e.name.clone()));
        }
        ov.base_dir_names.insert(dir_ino, Arc::clone(&arc));
        Ok(arc)
    }

    fn get_or_create_base_file(
        &self,
        thread: &RegisteredThread,
        ino: u64,
        base_size: u64,
    ) -> Result<(u64, Handle<FileContent>, bool), Errno> {
        {
            let mut ov = self.overlay.lock().unwrap();
            while ov.tearing_down.contains(&ino) {
                ov = self.overlay_cv.wait(ov).unwrap();
            }
            if let Some(entry) = ov.live_files.get_mut(&ino) {
                entry.in_flight_lookups = entry.in_flight_lookups.saturating_add(1);
                let dirty = entry.fh.is_dirty();
                return Ok((entry.backend_id, entry.fh.fc, dirty));
            }
        }

        // Load and defensively sort/validate base extents and construct `FileContent`
        // strictly outside `overlay` lock!
        let base_extents = validate_and_sort_extents(self.image.file_extents(ino)?)?;
        let units = normalize_copyup_units(&base_extents, self.config.max_copyup_extent_size);
        let backing: Arc<dyn FileBacking> = Arc::new(ExtentFileBacking {
            image: Arc::clone(&self.image),
            counters: Arc::clone(&self.counters),
            base_size,
            base_extents: base_extents.into(),
            readahead_pages: self.config.readahead_pages,
        });
        let fc = self
            .content_host
            .create_file_content(thread, base_size, Some(backing))?;

        let fh = Arc::new(ExtentFileHandle {
            is_base_file: true,
            fc,
            content_host: Arc::clone(&self.content_host),
            image: Arc::clone(&self.image),
            counters: Arc::clone(&self.counters),
            units,
            dirty: AtomicBool::new(false),
            write_state: Mutex::new(ExtentFileWriteState {
                copied_up_units: BTreeSet::new(),
                seen_writable: Vec::new(),
                base_valid_bytes: base_size,
            }),
        });

        let mut ov = self.overlay.lock().unwrap();
        while ov.tearing_down.contains(&ino) {
            ov = self.overlay_cv.wait(ov).unwrap();
        }
        if let Some(existing) = ov.live_files.get_mut(&ino) {
            existing.in_flight_lookups = existing.in_flight_lookups.saturating_add(1);
            let res = (existing.backend_id, existing.fh.fc, existing.fh.is_dirty());
            drop(ov);
            let _ = self.content_host.destroy_file_content(thread, fc);
            return Ok(res);
        }
        let backend_id = self.store.register(Arc::clone(&fh));
        ov.live_files.insert(
            ino,
            LiveFileEntry {
                backend_id,
                fh,
                active_inode: None,
                in_flight_lookups: 1,
                pending_unlink_reclaim: false,
            },
        );
        Ok((backend_id, fc, false))
    }

    fn finish_teardown_entry(
        &self,
        thread: &RegisteredThread,
        ino: u64,
        entry: LiveFileEntry,
        extra_backend_id: u64,
        keep_on_ebusy: bool,
    ) {
        let bid = entry.backend_id;
        let fc = entry.fh.fc;
        match self.content_host.destroy_file_content(thread, fc) {
            Ok(()) => {
                {
                    let mut ov = self.overlay.lock().unwrap();
                    ov.tearing_down.remove(&ino);
                }
                self.overlay_cv.notify_all();
                let _ = self.store.unregister(bid);
                if extra_backend_id != 0 && extra_backend_id != bid {
                    let _ = self.store.unregister(extra_backend_id);
                }
            }
            Err(Errno::EBUSY) => {
                if keep_on_ebusy {
                    // Still actively mapped via `mmap` in an AddressSpace and still linked
                    // in the base image: restore `live_files` entry so re-opening shares `fc`.
                    {
                        let mut ov = self.overlay.lock().unwrap();
                        ov.live_files.insert(ino, entry);
                        ov.tearing_down.remove(&ino);
                    }
                    self.overlay_cv.notify_all();
                } else {
                    // Unlinked (`nlink == 0`) or overlay file still mapped via `mmap`:
                    // no open FD or inode references `bid` anymore, so unregister `bid`
                    // and defer `fc` destruction until `munmap` + next teardown/unmount.
                    {
                        let mut ov = self.overlay.lock().unwrap();
                        ov.orphaned_fcs.push(fc);
                        ov.tearing_down.remove(&ino);
                    }
                    self.overlay_cv.notify_all();
                    let _ = self.store.unregister(bid);
                    if extra_backend_id != 0 && extra_backend_id != bid {
                        let _ = self.store.unregister(extra_backend_id);
                    }
                }
            }
            Err(_) => {
                {
                    let mut ov = self.overlay.lock().unwrap();
                    ov.tearing_down.remove(&ino);
                }
                self.overlay_cv.notify_all();
                let _ = self.store.unregister(bid);
                if extra_backend_id != 0 && extra_backend_id != bid {
                    let _ = self.store.unregister(extra_backend_id);
                }
            }
        }
    }

    fn drain_orphaned_fcs(&self, thread: &RegisteredThread) -> usize {
        let fcs = {
            let mut ov = self.overlay.lock().unwrap();
            if ov.orphaned_fcs.is_empty() {
                return 0;
            }
            core::mem::take(&mut ov.orphaned_fcs)
        };
        let mut still_busy = Vec::new();
        for fc in fcs {
            if matches!(
                self.content_host.destroy_file_content(thread, fc),
                Err(Errno::EBUSY)
            ) {
                still_busy.push(fc);
            }
        }
        let rem = still_busy.len();
        if !still_busy.is_empty() {
            self.overlay.lock().unwrap().orphaned_fcs.extend(still_busy);
        }
        rem
    }

    fn unmount_all(&self, thread: &RegisteredThread) -> Result<(), Errno> {
        let (drained, mut orphan_fcs) = {
            let mut ov = self.overlay.lock().unwrap();
            while !ov.tearing_down.is_empty() {
                ov = self.overlay_cv.wait(ov).unwrap();
            }
            ov.base_inode_handles.clear();
            ov.overlay_meta.clear();
            ov.entries.clear();
            let live: Vec<LiveFileEntry> = ov.live_files.drain().map(|(_, v)| v).collect();
            let orphans = core::mem::take(&mut ov.orphaned_fcs);
            (live, orphans)
        };

        let mut still_busy = Vec::new();
        for entry in drained {
            let _ = self.store.unregister(entry.backend_id);
            if matches!(
                self.content_host.destroy_file_content(thread, entry.fh.fc),
                Err(Errno::EBUSY)
            ) {
                still_busy.push(entry.fh.fc);
            }
        }
        for fc in orphan_fcs.drain(..) {
            if matches!(
                self.content_host.destroy_file_content(thread, fc),
                Err(Errno::EBUSY)
            ) {
                still_busy.push(fc);
            }
        }
        if !still_busy.is_empty() {
            self.overlay.lock().unwrap().orphaned_fcs.extend(still_busy);
            return Err(Errno::EBUSY);
        }
        Ok(())
    }

    fn cleanup_all_registered(&self) {
        let drained: Vec<LiveFileEntry> = {
            let mut ov = self.overlay.lock().unwrap();
            ov.live_files.drain().map(|(_, v)| v).collect()
        };
        for entry in drained {
            let _ = self.store.unregister(entry.backend_id);
        }
    }
}

impl FsBacking for ExtentFsBacking {
    fn usage(&self) -> crate::fs::FsUsage {
        // ExtentFs has a writable copy-on-write overlay without a hard disk quota;
        // report 256 MiB / 65,536 inodes free (matching unlimited TmpFs) so tools
        // like `apt-get` that check `statfs` free space before downloading succeed.
        crate::fs::FsUsage {
            total_bytes: 256 * 1024 * 1024,
            free_bytes: 256 * 1024 * 1024,
            total_inodes: 65_536,
            free_inodes: 65_536,
        }
    }

    fn supports_lookup_miss(&self) -> bool {
        true
    }

    fn lookup_with_thread(
        &self,
        thread: &RegisteredThread,
        parent_ino: u64,
        name: &[u8],
    ) -> Result<Option<(BackingEntry, BackingMetaExtra)>, Errno> {
        if !Self::is_base_ino(parent_ino) || self.is_whiteout(parent_ino, name) {
            return Ok(None);
        }

        let Some(child_id) = self.image.lookup_child(parent_ino, name)? else {
            return Ok(None);
        };
        let child_id = validate_base_ino(child_id)?;

        let Some(info) = self.image.inode_info(child_id)? else {
            return Ok(None);
        };
        let _ = validate_base_ino(info.id)?;
        if info.id != child_id {
            return Err(Errno::EIO);
        }

        let (existing_inode, meta_override) = {
            let mut ov = self.overlay.lock().unwrap();
            ov.known_base_entries.insert((parent_ino, name.to_vec()));
            (
                ov.base_inode_handles.get(&child_id).copied(),
                ov.overlay_meta.get(&child_id).copied(),
            )
        };

        let (file_kind, backend_id, content, symlink_target, is_dirty_file) = if is_reg(info.mode) {
            let (bid, fc, dirty) = self.get_or_create_base_file(thread, child_id, info.size)?;
            (FileKind::EXTENT_FILE, bid, fc, None, dirty)
        } else if is_dir(info.mode) {
            (FileKind::DIRECTORY, 0, Handle::INVALID, None, false)
        } else if is_symlink(info.mode) {
            let target = self.image.read_symlink(child_id)?;
            (FileKind::SYMLINK, 0, Handle::INVALID, Some(target), false)
        } else {
            (FileKind::CHAR_DEV, 0, Handle::INVALID, None, false)
        };

        let (mode, uid, gid, size, atime_ns, mtime_ns, ctime_ns, evictable) = match meta_override {
            Some(om) => {
                let cur_size = if is_reg(info.mode) && content.is_valid() {
                    self.content_host.file_size(content).unwrap_or(om.size)
                } else {
                    om.size
                };
                (
                    om.mode,
                    om.uid,
                    om.gid,
                    cur_size,
                    Some(om.atime_ns),
                    Some(om.mtime_ns),
                    Some(om.ctime_ns),
                    Some(false),
                )
            }
            None => {
                let ts = if info.mtime_ns != 0 {
                    Some(info.mtime_ns)
                } else {
                    None
                };
                let cur_size = if is_reg(info.mode) && content.is_valid() {
                    self.content_host.file_size(content).unwrap_or(info.size)
                } else {
                    info.size
                };
                (
                    info.mode,
                    info.uid,
                    info.gid,
                    cur_size,
                    ts,
                    ts,
                    ts,
                    Some(!is_dirty_file),
                )
            }
        };

        let entry = BackingEntry {
            ino: child_id,
            mode,
            uid,
            gid,
            nlink: info.nlink.max(1),
            size,
            rdev: info.rdev,
            file_kind,
            backend_id,
            symlink_target,
        };
        let extra = BackingMetaExtra {
            atime_ns,
            mtime_ns,
            ctime_ns,
            content,
            existing_inode,
            evictable,
        };
        Ok(Some((entry, extra)))
    }

    fn is_hidden_in_backing(&self, parent_ino: u64, name: &[u8]) -> bool {
        Self::is_base_ino(parent_ino) && self.is_whiteout(parent_ino, name)
    }

    fn register_or_get_inode(
        &self,
        pin: &OnlinePin<'_>,
        fs: &Filesystem,
        ino: u64,
        candidate: Handle<Inode>,
    ) -> Option<Handle<Inode>> {
        if !Self::is_base_ino(ino) {
            return None;
        }
        let mut ov = self.overlay.lock().unwrap();
        if let Some(&existing) = ov.base_inode_handles.get(&ino)
            && fs.try_pin_inode(pin, existing)
        {
            return Some(existing);
        }
        ov.base_inode_handles.insert(ino, candidate);
        if let Some(entry) = ov.live_files.get_mut(&ino) {
            entry.active_inode = Some(candidate);
            entry.pending_unlink_reclaim = false;
        }
        None
    }

    fn on_lookup_complete(&self, thread: &RegisteredThread, ino: u64, file_kind: FileKind) {
        if file_kind != FileKind::EXTENT_FILE || !Self::is_base_ino(ino) {
            return;
        }
        let aborted_entry = {
            let mut ov = self.overlay.lock().unwrap();
            if let Some(entry) = ov.live_files.get_mut(&ino) {
                entry.in_flight_lookups = entry.in_flight_lookups.saturating_sub(1);
                let pending_unlink = entry.pending_unlink_reclaim;
                if entry.in_flight_lookups == 0
                    && entry.active_inode.is_none()
                    && (pending_unlink || !entry.fh.is_dirty())
                    && !ov.tearing_down.contains(&ino)
                {
                    if pending_unlink {
                        ov.overlay_meta.remove(&ino);
                    }
                    let removed = ov.live_files.remove(&ino);
                    if removed.is_some() {
                        ov.tearing_down.insert(ino);
                    }
                    removed.map(|e| (e, pending_unlink))
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some((entry, pending_unlink)) = aborted_entry {
            self.finish_teardown_entry(thread, ino, entry, 0, !pending_unlink);
            let _ = self.drain_orphaned_fcs(thread);
        }
    }

    fn readdir_entries(
        &self,
        _thread: &RegisteredThread,
        dir_ino: u64,
        cached: &[Dirent],
    ) -> Result<Option<Vec<Dirent>>, Errno> {
        if !Self::is_base_ino(dir_ino) {
            return Ok(None);
        }
        let base_entries = self.image.readdir(dir_ino)?;
        for e in &base_entries {
            let _ = validate_base_ino(e.inode_id)?;
        }
        let mut seen: HashSet<Vec<u8>> = cached.iter().map(|d| d.name.clone()).collect();
        let mut merged: Vec<Dirent> = cached.to_vec();

        let whiteouts_copy: HashSet<Vec<u8>> = {
            let mut ov = self.overlay.lock().unwrap();
            let names: Vec<Vec<u8>> = base_entries.iter().map(|e| e.name.clone()).collect();
            for e in &base_entries {
                ov.known_base_entries.insert((dir_ino, e.name.clone()));
            }
            ov.base_dir_names.insert(dir_ino, Arc::new(names));
            ov.whiteouts.get(&dir_ino).cloned().unwrap_or_default()
        };

        for entry in base_entries {
            if whiteouts_copy.contains(&entry.name) || !seen.insert(entry.name.clone()) {
                continue;
            }
            merged.push(Dirent {
                ino: entry.inode_id,
                d_type: entry.d_type,
                name: entry.name,
            });
        }
        Ok(Some(merged))
    }

    fn prepare_regular_file(
        &self,
        thread: &RegisteredThread,
        mode_perms: u32,
    ) -> Result<Option<(CreateInodeSpec, Handle<FileContent>)>, Errno> {
        let ino = self.next_prepared_ino.fetch_add(1, Ordering::Relaxed);
        let fc = self.content_host.create_file_content(thread, 0, None)?;
        let fh = Arc::new(ExtentFileHandle {
            is_base_file: false,
            fc,
            content_host: Arc::clone(&self.content_host),
            image: Arc::clone(&self.image),
            counters: Arc::clone(&self.counters),
            units: Arc::from([]),
            dirty: AtomicBool::new(true),
            write_state: Mutex::new(ExtentFileWriteState {
                copied_up_units: BTreeSet::new(),
                seen_writable: Vec::new(),
                base_valid_bytes: 0,
            }),
        });
        let backend_id = self.store.register(Arc::clone(&fh));
        self.overlay.lock().unwrap().live_files.insert(
            ino,
            LiveFileEntry {
                backend_id,
                fh,
                active_inode: None,
                in_flight_lookups: 0,
                pending_unlink_reclaim: false,
            },
        );

        let spec = CreateInodeSpec {
            mode: S_IFREG | (mode_perms & 0o7777),
            uid: 0,
            gid: 0,
            rdev: 0,
            file_kind: FileKind::EXTENT_FILE,
            backend_id,
            size: 0,
            symlink_target: None,
            evictable: Some(false),
            explicit_ino: Some(ino),
            content: fc,
        };
        Ok(Some((spec, fc)))
    }

    fn abort_regular_file(
        &self,
        thread: &RegisteredThread,
        spec: &CreateInodeSpec,
        content: Handle<FileContent>,
    ) {
        if let Some(ino) = spec.explicit_ino {
            self.overlay.lock().unwrap().live_files.remove(&ino);
        }
        let _ = self.store.unregister(spec.backend_id);
        if content.is_valid() {
            let _ = self.content_host.destroy_file_content(thread, content);
        }
    }

    fn exists_in_backing(&self, parent_ino: u64, name: &[u8]) -> Result<bool, Errno> {
        if !Self::is_base_ino(parent_ino) || self.is_whiteout(parent_ino, name) {
            return Ok(false);
        }
        if let Some(child_id) = self.image.lookup_child(parent_ino, name)? {
            let _ = validate_base_ino(child_id)?;
            self.overlay
                .lock()
                .unwrap()
                .known_base_entries
                .insert((parent_ino, name.to_vec()));
            return Ok(true);
        }
        Ok(false)
    }

    fn prepare_dir_emptiness(&self, dir_ino: u64) -> Result<(), Errno> {
        if Self::is_base_ino(dir_ino) {
            let _ = self.ensure_base_dir_names(dir_ino)?;
        }
        Ok(())
    }

    fn dir_has_live_backing_children(&self, dir_ino: u64) -> Result<bool, Errno> {
        if !Self::is_base_ino(dir_ino) {
            return Ok(false);
        }
        let ov = self.overlay.lock().unwrap();
        let Some(names) = ov.base_dir_names.get(&dir_ino) else {
            return Ok(false);
        };
        let whiteouts = ov.whiteouts.get(&dir_ino);
        for name in names.iter() {
            if !whiteouts.is_some_and(|w| w.contains(name)) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn on_entry_created(
        &self,
        parent_ino: u64,
        name: &[u8],
        child_ino: u64,
        child_inode: Handle<Inode>,
        _mode: u32,
        _backend_id: u64,
    ) {
        let mut ov = self.overlay.lock().unwrap();
        if let Some(wset) = ov.whiteouts.get_mut(&parent_ino) {
            wset.remove(name);
            if wset.is_empty() {
                ov.whiteouts.remove(&parent_ino);
            }
        }
        ov.entries
            .entry(parent_ino)
            .or_default()
            .insert(name.to_vec(), (child_ino, child_inode));
        if !Self::is_base_ino(child_ino)
            && let Some(entry) = ov.live_files.get_mut(&child_ino)
        {
            entry.active_inode = Some(child_inode);
        }
    }

    fn on_entry_removed(&self, parent_ino: u64, name: &[u8], _child_ino: u64, _is_dir: bool) {
        let mut ov = self.overlay.lock().unwrap();
        ov.take_entry(parent_ino, name);
        if !Self::is_base_ino(parent_ino) {
            return;
        }
        if ov.known_base_entries.contains(&(parent_ino, name.to_vec())) {
            let inserted = ov
                .whiteouts
                .entry(parent_ino)
                .or_default()
                .insert(name.to_vec());
            if inserted {
                self.counters
                    .whiteouts_created
                    .fetch_add(1, Ordering::AcqRel);
            }
        }
    }

    fn on_entry_renamed(
        &self,
        old_parent_ino: u64,
        old_name: &[u8],
        new_parent_ino: u64,
        new_name: &[u8],
        moved_ino: u64,
        _replaced_ino: Option<u64>,
        _is_dir: bool,
    ) {
        let mut ov = self.overlay.lock().unwrap();
        let moved = ov
            .take_entry(old_parent_ino, old_name)
            .map(|(_, h)| h)
            .or_else(|| ov.base_inode_handles.get(&moved_ino).copied())
            .unwrap_or(Handle::INVALID);
        ov.entries
            .entry(new_parent_ino)
            .or_default()
            .insert(new_name.to_vec(), (moved_ino, moved));
        // Record whiteout at source if `(old_parent_ino, old_name)` belongs to the base image.
        if Self::is_base_ino(old_parent_ino)
            && ov
                .known_base_entries
                .contains(&(old_parent_ino, old_name.to_vec()))
        {
            let inserted = ov
                .whiteouts
                .entry(old_parent_ino)
                .or_default()
                .insert(old_name.to_vec());
            if inserted {
                self.counters
                    .whiteouts_created
                    .fetch_add(1, Ordering::AcqRel);
            }
        }
        // Clear any whiteout at destination since a live non-evictable dentry now sits there.
        if let Some(wset) = ov.whiteouts.get_mut(&new_parent_ino) {
            wset.remove(new_name);
            if wset.is_empty() {
                ov.whiteouts.remove(&new_parent_ino);
            }
        }
    }

    fn on_metadata_changed(
        &self,
        thread: &RegisteredThread,
        fs: &Filesystem,
        ino: u64,
        dentry: Option<Handle<Dentry>>,
        meta: &InodeMeta,
    ) {
        let mut ov = self.overlay.lock().unwrap();
        let entry = ov.overlay_meta.entry(ino).or_insert(OverlayInodeMeta {
            mode: meta.mode,
            uid: meta.uid,
            gid: meta.gid,
            size: meta.size,
            atime_ns: meta.atime_ns,
            mtime_ns: meta.mtime_ns,
            ctime_ns: meta.ctime_ns,
            meta_copied_up: false,
        });
        entry.mode = meta.mode;
        entry.uid = meta.uid;
        entry.gid = meta.gid;
        entry.size = meta.size;
        entry.atime_ns = meta.atime_ns;
        entry.mtime_ns = meta.mtime_ns;
        entry.ctime_ns = meta.ctime_ns;
        if Self::is_base_ino(ino) && !entry.meta_copied_up {
            entry.meta_copied_up = true;
            self.counters
                .metadata_copyups
                .fetch_add(1, Ordering::AcqRel);
        }
        drop(ov);

        if let Some(d) = dentry {
            fs.set_dentry_evictable(thread, d, false);
        }
    }

    fn truncate_inode(
        &self,
        _thread: &RegisteredThread,
        fs: &Filesystem,
        inode: Handle<Inode>,
        ino: u64,
        backend_id: u64,
        new_len: u64,
    ) -> Result<bool, Errno> {
        let Some(fh) = self.store.get(backend_id) else {
            return Ok(false);
        };
        fh.truncate(new_len)?;
        let now = host().realtime_nanos();
        let meta = fs.update_inode_meta(inode, |m| {
            m.size = fh.file_size().unwrap_or(new_len);
            m.mtime_ns = now;
            m.ctime_ns = now;
            *m
        })?;
        let mut ov = self.overlay.lock().unwrap();
        let entry = ov.overlay_meta.entry(ino).or_insert(OverlayInodeMeta {
            mode: meta.mode,
            uid: meta.uid,
            gid: meta.gid,
            size: meta.size,
            atime_ns: meta.atime_ns,
            mtime_ns: meta.mtime_ns,
            ctime_ns: meta.ctime_ns,
            meta_copied_up: false,
        });
        entry.size = meta.size;
        entry.mtime_ns = now;
        entry.ctime_ns = now;
        Ok(true)
    }

    fn on_inode_free_with_thread(
        &self,
        thread: &RegisteredThread,
        ino: u64,
        inode: Handle<Inode>,
        _file_kind: FileKind,
        backend_id: u64,
        nlink: u32,
    ) {
        let is_base = Self::is_base_ino(ino);
        let keep_on_ebusy = is_base && nlink > 0;
        let maybe_destroy = {
            let mut ov = self.overlay.lock().unwrap();
            while ov.tearing_down.contains(&ino) {
                ov = self.overlay_cv.wait(ov).unwrap();
            }
            if ov.base_inode_handles.get(&ino) == Some(&inode) {
                ov.base_inode_handles.remove(&ino);
            }
            if !is_base || nlink == 0 {
                ov.overlay_meta.remove(&ino);
            }
            let should_reclaim = if let Some(entry) = ov.live_files.get_mut(&ino) {
                if entry.active_inode == Some(inode) {
                    entry.active_inode = None;
                }
                if entry.active_inode.is_some() || entry.in_flight_lookups > 0 {
                    if nlink == 0 && entry.active_inode.is_none() {
                        entry.pending_unlink_reclaim = true;
                    }
                    false
                } else if is_base && nlink > 0 {
                    // Cache eviction of a still-linked base file: reclaim ONLY if clean
                    // (consulting both `ExtentFileHandle::dirty` and `has_dirty_pages`!).
                    !entry.fh.is_dirty()
                } else {
                    // Permanently unlinked (`nlink == 0`, including modified base files!)
                    // or freed overlay file: always reclaim!
                    true
                }
            } else {
                false
            };

            if should_reclaim {
                let removed = ov.live_files.remove(&ino);
                if removed.is_some() {
                    ov.tearing_down.insert(ino);
                }
                removed
            } else {
                None
            }
        };

        if let Some(entry) = maybe_destroy {
            self.finish_teardown_entry(thread, ino, entry, backend_id, keep_on_ebusy);
        }
        let _ = self.drain_orphaned_fcs(thread);
    }
}

// ---------------------------------------------------------------------------
// Public `ExtentFs` mountable filesystem façade
// ---------------------------------------------------------------------------

/// Mountable read-only base image with writable extent-level copy-up overlay (`ExtentFs`).
pub struct ExtentFs {
    fs: Arc<Filesystem>,
    backing: Arc<ExtentFsBacking>,
}

impl ExtentFs {
    /// Construct a new [`ExtentFs`] wired into an `rvisor-kernel-mm` [`FileContentHost`]
    /// (typically `Arc<MmManager<P>>`) and [`ExtentFileStore`] (typically `vfs.extent_store()`).
    pub fn new(
        quiescence: Arc<QuiescenceDomain>,
        thread: &RegisteredThread,
        image: Arc<dyn ExtentImageSource>,
        store: Arc<ExtentFileStore>,
        content_host: Arc<dyn FileContentHost>,
        config: ExtentFsConfig,
    ) -> Result<Self, Errno> {
        let root_id = validate_base_ino(image.root_inode())?;
        let root_info = image.inode_info(root_id)?;
        if let Some(ri) = root_info {
            let _ = validate_base_ino(ri.id)?;
            if ri.id != root_id {
                return Err(Errno::EIO);
            }
        }

        let counters = ExtentFsCounters::new();
        let backing = Arc::new(ExtentFsBacking {
            image: Arc::clone(&image),
            store,
            content_host,
            counters,
            config: config.clone(),
            next_prepared_ino: AtomicU64::new(OVERLAY_PREPARED_INO_BASE),
            overlay: Mutex::new(OverlayState::default()),
            overlay_cv: Condvar::new(),
        });

        let table_cfg = config.table_config.unwrap_or_default();
        let fs_cfg = FilesystemConfig {
            fs_type: "extentfs",
            dentry_table: table_cfg,
            inode_table: table_cfg,
            string_table: table_cfg,
            budget: config.budget,
            // Newly created overlay entries default to non-evictable; clean materialized
            // base entries explicitly set `evictable = true` in `lookup_with_thread`.
            default_evictable: false,
            ..FilesystemConfig::default()
        };
        let fs = Filesystem::new(
            quiescence,
            thread,
            fs_cfg,
            Some(Arc::clone(&backing) as Arc<dyn FsBacking>),
        )
        .map_err(host_to_errno)?;

        // Ensure overlay `mkdir`/`symlink` auto-allocated inodes never collide with image-local IDs.
        fs.ensure_next_ino_at_least(OVERLAY_INO_BASE);

        // Apply base image root directory attributes onto `fs.root_inode()`.
        if let Some(root_info) = root_info {
            let _ = fs.update_inode_meta(fs.root_inode(), |m| {
                m.ino = root_info.id;
                m.mode = S_IFDIR | (root_info.mode & 0o7777);
                m.uid = root_info.uid;
                m.gid = root_info.gid;
                m.nlink = root_info.nlink.max(2);
                if root_info.mtime_ns != 0 {
                    m.atime_ns = root_info.mtime_ns;
                    m.mtime_ns = root_info.mtime_ns;
                    m.ctime_ns = root_info.mtime_ns;
                }
            });
        }

        Ok(Self { fs, backing })
    }

    /// Convenience constructor using a standalone [`ExtentPool`]-backed [`StandaloneFileContentHost`]
    /// (for callers without an `MmManager<Platform>`).
    pub fn new_standalone(
        quiescence: Arc<QuiescenceDomain>,
        thread: &RegisteredThread,
        image: Arc<dyn ExtentImageSource>,
        store: Arc<ExtentFileStore>,
        pool: Arc<ExtentPool>,
        config: ExtentFsConfig,
    ) -> Result<Self, Errno> {
        let host = StandaloneFileContentHost::new(pool);
        Self::new(quiescence, thread, image, store, host, config)
    }

    /// Underlying per-FS [`Filesystem`] to mount in [`crate::Vfs`].
    #[inline]
    pub fn filesystem(&self) -> Arc<Filesystem> {
        Arc::clone(&self.fs)
    }

    /// Exact copy-up, base-read, and whiteout statistics snapshot.
    #[inline]
    pub fn stats(&self) -> ExtentFsStats {
        self.backing.counters.snapshot()
    }

    /// Returns `true` if `(parent_ino, name)` currently has a whiteout installed in the overlay.
    pub fn has_whiteout(&self, parent_ino: u64, name: &[u8]) -> bool {
        self.backing.is_whiteout(parent_ino, name)
    }

    /// `true` for an inode id of the base image, `false` for one the overlay created.
    pub const fn is_base_ino(ino: u64) -> bool {
        ino < OVERLAY_INO_BASE
    }

    /// Every directory and inode the overlay changed (read-only, apart from remembering which
    /// pages were seen written through a mapping). Call with the guest stopped: nothing may
    /// change this file system meanwhile. Only overlay state is visited, never the base image's
    /// untouched inodes, so the cost follows the size of the change.
    ///
    /// Note: `seen_writable` preserves pages already observed by an earlier `overlay_changes()`
    /// call across a later snapshot write-protect, but a `MAP_SHARED`-only dirty base page
    /// write-protected by a snapshot before the first `overlay_changes()` call will not be
    /// reported as writable by `resident_page_runs` and would not be in `seen_writable`.
    pub fn overlay_changes(
        &self,
        thread: &RegisteredThread,
    ) -> Result<ExtentOverlayChanges, Errno> {
        type Candidate = (
            u64,
            Handle<Inode>,
            Option<Arc<ExtentFileHandle>>,
            Option<OverlayInodeMeta>,
        );
        let mut dirs: BTreeMap<u64, ExtentDirChange> = BTreeMap::new();
        let candidates: Vec<Candidate> = {
            let ov = self.backing.overlay.lock().unwrap();
            let mut handles: BTreeMap<u64, Handle<Inode>> = BTreeMap::new();
            for (&ino, names) in &ov.whiteouts {
                let d = dirs.entry(ino).or_insert_with(|| ExtentDirChange {
                    ino,
                    ..ExtentDirChange::default()
                });
                d.removed = names.iter().cloned().collect();
                d.removed.sort_unstable();
            }
            for (&ino, names) in &ov.entries {
                let d = dirs.entry(ino).or_insert_with(|| ExtentDirChange {
                    ino,
                    ..ExtentDirChange::default()
                });
                d.entries = names.iter().map(|(n, &(c, _))| (n.clone(), c)).collect();
                d.entries.sort_unstable();
                for &(child, h) in names.values() {
                    if !Self::is_base_ino(child) {
                        handles.insert(child, h);
                    }
                }
            }
            for &ino in ov.overlay_meta.keys() {
                handles.entry(ino).or_insert(Handle::INVALID);
            }
            for (&ino, e) in &ov.live_files {
                if e.fh.is_dirty() {
                    handles.entry(ino).or_insert(Handle::INVALID);
                }
            }
            handles
                .into_iter()
                .map(|(ino, h)| {
                    let live = ov.live_files.get(&ino);
                    let h = [
                        Some(h),
                        ov.base_inode_handles.get(&ino).copied(),
                        live.and_then(|e| e.active_inode),
                    ]
                    .into_iter()
                    .flatten()
                    .find(|h| h.is_valid())
                    .unwrap_or(Handle::INVALID);
                    let fh = live.map(|e| Arc::clone(&e.fh));
                    (ino, h, fh, ov.overlay_meta.get(&ino).copied())
                })
                .collect()
        };

        let mut inodes = Vec::with_capacity(candidates.len());
        for (ino, h, fh, om) in candidates {
            let live = h
                .is_valid()
                .then(|| self.fs.read_inode_meta(h).ok())
                .flatten()
                .filter(|m| m.ino == ino);
            let base = if Self::is_base_ino(ino) {
                self.backing.image.inode_info(ino)?
            } else {
                None
            };
            let (mode, uid, gid, mut size, mtime_ns, rdev) = match (live, om, base) {
                (Some(m), _, _) => (m.mode, m.uid, m.gid, m.size, m.mtime_ns, m.rdev),
                (None, Some(om), b) => {
                    let rdev = b.map_or(0, |b| b.rdev);
                    (om.mode, om.uid, om.gid, om.size, om.mtime_ns, rdev)
                }
                (None, None, Some(b)) => (b.mode, b.uid, b.gid, b.size, b.mtime_ns, b.rdev),
                (None, None, None) => continue,
            };
            let symlink_target = if !Self::is_base_ino(ino) && is_symlink(mode) && h.is_valid() {
                Some(self.fs.readlink_inode(thread, h)?)
            } else {
                None
            };
            let data = match fh {
                Some(fh) if is_reg(mode) && fh.is_dirty() => {
                    size = fh.file_size()?;
                    Some(fh.changed_data()?)
                }
                _ => None,
            };
            inodes.push(ExtentInodeChange {
                ino,
                mode,
                uid,
                gid,
                size,
                mtime_ns,
                rdev,
                symlink_target,
                data,
            });
        }
        Ok(ExtentOverlayChanges {
            dirs: dirs.into_values().collect(),
            inodes,
        })
    }

    /// Read regular file `ino`'s current bytes (overlay and base alike) at `offset`.
    pub fn read_overlay_file(&self, ino: u64, offset: u64, dst: &mut [u8]) -> Result<usize, Errno> {
        let fh = self
            .backing
            .overlay
            .lock()
            .unwrap()
            .live_files
            .get(&ino)
            .map(|e| Arc::clone(&e.fh))
            .ok_or(Errno::ENOENT)?;
        fh.read_at(offset, dst)
    }

    /// File contents owned by this root, including mapped orphans without a linked image inode.
    pub fn snapshot_file_inodes(&self) -> Vec<(Handle<FileContent>, Option<u64>)> {
        let ov = self.backing.overlay.lock().unwrap();
        ov.live_files
            .iter()
            .map(|(&ino, e)| (e.fh.fc, Some(ino)))
            .chain(ov.orphaned_fcs.iter().map(|&fc| (fc, None)))
            .collect()
    }

    /// Hold a base inode's page cache through mapping installation, including the
    /// first restore lookup before a guest pathname or descriptor references it.
    pub fn with_image_file<T>(
        &self,
        thread: &RegisteredThread,
        ino: u64,
        map: impl FnOnce(Handle<FileContent>) -> T,
    ) -> Result<T, Errno> {
        let info = self
            .backing
            .image
            .inode_info(ino)?
            .filter(|i| i.nlink != 0 && is_reg(i.mode))
            .ok_or(Errno::ENOENT)?;
        let (_, fc, _) = self
            .backing
            .get_or_create_base_file(thread, ino, info.size)?;
        let result = map(fc);
        self.backing
            .on_lookup_complete(thread, ino, FileKind::EXTENT_FILE);
        Ok(result)
    }

    /// Return the `Handle<FileContent>` currently attached to image/overlay inode `ino`, if any.
    pub fn file_content_for_ino(&self, ino: u64) -> Option<Handle<FileContent>> {
        self.backing
            .overlay
            .lock()
            .unwrap()
            .live_files
            .get(&ino)
            .map(|e| e.fh.fc)
    }

    /// Explicitly tear down all remaining `FileContent` rows and `ExtentFileStore`
    /// registrations owned by this mount (call after unmounting from `Vfs` when sharing
    /// an `MmManager` across mounts).
    ///
    /// Returns `Err(Errno::EBUSY)` if any `FileContent` is still mapped in an `AddressSpace`
    /// (those handles remain tracked and can be reclaimed by retrying `unmount` after `munmap`).
    pub fn unmount(&self, thread: &RegisteredThread) -> Result<(), Errno> {
        self.backing.unmount_all(thread)
    }
}

impl Drop for ExtentFsBacking {
    fn drop(&mut self) {
        self.cleanup_all_registered();
    }
}
