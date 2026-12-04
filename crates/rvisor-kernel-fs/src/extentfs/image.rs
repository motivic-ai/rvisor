use super::EXTENT_ROOT_INO;
use crate::abi::{S_IFDIR, S_IFLNK, S_IFREG, is_dir, is_reg, is_symlink, mode_to_dtype};
use rvisor_kernel_abi::errno::Errno;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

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
