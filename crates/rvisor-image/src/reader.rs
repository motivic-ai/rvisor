//! Read-only image filesystem reader for `rvisor-kernel-fs` and tooling.
//!
//! [`ImageReader`] loads and verifies an [`IndexKind::ImageIndex`](rvisor_blob::IndexKind::ImageIndex)
//! blob from any [`BlobStore`] and exposes O(1) inode attribute lookup, O(log N) binary-search
//! directory lookup, POSIX path resolution with symlink-loop protection, resolved blob extents,
//! and sparse-aware range reads.

use rvisor_blob::{BlobId, BlobStore};

use crate::error::ImageError;
use crate::format::{
    ImageConfig, ImageIndex, ImageInode, ImageInodeId, ImageXattr, InodeKind, ROOT_INODE_ID,
};

/// Maximum number of symbolic links followed during a single path resolution (matches Linux).
pub const MAX_SYMLINK_DEPTH: usize = 40;

/// Borrowed directory entry returned by [`ImageReader::readdir`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DirEntryRef<'a> {
    pub name: &'a [u8],
    pub inode: ImageInodeId,
    pub kind: InodeKind,
}

impl<'a> DirEntryRef<'a> {
    /// Return the entry name as UTF-8 if it is valid UTF-8.
    pub fn name_str(&self) -> Option<&'a str> {
        std::str::from_utf8(self.name).ok()
    }
}

/// File extent whose `ref_index` has been resolved to its content-addressed [`BlobId`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct ResolvedExtent {
    pub file_offset: u64,
    pub blob_id: BlobId,
    pub blob_offset: u32,
    pub len: u32,
}

/// Verified, immutable reader over an ingested `RVIM` image index.
#[derive(Clone, Debug)]
pub struct ImageReader {
    image_id: BlobId,
    index: ImageIndex,
}

impl ImageReader {
    /// Load, hash-verify, decode, and validate an `ImageIndex` blob from `store`.
    pub fn load<S: BlobStore + ?Sized>(store: &S, image_id: &BlobId) -> Result<Self, ImageError> {
        let env = store.get_index(image_id)?;
        let index = ImageIndex::from_envelope(&env)?;
        Ok(Self {
            image_id: *image_id,
            index,
        })
    }

    /// Construct a reader from an already-decoded [`ImageIndex`] after validating its invariants.
    pub fn from_index(image_id: BlobId, index: ImageIndex) -> Result<Self, ImageError> {
        index.validate()?;
        Ok(Self { image_id, index })
    }

    /// Return the content-addressed [`BlobId`] of this image's `ImageIndex` blob.
    pub const fn image_id(&self) -> BlobId {
        self.image_id
    }

    /// Return the image runtime configuration (`entrypoint`, `cmd`, `env`, `working_dir`, `user`).
    pub fn config(&self) -> &ImageConfig {
        &self.index.config
    }

    /// Return the root directory inode ID (`ImageInodeId(1)`).
    pub const fn root_inode(&self) -> ImageInodeId {
        ROOT_INODE_ID
    }

    /// Return the total number of inodes in this image.
    pub fn inode_count(&self) -> usize {
        self.index.inodes.len()
    }

    /// Return all data [`BlobId`]s referenced in the image's `IndexEnvelope.refs`.
    pub fn refs(&self) -> &[BlobId] {
        &self.index.refs
    }

    /// Borrow the underlying validated [`ImageIndex`].
    pub fn index(&self) -> &ImageIndex {
        &self.index
    }

    /// Fetch inode metadata in O(1) by image-local [`ImageInodeId`].
    pub fn getattr(&self, ino: ImageInodeId) -> Result<&ImageInode, ImageError> {
        if !ino.is_valid() {
            return Err(ImageError::InodeNotFound(ino));
        }
        self.index
            .inodes
            .get((ino.0 - 1) as usize)
            .ok_or(ImageError::InodeNotFound(ino))
    }

    /// Return all extended attributes attached to inode `ino` in strictly ascending name order.
    pub fn xattrs(&self, ino: ImageInodeId) -> Result<&[ImageXattr], ImageError> {
        let _ = self.getattr(ino)?;
        Ok(self.index.xattrs.get(&ino).map_or(&[], Vec::as_slice))
    }

    /// Look up a single extended attribute `name` (e.g.
    /// [`XATTR_SECURITY_CAPABILITY`](crate::XATTR_SECURITY_CAPABILITY)) on inode `ino` via binary
    /// search.
    pub fn get_xattr(&self, ino: ImageInodeId, name: &[u8]) -> Result<Option<&[u8]>, ImageError> {
        let list = self.xattrs(ino)?;
        let found = list.binary_search_by(|x| x.name.as_slice().cmp(name));
        Ok(found.ok().map(|idx| list[idx].value.as_slice()))
    }

    /// Look up a single direct child entry `name` inside directory `dir` via binary search.
    ///
    /// Synthetic `.` and `..` entries are not stored in the directory table (use
    /// [`Self::resolve_path`] for full POSIX path traversal).
    pub fn lookup(
        &self,
        dir: ImageInodeId,
        name: &[u8],
    ) -> Result<Option<ImageInodeId>, ImageError> {
        let inode = self.getattr(dir)?;
        let Some((start, count)) = inode.dirent_range() else {
            return Err(ImageError::NotADirectory(dir));
        };
        let slice = &self.index.dirents[start as usize..(start + count) as usize];
        let pool = &self.index.string_pool;

        let found = slice.binary_search_by(|d| {
            let ns = d.name_offset as usize;
            let entry_name = &pool[ns..ns + d.name_len as usize];
            entry_name.cmp(name)
        });

        Ok(found.ok().map(|idx| slice[idx].child))
    }

    /// Resolve a UTF-8 path (e.g. `"/usr/bin/sh"`) without following a final symbolic link
    /// (unless the path ends with a trailing `'/'`, matching POSIX `lstat` semantics).
    ///
    /// Intermediate symbolic links are followed up to [`MAX_SYMLINK_DEPTH`].
    pub fn resolve_path(&self, path: &str) -> Result<Option<ImageInodeId>, ImageError> {
        self.resolve_path_bytes(path.as_bytes(), false)
    }

    /// Resolve a UTF-8 path with explicit control over whether a final symbolic link is followed.
    pub fn resolve_path_follow(
        &self,
        path: &str,
        follow_final_symlink: bool,
    ) -> Result<Option<ImageInodeId>, ImageError> {
        self.resolve_path_bytes(path.as_bytes(), follow_final_symlink)
    }

    /// Resolve a raw POSIX byte path with explicit control over whether a final symbolic link
    /// is followed.
    pub fn resolve_path_bytes(
        &self,
        path: &[u8],
        follow_final_symlink: bool,
    ) -> Result<Option<ImageInodeId>, ImageError> {
        if path.contains(&0) {
            return Err(ImageError::InvalidPath("path contains NUL byte".into()));
        }
        if path.is_empty() {
            return Ok(None);
        }

        let mut trailing_slash = path.ends_with(b"/");
        let mut pending: Vec<&[u8]> = path
            .split(|&b| b == b'/')
            .filter(|c| !c.is_empty())
            .rev()
            .collect();

        let mut dir_stack: Vec<ImageInodeId> = vec![ROOT_INODE_ID];
        let mut symlinks_followed = 0usize;

        while let Some(comp) = pending.pop() {
            let cur = *dir_stack.last().expect("dir_stack always has root");
            if !self.getattr(cur)?.kind.is_dir() {
                return Err(ImageError::NotADirectory(cur));
            }

            if comp == b"." {
                continue;
            }
            if comp == b".." {
                if dir_stack.len() > 1 {
                    dir_stack.pop();
                }
                continue;
            }

            let Some(child) = self.lookup(cur, comp)? else {
                return Ok(None);
            };
            let child_inode = self.getattr(child)?;
            let has_more = !pending.is_empty();

            if child_inode.kind.is_symlink() && (has_more || follow_final_symlink || trailing_slash)
            {
                symlinks_followed += 1;
                if symlinks_followed > MAX_SYMLINK_DEPTH {
                    return Err(ImageError::SymlinkLoop);
                }

                let target = self.readlink(child)?;
                if target.is_empty() {
                    return Ok(None);
                }
                if target.starts_with(b"/") {
                    dir_stack.truncate(1);
                }
                if !has_more && target.ends_with(b"/") {
                    trailing_slash = true;
                }
                for target_comp in target.split(|&b| b == b'/').filter(|c| !c.is_empty()).rev() {
                    pending.push(target_comp);
                }
            } else {
                dir_stack.push(child);
            }
        }

        let final_ino = *dir_stack.last().expect("dir_stack always has root");
        if trailing_slash && !self.getattr(final_ino)?.kind.is_dir() {
            return Err(ImageError::NotADirectory(final_ino));
        }
        Ok(Some(final_ino))
    }

    /// List all entries of directory `dir` in lexicographical byte order.
    pub fn readdir(&self, dir: ImageInodeId) -> Result<Vec<DirEntryRef<'_>>, ImageError> {
        let inode = self.getattr(dir)?;
        let Some((start, count)) = inode.dirent_range() else {
            return Err(ImageError::NotADirectory(dir));
        };
        let slice = &self.index.dirents[start as usize..(start + count) as usize];
        let pool = &self.index.string_pool;

        let mut out = Vec::with_capacity(slice.len());
        for d in slice {
            let ns = d.name_offset as usize;
            out.push(DirEntryRef {
                name: &pool[ns..ns + d.name_len as usize],
                inode: d.child,
                kind: d.kind,
            });
        }
        Ok(out)
    }

    /// Return the raw target bytes of symbolic link `ino`.
    pub fn readlink(&self, ino: ImageInodeId) -> Result<&[u8], ImageError> {
        let inode = self.getattr(ino)?;
        let Some((offset, len)) = inode.symlink_target_range() else {
            return Err(ImageError::NotASymlink(ino));
        };
        let start = offset as usize;
        Ok(&self.index.string_pool[start..start + len as usize])
    }

    /// Return the resolved data extents for regular file `ino`.
    pub fn file_extents(&self, ino: ImageInodeId) -> Result<Vec<ResolvedExtent>, ImageError> {
        let inode = self.getattr(ino)?;
        let Some((start, count)) = inode.extent_range() else {
            return Err(ImageError::NotARegularFile(ino));
        };
        let slice = &self.index.extents[start as usize..(start + count) as usize];

        let mut out = Vec::with_capacity(slice.len());
        for ext in slice {
            out.push(ResolvedExtent {
                file_offset: ext.file_offset,
                blob_id: self.index.refs[ext.ref_index as usize],
                blob_offset: ext.blob_offset,
                len: ext.len,
            });
        }
        Ok(out)
    }

    /// Read up to `len` bytes from regular file `ino` starting at `offset`, clamping at EOF
    /// and zero-filling any sparse holes not covered by an extent.
    pub fn read_file_range<S: BlobStore + ?Sized>(
        &self,
        store: &S,
        ino: ImageInodeId,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, ImageError> {
        let inode = self.getattr(ino)?;
        let Some((start, count)) = inode.extent_range() else {
            return Err(ImageError::NotARegularFile(ino));
        };

        if offset >= inode.size || len == 0 {
            return Ok(Vec::new());
        }

        let remaining = inode.size - offset;
        let to_read = remaining.min(len as u64) as usize;
        let end = offset + to_read as u64;
        let mut out = vec![0u8; to_read];

        let extents = &self.index.extents[start as usize..(start + count) as usize];
        if extents.is_empty() {
            return Ok(out);
        }

        // Jump directly to the first extent whose end exceeds `offset`.
        let first_idx = extents.partition_point(|e| e.file_offset + u64::from(e.len) <= offset);

        for ext in &extents[first_idx..] {
            if ext.file_offset >= end {
                break;
            }
            let ext_end = ext.file_offset + u64::from(ext.len);
            let overlap_start = offset.max(ext.file_offset);
            let overlap_end = end.min(ext_end);
            if overlap_start >= overlap_end {
                continue;
            }

            let ext_delta = overlap_start - ext.file_offset;
            let read_len = (overlap_end - overlap_start) as usize;
            let blob_id = self.index.refs[ext.ref_index as usize];
            let blob_offset = u64::from(ext.blob_offset) + ext_delta;

            let data = store.get_range(&blob_id, blob_offset, read_len)?;
            let dst_start = (overlap_start - offset) as usize;
            out[dst_start..dst_start + read_len].copy_from_slice(&data);
        }

        Ok(out)
    }

    /// Read the complete contents of regular file `ino` (zero-filling any sparse holes).
    pub fn read_file<S: BlobStore + ?Sized>(
        &self,
        store: &S,
        ino: ImageInodeId,
    ) -> Result<Vec<u8>, ImageError> {
        let inode = self.getattr(ino)?;
        if !inode.kind.is_regular() {
            return Err(ImageError::NotARegularFile(ino));
        }
        let len = usize::try_from(inode.size).map_err(|_| {
            ImageError::InvalidFormat(format!("file inode {ino} size exceeds platform usize"))
        })?;
        self.read_file_range(store, ino, 0, len)
    }
}
