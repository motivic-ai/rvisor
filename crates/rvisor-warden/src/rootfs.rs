//! `RVIM` images as a sandbox root: [`RvimExtentImageSource`] adapts
//! `rvisor_image::ImageReader` plus any `BlobStore` (`LocalDirStore`,
//! `PagerClientBlobStore`, ...) to `rvisor_kernel_fs::ExtentImageSource`, which
//! `crate::fs_mount::RootSource::Image` mounts as `/` through `ExtentFs`.

use std::fmt;
use std::sync::Arc;

use rvisor_blob::{BlobId, BlobStore};
use rvisor_image::{ImageError, ImageInodeId, ImageReader, InodeKind};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::abi::mode_to_dtype;
use rvisor_kernel_fs::{
    ExtentImageSource, ImageBlobId, ImageDirEntry, ImageExtentDesc, ImageInodeInfo,
};

/// `ExtentImageSource` over a verified `RVIM` image index and the store holding its data blobs.
///
/// `ImageBlobId` carries the extent's index into the image's `refs` (little-endian `u64`), so
/// resolving it to the 33-byte `BlobId` is one bounds-checked array load.
pub struct RvimExtentImageSource {
    reader: ImageReader,
    store: Arc<dyn BlobStore>,
}

impl RvimExtentImageSource {
    /// Load and verify image index `image_id` from `store`.
    pub fn load(store: Arc<dyn BlobStore>, image_id: &BlobId) -> Result<Self, ImageError> {
        let reader = ImageReader::load(store.as_ref(), image_id)?;
        Ok(Self::new(reader, store))
    }

    /// Wrap an already loaded `reader` whose data blobs live in `store`.
    pub fn new(reader: ImageReader, store: Arc<dyn BlobStore>) -> Self {
        Self { reader, store }
    }

    pub fn reader(&self) -> &ImageReader {
        &self.reader
    }

    /// Resolve an `ImageBlobId` handed out by [`ExtentImageSource::file_extents`].
    pub fn blob_id(&self, id: ImageBlobId) -> Option<BlobId> {
        let b = id.as_bytes();
        if b[8..].iter().any(|&x| x != 0) {
            return None;
        }
        let idx = u64::from_le_bytes(b[..8].try_into().ok()?);
        self.reader.refs().get(usize::try_from(idx).ok()?).copied()
    }
}

impl fmt::Debug for RvimExtentImageSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RvimExtentImageSource")
            .field("image_id", &self.reader.image_id())
            .finish_non_exhaustive()
    }
}

fn image_errno(err: ImageError) -> Errno {
    match err {
        ImageError::InodeNotFound(_) => Errno::ENOENT,
        ImageError::NotADirectory(_) => Errno::ENOTDIR,
        ImageError::NotASymlink(_) | ImageError::NotARegularFile(_) => Errno::EINVAL,
        _ => Errno::EIO,
    }
}

fn ino(id: u64) -> Result<ImageInodeId, Errno> {
    u32::try_from(id)
        .map(ImageInodeId)
        .map_err(|_| Errno::ENOENT)
}

impl ExtentImageSource for RvimExtentImageSource {
    fn lookup_child(&self, parent_id: u64, name: &[u8]) -> Result<Option<u64>, Errno> {
        self.reader
            .lookup(ino(parent_id)?, name)
            .map(|c| c.map(|c| u64::from(c.0)))
            .map_err(image_errno)
    }

    fn readdir(&self, dir_id: u64) -> Result<Vec<ImageDirEntry>, Errno> {
        let entries = self.reader.readdir(ino(dir_id)?).map_err(image_errno)?;
        Ok(entries
            .into_iter()
            .map(|e| ImageDirEntry {
                name: e.name.to_vec(),
                inode_id: u64::from(e.inode.0),
                d_type: mode_to_dtype(e.kind.mode_type_bits()),
            })
            .collect())
    }

    fn inode_info(&self, id: u64) -> Result<Option<ImageInodeInfo>, Errno> {
        let Ok(i) = ino(id) else { return Ok(None) };
        let inode = match self.reader.getattr(i) {
            Ok(inode) => inode,
            Err(ImageError::InodeNotFound(_)) => return Ok(None),
            Err(err) => return Err(image_errno(err)),
        };
        let mtime_ns = u64::try_from(inode.mtime_sec)
            .unwrap_or(0)
            .saturating_mul(1_000_000_000)
            .saturating_add(u64::from(inode.mtime_nsec));
        Ok(Some(ImageInodeInfo {
            id,
            mode: inode.full_mode(),
            uid: inode.uid,
            gid: inode.gid,
            size: inode.size,
            mtime_ns,
            nlink: inode.nlink,
            rdev: inode.linux_rdev(),
        }))
    }

    fn read_symlink(&self, id: u64) -> Result<Vec<u8>, Errno> {
        self.reader
            .readlink(ino(id)?)
            .map(<[u8]>::to_vec)
            .map_err(image_errno)
    }

    fn file_extents(&self, id: u64) -> Result<Vec<ImageExtentDesc>, Errno> {
        let inode = self.reader.getattr(ino(id)?).map_err(image_errno)?;
        if inode.kind != InodeKind::Regular {
            return Err(Errno::EINVAL);
        }
        let (start, count) = inode.extent_range().ok_or(Errno::EINVAL)?;
        let extents = self
            .reader
            .index()
            .extents
            .get(start as usize..(start as usize + count as usize))
            .ok_or(Errno::EIO)?;
        Ok(extents
            .iter()
            .map(|e| ImageExtentDesc {
                file_offset: e.file_offset,
                len: u64::from(e.len),
                blob_id: ImageBlobId::from_u64(u64::from(e.ref_index)),
                blob_offset: u64::from(e.blob_offset),
            })
            .collect())
    }

    fn read_blob_range(
        &self,
        blob_id: ImageBlobId,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<usize, Errno> {
        if dst.is_empty() {
            return Ok(0);
        }
        let id = self.blob_id(blob_id).ok_or(Errno::EIO)?;
        let bytes = self
            .store
            .get_range(&id, offset, dst.len())
            .map_err(|_| Errno::EIO)?;
        let n = bytes.len().min(dst.len());
        dst[..n].copy_from_slice(&bytes[..n]);
        Ok(n)
    }
}
