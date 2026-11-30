//! Copy-on-write overlay commits: [`ImageOverlay`] records filesystem mutations and
//! [`apply_overlay_to_image`] replays them on a base `RVIM` image, storing only new bytes.
//!
//! Used for rootfs snapshots (extent patches keep untouched base extents) and for
//! `ImageBuildExecutor` steps (`COPY` reuses source extents; metadata steps write no data).

use std::collections::{BTreeMap, HashMap};

use rvisor_blob::{BlobClass, BlobError, BlobId, BlobSlice, BlobStore, ExtentPacker, split_fixed};

use crate::error::ImageError;
use crate::format::{
    ImageConfig, ImageDirent, ImageExtent, ImageIndex, ImageInode, ImageInodeId, ImageXattr,
    InodeKind, MODE_PERM_MASK, ROOT_INODE_ID, XATTR_SECURITY_CAPABILITY,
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

/// Replacement payload for one byte range of [`ImageOverlay::patch_file_extents`].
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

/// What a create op puts at its path.
#[derive(Clone, Debug, Eq, PartialEq)]
enum NodeSpec {
    Directory {
        opaque: bool,
    },
    Bytes(Vec<u8>),
    Extents {
        size: u64,
        extents: Vec<ResolvedExtent>,
    },
    Symlink(Vec<u8>),
    Special {
        kind: InodeKind,
        major: u32,
        minor: u32,
    },
}

/// One recorded filesystem mutation; paths are normalized when recorded.
#[derive(Clone, Debug, Eq, PartialEq)]
enum OverlayOp {
    Whiteout(String),
    Create {
        path: String,
        meta: OverlayNodeMeta,
        spec: NodeSpec,
    },
    Patch {
        path: String,
        meta: Option<OverlayNodeMeta>,
        new_size: u64,
        patches: Vec<OverlayExtentPatch>,
    },
    Link {
        link: String,
        target: String,
    },
    Metadata(String, OverlayMetadataPatch),
}

/// Filesystem mutations on top of an optional base [`ImageReader`] (`None` = `FROM scratch`).
///
/// Mutations are recorded in call order and replayed in that order on commit, the way the
/// equivalent syscalls would run: a whiteout only detaches a name, so an inode that is still
/// linked elsewhere keeps every edit made to it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ImageOverlay {
    ops: Vec<OverlayOp>,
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
        self.ops.is_empty() && self.config.is_none()
    }

    /// Delete `path` (`unlink` / `rm -r`).
    pub fn whiteout(&mut self, path: impl AsRef<str>) -> Result<&mut Self, ImageError> {
        let path = normalize_non_root_path(path.as_ref(), "whiteout")?;
        self.ops.push(OverlayOp::Whiteout(path));
        Ok(self)
    }

    /// Return `true` if a whiteout of `path` has been recorded.
    pub fn is_whiteout(&self, path: &str) -> bool {
        normalize_overlay_path(path).is_ok_and(|norm| {
            self.ops
                .iter()
                .any(|op| matches!(op, OverlayOp::Whiteout(p) if *p == norm))
        })
    }

    /// Create or replace a regular file at `path` with default file metadata.
    pub fn write_file(
        &mut self,
        path: impl AsRef<str>,
        bytes: impl Into<Vec<u8>>,
    ) -> Result<&mut Self, ImageError> {
        self.write_file_with_meta(path, OverlayNodeMeta::default_file(), bytes)
    }

    /// Create or replace a regular file at `path` with explicit metadata.
    pub fn write_file_with_meta(
        &mut self,
        path: impl AsRef<str>,
        meta: OverlayNodeMeta,
        bytes: impl Into<Vec<u8>>,
    ) -> Result<&mut Self, ImageError> {
        self.create(path.as_ref(), meta, NodeSpec::Bytes(bytes.into()))
    }

    /// Create or replace a regular file at `path` from already-stored extents (no data copied).
    pub fn put_file_extents(
        &mut self,
        path: impl AsRef<str>,
        meta: OverlayNodeMeta,
        size: u64,
        extents: Vec<ResolvedExtent>,
    ) -> Result<&mut Self, ImageError> {
        self.create(path.as_ref(), meta, NodeSpec::Extents { size, extents })
    }

    /// `pwrite` / `ftruncate` the regular file at `path` (or create it when absent), keeping its
    /// metadata and every untouched extent. Every hardlink to the inode sees the change. A
    /// non-regular entry at `path` (including a symlink, which is not followed) fails the commit.
    pub fn patch_file_extents(
        &mut self,
        path: impl AsRef<str>,
        new_size: u64,
        patches: Vec<OverlayExtentPatch>,
    ) -> Result<&mut Self, ImageError> {
        self.patch(path.as_ref(), None, new_size, patches)
    }

    /// [`Self::patch_file_extents`] that also replaces the inode metadata.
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

    /// Create a directory at `path`, or set the metadata of the directory already there.
    pub fn mkdir(
        &mut self,
        path: impl AsRef<str>,
        meta: OverlayNodeMeta,
    ) -> Result<&mut Self, ImageError> {
        self.create_dir(path.as_ref(), meta, false)
    }

    /// Create an empty directory at `path`, discarding whatever was beneath it.
    pub fn mkdir_opaque(
        &mut self,
        path: impl AsRef<str>,
        meta: OverlayNodeMeta,
    ) -> Result<&mut Self, ImageError> {
        self.create_dir(path.as_ref(), meta, true)
    }

    /// Create or replace a symbolic link at `path` with default symlink metadata.
    pub fn symlink(
        &mut self,
        path: impl AsRef<str>,
        target: impl Into<Vec<u8>>,
    ) -> Result<&mut Self, ImageError> {
        self.symlink_with_meta(path, OverlayNodeMeta::default_symlink(), target)
    }

    /// Create or replace a symbolic link at `path` with explicit metadata.
    pub fn symlink_with_meta(
        &mut self,
        path: impl AsRef<str>,
        meta: OverlayNodeMeta,
        target: impl Into<Vec<u8>>,
    ) -> Result<&mut Self, ImageError> {
        let target = target.into();
        validate_symlink_target(&target)?;
        self.create(path.as_ref(), meta, NodeSpec::Symlink(target))
    }

    /// Create or replace a character device node at `path`.
    pub fn mknod_char(
        &mut self,
        path: impl AsRef<str>,
        meta: OverlayNodeMeta,
        major: u32,
        minor: u32,
    ) -> Result<&mut Self, ImageError> {
        let kind = InodeKind::CharDevice;
        self.create(
            path.as_ref(),
            meta,
            NodeSpec::Special { kind, major, minor },
        )
    }

    /// Create or replace a block device node at `path`.
    pub fn mknod_block(
        &mut self,
        path: impl AsRef<str>,
        meta: OverlayNodeMeta,
        major: u32,
        minor: u32,
    ) -> Result<&mut Self, ImageError> {
        let kind = InodeKind::BlockDevice;
        self.create(
            path.as_ref(),
            meta,
            NodeSpec::Special { kind, major, minor },
        )
    }

    /// Create or replace a named pipe (FIFO) node at `path`.
    pub fn mknod_fifo(
        &mut self,
        path: impl AsRef<str>,
        meta: OverlayNodeMeta,
    ) -> Result<&mut Self, ImageError> {
        let kind = InodeKind::Fifo;
        let spec = NodeSpec::Special {
            kind,
            major: 0,
            minor: 0,
        };
        self.create(path.as_ref(), meta, spec)
    }

    /// Create a hardlink at `link_path` to the non-directory inode at `target_path`, replacing a
    /// non-directory already at `link_path` (`ln -f`); an existing directory fails the commit.
    pub fn link(
        &mut self,
        link_path: impl AsRef<str>,
        target_path: impl AsRef<str>,
    ) -> Result<&mut Self, ImageError> {
        let link = normalize_non_root_path(link_path.as_ref(), "hardlink")?;
        let target = normalize_non_root_path(target_path.as_ref(), "hardlink target")?;
        self.ops.push(OverlayOp::Link { link, target });
        Ok(self)
    }

    /// Metadata-only update (`chmod` / `chown` / `utimensat`) of the inode at `path`.
    pub fn patch_metadata(
        &mut self,
        path: impl AsRef<str>,
        patch: OverlayMetadataPatch,
    ) -> Result<&mut Self, ImageError> {
        patch.validate()?;
        let path = normalize_overlay_path(path.as_ref())?;
        self.ops.push(OverlayOp::Metadata(path, patch));
        Ok(self)
    }

    /// Metadata-only `chmod` at `path`.
    pub fn chmod(&mut self, path: impl AsRef<str>, mode: u32) -> Result<&mut Self, ImageError> {
        self.patch_metadata(
            path,
            OverlayMetadataPatch {
                mode: Some(mode & MODE_PERM_MASK),
                ..OverlayMetadataPatch::default()
            },
        )
    }

    /// Metadata-only `chown` at `path`.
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
        meta: OverlayNodeMeta,
        spec: NodeSpec,
    ) -> Result<&mut Self, ImageError> {
        meta.validate()?;
        let path = normalize_non_root_path(path, "non-directory")?;
        self.ops.push(OverlayOp::Create { path, meta, spec });
        Ok(self)
    }

    fn create_dir(
        &mut self,
        path: &str,
        meta: OverlayNodeMeta,
        opaque: bool,
    ) -> Result<&mut Self, ImageError> {
        meta.validate()?;
        let path = normalize_overlay_path(path)?;
        let spec = NodeSpec::Directory { opaque };
        self.ops.push(OverlayOp::Create { path, meta, spec });
        Ok(self)
    }

    fn patch(
        &mut self,
        path: &str,
        meta: Option<OverlayNodeMeta>,
        new_size: u64,
        patches: Vec<OverlayExtentPatch>,
    ) -> Result<&mut Self, ImageError> {
        let path = normalize_non_root_path(path, "regular file")?;
        self.ops.push(OverlayOp::Patch {
            path,
            meta,
            new_size,
            patches,
        });
        Ok(self)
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

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum PatchDataRef<'a> {
    Bytes(&'a [u8]),
    Extent {
        blob_id: BlobId,
        blob_offset: u32,
        len: u32,
    },
    Zero(u64),
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct PatchEntry<'a> {
    file_offset: u64,
    data: PatchDataRef<'a>,
}

impl<'a> PatchEntry<'a> {
    fn from_patch(patch: &'a OverlayExtentPatch) -> Self {
        let data = match &patch.data {
            OverlayPatchData::Bytes(b) => PatchDataRef::Bytes(b.as_slice()),
            OverlayPatchData::Extent {
                blob_id,
                blob_offset,
                len,
            } => PatchDataRef::Extent {
                blob_id: *blob_id,
                blob_offset: *blob_offset,
                len: *len,
            },
            OverlayPatchData::Zero(len) => PatchDataRef::Zero(*len),
        };
        Self {
            file_offset: patch.file_offset,
            data,
        }
    }

    const fn bytes(file_offset: u64, bytes: &'a [u8]) -> Self {
        Self {
            file_offset,
            data: PatchDataRef::Bytes(bytes),
        }
    }

    const fn zero(file_offset: u64, len: u64) -> Self {
        Self {
            file_offset,
            data: PatchDataRef::Zero(len),
        }
    }

    const fn len(&self) -> u64 {
        match self.data {
            PatchDataRef::Bytes(b) => b.len() as u64,
            PatchDataRef::Extent { len, .. } => len as u64,
            PatchDataRef::Zero(len) => len,
        }
    }

    const fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn slice_patch<'a>(p: PatchEntry<'a>, from: u64, to: u64) -> PatchEntry<'a> {
    let skip = from - p.file_offset;
    let len = to - from;
    let data = match p.data {
        PatchDataRef::Bytes(b) => PatchDataRef::Bytes(&b[skip as usize..(skip + len) as usize]),
        PatchDataRef::Extent {
            blob_id,
            blob_offset,
            ..
        } => PatchDataRef::Extent {
            blob_id,
            blob_offset: blob_offset + skip as u32,
            len: len as u32,
        },
        PatchDataRef::Zero(_) => PatchDataRef::Zero(len),
    };
    PatchEntry {
        file_offset: from,
        data,
    }
}

/// A file's patches, sorted and non-overlapping, keyed by `file_offset`. Each `pwrite` is one
/// insert that splits only the patches it overlaps in O(1) without copying buffered bytes, so
/// overwritten bytes are never stored.
type PatchSet<'a> = BTreeMap<u64, PatchEntry<'a>>;

fn insert_patch<'a>(set: &mut PatchSet<'a>, p: PatchEntry<'a>) {
    if p.is_empty() {
        return;
    }
    let (start, end) = (p.file_offset, p.file_offset + p.len());
    let first = set
        .range(..start)
        .next_back()
        .filter(|(_, q)| q.file_offset + q.len() > start)
        .map_or(start, |(&k, _)| k);
    let hit: Vec<u64> = set.range(first..end).map(|(&k, _)| k).collect();
    for k in hit {
        let q = set.remove(&k).expect("key from range");
        let q_end = q.file_offset + q.len();
        if q.file_offset < start {
            set.insert(q.file_offset, slice_patch(q, q.file_offset, start));
        }
        if q_end > end {
            set.insert(end, slice_patch(q, end, q_end));
        }
    }
    set.insert(start, p);
}

/// `ftruncate` from `prev_size` to `new_size`: drop or clip patches past a shrink, zero-fill
/// a growth so nothing beneath shows through.
fn resize_patches<'a>(set: &mut PatchSet<'a>, prev_size: u64, new_size: u64) {
    if new_size > prev_size {
        insert_patch(set, PatchEntry::zero(prev_size, new_size - prev_size));
        return;
    }
    set.split_off(&new_size);
    if let Some((_, &last)) = set.last_key_value()
        && last.file_offset + last.len() > new_size
    {
        let clipped = slice_patch(last, last.file_offset, new_size);
        set.insert(clipped.file_offset, clipped);
    }
}

/// Result returned by [`apply_overlay_to_image`].
#[derive(Clone, Debug)]
pub struct OverlayCommitResult {
    /// Content-addressed [`BlobId`] of the committed `RVIM` [`ImageIndex`].
    pub image_id: BlobId,
    /// Verified [`ImageReader`] over the committed image.
    pub reader: ImageReader,
    /// Number of newly written data blobs.
    pub data_blobs_written: usize,
    /// Total bytes written into newly created data blobs.
    pub data_bytes_written: u64,
    /// Number of regular-file extents carried over from `base` without copying.
    pub reused_base_extents: usize,
}

/// Replay `overlay` on top of `base` (`None` = `FROM scratch`) and store the result in `store`
/// as a validated `RVIM` [`ImageIndex`].
///
/// Only new bytes are written: untouched and metadata-patched files keep their base extents,
/// extent patches store only the patched ranges, and [`ImageOverlay::put_file_extents`] reuses
/// stored blobs as they are.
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

    for op in &overlay.ops {
        match op {
            OverlayOp::Whiteout(path) => tree.remove_path(&split_components(path))?,
            OverlayOp::Create { path, meta, spec } => {
                tree.create(path, *meta, spec, &mut external_extents)?;
            }
            OverlayOp::Patch {
                path,
                meta,
                new_size,
                patches,
            } => {
                validate_patches(*new_size, patches, &mut external_extents)?;
                tree.patch(path, *meta, *new_size, patches)?;
            }
            OverlayOp::Link { link, target } => tree.link(link, target)?,
            OverlayOp::Metadata(path, patch) => tree.patch_metadata(path, patch)?,
        }
    }

    // Caller-supplied extents must lie inside blobs present in `store`.
    verify_extent_bounds(store, &external_extents)?;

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

// ---------------------------------------------------------------------------
// Internal Overlay Tree & Extent Splicing Engine
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct TaggedExtent {
    pub(crate) ext: ResolvedExtent,
    pub(crate) from_base: bool,
}

enum OverlayFileBody<'a> {
    Resolved {
        size: u64,
        extents: Vec<TaggedExtent>,
    },
    NewBytes(&'a [u8]),
    Patched {
        base_extents: Vec<TaggedExtent>,
        new_size: u64,
        patches: PatchSet<'a>,
    },
}

impl<'a> OverlayFileBody<'a> {
    const EMPTY: Self = Self::Resolved {
        size: 0,
        extents: Vec::new(),
    };

    fn patched(self, new_size: u64, patches: &'a [OverlayExtentPatch]) -> Self {
        let (base_extents, prev_size, mut set) = match self {
            Self::Resolved { extents, size } => (extents, size, PatchSet::new()),
            Self::Patched {
                base_extents,
                new_size,
                patches,
            } => (base_extents, new_size, patches),
            Self::NewBytes(b) => {
                let mut set = PatchSet::new();
                let size = b.len() as u64;
                insert_patch(&mut set, PatchEntry::bytes(0, b));
                (Vec::new(), size, set)
            }
        };
        resize_patches(&mut set, prev_size, new_size);
        for p in patches {
            insert_patch(&mut set, PatchEntry::from_patch(p));
        }
        Self::Patched {
            base_extents,
            new_size,
            patches: set,
        }
    }
}

enum OverlayBody<'a> {
    Directory(BTreeMap<Vec<u8>, usize>),
    Regular(OverlayFileBody<'a>),
    Symlink(Vec<u8>),
    Special,
}

struct OverlayNode<'a> {
    kind: InodeKind,
    mode: u32,
    uid: u32,
    gid: u32,
    mtime_sec: i64,
    mtime_nsec: u32,
    rdev_major: u32,
    rdev_minor: u32,
    body: OverlayBody<'a>,
    xattrs: Vec<ImageXattr>,
}

impl<'a> OverlayNode<'a> {
    fn new(
        kind: InodeKind,
        meta: OverlayNodeMeta,
        rdev: (u32, u32),
        body: OverlayBody<'a>,
    ) -> Self {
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
            xattrs: Vec::new(),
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
}

fn strip_security_capability(xattrs: &mut Vec<ImageXattr>) {
    xattrs.retain(|x| x.name.as_slice() != XATTR_SECURITY_CAPABILITY);
}

fn apply_meta(node: &mut OverlayNode<'_>, meta: OverlayNodeMeta) {
    if meta.uid != node.uid || meta.gid != node.gid {
        strip_security_capability(&mut node.xattrs);
    }
    node.mode = meta.mode & MODE_PERM_MASK;
    node.uid = meta.uid;
    node.gid = meta.gid;
    node.mtime_sec = meta.mtime_sec;
    node.mtime_nsec = meta.mtime_nsec;
}

struct OverlayTree<'a> {
    nodes: Vec<OverlayNode<'a>>,
}

impl<'a> OverlayTree<'a> {
    fn empty_scratch() -> Self {
        Self {
            nodes: vec![OverlayNode::default_dir()],
        }
    }

    /// Mutable tree over a validated base image (no store I/O); hardlinks keep sharing a node.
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

            let xattrs = index.xattrs.get(&inode.id).cloned().unwrap_or_default();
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
                xattrs,
            });
        }

        Ok(Self { nodes })
    }

    fn alloc_node(&mut self, node: OverlayNode<'a>) -> usize {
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
        Ok(*self
            .ensure_dir_stack(components)?
            .last()
            .expect("stack non-empty"))
    }

    /// [`Self::ensure_parent_dir`], returning the directory stack from the root.
    fn ensure_dir_stack(&mut self, components: &[Vec<u8>]) -> Result<Vec<usize>, ImageError> {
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
        Ok(stack)
    }

    fn create(
        &mut self,
        path: &str,
        meta: OverlayNodeMeta,
        spec: &'a NodeSpec,
        external_extents: &mut HashMap<BlobId, u64>,
    ) -> Result<(), ImageError> {
        let comps = split_components(path);
        let Some((name, parents)) = comps.split_last() else {
            let NodeSpec::Directory { opaque } = spec else {
                return Err(ImageError::InvalidPath(
                    "cannot replace root directory `/` with a non-directory".into(),
                ));
            };
            self.update_dir(ROOT_NODE_IDX, meta, *opaque);
            return Ok(());
        };
        let stack = self.ensure_dir_stack(parents)?;
        let parent = *stack.last().expect("stack non-empty");
        let existing = self.lookup_child(parent, name);
        let (kind, rdev, body) = match spec {
            NodeSpec::Directory { opaque } => {
                // An existing directory, or a symlink to one (merged-usr `/lib -> usr/lib`),
                // is updated in place, as `mkdir -p` plus a metadata copy would.
                let dir = match existing {
                    Some(i) if self.nodes[i].kind.is_dir() => Some(i),
                    Some(i) if !opaque => self
                        .resolve_symlink_dir(&stack, i)?
                        .and_then(|s| s.last().copied()),
                    _ => None,
                };
                if let Some(dir) = dir {
                    self.update_dir(dir, meta, *opaque);
                    return Ok(());
                }
                let body = OverlayBody::Directory(BTreeMap::new());
                (InodeKind::Directory, (0, 0), body)
            }
            NodeSpec::Bytes(bytes) => {
                let body = OverlayBody::Regular(OverlayFileBody::NewBytes(bytes.as_slice()));
                (InodeKind::Regular, (0, 0), body)
            }
            NodeSpec::Extents { size, extents } => {
                let extents = validate_and_sort_extents(*size, extents, external_extents)?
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
                (InodeKind::Regular, (0, 0), OverlayBody::Regular(body))
            }
            NodeSpec::Symlink(target) => {
                validate_symlink_target(target)?;
                let body = OverlayBody::Symlink(target.clone());
                (InodeKind::Symlink, (0, 0), body)
            }
            NodeSpec::Special { kind, major, minor } => {
                (*kind, (*major, *minor), OverlayBody::Special)
            }
        };
        let node = self.alloc_node(OverlayNode::new(kind, meta, rdev, body));
        self.insert_child(parent, name.clone(), node);
        Ok(())
    }

    fn update_dir(&mut self, dir: usize, meta: OverlayNodeMeta, opaque: bool) {
        let node = &mut self.nodes[dir];
        apply_meta(node, meta);
        if opaque && let OverlayBody::Directory(children) = &mut node.body {
            children.clear();
        }
    }

    /// Patch the regular file at `path` in place (so hardlinks share the change), or create it.
    fn patch(
        &mut self,
        path: &str,
        meta: Option<OverlayNodeMeta>,
        new_size: u64,
        patches: &'a [OverlayExtentPatch],
    ) -> Result<(), ImageError> {
        let comps = split_components(path);
        let (name, parents) = comps.split_last().expect("non-root path");
        let parent = self.ensure_parent_dir(parents)?;
        let existing = self.lookup_child(parent, name);
        if let Some(i) = existing
            && self.nodes[i].kind != InodeKind::Regular
        {
            // `pwrite` needs a regular file; symlinks are not followed.
            return Err(ImageError::InvalidPath(format!(
                "cannot patch non-regular {:?} at {path:?}",
                self.nodes[i].kind
            )));
        }
        let Some(idx) = existing else {
            let body = OverlayFileBody::EMPTY.patched(new_size, patches);
            let node = OverlayNode::new(
                InodeKind::Regular,
                meta.unwrap_or_default(),
                (0, 0),
                OverlayBody::Regular(body),
            );
            let node = self.alloc_node(node);
            self.insert_child(parent, name.clone(), node);
            return Ok(());
        };
        let node = &mut self.nodes[idx];
        strip_security_capability(&mut node.xattrs);
        if let Some(m) = meta {
            apply_meta(node, m);
        }
        let OverlayBody::Regular(prev) = std::mem::replace(&mut node.body, OverlayBody::Special)
        else {
            unreachable!("regular inode has a regular body");
        };
        node.body = OverlayBody::Regular(prev.patched(new_size, patches));
        Ok(())
    }

    fn link(&mut self, link: &str, target: &str) -> Result<(), ImageError> {
        let Some(target_node) = self.lookup_node_nofollow(&split_components(target))? else {
            return Err(ImageError::InvalidPath(format!(
                "hardlink target {target:?} does not exist"
            )));
        };
        if self.nodes[target_node].kind.is_dir() {
            return Err(ImageError::InvalidPath(format!(
                "hardlink target {target:?} cannot be a directory"
            )));
        }
        let comps = split_components(link);
        let (name, parents) = comps.split_last().expect("non-root path");
        let parent = self.ensure_parent_dir(parents)?;
        if self
            .lookup_child(parent, name)
            .is_some_and(|i| self.nodes[i].kind.is_dir())
        {
            return Err(ImageError::InvalidPath(format!(
                "hardlink path {link:?} is an existing directory"
            )));
        }
        self.insert_child(parent, name.clone(), target_node);
        Ok(())
    }

    fn patch_metadata(
        &mut self,
        path: &str,
        patch: &OverlayMetadataPatch,
    ) -> Result<(), ImageError> {
        let Some(idx) = self.lookup_node_nofollow(&split_components(path))? else {
            return Err(ImageError::InvalidPath(format!(
                "metadata patch target {path:?} does not exist"
            )));
        };
        let node = &mut self.nodes[idx];
        let owner_changed = patch.uid.is_some_and(|uid| uid != node.uid)
            || patch.gid.is_some_and(|gid| gid != node.gid);
        if owner_changed {
            strip_security_capability(&mut node.xattrs);
        }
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
        Ok(())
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

        // 2. Store new bytes (`NewBytes` files and `Bytes` patches).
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
                        bytes,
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
                    for (patch_idx, patch) in patches.values().enumerate() {
                        if let PatchDataRef::Bytes(bytes) = patch.data
                            && !bytes.is_empty()
                        {
                            let src = stage_new_bytes(
                                &store_ref,
                                bytes,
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

        // 3. Splice patched files onto their base extents.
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
            for (patch_idx, patch) in patches.values().enumerate() {
                let len = patch.len();
                if len == 0 {
                    continue;
                }
                let start = patch.file_offset;
                let end = start + len;
                let replacement = match patch.data {
                    PatchDataRef::Bytes(_) => {
                        let src = patch_byte_sources
                            .get(&(ino_idx, patch_idx))
                            .expect("non-empty byte patch must be staged");
                        let slices = match src {
                            PendingSliceSource::PackedRun(run_idx) => &packed_runs[*run_idx],
                            PendingSliceSource::Split(v) => v,
                        };
                        slices_to_tagged_extents(start, slices)
                    }
                    PatchDataRef::Extent {
                        blob_id,
                        blob_offset,
                        len,
                    } => vec![TaggedExtent {
                        ext: ResolvedExtent {
                            file_offset: start,
                            blob_id,
                            blob_offset,
                            len,
                        },
                        from_base: false,
                    }],
                    PatchDataRef::Zero(_) => Vec::new(),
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
        let mut xattrs: BTreeMap<ImageInodeId, Vec<ImageXattr>> = BTreeMap::new();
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
            if !node.xattrs.is_empty() {
                xattrs.insert(id, node.xattrs.clone());
            }
        }

        let index = ImageIndex {
            config,
            refs,
            inodes,
            dirents,
            extents,
            string_pool,
            xattrs,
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
pub(crate) fn stage_new_bytes<'a, S: BlobStore + ?Sized>(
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

pub(crate) enum PendingSliceSource {
    PackedRun(usize),
    Split(Vec<BlobSlice>),
}

pub(crate) fn record_written_slice(written_blob_sizes: &mut HashMap<BlobId, u64>, s: BlobSlice) {
    note_extent_end(
        written_blob_sizes,
        s.blob_id,
        u64::from(s.offset) + u64::from(s.len),
    );
}

pub(crate) fn slices_to_tagged_extents(
    base_file_offset: u64,
    slices: &[BlobSlice],
) -> Vec<TaggedExtent> {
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

fn push_coalesced(out: &mut Vec<TaggedExtent>, te: TaggedExtent) {
    if te.ext.len == 0 {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.from_base == te.from_base
        && last.ext.blob_id == te.ext.blob_id
        && last.ext.file_offset.checked_add(u64::from(last.ext.len)) == Some(te.ext.file_offset)
        && last.ext.blob_offset.checked_add(last.ext.len) == Some(te.ext.blob_offset)
        && let Some(sum_len) = last.ext.len.checked_add(te.ext.len)
    {
        last.ext.len = sum_len;
        return;
    }
    out.push(te);
}

/// Splice sorted, non-overlapping `(start, end, replacement)` ranges onto `base_extents` clipped
/// to `new_size` in a single O(N + M) pass; untouched extents are kept as they are.
pub(crate) fn splice_extents(
    base_extents: &[TaggedExtent],
    new_size: u64,
    patches: &[(u64, u64, Vec<TaggedExtent>)],
) -> Vec<TaggedExtent> {
    let mut out = Vec::with_capacity(base_extents.len() + patches.len());
    let mut base_iter = base_extents.iter().filter_map(|te| {
        if te.ext.file_offset >= new_size || te.ext.len == 0 {
            return None;
        }
        let ext_end = te.ext.file_offset + u64::from(te.ext.len);
        let clipped_len = (ext_end.min(new_size) - te.ext.file_offset) as u32;
        (clipped_len > 0).then_some(TaggedExtent {
            ext: ResolvedExtent {
                file_offset: te.ext.file_offset,
                blob_id: te.ext.blob_id,
                blob_offset: te.ext.blob_offset,
                len: clipped_len,
            },
            from_base: te.from_base,
        })
    });

    let mut cur = base_iter.next();
    let mut prev_patch_end = 0u64;
    for (patch_start, patch_end, replacement) in patches {
        let patch_start = *patch_start;
        let patch_end = *patch_end;
        if patch_start >= patch_end {
            continue;
        }
        debug_assert!(
            patch_start >= prev_patch_end,
            "splice_extents requires sorted, non-overlapping patches"
        );
        prev_patch_end = patch_end;

        // Emit base extents (or left prefix) strictly before `patch_start`.
        while let Some(te) = cur {
            let te_end = te.ext.file_offset + u64::from(te.ext.len);
            if te_end <= patch_start {
                push_coalesced(&mut out, te);
                cur = base_iter.next();
            } else if te.ext.file_offset < patch_start {
                let left_len = (patch_start - te.ext.file_offset) as u32;
                push_coalesced(
                    &mut out,
                    TaggedExtent {
                        ext: ResolvedExtent {
                            file_offset: te.ext.file_offset,
                            blob_id: te.ext.blob_id,
                            blob_offset: te.ext.blob_offset,
                            len: left_len,
                        },
                        from_base: te.from_base,
                    },
                );
                cur = Some(TaggedExtent {
                    ext: ResolvedExtent {
                        file_offset: patch_start,
                        blob_id: te.ext.blob_id,
                        blob_offset: te.ext.blob_offset + left_len,
                        len: te.ext.len - left_len,
                    },
                    from_base: te.from_base,
                });
                break;
            } else {
                break;
            }
        }

        // Emit replacement extents for `[patch_start, patch_end)`.
        for te in replacement {
            push_coalesced(&mut out, *te);
        }

        // Discard base extents (or prefix) covered by `[patch_start, patch_end)`.
        while let Some(te) = cur {
            let te_end = te.ext.file_offset + u64::from(te.ext.len);
            if te_end <= patch_end {
                cur = base_iter.next();
            } else if te.ext.file_offset < patch_end {
                let skip = (patch_end - te.ext.file_offset) as u32;
                cur = Some(TaggedExtent {
                    ext: ResolvedExtent {
                        file_offset: patch_end,
                        blob_id: te.ext.blob_id,
                        blob_offset: te.ext.blob_offset + skip,
                        len: te.ext.len - skip,
                    },
                    from_base: te.from_base,
                });
                break;
            } else {
                break;
            }
        }
    }

    // Emit any remaining base extents after the last patch.
    while let Some(te) = cur {
        push_coalesced(&mut out, te);
        cur = base_iter.next();
    }

    out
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

pub(crate) fn validate_patches(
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_set_splits_buffered_bytes_without_copying_and_clips_on_resize() {
        let base_buf = vec![0xA5u8; 64 * 1024];
        let base_range = base_buf.as_ptr() as usize..(base_buf.as_ptr() as usize + base_buf.len());
        let patch_a = vec![0x11u8; 4096];
        let patch_b = vec![0x22u8; 4096];

        let mut set = PatchSet::new();
        insert_patch(&mut set, PatchEntry::bytes(0, &base_buf));
        insert_patch(&mut set, PatchEntry::bytes(8192, &patch_a));
        insert_patch(&mut set, PatchEntry::bytes(24576, &patch_b));

        // Every remaining slice of `base_buf` must point directly inside `base_buf` (zero copy).
        assert_eq!(set.len(), 5);
        for (&off, entry) in &set {
            let PatchDataRef::Bytes(slice) = entry.data else {
                panic!("expected bytes entry at {off}");
            };
            if off == 8192 {
                assert_eq!(slice.as_ptr(), patch_a.as_ptr());
            } else if off == 24576 {
                assert_eq!(slice.as_ptr(), patch_b.as_ptr());
            } else {
                let ptr = slice.as_ptr() as usize;
                assert!(
                    base_range.contains(&ptr) && ptr + slice.len() <= base_range.end,
                    "split slice at {off} must borrow directly from base_buf"
                );
            }
        }

        // Truncate inside `patch_b`: trailing base slice must be dropped and `patch_b` clipped.
        resize_patches(&mut set, 64 * 1024, 26000);
        let last = set.last_key_value().unwrap().1;
        assert_eq!(last.file_offset, 24576);
        assert_eq!(last.len(), 26000 - 24576);
        assert!(set.values().all(|e| e.file_offset + e.len() <= 26000));

        // Completely overwrite `[0, 26000)`: no slice of `base_buf` remains in `set`.
        let full_override = vec![0x33u8; 26000];
        insert_patch(&mut set, PatchEntry::bytes(0, &full_override));
        assert_eq!(set.len(), 1);
        let only = set.get(&0).unwrap();
        assert_eq!(only.data, PatchDataRef::Bytes(full_override.as_slice()));

        // Truncate to zero: patch set must become completely empty.
        resize_patches(&mut set, 26000, 0);
        assert!(set.is_empty());
    }

    #[test]
    fn apply_overlay_preserves_base_xattrs_and_strips_caps_on_modify_or_chown() {
        let store = rvisor_blob::MemoryStore::new();
        let (blob, _) = store.put_data(b"base-bin").unwrap();
        let cap = vec![0x01, 0x00, 0x00, 0x02, 0x00, 0x20, 0x00, 0x00];

        let mut pool = Vec::new();
        let mut intern = |s: &[u8]| {
            let off = pool.len() as u32;
            pool.extend_from_slice(s);
            (off, s.len() as u32)
        };
        let (k_off, k_len) = intern(b"keep");
        let (p_off, p_len) = intern(b"patched");
        let (c_off, c_len) = intern(b"chowned");
        let (r_off, r_len) = intern(b"replaced");
        let (w_off, w_len) = intern(b"whited");

        let mk_reg = |id: u32| ImageInode {
            id: ImageInodeId(id),
            kind: InodeKind::Regular,
            mode: 0o755,
            uid: 0,
            gid: 0,
            size: 8,
            mtime_sec: 0,
            mtime_nsec: 0,
            nlink: 1,
            rdev_major: 0,
            rdev_minor: 0,
            data_start: 0,
            data_len: 1,
        };

        let mut base_xattrs = BTreeMap::new();
        for id in 2..=6 {
            base_xattrs.insert(
                ImageInodeId(id),
                vec![
                    ImageXattr::new(XATTR_SECURITY_CAPABILITY, cap.clone()),
                    ImageXattr::new(b"user.tag", b"base"),
                ],
            );
        }

        let base_index = ImageIndex {
            config: ImageConfig::default(),
            refs: vec![blob],
            inodes: vec![
                ImageInode {
                    id: ROOT_INODE_ID,
                    kind: InodeKind::Directory,
                    mode: 0o755,
                    uid: 0,
                    gid: 0,
                    size: 0,
                    mtime_sec: 0,
                    mtime_nsec: 0,
                    nlink: 2,
                    rdev_major: 0,
                    rdev_minor: 0,
                    data_start: 0,
                    data_len: 5,
                },
                mk_reg(2),
                mk_reg(3),
                mk_reg(4),
                mk_reg(5),
                mk_reg(6),
            ],
            // Sorted by name: chowned, keep, patched, replaced, whited.
            dirents: vec![
                ImageDirent {
                    name_offset: c_off,
                    name_len: c_len,
                    child: ImageInodeId(4),
                    kind: InodeKind::Regular,
                },
                ImageDirent {
                    name_offset: k_off,
                    name_len: k_len,
                    child: ImageInodeId(2),
                    kind: InodeKind::Regular,
                },
                ImageDirent {
                    name_offset: p_off,
                    name_len: p_len,
                    child: ImageInodeId(3),
                    kind: InodeKind::Regular,
                },
                ImageDirent {
                    name_offset: r_off,
                    name_len: r_len,
                    child: ImageInodeId(5),
                    kind: InodeKind::Regular,
                },
                ImageDirent {
                    name_offset: w_off,
                    name_len: w_len,
                    child: ImageInodeId(6),
                    kind: InodeKind::Regular,
                },
            ],
            extents: vec![ImageExtent {
                file_offset: 0,
                ref_index: 0,
                blob_offset: 0,
                len: 8,
            }],
            string_pool: pool,
            xattrs: base_xattrs,
        };
        let (base_id, _) = store.put_index(&base_index.to_envelope().unwrap()).unwrap();
        let base = ImageReader::load(&store, &base_id).unwrap();

        let mut overlay = ImageOverlay::new();
        overlay
            .write_file("/unrelated", b"new-layer-file")
            .unwrap()
            .patch_file_extents("/patched", 8, vec![OverlayExtentPatch::bytes(0, b"XXXX")])
            .unwrap()
            .chown("/chowned", 1000, 1000)
            .unwrap()
            .write_file("/replaced", b"fresh")
            .unwrap()
            .whiteout("/whited")
            .unwrap();

        let res = apply_overlay_to_image(&store, Some(&base), &overlay, &IngestOptions::default())
            .unwrap();

        // Untouched `/keep` retains both `security.capability` and `user.tag`.
        let keep_ino = res.reader.resolve_path("/keep").unwrap().unwrap();
        assert_eq!(
            res.reader
                .get_xattr(keep_ino, XATTR_SECURITY_CAPABILITY)
                .unwrap(),
            Some(cap.as_slice())
        );
        assert_eq!(
            res.reader.get_xattr(keep_ino, b"user.tag").unwrap(),
            Some(b"base".as_slice())
        );

        // Patched `/patched` strips `security.capability` but preserves `user.tag`.
        let patched_ino = res.reader.resolve_path("/patched").unwrap().unwrap();
        assert_eq!(
            res.reader
                .get_xattr(patched_ino, XATTR_SECURITY_CAPABILITY)
                .unwrap(),
            None
        );
        assert_eq!(
            res.reader.get_xattr(patched_ino, b"user.tag").unwrap(),
            Some(b"base".as_slice())
        );

        // Chowned `/chowned` strips `security.capability` but preserves `user.tag`.
        let chowned_ino = res.reader.resolve_path("/chowned").unwrap().unwrap();
        assert_eq!(
            res.reader
                .get_xattr(chowned_ino, XATTR_SECURITY_CAPABILITY)
                .unwrap(),
            None
        );
        assert_eq!(
            res.reader.get_xattr(chowned_ino, b"user.tag").unwrap(),
            Some(b"base".as_slice())
        );

        // Replaced `/replaced` has no xattrs; whited-out `/whited` is gone.
        let replaced_ino = res.reader.resolve_path("/replaced").unwrap().unwrap();
        assert!(res.reader.xattrs(replaced_ino).unwrap().is_empty());
        assert_eq!(res.reader.resolve_path("/whited").unwrap(), None);
    }
}
