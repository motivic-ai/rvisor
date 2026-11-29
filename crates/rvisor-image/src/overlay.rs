//! Copy-on-write overlay commit engine (`ImageOverlay` + [`apply_overlay_to_image`]) for
//! producing content-addressed `RVIM` [`ImageIndex`] snapshots with zero-copy extent sharing.
//!
//! Serves both:
//! 1. **Rootfs overlay commits (`ExtentFs` -> `RVIM` / `SnapshotParts::FILESYSTEM`):** patching
//!    4 KiB inside a 100 MiB multi-extent file writes ONLY the 4 KiB dirty extent and keeps 100%
//!    of untouched base extents pointing at their original base [`BlobId`]s; metadata-only
//!    `chmod`/`chown` writes `0` data bytes.
//! 2. **Image build step commits (`ImageBuildExecutor`):** `COPY` steps reuse source extents via
//!    [`OverlayFileData::Extents`] with zero re-hashing/re-uploading, metadata instructions update
//!    [`ImageConfig`] with zero data bytes written, and `RUN` steps commit dirty rootfs overlays.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rvisor_blob::{BlobClass, BlobError, BlobId, BlobSlice, BlobStore, ExtentPacker, split_fixed};

use crate::error::ImageError;
use crate::format::{
    ImageConfig, ImageDirent, ImageExtent, ImageIndex, ImageInode, ImageInodeId, InodeKind,
    MODE_PERM_MASK, ROOT_INODE_ID,
};
use crate::ingest::{IngestOptions, StoreRef};
use crate::reader::{ImageReader, MAX_SYMLINK_DEPTH, ResolvedExtent};

const MAX_NSEC: u32 = 999_999_999;
const ROOT_NODE_IDX: usize = 0;

/// Explicit inode metadata for a newly created or replaced entry in an [`ImageOverlay`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct OverlayNodeMeta {
    /// POSIX permission and special bits (`0..=0o7777`; masked with [`MODE_PERM_MASK`] on commit).
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
}

impl OverlayNodeMeta {
    /// Default metadata for a newly created regular file (`0o644`, `0:0`, epoch `0`).
    pub const fn default_file() -> Self {
        Self {
            mode: 0o644,
            uid: 0,
            gid: 0,
            mtime_sec: 0,
            mtime_nsec: 0,
        }
    }

    /// Default metadata for a newly created directory (`0o755`, `0:0`, epoch `0`).
    pub const fn default_dir() -> Self {
        Self {
            mode: 0o755,
            uid: 0,
            gid: 0,
            mtime_sec: 0,
            mtime_nsec: 0,
        }
    }

    /// Default metadata for a newly created symbolic link (`0o777`, `0:0`, epoch `0`).
    pub const fn default_symlink() -> Self {
        Self {
            mode: 0o777,
            uid: 0,
            gid: 0,
            mtime_sec: 0,
            mtime_nsec: 0,
        }
    }

    /// Copy metadata fields from an existing [`ImageInode`].
    pub const fn from_inode(inode: &ImageInode) -> Self {
        Self {
            mode: inode.mode & MODE_PERM_MASK,
            uid: inode.uid,
            gid: inode.gid,
            mtime_sec: inode.mtime_sec,
            mtime_nsec: inode.mtime_nsec,
        }
    }

    fn validate(&self) -> Result<(), ImageError> {
        if self.mtime_nsec > MAX_NSEC {
            return Err(ImageError::InvalidFormat(format!(
                "overlay mtime_nsec {} exceeds {MAX_NSEC}",
                self.mtime_nsec
            )));
        }
        Ok(())
    }
}

impl Default for OverlayNodeMeta {
    fn default() -> Self {
        Self::default_file()
    }
}

/// Partial in-place metadata update (`chmod` / `chown` / `utimensat`) applied without touching
/// or copying any file data extents.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct OverlayMetadataPatch {
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub mtime_sec: Option<i64>,
    pub mtime_nsec: Option<u32>,
}

impl OverlayMetadataPatch {
    /// Return `true` if no metadata field is set.
    pub const fn is_empty(&self) -> bool {
        self.mode.is_none()
            && self.uid.is_none()
            && self.gid.is_none()
            && self.mtime_sec.is_none()
            && self.mtime_nsec.is_none()
    }

    /// Merge `other` into `self` (any `Some` field in `other` overrides `self`).
    pub fn merge(&mut self, other: Self) {
        if other.mode.is_some() {
            self.mode = other.mode;
        }
        if other.uid.is_some() {
            self.uid = other.uid;
        }
        if other.gid.is_some() {
            self.gid = other.gid;
        }
        if other.mtime_sec.is_some() {
            self.mtime_sec = other.mtime_sec;
        }
        if other.mtime_nsec.is_some() {
            self.mtime_nsec = other.mtime_nsec;
        }
    }

    fn validate(&self) -> Result<(), ImageError> {
        if let Some(nsec) = self.mtime_nsec
            && nsec > MAX_NSEC
        {
            return Err(ImageError::InvalidFormat(format!(
                "overlay metadata patch mtime_nsec {nsec} exceeds {MAX_NSEC}"
            )));
        }
        Ok(())
    }
}

/// Replacement payload for one byte range inside [`OverlayFileData::ExtentPatches`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OverlayPatchData {
    /// Newly written dirty bytes to be stored/packed in the target [`BlobStore`].
    Bytes(Vec<u8>),
    /// Already-stored content-addressed data blob slice (reused with zero data copying).
    Extent {
        blob_id: BlobId,
        blob_offset: u32,
        len: u32,
    },
    /// Sparse zero hole (`len` bytes, punching out any overlapping base extents).
    Zero(u64),
}

/// Byte-range override spliced onto an existing regular file's base extent list.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OverlayExtentPatch {
    pub file_offset: u64,
    pub data: OverlayPatchData,
}

impl OverlayExtentPatch {
    /// Construct a dirty-byte patch at `file_offset`.
    pub fn bytes(file_offset: u64, bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            file_offset,
            data: OverlayPatchData::Bytes(bytes.into()),
        }
    }

    /// Construct a zero-copy patch referencing an already-stored [`ResolvedExtent`].
    pub const fn extent(ext: ResolvedExtent) -> Self {
        Self {
            file_offset: ext.file_offset,
            data: OverlayPatchData::Extent {
                blob_id: ext.blob_id,
                blob_offset: ext.blob_offset,
                len: ext.len,
            },
        }
    }

    /// Construct a sparse zero-fill / hole-punch patch at `file_offset` of length `len`.
    pub const fn zero(file_offset: u64, len: u64) -> Self {
        Self {
            file_offset,
            data: OverlayPatchData::Zero(len),
        }
    }

    /// Return the byte length covered by this patch.
    pub fn len(&self) -> u64 {
        match &self.data {
            OverlayPatchData::Bytes(b) => b.len() as u64,
            OverlayPatchData::Extent { len, .. } => u64::from(*len),
            OverlayPatchData::Zero(len) => *len,
        }
    }

    /// Return `true` if this patch covers zero bytes.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// File payload representation for regular-file creations, replacements, and extent splices.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OverlayFileData {
    /// Complete replacement file bytes (packed/split into data blobs in the target store).
    Bytes(Vec<u8>),
    /// Zero-copy replacement reusing already-stored content-addressed [`ResolvedExtent`]s.
    Extents {
        size: u64,
        extents: Vec<ResolvedExtent>,
    },
    /// Extent-level splicing on top of an existing base regular file: splits/replaces ONLY
    /// touched `[file_offset, file_offset + len)` ranges while preserving 100% of untouched
    /// base extents verbatim.
    ExtentPatches {
        new_size: u64,
        patches: Vec<OverlayExtentPatch>,
    },
}

/// Filesystem node creation or replacement in an [`ImageOverlay`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OverlayEntry {
    /// Regular file creation, replacement, or extent-level splice.
    ///
    /// When `meta` is `None`, inherits the existing base file's metadata if present (falling back
    /// to [`OverlayNodeMeta::default_file`] when creating a new file).
    Regular {
        meta: Option<OverlayNodeMeta>,
        data: OverlayFileData,
    },
    /// Directory creation or metadata update. When `opaque` is `true`, any lower-layer children
    /// are discarded before applying overlay entries under this directory.
    Directory { meta: OverlayNodeMeta, opaque: bool },
    /// Symbolic link creation or replacement.
    Symlink {
        meta: OverlayNodeMeta,
        target: Vec<u8>,
    },
    /// Character device node (`mknod`).
    CharDevice {
        meta: OverlayNodeMeta,
        major: u32,
        minor: u32,
    },
    /// Block device node (`mknod`).
    BlockDevice {
        meta: OverlayNodeMeta,
        major: u32,
        minor: u32,
    },
    /// Named pipe / FIFO node (`mknod` / `mkfifo`).
    Fifo { meta: OverlayNodeMeta },
}

/// Dirty filesystem overlay mutations to commit on top of an optional base [`ImageReader`]
/// (including `FROM scratch` when base is `None`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ImageOverlay {
    /// Deleted paths (removes a base file, symlink, special node, or entire directory subtree).
    pub whiteouts: BTreeSet<String>,
    /// File, directory, symlink, and device/FIFO creations or replacements.
    pub entries: BTreeMap<String, OverlayEntry>,
    /// Metadata-only updates (`chmod`/`chown`/`utimensat`), copying zero file extents.
    pub metadata_patches: BTreeMap<String, OverlayMetadataPatch>,
    /// Hardlink creations (`link_path -> target_path`), applied after `entries`.
    pub hardlinks: BTreeMap<String, String>,
    /// Optional replacement runtime [`ImageConfig`] (inherits base config when `None`).
    pub config: Option<ImageConfig>,
}

impl ImageOverlay {
    /// Create an empty [`ImageOverlay`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Return `true` if no filesystem or config mutations have been recorded.
    pub fn is_empty(&self) -> bool {
        self.whiteouts.is_empty()
            && self.entries.is_empty()
            && self.metadata_patches.is_empty()
            && self.hardlinks.is_empty()
            && self.config.is_none()
    }

    /// Record a whiteout deleting `path` (and its entire subtree if it was a directory).
    ///
    /// Clears any previously queued overlay entries, metadata patches, or hardlinks at or beneath
    /// `path`. The whiteout stays in place when `path` is created again: commits apply every
    /// whiteout first, so a re-created path never sees the deleted lower-layer entry.
    pub fn whiteout(&mut self, path: impl AsRef<str>) -> Result<&mut Self, ImageError> {
        let norm = normalize_non_root_path(path.as_ref(), "whiteout")?;
        self.clear_subtree(&norm);
        self.whiteouts.insert(norm);
        Ok(self)
    }

    /// Return `true` if `path` currently has a pending whiteout.
    pub fn is_whiteout(&self, path: &str) -> bool {
        normalize_overlay_path(path).is_ok_and(|norm| self.whiteouts.contains(&norm))
    }

    /// Create or replace a regular file at `path` from raw `bytes` using default file metadata
    /// (`0o644`, `0:0`, epoch `0`).
    pub fn write_file(
        &mut self,
        path: impl AsRef<str>,
        bytes: impl Into<Vec<u8>>,
    ) -> Result<&mut Self, ImageError> {
        self.write_file_with_meta(path, OverlayNodeMeta::default_file(), bytes)
    }

    /// Create or replace a regular file at `path` from raw `bytes` with explicit metadata.
    pub fn write_file_with_meta(
        &mut self,
        path: impl AsRef<str>,
        meta: OverlayNodeMeta,
        bytes: impl Into<Vec<u8>>,
    ) -> Result<&mut Self, ImageError> {
        let data = OverlayFileData::Bytes(bytes.into());
        self.create(
            path.as_ref(),
            "regular file",
            OverlayEntry::Regular {
                meta: Some(meta),
                data,
            },
        )
    }

    /// Create or replace a regular file at `path` reusing already-stored [`ResolvedExtent`]s
    /// with zero data copying.
    pub fn put_file_extents(
        &mut self,
        path: impl AsRef<str>,
        meta: OverlayNodeMeta,
        size: u64,
        extents: Vec<ResolvedExtent>,
    ) -> Result<&mut Self, ImageError> {
        let data = OverlayFileData::Extents { size, extents };
        self.create(
            path.as_ref(),
            "regular file",
            OverlayEntry::Regular {
                meta: Some(meta),
                data,
            },
        )
    }

    /// Splice extent-level byte patches onto the regular file at `path`, preserving its
    /// metadata and 100% of untouched extents.
    ///
    /// Patches queued earlier for `path` (or a file written earlier with [`Self::write_file`] /
    /// [`Self::put_file_extents`]) are kept and patched further, as sequential `pwrite` /
    /// `ftruncate` calls would.
    pub fn patch_file_extents(
        &mut self,
        path: impl AsRef<str>,
        new_size: u64,
        patches: Vec<OverlayExtentPatch>,
    ) -> Result<&mut Self, ImageError> {
        self.patch(path.as_ref(), None, new_size, patches)
    }

    /// [`Self::patch_file_extents`] with explicit replacement metadata.
    pub fn patch_file_extents_with_meta(
        &mut self,
        path: impl AsRef<str>,
        meta: OverlayNodeMeta,
        new_size: u64,
        patches: Vec<OverlayExtentPatch>,
    ) -> Result<&mut Self, ImageError> {
        meta.validate()?;
        self.patch(path.as_ref(), Some(meta), new_size, patches)
    }

    /// Create (or update metadata of) a directory at `path`.
    pub fn mkdir(
        &mut self,
        path: impl AsRef<str>,
        meta: OverlayNodeMeta,
    ) -> Result<&mut Self, ImageError> {
        meta.validate()?;
        let norm = normalize_overlay_path(path.as_ref())?;
        self.hardlinks.remove(&norm);
        self.metadata_patches.remove(&norm);
        let opaque = matches!(
            self.entries.get(&norm),
            Some(OverlayEntry::Directory { opaque: true, .. })
        );
        self.entries
            .insert(norm, OverlayEntry::Directory { meta, opaque });
        Ok(self)
    }

    /// Create an opaque directory at `path`, discarding any lower-layer children and any
    /// previously queued entries beneath it.
    pub fn mkdir_opaque(
        &mut self,
        path: impl AsRef<str>,
        meta: OverlayNodeMeta,
    ) -> Result<&mut Self, ImageError> {
        meta.validate()?;
        let norm = normalize_overlay_path(path.as_ref())?;
        self.clear_subtree(&norm);
        self.entries
            .insert(norm, OverlayEntry::Directory { meta, opaque: true });
        Ok(self)
    }

    /// Create or replace a symbolic link at `path` pointing to `target` with default symlink
    /// metadata (`0o777`, `0:0`, epoch `0`).
    pub fn symlink(
        &mut self,
        path: impl AsRef<str>,
        target: impl Into<Vec<u8>>,
    ) -> Result<&mut Self, ImageError> {
        self.symlink_with_meta(path, OverlayNodeMeta::default_symlink(), target)
    }

    /// Create or replace a symbolic link at `path` pointing to `target` with explicit metadata.
    pub fn symlink_with_meta(
        &mut self,
        path: impl AsRef<str>,
        meta: OverlayNodeMeta,
        target: impl Into<Vec<u8>>,
    ) -> Result<&mut Self, ImageError> {
        let target = target.into();
        validate_symlink_target(&target)?;
        self.create(
            path.as_ref(),
            "symlink",
            OverlayEntry::Symlink { meta, target },
        )
    }

    /// Create or replace a character device node at `path`.
    pub fn mknod_char(
        &mut self,
        path: impl AsRef<str>,
        meta: OverlayNodeMeta,
        major: u32,
        minor: u32,
    ) -> Result<&mut Self, ImageError> {
        let entry = OverlayEntry::CharDevice { meta, major, minor };
        self.create(path.as_ref(), "character device", entry)
    }

    /// Create or replace a block device node at `path`.
    pub fn mknod_block(
        &mut self,
        path: impl AsRef<str>,
        meta: OverlayNodeMeta,
        major: u32,
        minor: u32,
    ) -> Result<&mut Self, ImageError> {
        let entry = OverlayEntry::BlockDevice { meta, major, minor };
        self.create(path.as_ref(), "block device", entry)
    }

    /// Create or replace a named pipe (FIFO) node at `path`.
    pub fn mknod_fifo(
        &mut self,
        path: impl AsRef<str>,
        meta: OverlayNodeMeta,
    ) -> Result<&mut Self, ImageError> {
        self.create(path.as_ref(), "FIFO", OverlayEntry::Fifo { meta })
    }

    /// Create a hardlink at `link_path` pointing to the non-directory inode at `target_path`.
    pub fn link(
        &mut self,
        link_path: impl AsRef<str>,
        target_path: impl AsRef<str>,
    ) -> Result<&mut Self, ImageError> {
        let norm_link = normalize_non_root_path(link_path.as_ref(), "hardlink")?;
        let norm_target = normalize_non_root_path(target_path.as_ref(), "hardlink target")?;
        self.clear_subtree(&norm_link);
        self.hardlinks.insert(norm_link, norm_target);
        Ok(self)
    }

    /// Apply a metadata-only patch (`chmod`/`chown`/`utimensat`) at `path`.
    ///
    /// Merges with any existing patch queued for `path` so sequential `chmod` + `chown` calls
    /// preserve both updates.
    pub fn patch_metadata(
        &mut self,
        path: impl AsRef<str>,
        patch: OverlayMetadataPatch,
    ) -> Result<&mut Self, ImageError> {
        patch.validate()?;
        let norm = normalize_overlay_path(path.as_ref())?;
        self.metadata_patches
            .entry(norm)
            .and_modify(|existing| existing.merge(patch))
            .or_insert(patch);
        Ok(self)
    }

    /// Convenience metadata-only `chmod` at `path` (copies zero file extents).
    pub fn chmod(&mut self, path: impl AsRef<str>, mode: u32) -> Result<&mut Self, ImageError> {
        self.patch_metadata(
            path,
            OverlayMetadataPatch {
                mode: Some(mode & MODE_PERM_MASK),
                ..OverlayMetadataPatch::default()
            },
        )
    }

    /// Convenience metadata-only `chown` at `path` (copies zero file extents).
    pub fn chown(
        &mut self,
        path: impl AsRef<str>,
        uid: u32,
        gid: u32,
    ) -> Result<&mut Self, ImageError> {
        self.patch_metadata(
            path,
            OverlayMetadataPatch {
                uid: Some(uid),
                gid: Some(gid),
                ..OverlayMetadataPatch::default()
            },
        )
    }

    /// Override the runtime [`ImageConfig`] stored in the committed image.
    pub fn set_config(&mut self, config: ImageConfig) -> &mut Self {
        self.config = Some(config);
        self
    }

    fn create(
        &mut self,
        path: &str,
        label: &str,
        entry: OverlayEntry,
    ) -> Result<&mut Self, ImageError> {
        entry_meta(&entry).validate()?;
        let norm = normalize_non_root_path(path, label)?;
        self.clear_subtree(&norm);
        self.entries.insert(norm, entry);
        Ok(self)
    }

    fn patch(
        &mut self,
        path: &str,
        meta: Option<OverlayNodeMeta>,
        new_size: u64,
        patches: Vec<OverlayExtentPatch>,
    ) -> Result<&mut Self, ImageError> {
        let norm = normalize_non_root_path(path, "regular file")?;
        if self.hardlinks.contains_key(&norm) {
            return Err(ImageError::InvalidPath(format!(
                "cannot patch pending hardlink {norm:?}"
            )));
        }
        // A file replaced earlier in this overlay is whited out underneath so the lower file
        // never shows through unpatched holes.
        let (meta, patches) = match self.entries.remove(&norm) {
            None => (meta, patches),
            Some(OverlayEntry::Regular {
                meta: prev_meta,
                data,
            }) => {
                let (prev_size, prev) = match data {
                    OverlayFileData::ExtentPatches { new_size, patches } => (new_size, patches),
                    OverlayFileData::Bytes(b) => {
                        self.whiteouts.insert(norm.clone());
                        (b.len() as u64, vec![OverlayExtentPatch::bytes(0, b)])
                    }
                    OverlayFileData::Extents { size, extents } => {
                        self.whiteouts.insert(norm.clone());
                        let prev = extents.into_iter().map(OverlayExtentPatch::extent);
                        (size, prev.collect())
                    }
                };
                (
                    meta.or(prev_meta),
                    merge_patches(prev_size, prev, new_size, patches),
                )
            }
            Some(other) => {
                self.entries.insert(norm.clone(), other);
                return Err(ImageError::InvalidPath(format!(
                    "cannot patch non-regular entry {norm:?}"
                )));
            }
        };
        self.entries.insert(
            norm,
            OverlayEntry::Regular {
                meta,
                data: OverlayFileData::ExtentPatches { new_size, patches },
            },
        );
        Ok(self)
    }

    fn clear_subtree(&mut self, norm: &str) {
        self.entries.retain(|k, _| !is_at_or_under(k, norm));
        self.hardlinks.retain(|k, _| !is_at_or_under(k, norm));
        self.metadata_patches
            .retain(|k, _| !is_at_or_under(k, norm));
    }
}

fn is_at_or_under(path: &str, dir: &str) -> bool {
    dir == "/"
        || path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn entry_meta(entry: &OverlayEntry) -> OverlayNodeMeta {
    match entry {
        OverlayEntry::Regular { meta, .. } => meta.unwrap_or_default(),
        OverlayEntry::Directory { meta, .. }
        | OverlayEntry::Symlink { meta, .. }
        | OverlayEntry::CharDevice { meta, .. }
        | OverlayEntry::BlockDevice { meta, .. }
        | OverlayEntry::Fifo { meta } => *meta,
    }
}

fn validate_symlink_target(target: &[u8]) -> Result<(), ImageError> {
    if target.is_empty() || target.contains(&0) {
        return Err(ImageError::InvalidPath(
            "symlink target must be non-empty and NUL-free".into(),
        ));
    }
    Ok(())
}

/// Patches applying `next` after `prev` once the file is resized from `prev_size` to `next_size`.
fn merge_patches(
    prev_size: u64,
    prev: Vec<OverlayExtentPatch>,
    next_size: u64,
    next: Vec<OverlayExtentPatch>,
) -> Vec<OverlayExtentPatch> {
    let mut out: Vec<OverlayExtentPatch> = prev
        .into_iter()
        .filter(|p| p.file_offset < next_size)
        .map(|p| {
            let end = p.file_offset.saturating_add(p.len());
            if end > next_size {
                slice_patch(&p, p.file_offset, next_size)
            } else {
                p
            }
        })
        .collect();
    if next_size > prev_size {
        out.push(OverlayExtentPatch::zero(prev_size, next_size - prev_size));
    }
    out.extend(next);
    out
}

fn slice_patch(p: &OverlayExtentPatch, from: u64, to: u64) -> OverlayExtentPatch {
    let skip = from - p.file_offset;
    let len = to - from;
    let data = match &p.data {
        OverlayPatchData::Bytes(b) => {
            OverlayPatchData::Bytes(b[skip as usize..(skip + len) as usize].to_vec())
        }
        OverlayPatchData::Extent {
            blob_id,
            blob_offset,
            ..
        } => OverlayPatchData::Extent {
            blob_id: *blob_id,
            blob_offset: blob_offset + skip as u32,
            len: len as u32,
        },
        OverlayPatchData::Zero(_) => OverlayPatchData::Zero(len),
    };
    OverlayExtentPatch {
        file_offset: from,
        data,
    }
}

/// Sorted, non-overlapping patches where later patches win, so overwritten bytes are never stored.
fn flatten_patches(patches: Vec<OverlayExtentPatch>) -> Vec<OverlayExtentPatch> {
    let mut map: BTreeMap<u64, OverlayExtentPatch> = BTreeMap::new();
    for p in patches {
        if p.is_empty() {
            continue;
        }
        let (start, end) = (p.file_offset, p.file_offset + p.len());
        let first = map
            .range(..start)
            .next_back()
            .filter(|(_, q)| q.file_offset + q.len() > start)
            .map_or(start, |(&k, _)| k);
        let hit: Vec<u64> = map.range(first..end).map(|(&k, _)| k).collect();
        for k in hit {
            let q = map.remove(&k).expect("key from range");
            let q_end = q.file_offset + q.len();
            if q.file_offset < start {
                map.insert(q.file_offset, slice_patch(&q, q.file_offset, start));
            }
            if q_end > end {
                map.insert(end, slice_patch(&q, end, q_end));
            }
        }
        map.insert(start, p);
    }
    map.into_values().collect()
}

/// Result returned by [`apply_overlay_to_image`].
#[derive(Clone, Debug)]
pub struct OverlayCommitResult {
    /// Content-addressed [`BlobId`] of the committed `RVIM` [`ImageIndex`].
    pub image_id: BlobId,
    /// Verified [`ImageReader`] over the committed image.
    pub reader: ImageReader,
    /// Number of newly written data blobs (`0` for metadata-only, whiteout-only, and zero-copy
    /// extent-reuse commits).
    pub data_blobs_written: usize,
    /// Total bytes written into newly created data blobs (`0` when no new file bytes were stored).
    pub data_bytes_written: u64,
    /// Number of surviving regular-file extents carried over directly from `base` without copying.
    pub reused_base_extents: usize,
}

/// Commit `overlay` deterministically on top of optional `base` (`None` = `FROM scratch`) into
/// `store` as a validated, content-addressed `RVIM` [`ImageIndex`].
///
/// Guarantees:
/// - Untouched base files and metadata-patched base files reuse 100% of base extents with `0`
///   bytes copied (`data_blobs_written == 0`, `data_bytes_written == 0`).
/// - [`OverlayFileData::ExtentPatches`] writes ONLY the patched byte ranges while keeping 100% of
///   untouched base extents pointing at their original base [`BlobId`]s.
/// - [`OverlayFileData::Extents`] reuses already-stored data blobs with `0` bytes copied.
/// - Output dirents are strictly sorted, extents are sorted and non-overlapping, `refs` are
///   deduplicated (GC-safe), and the output [`ImageIndex`] passes full validation before storing.
pub fn apply_overlay_to_image<S: BlobStore + ?Sized>(
    store: &S,
    base: Option<&ImageReader>,
    overlay: &ImageOverlay,
    opts: &IngestOptions,
) -> Result<OverlayCommitResult, ImageError> {
    opts.validate()?;

    let mut tree = match base {
        Some(reader) => OverlayTree::from_base(reader)?,
        None => OverlayTree::empty_scratch(),
    };
    let mut external_extents: HashMap<BlobId, u64> = HashMap::new();

    // Phase 1: whiteouts go first, so every path created afterwards starts from nothing.
    for raw_path in &overlay.whiteouts {
        let norm = normalize_non_root_path(raw_path, "whiteout")?;
        tree.remove_path(&split_components(&norm))?;
    }

    // Phase 2: entries in deterministic parent-before-child order `(depth, path)`.
    let mut ordered_entries: Vec<_> = normalized_keys(&overlay.entries, "entry")?
        .into_iter()
        .collect();
    ordered_entries.sort_by(|(a, _), (b, _)| {
        component_count(a)
            .cmp(&component_count(b))
            .then_with(|| a.cmp(b))
    });

    for (norm, entry) in ordered_entries {
        entry_meta(entry).validate()?;
        let comps = split_components(&norm);
        let Some((name, parents)) = comps.split_last() else {
            let OverlayEntry::Directory { meta, opaque } = entry else {
                return Err(ImageError::InvalidPath(
                    "cannot replace root directory `/` with a non-directory".into(),
                ));
            };
            let root = &mut tree.nodes[ROOT_NODE_IDX];
            apply_meta(root, *meta);
            if *opaque && let OverlayBody::Directory(children) = &mut root.body {
                children.clear();
            }
            continue;
        };
        let parent_dir = tree.ensure_parent_dir(parents)?;
        let existing = tree.lookup_child(parent_dir, name);

        let (kind, meta, rdev, body) = match entry {
            OverlayEntry::Directory { meta, opaque } => {
                if let Some(dir) = existing.filter(|&i| tree.nodes[i].kind.is_dir()) {
                    let node = &mut tree.nodes[dir];
                    apply_meta(node, *meta);
                    if *opaque && let OverlayBody::Directory(children) = &mut node.body {
                        children.clear();
                    }
                    continue;
                }
                let body = OverlayBody::Directory(BTreeMap::new());
                (InodeKind::Directory, *meta, (0, 0), body)
            }
            OverlayEntry::Regular { meta, data } => {
                let inherited = || {
                    meta.or_else(|| existing.map(|i| tree.nodes[i].meta()))
                        .unwrap_or_default()
                };
                let (meta, body) = match data {
                    OverlayFileData::Bytes(bytes) => {
                        (inherited(), OverlayFileBody::NewBytes(bytes.clone()))
                    }
                    OverlayFileData::Extents { size, extents } => {
                        let extents =
                            validate_and_sort_extents(*size, extents, &mut external_extents)?
                                .into_iter()
                                .map(|ext| TaggedExtent {
                                    ext,
                                    from_base: false,
                                })
                                .collect();
                        let body = OverlayFileBody::Resolved {
                            size: *size,
                            extents,
                        };
                        (inherited(), body)
                    }
                    OverlayFileData::ExtentPatches { new_size, patches } => {
                        validate_patches(*new_size, patches, &mut external_extents)?;
                        let patches = patches.clone();
                        if let Some(idx) =
                            existing.filter(|&i| tree.nodes[i].kind == InodeKind::Regular)
                        {
                            // In place, so every hardlink to this inode sees the patch.
                            let node = &mut tree.nodes[idx];
                            if let Some(m) = meta {
                                apply_meta(node, *m);
                            }
                            let OverlayBody::Regular(prev) =
                                std::mem::replace(&mut node.body, OverlayBody::Special)
                            else {
                                unreachable!("regular inode has a regular body");
                            };
                            node.body = OverlayBody::Regular(prev.patched(*new_size, patches));
                            continue;
                        }
                        (
                            meta.unwrap_or_default(),
                            OverlayFileBody::EMPTY.patched(*new_size, patches),
                        )
                    }
                };
                (InodeKind::Regular, meta, (0, 0), OverlayBody::Regular(body))
            }
            OverlayEntry::Symlink { meta, target } => {
                validate_symlink_target(target)?;
                let body = OverlayBody::Symlink(target.clone());
                (InodeKind::Symlink, *meta, (0, 0), body)
            }
            OverlayEntry::CharDevice { meta, major, minor } => (
                InodeKind::CharDevice,
                *meta,
                (*major, *minor),
                OverlayBody::Special,
            ),
            OverlayEntry::BlockDevice { meta, major, minor } => (
                InodeKind::BlockDevice,
                *meta,
                (*major, *minor),
                OverlayBody::Special,
            ),
            OverlayEntry::Fifo { meta } => (InodeKind::Fifo, *meta, (0, 0), OverlayBody::Special),
        };
        let node = tree.alloc_node(OverlayNode::new(kind, meta, rdev, body));
        tree.insert_child(parent_dir, name.clone(), node);
    }

    // Phase 3: hardlinks, following pending link chains so key order never matters.
    let links = normalized_keys(&overlay.hardlinks, "hardlink")?;
    for (link, raw_target) in &links {
        let link_comps = split_components(link);
        let Some((name, parents)) = link_comps.split_last() else {
            return Err(ImageError::InvalidPath(
                "hardlink path cannot be root `/`".into(),
            ));
        };
        let mut target = normalize_non_root_path(raw_target, "hardlink target")?;
        for _ in 0..=links.len() {
            let Some(next) = links.get(&target) else {
                break;
            };
            target = normalize_non_root_path(next, "hardlink target")?;
        }
        if links.contains_key(&target) {
            return Err(ImageError::InvalidPath(format!(
                "hardlink cycle through {link:?}"
            )));
        }
        let Some(target_node) = tree.lookup_node_nofollow(&split_components(&target))? else {
            return Err(ImageError::InvalidPath(format!(
                "hardlink target {target:?} does not exist"
            )));
        };
        if tree.nodes[target_node].kind.is_dir() {
            return Err(ImageError::InvalidPath(format!(
                "hardlink target {target:?} cannot be a directory"
            )));
        }
        let parent_dir = tree.ensure_parent_dir(parents)?;
        tree.insert_child(parent_dir, name.clone(), target_node);
    }

    // Phase 4: metadata-only patches (inode attributes only, zero extents touched).
    for (norm, patch) in normalized_keys(&overlay.metadata_patches, "metadata patch")? {
        patch.validate()?;
        let Some(node_idx) = tree.lookup_node_nofollow(&split_components(&norm))? else {
            return Err(ImageError::InvalidPath(format!(
                "metadata patch target {norm:?} does not exist"
            )));
        };
        let node = &mut tree.nodes[node_idx];
        if let Some(mode) = patch.mode {
            node.mode = mode & MODE_PERM_MASK;
        }
        if let Some(uid) = patch.uid {
            node.uid = uid;
        }
        if let Some(gid) = patch.gid {
            node.gid = gid;
        }
        if let Some(mtime_sec) = patch.mtime_sec {
            node.mtime_sec = mtime_sec;
        }
        if let Some(mtime_nsec) = patch.mtime_nsec {
            node.mtime_nsec = mtime_nsec;
        }
    }

    // Phase 5: caller-supplied extents must lie inside blobs present in `store`.
    verify_extent_bounds(store, &external_extents)?;

    // Phase 6: finalize the reachable graph into a canonical `RVIM` ImageIndex.
    let config = overlay
        .config
        .clone()
        .unwrap_or_else(|| base.map(|r| r.config().clone()).unwrap_or_default());

    tree.finalize(store, config, opts)
}

/// Fail unless every `blob_id -> end` lies within a blob present in `store`.
pub(crate) fn verify_extent_bounds<S: BlobStore + ?Sized>(
    store: &S,
    ends: &HashMap<BlobId, u64>,
) -> Result<(), ImageError> {
    for (id, &end) in ends {
        let meta = store
            .head(id)?
            .ok_or(ImageError::Blob(BlobError::NotFound(*id)))?;
        if end > meta.size {
            return Err(ImageError::InvalidFormat(format!(
                "extent end {end} exceeds blob {id:?} size {}",
                meta.size
            )));
        }
    }
    Ok(())
}

pub(crate) fn note_extent_end(ends: &mut HashMap<BlobId, u64>, id: BlobId, end: u64) {
    ends.entry(id)
        .and_modify(|m| *m = (*m).max(end))
        .or_insert(end);
}

fn normalized_keys<'a, V>(
    map: &'a BTreeMap<String, V>,
    label: &str,
) -> Result<BTreeMap<String, &'a V>, ImageError> {
    let mut out = BTreeMap::new();
    for (raw, v) in map {
        if out.insert(normalize_overlay_path(raw)?, v).is_some() {
            return Err(ImageError::InvalidPath(format!(
                "duplicate {label} path {raw:?} after normalization"
            )));
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Internal Overlay Tree & Extent Splicing Engine
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct TaggedExtent {
    ext: ResolvedExtent,
    from_base: bool,
}

enum OverlayFileBody {
    Resolved {
        size: u64,
        extents: Vec<TaggedExtent>,
    },
    NewBytes(Vec<u8>),
    Patched {
        base_extents: Vec<TaggedExtent>,
        new_size: u64,
        patches: Vec<OverlayExtentPatch>,
    },
}

impl OverlayFileBody {
    const EMPTY: Self = Self::Resolved {
        size: 0,
        extents: Vec::new(),
    };

    fn patched(self, new_size: u64, patches: Vec<OverlayExtentPatch>) -> Self {
        let (base_extents, patches) = match self {
            Self::Resolved { extents, .. } => (extents, patches),
            Self::Patched {
                base_extents,
                new_size: prev_size,
                patches: prev,
            } => (
                base_extents,
                merge_patches(prev_size, prev, new_size, patches),
            ),
            Self::NewBytes(b) => {
                let prev_size = b.len() as u64;
                let prev = vec![OverlayExtentPatch::bytes(0, b)];
                (
                    Vec::new(),
                    merge_patches(prev_size, prev, new_size, patches),
                )
            }
        };
        Self::Patched {
            base_extents,
            new_size,
            patches: flatten_patches(patches),
        }
    }
}

enum OverlayBody {
    Directory(BTreeMap<Vec<u8>, usize>),
    Regular(OverlayFileBody),
    Symlink(Vec<u8>),
    Special,
}

struct OverlayNode {
    kind: InodeKind,
    mode: u32,
    uid: u32,
    gid: u32,
    mtime_sec: i64,
    mtime_nsec: u32,
    rdev_major: u32,
    rdev_minor: u32,
    body: OverlayBody,
}

impl OverlayNode {
    fn new(kind: InodeKind, meta: OverlayNodeMeta, rdev: (u32, u32), body: OverlayBody) -> Self {
        Self {
            kind,
            mode: meta.mode & MODE_PERM_MASK,
            uid: meta.uid,
            gid: meta.gid,
            mtime_sec: meta.mtime_sec,
            mtime_nsec: meta.mtime_nsec,
            rdev_major: rdev.0,
            rdev_minor: rdev.1,
            body,
        }
    }

    fn default_dir() -> Self {
        let body = OverlayBody::Directory(BTreeMap::new());
        Self::new(
            InodeKind::Directory,
            OverlayNodeMeta::default_dir(),
            (0, 0),
            body,
        )
    }

    fn meta(&self) -> OverlayNodeMeta {
        OverlayNodeMeta {
            mode: self.mode,
            uid: self.uid,
            gid: self.gid,
            mtime_sec: self.mtime_sec,
            mtime_nsec: self.mtime_nsec,
        }
    }
}

fn apply_meta(node: &mut OverlayNode, meta: OverlayNodeMeta) {
    node.mode = meta.mode & MODE_PERM_MASK;
    node.uid = meta.uid;
    node.gid = meta.gid;
    node.mtime_sec = meta.mtime_sec;
    node.mtime_nsec = meta.mtime_nsec;
}

struct OverlayTree {
    nodes: Vec<OverlayNode>,
}

impl OverlayTree {
    fn empty_scratch() -> Self {
        Self {
            nodes: vec![OverlayNode::default_dir()],
        }
    }

    /// Materialize a validated base [`ImageReader`] into an in-memory mutable tree with ZERO
    /// `BlobStore` I/O, preserving hardlinks and tagging all base extents `from_base = true`.
    fn from_base(reader: &ImageReader) -> Result<Self, ImageError> {
        let index = reader.index();
        let mut nodes = Vec::with_capacity(index.inodes.len());
        let pool = &index.string_pool;

        for inode in &index.inodes {
            let body = match inode.kind {
                InodeKind::Directory => {
                    let start = inode.data_start as usize;
                    let end = start + inode.data_len as usize;
                    let mut children = BTreeMap::new();
                    for d in &index.dirents[start..end] {
                        let ns = d.name_offset as usize;
                        let name = pool[ns..ns + d.name_len as usize].to_vec();
                        let child_idx = (d.child.0 - 1) as usize;
                        children.insert(name, child_idx);
                    }
                    OverlayBody::Directory(children)
                }
                InodeKind::Regular => {
                    let start = inode.data_start as usize;
                    let end = start + inode.data_len as usize;
                    let mut extents = Vec::with_capacity(inode.data_len as usize);
                    for ext in &index.extents[start..end] {
                        extents.push(TaggedExtent {
                            ext: ResolvedExtent {
                                file_offset: ext.file_offset,
                                blob_id: index.refs[ext.ref_index as usize],
                                blob_offset: ext.blob_offset,
                                len: ext.len,
                            },
                            from_base: true,
                        });
                    }
                    OverlayBody::Regular(OverlayFileBody::Resolved {
                        size: inode.size,
                        extents,
                    })
                }
                InodeKind::Symlink => {
                    let start = inode.data_start as usize;
                    let end = start + inode.data_len as usize;
                    OverlayBody::Symlink(pool[start..end].to_vec())
                }
                InodeKind::CharDevice | InodeKind::BlockDevice | InodeKind::Fifo => {
                    OverlayBody::Special
                }
            };

            nodes.push(OverlayNode {
                kind: inode.kind,
                mode: inode.mode & MODE_PERM_MASK,
                uid: inode.uid,
                gid: inode.gid,
                mtime_sec: inode.mtime_sec,
                mtime_nsec: inode.mtime_nsec,
                rdev_major: inode.rdev_major,
                rdev_minor: inode.rdev_minor,
                body,
            });
        }

        Ok(Self { nodes })
    }

    fn alloc_node(&mut self, node: OverlayNode) -> usize {
        let idx = self.nodes.len();
        self.nodes.push(node);
        idx
    }

    fn insert_child(&mut self, dir_idx: usize, name: Vec<u8>, child: usize) {
        if let OverlayBody::Directory(children) = &mut self.nodes[dir_idx].body {
            children.insert(name, child);
        } else {
            unreachable!("insert_child target must be a directory");
        }
    }

    fn lookup_child(&self, dir_idx: usize, name: &[u8]) -> Option<usize> {
        match &self.nodes[dir_idx].body {
            OverlayBody::Directory(children) => children.get(name).copied(),
            _ => None,
        }
    }

    /// Walk to the directory at `components`, creating missing directories; a file or a symlink
    /// that does not resolve to a directory is an error, never silently replaced.
    fn ensure_parent_dir(&mut self, components: &[Vec<u8>]) -> Result<usize, ImageError> {
        let mut stack: Vec<usize> = vec![ROOT_NODE_IDX];
        for comp in components {
            let cur = *stack.last().expect("stack non-empty");
            match self.lookup_child(cur, comp) {
                None => {
                    let new_dir = self.alloc_node(OverlayNode::default_dir());
                    self.insert_child(cur, comp.clone(), new_dir);
                    stack.push(new_dir);
                }
                Some(child) if self.nodes[child].kind.is_dir() => stack.push(child),
                Some(child) => match self.resolve_symlink_dir(&stack, child)? {
                    Some(resolved) => stack = resolved,
                    None => {
                        return Err(ImageError::InvalidPath(format!(
                            "parent component {:?} is not a directory",
                            String::from_utf8_lossy(comp)
                        )));
                    }
                },
            }
        }
        Ok(*stack.last().expect("stack non-empty"))
    }

    fn lookup_existing_dir(&self, components: &[Vec<u8>]) -> Result<Option<usize>, ImageError> {
        let mut stack: Vec<usize> = vec![ROOT_NODE_IDX];
        for comp in components {
            let cur = *stack.last().expect("stack non-empty");
            let Some(child) = self.lookup_child(cur, comp) else {
                return Ok(None);
            };
            match self.nodes[child].kind {
                InodeKind::Directory => stack.push(child),
                InodeKind::Symlink => {
                    let Some(resolved) = self.resolve_symlink_dir(&stack, child)? else {
                        return Ok(None);
                    };
                    stack = resolved;
                }
                _ => return Ok(None),
            }
        }
        Ok(Some(*stack.last().expect("stack non-empty")))
    }

    fn lookup_node_nofollow(&self, components: &[Vec<u8>]) -> Result<Option<usize>, ImageError> {
        let Some((name, parents)) = components.split_last() else {
            return Ok(Some(ROOT_NODE_IDX));
        };
        let Some(parent_dir) = self.lookup_existing_dir(parents)? else {
            return Ok(None);
        };
        Ok(self.lookup_child(parent_dir, name))
    }

    fn remove_path(&mut self, components: &[Vec<u8>]) -> Result<(), ImageError> {
        let Some((name, parents)) = components.split_last() else {
            return Err(ImageError::InvalidPath(
                "cannot remove root directory `/`".into(),
            ));
        };
        let Some(parent_dir) = self.lookup_existing_dir(parents)? else {
            return Ok(());
        };
        if let OverlayBody::Directory(children) = &mut self.nodes[parent_dir].body {
            children.remove(name);
        }
        Ok(())
    }

    fn resolve_symlink_dir(
        &self,
        parent_stack: &[usize],
        symlink_node: usize,
    ) -> Result<Option<Vec<usize>>, ImageError> {
        let OverlayBody::Symlink(initial_target) = &self.nodes[symlink_node].body else {
            return Ok(None);
        };
        let mut stack = parent_stack.to_vec();
        let mut pending: Vec<Vec<u8>> = Vec::new();
        if initial_target.starts_with(b"/") {
            stack.truncate(1);
        }
        for c in initial_target
            .split(|&b| b == b'/')
            .filter(|c| !c.is_empty())
            .rev()
        {
            pending.push(c.to_vec());
        }

        let mut followed = 1usize;
        while let Some(comp) = pending.pop() {
            if comp == b"." {
                continue;
            }
            if comp == b".." {
                if stack.len() > 1 {
                    stack.pop();
                }
                continue;
            }
            let cur = *stack.last().expect("stack non-empty");
            let Some(child) = self.lookup_child(cur, &comp) else {
                return Ok(None);
            };
            match &self.nodes[child].body {
                OverlayBody::Directory(_) => stack.push(child),
                OverlayBody::Symlink(next_target) => {
                    followed += 1;
                    if followed > MAX_SYMLINK_DEPTH {
                        return Err(ImageError::SymlinkLoop);
                    }
                    if next_target.starts_with(b"/") {
                        stack.truncate(1);
                    }
                    for c in next_target
                        .split(|&b| b == b'/')
                        .filter(|c| !c.is_empty())
                        .rev()
                    {
                        pending.push(c.to_vec());
                    }
                }
                _ => return Ok(None),
            }
        }
        Ok(Some(stack))
    }

    /// Pre-order DFS (iterative, so tree depth never touches the call stack) assigning canonical
    /// image-local inode IDs `1..=N` and exact nlinks.
    #[allow(clippy::type_complexity)]
    fn assign_inodes(
        &self,
    ) -> Result<(HashMap<usize, ImageInodeId>, Vec<usize>, Vec<u32>), ImageError> {
        let mut node_to_ino = HashMap::from([(ROOT_NODE_IDX, ROOT_INODE_ID)]);
        let mut ordered_nodes = vec![ROOT_NODE_IDX];
        let mut nlinks = vec![2u32];
        let OverlayBody::Directory(root_children) = &self.nodes[ROOT_NODE_IDX].body else {
            unreachable!("root is a directory");
        };
        let mut stack = vec![(0usize, root_children.values())];
        while let Some((dir_pos, children)) = stack.last_mut() {
            let dir_pos = *dir_pos;
            let Some(&child) = children.next() else {
                stack.pop();
                continue;
            };
            let overflow = || ImageError::InvalidFormat("nlink overflow".into());
            if let Some(&ino) = node_to_ino.get(&child) {
                let n = &mut nlinks[(ino.0 - 1) as usize];
                *n = n.checked_add(1).ok_or_else(overflow)?;
                continue;
            }
            let next_raw = u32::try_from(ordered_nodes.len() + 1)
                .map_err(|_| ImageError::InvalidFormat("inode count exceeds u32".into()))?;
            node_to_ino.insert(child, ImageInodeId(next_raw));
            ordered_nodes.push(child);
            if let OverlayBody::Directory(grandchildren) = &self.nodes[child].body {
                nlinks.push(2);
                nlinks[dir_pos] = nlinks[dir_pos].checked_add(1).ok_or_else(overflow)?;
                stack.push((ordered_nodes.len() - 1, grandchildren.values()));
            } else {
                nlinks.push(1);
            }
        }
        Ok((node_to_ino, ordered_nodes, nlinks))
    }

    fn finalize<S: BlobStore + ?Sized>(
        &self,
        store: &S,
        config: ImageConfig,
        opts: &IngestOptions,
    ) -> Result<OverlayCommitResult, ImageError> {
        // 1. Canonical inode IDs and nlinks.
        let (node_to_ino, ordered_nodes, nlinks) = self.assign_inodes()?;

        // 2. Pack / store ONLY newly written bytes (both `NewBytes` files and `Bytes` patches).
        let store_ref = StoreRef(store);
        let mut packer = ExtentPacker::new(&store_ref, opts.blob_cap)?;
        let effective_pack_limit = opts
            .small_file_threshold
            .min(opts.blob_cap.saturating_sub(1));

        let mut small_dedupe: HashMap<&[u8], usize> = HashMap::new();
        let mut split_dedupe: HashMap<&[u8], Vec<BlobSlice>> = HashMap::new();
        let mut written_blob_sizes: HashMap<BlobId, u64> = HashMap::new();

        let mut new_file_sources: Vec<(usize, PendingSliceSource)> = Vec::new();
        let mut patch_byte_sources: HashMap<(usize, usize), PendingSliceSource> = HashMap::new();

        let mut resolved_file_extents: Vec<(u64, Vec<TaggedExtent>)> =
            vec![(0, Vec::new()); ordered_nodes.len()];

        for (ino_idx, &node_idx) in ordered_nodes.iter().enumerate() {
            let OverlayBody::Regular(body) = &self.nodes[node_idx].body else {
                continue;
            };
            match body {
                OverlayFileBody::Resolved { size, extents } => {
                    resolved_file_extents[ino_idx] = (*size, extents.clone());
                }
                OverlayFileBody::NewBytes(bytes) => {
                    resolved_file_extents[ino_idx].0 = bytes.len() as u64;
                    if bytes.is_empty() {
                        continue;
                    }
                    let src = stage_new_bytes(
                        &store_ref,
                        bytes.as_slice(),
                        opts,
                        effective_pack_limit,
                        &mut packer,
                        &mut small_dedupe,
                        &mut split_dedupe,
                        &mut written_blob_sizes,
                    )?;
                    new_file_sources.push((ino_idx, src));
                }
                OverlayFileBody::Patched {
                    new_size, patches, ..
                } => {
                    resolved_file_extents[ino_idx].0 = *new_size;
                    for (patch_idx, patch) in patches.iter().enumerate() {
                        if let OverlayPatchData::Bytes(bytes) = &patch.data
                            && !bytes.is_empty()
                        {
                            let src = stage_new_bytes(
                                &store_ref,
                                bytes.as_slice(),
                                opts,
                                effective_pack_limit,
                                &mut packer,
                                &mut small_dedupe,
                                &mut split_dedupe,
                                &mut written_blob_sizes,
                            )?;
                            patch_byte_sources.insert((ino_idx, patch_idx), src);
                        }
                    }
                }
            }
        }

        let packed_runs = packer.finish()?;
        for run in &packed_runs {
            for s in run {
                record_written_slice(&mut written_blob_sizes, *s);
            }
        }

        for (ino_idx, src) in new_file_sources {
            let slices = match src {
                PendingSliceSource::PackedRun(run_idx) => &packed_runs[run_idx],
                PendingSliceSource::Split(ref v) => v,
            };
            resolved_file_extents[ino_idx].1 = slices_to_tagged_extents(0, slices);
        }

        // 3. Splice patched regular files cleanly (preserving untouched base extents!).
        for (ino_idx, &node_idx) in ordered_nodes.iter().enumerate() {
            let OverlayBody::Regular(OverlayFileBody::Patched {
                base_extents,
                new_size,
                patches,
            }) = &self.nodes[node_idx].body
            else {
                continue;
            };

            let mut resolved_patches: Vec<(u64, u64, Vec<TaggedExtent>)> =
                Vec::with_capacity(patches.len());
            for (patch_idx, patch) in patches.iter().enumerate() {
                let len = patch.len();
                if len == 0 {
                    continue;
                }
                let start = patch.file_offset;
                let end = start + len;
                let replacement = match &patch.data {
                    OverlayPatchData::Bytes(_) => {
                        let src = patch_byte_sources
                            .get(&(ino_idx, patch_idx))
                            .expect("non-empty byte patch must be staged");
                        let slices = match src {
                            PendingSliceSource::PackedRun(run_idx) => &packed_runs[*run_idx],
                            PendingSliceSource::Split(v) => v,
                        };
                        slices_to_tagged_extents(start, slices)
                    }
                    OverlayPatchData::Extent {
                        blob_id,
                        blob_offset,
                        len,
                    } => vec![TaggedExtent {
                        ext: ResolvedExtent {
                            file_offset: start,
                            blob_id: *blob_id,
                            blob_offset: *blob_offset,
                            len: *len,
                        },
                        from_base: false,
                    }],
                    OverlayPatchData::Zero(_) => Vec::new(),
                };
                resolved_patches.push((start, end, replacement));
            }

            let spliced = splice_extents(base_extents, *new_size, &resolved_patches);
            resolved_file_extents[ino_idx] = (*new_size, spliced);
        }

        // 4. Emit flat tables (`inodes`, `dirents`, `extents`, `string_pool`, deduplicated `refs`).
        let mut refs: Vec<BlobId> = Vec::new();
        let mut ref_map: HashMap<BlobId, u32> = HashMap::new();
        let mut inodes: Vec<ImageInode> = Vec::with_capacity(ordered_nodes.len());
        let mut dirents: Vec<ImageDirent> = Vec::new();
        let mut extents: Vec<ImageExtent> = Vec::new();
        let mut string_pool: Vec<u8> = Vec::new();
        let mut string_intern: HashMap<&[u8], u32> = HashMap::new();
        let mut reused_base_extents = 0usize;

        for (ino_idx, &node_idx) in ordered_nodes.iter().enumerate() {
            let node = &self.nodes[node_idx];
            let id = ImageInodeId((ino_idx + 1) as u32);
            let nlink = nlinks[ino_idx];

            let (size, data_start, data_len) = match &node.body {
                OverlayBody::Directory(children) => {
                    let start = u32::try_from(dirents.len()).map_err(|_| {
                        ImageError::InvalidFormat("dirent_count exceeds u32".into())
                    })?;
                    let count = u32::try_from(children.len()).map_err(|_| {
                        ImageError::InvalidFormat("dirent_count exceeds u32".into())
                    })?;
                    for (name, &child_idx) in children {
                        let (name_offset, name_len) =
                            intern_bytes(&mut string_pool, &mut string_intern, name)?;
                        let child_ino = node_to_ino[&child_idx];
                        let child_kind = self.nodes[child_idx].kind;
                        dirents.push(ImageDirent {
                            name_offset,
                            name_len,
                            child: child_ino,
                            kind: child_kind,
                        });
                    }
                    (0u64, start, count)
                }
                OverlayBody::Regular(_) => {
                    let (file_size, ref file_exts) = resolved_file_extents[ino_idx];
                    let start = u32::try_from(extents.len()).map_err(|_| {
                        ImageError::InvalidFormat("extent_count exceeds u32".into())
                    })?;
                    let count = u32::try_from(file_exts.len()).map_err(|_| {
                        ImageError::InvalidFormat("extent_count exceeds u32".into())
                    })?;
                    for te in file_exts {
                        if te.from_base {
                            reused_base_extents += 1;
                        }
                        let ref_index = intern_ref(&mut refs, &mut ref_map, te.ext.blob_id)?;
                        extents.push(ImageExtent {
                            file_offset: te.ext.file_offset,
                            ref_index,
                            blob_offset: te.ext.blob_offset,
                            len: te.ext.len,
                        });
                    }
                    (file_size, start, count)
                }
                OverlayBody::Symlink(target) => {
                    let (offset, len) = intern_bytes(&mut string_pool, &mut string_intern, target)?;
                    (target.len() as u64, offset, len)
                }
                OverlayBody::Special => (0u64, 0u32, 0u32),
            };

            inodes.push(ImageInode {
                id,
                kind: node.kind,
                mode: node.mode & MODE_PERM_MASK,
                uid: node.uid,
                gid: node.gid,
                size,
                mtime_sec: node.mtime_sec,
                mtime_nsec: node.mtime_nsec,
                nlink,
                rdev_major: node.rdev_major,
                rdev_minor: node.rdev_minor,
                data_start,
                data_len,
            });
        }

        let index = ImageIndex {
            config,
            refs,
            inodes,
            dirents,
            extents,
            string_pool,
        };
        let envelope = index.to_envelope()?;
        let (image_id, _) = store.put_index(&envelope)?;
        let reader = ImageReader::from_index(image_id, index)?;

        let data_blobs_written = written_blob_sizes.len();
        let data_bytes_written = written_blob_sizes.values().sum();

        Ok(OverlayCommitResult {
            image_id,
            reader,
            data_blobs_written,
            data_bytes_written,
            reused_base_extents,
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn stage_new_bytes<'a, S: BlobStore + ?Sized>(
    store: &StoreRef<'_, S>,
    bytes: &'a [u8],
    opts: &IngestOptions,
    effective_pack_limit: usize,
    packer: &mut ExtentPacker<'_, StoreRef<'_, S>>,
    small_dedupe: &mut HashMap<&'a [u8], usize>,
    split_dedupe: &mut HashMap<&'a [u8], Vec<BlobSlice>>,
    written_blob_sizes: &mut HashMap<BlobId, u64>,
) -> Result<PendingSliceSource, ImageError> {
    if opts.pack_small_files && bytes.len() <= effective_pack_limit {
        let run_idx = match small_dedupe.get(bytes) {
            Some(&existing) => existing,
            None => {
                let run = packer.push(bytes)?;
                small_dedupe.insert(bytes, run);
                run
            }
        };
        Ok(PendingSliceSource::PackedRun(run_idx))
    } else if let Some(existing_slices) = split_dedupe.get(bytes) {
        Ok(PendingSliceSource::Split(existing_slices.clone()))
    } else {
        let slices = split_fixed(store, bytes, opts.blob_cap)?;
        for s in &slices {
            record_written_slice(written_blob_sizes, *s);
        }
        split_dedupe.insert(bytes, slices.clone());
        Ok(PendingSliceSource::Split(slices))
    }
}

enum PendingSliceSource {
    PackedRun(usize),
    Split(Vec<BlobSlice>),
}

fn record_written_slice(written_blob_sizes: &mut HashMap<BlobId, u64>, s: BlobSlice) {
    note_extent_end(
        written_blob_sizes,
        s.blob_id,
        u64::from(s.offset) + u64::from(s.len),
    );
}

fn slices_to_tagged_extents(base_file_offset: u64, slices: &[BlobSlice]) -> Vec<TaggedExtent> {
    let mut out = Vec::with_capacity(slices.len());
    let mut cur = base_file_offset;
    for s in slices {
        out.push(TaggedExtent {
            ext: ResolvedExtent {
                file_offset: cur,
                blob_id: s.blob_id,
                blob_offset: s.offset,
                len: s.len,
            },
            from_base: false,
        });
        cur += u64::from(s.len);
    }
    out
}

/// Splice ordered `(patch_start, patch_end, replacement)` ranges onto `base_extents` clipped to
/// `new_size`, preserving 100% of untouched base extents verbatim in O(log N) per patch.
fn splice_extents(
    base_extents: &[TaggedExtent],
    new_size: u64,
    patches: &[(u64, u64, Vec<TaggedExtent>)],
) -> Vec<TaggedExtent> {
    // 1. Clip base extents to `[0, new_size)`.
    let mut current: Vec<TaggedExtent> = Vec::with_capacity(base_extents.len());
    for te in base_extents {
        if te.ext.file_offset >= new_size || te.ext.len == 0 {
            continue;
        }
        let ext_end = te.ext.file_offset + u64::from(te.ext.len);
        let clipped_len = (ext_end.min(new_size) - te.ext.file_offset) as u32;
        if clipped_len > 0 {
            current.push(TaggedExtent {
                ext: ResolvedExtent {
                    file_offset: te.ext.file_offset,
                    blob_id: te.ext.blob_id,
                    blob_offset: te.ext.blob_offset,
                    len: clipped_len,
                },
                from_base: te.from_base,
            });
        }
    }

    // 2. Apply each patch sequentially (later patches win on overlap, matching POSIX `pwrite`).
    for (patch_start, patch_end, replacement) in patches {
        let patch_start = *patch_start;
        let patch_end = *patch_end;
        if patch_start >= patch_end {
            continue;
        }

        // `lo`: first extent whose end > patch_start.
        let lo =
            current.partition_point(|te| te.ext.file_offset + u64::from(te.ext.len) <= patch_start);
        // `hi`: first extent whose start >= patch_end.
        let hi = current.partition_point(|te| te.ext.file_offset < patch_end);

        let mut spliced: Vec<TaggedExtent> = Vec::with_capacity(replacement.len() + 2);

        if lo < hi {
            let first = current[lo];
            if first.ext.file_offset < patch_start {
                let left_len = (patch_start - first.ext.file_offset) as u32;
                spliced.push(TaggedExtent {
                    ext: ResolvedExtent {
                        file_offset: first.ext.file_offset,
                        blob_id: first.ext.blob_id,
                        blob_offset: first.ext.blob_offset,
                        len: left_len,
                    },
                    from_base: first.from_base,
                });
            }
        }

        spliced.extend_from_slice(replacement);

        if lo < hi {
            let last = current[hi - 1];
            let last_end = last.ext.file_offset + u64::from(last.ext.len);
            if last_end > patch_end {
                let delta = (patch_end - last.ext.file_offset) as u32;
                let right_len = (last_end - patch_end) as u32;
                spliced.push(TaggedExtent {
                    ext: ResolvedExtent {
                        file_offset: patch_end,
                        blob_id: last.ext.blob_id,
                        blob_offset: last.ext.blob_offset + delta,
                        len: right_len,
                    },
                    from_base: last.from_base,
                });
            }
        }

        current.splice(lo..hi, spliced);
    }

    // 3. Coalesce adjacent contiguous extents sharing the same `(blob_id, from_base)`.
    let mut coalesced: Vec<TaggedExtent> = Vec::with_capacity(current.len());
    for te in current {
        if let Some(last) = coalesced.last_mut()
            && last.from_base == te.from_base
            && last.ext.blob_id == te.ext.blob_id
            && last.ext.file_offset.checked_add(u64::from(last.ext.len)) == Some(te.ext.file_offset)
            && last.ext.blob_offset.checked_add(last.ext.len) == Some(te.ext.blob_offset)
            && let Some(sum_len) = last.ext.len.checked_add(te.ext.len)
        {
            last.ext.len = sum_len;
            continue;
        }
        coalesced.push(te);
    }
    coalesced
}

fn validate_data_blob_id(id: &BlobId, label: &str) -> Result<(), ImageError> {
    if id.is_zero() {
        return Err(ImageError::InvalidFormat(format!(
            "{label} contains zero BlobId"
        )));
    }
    let _alg = id
        .tag
        .algorithm()
        .map_err(|e| ImageError::InvalidFormat(format!("{label} has invalid tag: {e}")))?;
    if id.tag.class() != BlobClass::Data {
        return Err(ImageError::InvalidFormat(format!(
            "{label} must have BlobClass::Data, got {:?}",
            id.tag.class()
        )));
    }
    Ok(())
}

fn validate_and_sort_extents(
    size: u64,
    extents: &[ResolvedExtent],
    external_extents: &mut HashMap<BlobId, u64>,
) -> Result<Vec<ResolvedExtent>, ImageError> {
    let mut sorted = extents.to_vec();
    sorted.sort_by_key(|e| e.file_offset);

    let mut prev_end = 0u64;
    for (i, ext) in sorted.iter().enumerate() {
        if ext.len == 0 {
            return Err(ImageError::InvalidFormat(format!(
                "overlay extent[{i}] has zero length"
            )));
        }
        validate_data_blob_id(&ext.blob_id, "overlay extent")?;
        if ext.blob_offset.checked_add(ext.len).is_none() {
            return Err(ImageError::InvalidFormat(format!(
                "overlay extent[{i}] blob_offset + len overflows u32"
            )));
        }
        let end = ext
            .file_offset
            .checked_add(u64::from(ext.len))
            .ok_or_else(|| {
                ImageError::InvalidFormat(format!(
                    "overlay extent[{i}] file_offset + len overflows u64"
                ))
            })?;
        if end > size {
            return Err(ImageError::InvalidFormat(format!(
                "overlay extent[{i}] end {end} exceeds file size {size}"
            )));
        }
        if i > 0 && ext.file_offset < prev_end {
            return Err(ImageError::InvalidFormat(format!(
                "overlay extents overlap at extent[{i}] (offset {} < prev_end {prev_end})",
                ext.file_offset
            )));
        }
        prev_end = end;
        let blob_end = u64::from(ext.blob_offset) + u64::from(ext.len);
        note_extent_end(external_extents, ext.blob_id, blob_end);
    }
    Ok(sorted)
}

fn validate_patches(
    new_size: u64,
    patches: &[OverlayExtentPatch],
    external_extents: &mut HashMap<BlobId, u64>,
) -> Result<(), ImageError> {
    for (i, patch) in patches.iter().enumerate() {
        let len = patch.len();
        let end = patch.file_offset.checked_add(len).ok_or_else(|| {
            ImageError::InvalidFormat(format!(
                "overlay patch[{i}] file_offset + len overflows u64"
            ))
        })?;
        if end > new_size {
            return Err(ImageError::InvalidFormat(format!(
                "overlay patch[{i}] end {end} exceeds new_size {new_size}"
            )));
        }
        if let OverlayPatchData::Extent {
            blob_id,
            blob_offset,
            len,
        } = patch.data
            && len > 0
        {
            validate_data_blob_id(&blob_id, "overlay extent patch")?;
            if blob_offset.checked_add(len).is_none() {
                return Err(ImageError::InvalidFormat(format!(
                    "overlay patch[{i}] blob_offset + len overflows u32"
                )));
            }
            let blob_end = u64::from(blob_offset) + u64::from(len);
            note_extent_end(external_extents, blob_id, blob_end);
        }
    }
    Ok(())
}

pub(crate) fn normalize_overlay_path(raw: &str) -> Result<String, ImageError> {
    if raw.is_empty() {
        return Err(ImageError::InvalidPath(
            "overlay path cannot be empty".into(),
        ));
    }
    if raw.as_bytes().contains(&0) {
        return Err(ImageError::InvalidPath(
            "overlay path contains NUL byte".into(),
        ));
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if parts.pop().is_none() {
                return Err(ImageError::InvalidPath(format!(
                    "overlay path {raw:?} escapes root directory"
                )));
            }
            continue;
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        Ok("/".to_owned())
    } else {
        Ok(format!("/{}", parts.join("/")))
    }
}

fn normalize_non_root_path(raw: &str, label: &str) -> Result<String, ImageError> {
    let norm = normalize_overlay_path(raw)?;
    if norm == "/" {
        return Err(ImageError::InvalidPath(format!(
            "{label} path cannot be root `/`"
        )));
    }
    Ok(norm)
}

fn split_components(norm: &str) -> Vec<Vec<u8>> {
    norm.split('/')
        .filter(|s| !s.is_empty())
        .map(|s| s.as_bytes().to_vec())
        .collect()
}

fn component_count(norm: &str) -> usize {
    norm.split('/').filter(|s| !s.is_empty()).count()
}

fn intern_ref(
    refs: &mut Vec<BlobId>,
    ref_map: &mut HashMap<BlobId, u32>,
    id: BlobId,
) -> Result<u32, ImageError> {
    if let Some(&idx) = ref_map.get(&id) {
        return Ok(idx);
    }
    let idx = u32::try_from(refs.len())
        .map_err(|_| ImageError::InvalidFormat("ref table exceeds u32".into()))?;
    refs.push(id);
    ref_map.insert(id, idx);
    Ok(idx)
}

fn intern_bytes<'a>(
    pool: &mut Vec<u8>,
    intern: &mut HashMap<&'a [u8], u32>,
    bytes: &'a [u8],
) -> Result<(u32, u32), ImageError> {
    let len = u32::try_from(bytes.len())
        .map_err(|_| ImageError::InvalidFormat("string exceeds u32".into()))?;
    if bytes.is_empty() {
        return Ok((0, 0));
    }
    if let Some(&offset) = intern.get(bytes) {
        return Ok((offset, len));
    }
    let offset = u32::try_from(pool.len())
        .map_err(|_| ImageError::InvalidFormat("string_pool exceeds u32".into()))?;
    pool.extend_from_slice(bytes);
    intern.insert(bytes, offset);
    Ok((offset, len))
}
