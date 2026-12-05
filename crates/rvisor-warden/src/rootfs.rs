//! `RVIM` images as a sandbox root: [`RvimExtentImageSource`] adapts
//! `rvisor_image::ImageReader` plus any `BlobStore` (`LocalDirStore`,
//! `PagerClientBlobStore`, ...) to `rvisor_kernel_fs::ExtentImageSource`, which
//! `crate::fs_mount::RootSource::Image` mounts as `/` through `ExtentFs`;
//! [`export_image_root`] turns what the guest wrote there back into an image.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

use rvisor_blob::{BlobClass, BlobError, BlobId, BlobMeta, BlobStore, LocalDirStore};
use rvisor_image::{
    DeltaContent, DeltaInode, DeltaNode, ImageDelta, ImageError, ImageInodeId, ImageReader,
    IngestOptions, InodeKind, OverlayCommitResult, OverlayExtentPatch, OverlayNodeMeta,
    commit_image_delta,
};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::abi::{
    S_IFBLK, S_IFCHR, S_IFDIR, S_IFIFO, S_IFLNK, S_IFMT, S_IFREG, major, minor, mode_to_dtype,
};
use rvisor_kernel_fs::{
    EXTENT_ROOT_INO, ExtentDataChange, ExtentDirChange, ExtentFs, ExtentImageSource,
    ExtentInodeChange, ImageBlobId, ImageDirEntry, ImageExtentDesc, ImageInodeInfo,
};
use rvisor_kernel_table::RegisteredThread;
use rvisor_warden_snapshot::{ImageFileInodes, SnapshotError, SnapshotManifest};

use crate::error::WardenError;
use crate::fs_mount::MOUNTPOINTS;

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

    pub fn store(&self) -> &Arc<dyn BlobStore> {
        &self.store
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
        self.store
            .get_range_into(&id, offset, dst)
            .map_err(|_| Errno::EIO)?;
        Ok(dst.len())
    }

    fn direct_reads(&self) -> bool {
        self.store.ranges_are_local()
    }
}

/// Store what the guest sees under `/` of `efs` (mounted over `base`) as a new `RVIM` image in
/// `store` (which must hold `base`'s data blobs): every extent the guest did not change keeps
/// `base`'s data blob, and an untouched root exports `base` itself.
///
/// Call with the guest stopped. Left out: the directories the warden made for its mounts
/// ([`MOUNTPOINTS`]) while they hold nothing, whatever is mounted over the root, files that are
/// open but no longer linked, and sockets (`RVIM` has no socket inode).
pub fn export_image_root(
    efs: &ExtentFs,
    thread: &RegisteredThread,
    base: &ImageReader,
    store: &dyn BlobStore,
) -> Result<OverlayCommitResult, WardenError> {
    let delta = image_delta(efs, thread, base, &MOUNTPOINTS)?;
    Ok(commit_image_delta(
        store,
        base,
        &delta,
        &IngestOptions::default(),
    )?)
}

/// The [`ImageDelta`] from `base` to what `efs` shows, leaving out directories at `scaffold`
/// paths that the overlay created and that hold nothing.
pub fn image_delta(
    efs: &ExtentFs,
    thread: &RegisteredThread,
    base: &ImageReader,
    scaffold: &[&[u8]],
) -> Result<ImageDelta, WardenError> {
    Ok(prepare_image_delta(efs, thread, base, scaffold, false)?.0)
}

/// Result of exporting a portable `RVIM` rootfs image from a live or stopped sandbox.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ExportedImage {
    /// Content-addressed `RVIM` index [`BlobId`] committed in the destination store.
    pub image_id: BlobId,
    /// Total bytes written (newly created data blobs + index/copied blobs) into the store.
    pub bytes_written: u64,
    /// Number of overlay-changed inodes included in the exported image delta.
    pub changed_inodes: usize,
}

/// Export a portable `RVIM` rootfs image from `efs` (mounted over `base`) into `store`.
///
/// Unlike [`checkpoint_image_root`], this runs in non-strict mode (`strict = false`):
/// empty warden mountpoint scaffolds (`scaffold`) are scrubbed and unrepresentable
/// sockets are skipped so the resulting `RVIM` image boots cleanly as a standalone image.
/// When `store` differs from `base.store`, any missing base blobs referenced by the
/// exported index are copied so the exported image is 100% self-contained in `store`.
pub fn export_portable_image_root(
    efs: &ExtentFs,
    thread: &RegisteredThread,
    base: &RvimExtentImageSource,
    store: &Arc<dyn BlobStore>,
    scaffold: &[&[u8]],
) -> Result<ExportedImage, WardenError> {
    let (delta, _ids, changed_inodes) =
        prepare_image_delta(efs, thread, base.reader(), scaffold, false)?;
    let export = commit_image_delta(
        store.as_ref(),
        base.reader(),
        &delta,
        &IngestOptions::default(),
    )?;
    let mut bytes_written = export.data_bytes_written;
    if let Some(meta) = store.head(&export.image_id)? {
        bytes_written = bytes_written.saturating_add(meta.size);
    }
    if !Arc::ptr_eq(&base.store, store) {
        for id in export
            .reader
            .refs()
            .iter()
            .chain(std::iter::once(&export.image_id))
        {
            if store.head(id)?.is_none() {
                let bytes = base.store.get_verified(id)?;
                let len = bytes.len() as u64;
                store.put(id, &bytes)?;
                bytes_written = bytes_written.saturating_add(len);
            }
        }
    }
    Ok(ExportedImage {
        image_id: export.image_id,
        bytes_written,
        changed_inodes,
    })
}

/// Extract and verify the portable `RVIM` rootfs image referenced by a committed
/// [`SnapshotManifest`] without loading any RAM extents.
pub fn export_image_from_snapshot(
    store: &dyn BlobStore,
    manifest_id: &BlobId,
) -> Result<ExportedImage, WardenError> {
    let manifest = SnapshotManifest::load(store, manifest_id)?;
    let image_id = manifest.rootfs_image_id().ok_or_else(|| {
        WardenError::Snapshot(SnapshotError::InvalidArgument(
            "snapshot manifest does not contain an RVIM root filesystem".into(),
        ))
    })?;
    let reader = ImageReader::load(store, &image_id)?;
    for blob_id in reader.refs() {
        if store.head(blob_id)?.is_none() {
            return Err(WardenError::Blob(BlobError::NotFound(*blob_id)));
        }
    }
    Ok(ExportedImage {
        image_id,
        bytes_written: 0,
        changed_inodes: 0,
    })
}

/// Export files visible by pathname and the resulting image IDs of open or mapped
/// inodes. An orphaned inode has no representation in this root.
pub(crate) fn checkpoint_image_root(
    efs: &ExtentFs,
    thread: &RegisteredThread,
    base: &RvimExtentImageSource,
    store: &Arc<dyn BlobStore>,
    scaffold: &[&[u8]],
) -> Result<(BlobId, ImageFileInodes), WardenError> {
    let (delta, ids, _) = prepare_image_delta(efs, thread, base.reader(), scaffold, true)?;
    let (export, inode_map) = rvisor_image::commit_delta_with_inode_map(
        store.as_ref(),
        base.reader(),
        &delta,
        &IngestOptions::default(),
    )?;
    if !Arc::ptr_eq(&base.store, store) {
        // The destination may already hold a deduplicated index but only some
        // of its children. Publish a snapshot only once its entire root is available.
        for id in export
            .reader
            .refs()
            .iter()
            .chain(std::iter::once(&export.image_id))
        {
            if store.head(id)?.is_none() {
                store.put(id, &base.store.get_verified(id)?)?;
            }
        }
    }
    let mut files = ImageFileInodes::new();
    for (fc, ino) in efs.snapshot_file_inodes() {
        let id = ino
            .and_then(|ino| {
                if ExtentFs::is_base_ino(ino) {
                    u32::try_from(ino)
                        .ok()
                        .map(|i| DeltaNode::Base(ImageInodeId(i)))
                } else {
                    ids.get(&ino).copied().map(DeltaNode::New)
                }
            })
            .and_then(|node| inode_map.lookup(node))
            .filter(|id| {
                export
                    .reader
                    .getattr(*id)
                    .is_ok_and(|i| i.nlink > 0 && i.kind == InodeKind::Regular)
            })
            .map(|i| i.0);
        files.insert(fc, id);
    }
    Ok((export.image_id, files))
}

fn prepare_image_delta(
    efs: &ExtentFs,
    thread: &RegisteredThread,
    base: &ImageReader,
    scaffold: &[&[u8]],
    strict: bool,
) -> Result<(ImageDelta, BTreeMap<u64, u32>, usize), WardenError> {
    let changes = efs.overlay_changes(thread).map_err(export_err)?;
    let inodes: BTreeMap<u64, ExtentInodeChange> =
        changes.inodes.into_iter().map(|i| (i.ino, i)).collect();
    let mut dirs: BTreeMap<u64, ExtentDirChange> =
        changes.dirs.into_iter().map(|d| (d.ino, d)).collect();
    let kind = |ino: u64| inodes.get(&ino).map(|i| i.mode & S_IFMT);
    for d in dirs.values_mut() {
        let mut skipped = Vec::new();
        d.entries.retain(|(name, c)| {
            let keep = kind(*c).is_none_or(|k| {
                matches!(k, S_IFREG | S_IFDIR | S_IFLNK | S_IFCHR | S_IFBLK | S_IFIFO)
            });
            if !keep {
                skipped.push(name.clone());
            }
            keep
        });
        if strict && !skipped.is_empty() {
            return Err(export_err(Errno::EOPNOTSUPP));
        }
        d.removed.extend(skipped);
    }

    let mut paths = scaffold.to_vec();
    paths.sort_by_key(|p| std::cmp::Reverse(p.len()));
    for path in paths {
        let comps: Vec<&[u8]> = path
            .split(|&b| b == b'/')
            .filter(|c| !c.is_empty())
            .collect();
        let Some((name, parents)) = comps.split_last() else {
            continue;
        };
        let Some(parent) = parents
            .iter()
            .try_fold(EXTENT_ROOT_INO, |dir, c| child_of(&dirs, base, dir, c))
        else {
            continue;
        };
        let Some(child) = dirs
            .get(&parent)
            .and_then(|d| d.entries.iter().find(|(n, _)| n == name))
            .map(|e| e.1)
        else {
            continue;
        };
        let empty = dirs.get(&child).is_none_or(|d| d.entries.is_empty());
        if ExtentFs::is_base_ino(child) || kind(child) != Some(S_IFDIR) || !empty {
            continue;
        }
        if let Some(d) = dirs.get_mut(&parent) {
            d.entries.retain(|(n, _)| n != name);
        }
        dirs.remove(&child);
    }

    let mut new_ids: BTreeMap<u64, u32> = BTreeMap::new();
    for &(_, c) in dirs.values().flat_map(|d| &d.entries) {
        if !ExtentFs::is_base_ino(c) {
            new_ids.insert(c, 0);
        }
    }
    for (k, v) in new_ids.values_mut().enumerate() {
        *v = k as u32;
    }
    let node = |ino: u64| -> Option<DeltaNode> {
        if ExtentFs::is_base_ino(ino) {
            u32::try_from(ino)
                .ok()
                .map(|i| DeltaNode::Base(ImageInodeId(i)))
        } else {
            new_ids.get(&ino).map(|&k| DeltaNode::New(k))
        }
    };

    let mut delta = ImageDelta::new();
    for d in dirs.values() {
        let Some(dir) = node(d.ino) else { continue };
        let base_child = |name: &[u8]| match dir {
            DeltaNode::Base(id) => base.lookup(id, name).ok().flatten(),
            DeltaNode::New(_) => None,
        };
        for name in &d.removed {
            if base_child(name).is_some() && !d.entries.iter().any(|(n, _)| n == name) {
                delta.unlink(dir, name);
            }
        }
        for (name, c) in &d.entries {
            let Some(child) = node(*c) else { continue };
            if base_child(name).map(DeltaNode::Base) != Some(child) {
                delta.link(dir, name, child);
            }
        }
    }

    let mut changed_inodes = 0usize;
    for (&ino, i) in &inodes {
        let Some(n) = node(ino) else { continue };
        let is_base = matches!(n, DeltaNode::Base(_));
        let content = match (i.mode & S_IFMT, &i.data) {
            (S_IFREG, Some(data)) => DeltaContent::File {
                size: i.size,
                patches: overlay_patches(efs, ino, i.size, data, is_base)?,
            },
            _ if is_base => DeltaContent::Unchanged,
            (S_IFDIR, _) => DeltaContent::Directory,
            (S_IFREG, None) => DeltaContent::File {
                size: 0,
                patches: Vec::new(),
            },
            (S_IFLNK, _) => match &i.symlink_target {
                Some(t) => DeltaContent::Symlink(t.clone()),
                None => return Err(export_err(Errno::EIO)),
            },
            (t @ (S_IFCHR | S_IFBLK | S_IFIFO), _) => DeltaContent::Special {
                kind: match t {
                    S_IFCHR => InodeKind::CharDevice,
                    S_IFBLK => InodeKind::BlockDevice,
                    _ => InodeKind::Fifo,
                },
                major: major(i.rdev),
                minor: minor(i.rdev),
            },
            _ => continue,
        };
        let meta = OverlayNodeMeta {
            mode: i.mode & 0o7777,
            uid: i.uid,
            gid: i.gid,
            mtime_sec: (i.mtime_ns / 1_000_000_000) as i64,
            mtime_nsec: (i.mtime_ns % 1_000_000_000) as u32,
        };
        if let DeltaNode::Base(id) = n
            && content == DeltaContent::Unchanged
            && OverlayNodeMeta::from_inode(base.getattr(id)?) == meta
        {
            continue;
        }
        delta.set_inode(n, DeltaInode { meta, content });
        changed_inodes += 1;
    }
    Ok((delta, new_ids, changed_inodes))
}

fn export_err(errno: Errno) -> WardenError {
    WardenError::Fs {
        context: "export ExtentFs overlay".into(),
        errno,
    }
}

/// Entry `name` of directory `dir` as the overlay shows it.
fn child_of(
    dirs: &BTreeMap<u64, ExtentDirChange>,
    base: &ImageReader,
    dir: u64,
    name: &[u8],
) -> Option<u64> {
    if let Some(d) = dirs.get(&dir) {
        if let Some(&(_, c)) = d.entries.iter().find(|(n, _)| n == name) {
            return Some(c);
        }
        if d.removed.iter().any(|n| n == name) {
            return None;
        }
    }
    let id = ImageInodeId(u32::try_from(dir).ok()?);
    ExtentFs::is_base_ino(dir)
        .then(|| base.lookup(id, name).ok().flatten())
        .flatten()
        .map(|c| u64::from(c.0))
}

/// Patches that turn the base file (or nothing, for a new file) into `ino`'s overlay data.
fn overlay_patches(
    efs: &ExtentFs,
    ino: u64,
    size: u64,
    data: &ExtentDataChange,
    is_base: bool,
) -> Result<Vec<OverlayExtentPatch>, WardenError> {
    let mut patches = Vec::with_capacity(data.runs.len() + 1);
    if is_base && size > data.base_valid_bytes {
        patches.push(OverlayExtentPatch::zero(
            data.base_valid_bytes,
            size - data.base_valid_bytes,
        ));
    }
    for &(start, end) in &data.runs {
        let len = usize::try_from(end - start).map_err(|_| export_err(Errno::EFBIG))?;
        let mut buf = vec![0u8; len];
        let mut done = 0;
        while done < len {
            let n = efs
                .read_overlay_file(ino, start + done as u64, &mut buf[done..])
                .map_err(export_err)?;
            if n == 0 {
                return Err(export_err(Errno::EIO));
            }
            done += n;
        }
        patches.push(OverlayExtentPatch::bytes(start, buf));
    }
    Ok(patches)
}

/// Layered `BlobStore`: reads try `upper` then `lower` without promotion; writes go only to `upper`.
pub struct LayeredBlobStore {
    upper: Arc<dyn BlobStore>,
    lower: Arc<dyn BlobStore>,
}

impl LayeredBlobStore {
    /// Wrap `upper` (writes and first read lookup) over `lower` (read-only fallback).
    pub fn new(upper: Arc<dyn BlobStore>, lower: Arc<dyn BlobStore>) -> Self {
        Self { upper, lower }
    }
}

impl BlobStore for LayeredBlobStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.upper.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        match self.upper.get(id) {
            Ok(bytes) => Ok(bytes),
            Err(BlobError::NotFound(_)) => self.lower.get(id),
            Err(err) => Err(err),
        }
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        match self.upper.get_range(id, offset, len) {
            Ok(bytes) => Ok(bytes),
            Err(BlobError::NotFound(_)) => self.lower.get_range(id, offset, len),
            Err(err) => Err(err),
        }
    }

    fn get_range_into(&self, id: &BlobId, offset: u64, dst: &mut [u8]) -> Result<(), BlobError> {
        match self.upper.get_range_into(id, offset, dst) {
            Ok(()) => Ok(()),
            Err(BlobError::NotFound(_)) => self.lower.get_range_into(id, offset, dst),
            Err(err) => Err(err),
        }
    }

    fn ranges_are_local(&self) -> bool {
        self.upper.ranges_are_local() && self.lower.ranges_are_local()
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        if let Some(meta) = self.upper.head(id)? {
            return Ok(Some(meta));
        }
        self.lower.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.upper.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        let mut merged: BTreeMap<BlobId, BlobMeta> = BTreeMap::new();
        for (id, meta) in self.lower.list(class)? {
            merged.insert(id, meta);
        }
        for (id, meta) in self.upper.list(class)? {
            merged.insert(id, meta);
        }
        Ok(merged.into_iter().collect())
    }
}

/// Layer `export_dir` over `base` when set, otherwise return `base` unchanged.
pub(crate) fn layer_export_store(
    base: Arc<dyn BlobStore>,
    export_dir: Option<&Path>,
) -> Result<Arc<dyn BlobStore>, WardenError> {
    match export_dir {
        Some(dir) => {
            let upper: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(dir)?);
            Ok(Arc::new(LayeredBlobStore::new(upper, base)))
        }
        None => Ok(base),
    }
}

/// Remove a stale `--export-root <file>` before launch and require its directory to exist.
pub(crate) fn remove_stale_export_file(path: &Path) -> Result<(), WardenError> {
    match fs::remove_file(path) {
        Ok(()) => return Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(WardenError::Io {
                context: "remove stale root export file",
                source,
            });
        }
    }
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    if parent.is_dir() {
        Ok(())
    } else {
        Err(WardenError::Cli(format!(
            "`--export-root` directory `{}` does not exist",
            parent.display()
        )))
    }
}

/// Atomically write `id` as `<66-hex>\n` to `path` via a same-directory temp file and rename.
pub(crate) fn write_export_id_atomic(path: &Path, id: &BlobId) -> Result<(), WardenError> {
    let file_name = path.file_name().ok_or_else(|| WardenError::Io {
        context: "write root export file",
        source: io::Error::new(io::ErrorKind::InvalidInput, "export path has no file name"),
    })?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let mut tmp_name = OsString::from(".");
    tmp_name.push(file_name);
    tmp_name.push(format!(".{}.tmp", std::process::id()));
    let tmp_path = parent.join(tmp_name);
    let line = format!("{}\n", crate::guestfs_bridge::format_blob_id_hex(id));
    let res = (|| -> io::Result<()> {
        let mut tmp = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        tmp.write_all(line.as_bytes())?;
        tmp.sync_all()?;
        drop(tmp);
        fs::rename(&tmp_path, path)?;
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if let Err(source) = res {
        let _ = fs::remove_file(&tmp_path);
        return Err(WardenError::Io {
            context: "write root export file",
            source,
        });
    }
    Ok(())
}
