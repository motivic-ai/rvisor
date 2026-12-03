//! Vivid job disk images over [`rvisor_blob::ExtentTree`] and [`BlobRangeSource`].
//!
//! A Vivid virtual machine's root disk is stored in the blob store as a **disk tree**: an
//! [`ExtentTree`] over the disk's 4 KiB-aligned bytes where zero pages and filesystem holes are
//! represented as zero runs and store no data blobs.
//!
//! This module provides the first-slice local-disk lifecycle for Vivid jobs:
//!
//! 1. [`write_disk_tree`]: streams a local disk image file into a [`BlobStore`] in bounded windows,
//!    skipping filesystem holes via `SEEK_DATA`/`SEEK_HOLE` where supported and dropping all-zero
//!    4 KiB pages inside allocated data ranges.
//! 2. [`materialize`] and [`BaseDiskCache`]: reconstruct a sparse local base file from a disk tree
//!    through a [`BlobRangeSource`] (keeping zero runs as holes and atomically renaming into place
//!    only after `sync_all`).
//! 3. [`JobDisk`]: a job's private writable copy of a base disk file — reflinked (`FICLONE`) where
//!    the filesystem supports it, or sparsely copied across only the tree's non-zero runs
//!    otherwise — exposing the `BlockBackend` surface (`len`, `read_at`, `write_at`, `flush`),
//!    tracking written 4 KiB pages in a lock-free bitmap, and capturing incremental delta trees
//!    back to a [`BlobStore`] via [`JobDisk::capture`].
//!
//! # Not Implemented Yet
//!
//! - **[`JobDisk`] copies the base for every job.** [`LazyJobDisk`](crate::LazyJobDisk) is the
//!   write layer over a lazily fetched base; which of the two a job gets is decided from the
//!   benchmark numbers.
//! - **No eviction in [`BaseDiskCache`]:** materialised base files accumulate under `dir` until
//!   an external cleanup or future eviction policy removes them.
//! - **No encryption at rest** beyond whatever the underlying blob store provides.

use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use rustix::fs::{SeekFrom, seek};
use rustix::io::Errno;
use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, DEFAULT_BLOB_CAP, DEFAULT_LEAF_SIZE,
    EXTENT_PAGE_SIZE, ExtentRun, ExtentSource, ExtentTree, ExtentWriteStats, IndexEnvelope,
    LeafManifest,
};

use crate::cache::PagerBlobStore;
use crate::error::PagerError;
use crate::presence::format_blob_filename;
use crate::ram_restore::BlobRangeSource;

/// Default bounded window size (4 MiB) used when scanning disk image files or dirty runs.
pub const DEFAULT_DISK_WINDOW_BYTES: usize = 4 * 1024 * 1024;

/// Bounded userspace scratch buffer size used when `copy_file_range` is unavailable.
const COPY_FALLBACK_BUF_BYTES: usize = 256 * 1024;

/// Global sequence counter for unique crash-safe staging filenames.
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Options controlling streaming disk-tree writes and delta captures.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DiskTreeWriteOptions {
    /// Maximum data blob size in bytes (`0` selects [`DEFAULT_BLOB_CAP`]).
    pub blob_cap: usize,
    /// Maximum window read from disk into RAM at a time (must be a non-zero multiple of 4 KiB).
    pub window_bytes: usize,
}

impl Default for DiskTreeWriteOptions {
    fn default() -> Self {
        Self {
            blob_cap: DEFAULT_BLOB_CAP,
            window_bytes: DEFAULT_DISK_WINDOW_BYTES,
        }
    }
}

/// Statistics returned by [`write_disk_tree`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct DiskTreeWriteStats {
    /// Logical byte length of the disk image.
    pub total_bytes: u64,
    /// Bytes skipped without reading because the filesystem reported them as holes.
    pub hole_bytes_skipped: u64,
    /// Bytes read from allocated data ranges of the file.
    pub data_bytes_read: u64,
    /// Bytes inside allocated data ranges that were all-zero 4 KiB pages and stored nothing.
    pub zero_data_bytes_skipped: u64,
    /// Underlying [`ExtentTree`] write statistics (blobs, index nodes, bytes written).
    pub extent: ExtentWriteStats,
}

/// Statistics returned by [`materialize`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct MaterializeStats {
    /// Logical byte length of the materialised sparse disk file.
    pub total_bytes: u64,
    /// Non-zero data bytes written into the sparse file.
    pub data_bytes_written: u64,
    /// Zero-run bytes left unwritten as sparse holes.
    pub zero_bytes_skipped: u64,
    /// Number of non-zero extent runs copied into the file.
    pub runs_written: usize,
    /// Number of [`BlobRangeSource::resolve_range`] calls issued.
    pub range_fetches: u64,
}

/// RAII cleanup guard that deletes a temporary or partially created file on drop unless disarmed.
struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

pub(crate) fn validate_disk_len(len: u64, context: &str) -> Result<(), PagerError> {
    if !len.is_multiple_of(EXTENT_PAGE_SIZE) {
        return Err(PagerError::InvalidRequest(format!(
            "{context} length {len} is not a multiple of {EXTENT_PAGE_SIZE} bytes (4 KiB)"
        )));
    }
    Ok(())
}

fn validate_write_options(options: DiskTreeWriteOptions) -> Result<(), PagerError> {
    let page = EXTENT_PAGE_SIZE as usize;
    if options.window_bytes == 0 || !options.window_bytes.is_multiple_of(page) {
        return Err(PagerError::InvalidRequest(format!(
            "disk window_bytes ({}) must be a non-zero multiple of {EXTENT_PAGE_SIZE}",
            options.window_bytes
        )));
    }
    if options.blob_cap != 0
        && (options.blob_cap < page
            || !options.blob_cap.is_multiple_of(page)
            || u32::try_from(options.blob_cap).is_err())
    {
        return Err(PagerError::InvalidRequest(format!(
            "disk blob_cap ({}) must be 0 or a non-zero multiple of {EXTENT_PAGE_SIZE} fitting in u32",
            options.blob_cap
        )));
    }
    Ok(())
}

pub(crate) fn validate_no_peer_runs(runs: &[ExtentRun]) -> Result<(), PagerError> {
    for run in runs {
        if let ExtentSource::Peer {
            worker_id,
            job_id,
            placement_epoch,
            ..
        } = run.source
        {
            return Err(PagerError::InvalidRequest(format!(
                "disk extent tree contains unsupported ExtentSource::Peer run at offset {} len {} (worker={worker_id}, job={job_id:?}, epoch={})",
                run.guest_offset, run.len, placement_epoch.0
            )));
        }
    }
    Ok(())
}

/// Query the next allocated data range `[start, end)` at or after `cursor` within a file of length
/// `total_size`.
///
/// Returns:
/// - `Ok(Some((start, end)))` with page-aligned bounds (`cursor <= start < end <= total_size`),
/// - `Ok(None)` if `[cursor, total_size)` is a hole all the way to EOF,
/// - `Err(err)` on an unexpected I/O error.
///
/// If the filesystem does not support `SEEK_DATA` / `SEEK_HOLE`, falls back to reporting
/// `[cursor, total_size)` as a single data range.
fn next_data_range(file: &File, cursor: u64, total_size: u64) -> io::Result<Option<(u64, u64)>> {
    if cursor >= total_size {
        return Ok(None);
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
        target_os = "solaris",
        target_os = "illumos",
    ))]
    {
        match seek(file, SeekFrom::Data(cursor)) {
            Ok(data_start) => {
                if data_start >= total_size {
                    return Ok(None);
                }
                let aligned_start = (data_start / EXTENT_PAGE_SIZE)
                    .saturating_mul(EXTENT_PAGE_SIZE)
                    .max(cursor);
                let hole_end = match seek(file, SeekFrom::Hole(data_start)) {
                    Ok(hole_start) => hole_start
                        .div_ceil(EXTENT_PAGE_SIZE)
                        .saturating_mul(EXTENT_PAGE_SIZE)
                        .max(aligned_start.saturating_add(EXTENT_PAGE_SIZE))
                        .min(total_size),
                    Err(err) if is_seek_hole_unsupported(err) || err == Errno::NXIO => total_size,
                    Err(err) => return Err(io::Error::from(err)),
                };
                Ok(Some((aligned_start, hole_end)))
            }
            Err(Errno::NXIO) => Ok(None),
            Err(err) if is_seek_hole_unsupported(err) => Ok(Some((cursor, total_size))),
            Err(err) => Err(io::Error::from(err)),
        }
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
        target_os = "solaris",
        target_os = "illumos",
    )))]
    {
        let _ = file;
        Ok(Some((cursor, total_size)))
    }
}

#[inline]
#[allow(unreachable_patterns)]
fn is_seek_hole_unsupported(err: Errno) -> bool {
    matches!(
        err,
        Errno::INVAL | Errno::OPNOTSUPP | Errno::NOTSUP | Errno::NOSYS | Errno::SPIPE
    )
}

struct DiskTreeStore<'a, S: ?Sized>(&'a S);

impl<S: PagerBlobStore + ?Sized> BlobStore for DiskTreeStore<'_, S> {
    fn put_data(&self, data: &[u8]) -> Result<(BlobId, BlobMeta), BlobError> {
        let (id, manifest) = LeafManifest::compute(BlobClass::Data, data, DEFAULT_LEAF_SIZE)?;
        let meta = self.0.put(&id, data)?;
        self.0.put_leaf_manifest_sidecar(&id, &manifest)?;
        Ok((id, meta))
    }

    fn put_index(&self, env: &IndexEnvelope) -> Result<(BlobId, BlobMeta), BlobError> {
        self.0.put_index(env)
    }

    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.0.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.0.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.0.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.0.head(id)
    }

    fn delete(&self, id: &BlobId, version: Option<&str>) -> Result<bool, BlobError> {
        self.0.delete(id, version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.0.list(class)
    }
}

/// Stream a disk image `file` into an [`ExtentTree`] stored in `store`.
///
/// - The file's byte length MUST be a multiple of 4 KiB (`EXTENT_PAGE_SIZE`); any other length is
///   refused with [`PagerError::InvalidRequest`].
/// - `file` MUST NOT change (be written, truncated, or extended) while `write_disk_tree` is
///   reading it.
/// - Scanning holes via `SEEK_DATA`/`SEEK_HOLE` moves `file`'s descriptor seek position.
/// - Unallocated filesystem holes reported by `SEEK_DATA`/`SEEK_HOLE` are skipped without reading,
///   and all-zero 4 KiB pages inside allocated data ranges are omitted so zero runs store nothing.
/// - Each data put also writes its leaf manifest when the store supports sidecars.
/// - Memory usage is bounded by `options.window_bytes + blob_cap` regardless of disk size.
/// - The resulting blobs and root [`BlobId`] depend only on the disk's logical bytes and
///   `options.blob_cap`, never on `options.window_bytes` or whether zero pages were stored as
///   holes vs allocated zeros.
pub fn write_disk_tree<S: PagerBlobStore + ?Sized>(
    store: &S,
    file: &File,
    options: DiskTreeWriteOptions,
) -> Result<(ExtentTree, DiskTreeWriteStats), PagerError> {
    validate_write_options(options)?;
    let total_size = file.metadata()?.len();
    validate_disk_len(total_size, "disk image")?;

    let store = DiskTreeStore(store);
    let mut writer = ExtentTree::writer(&store, total_size, options.blob_cap)?;
    let mut buf: Vec<u8> = Vec::new();
    let mut cursor: u64 = 0;
    let mut hole_bytes_skipped: u64 = 0;
    let mut data_bytes_read: u64 = 0;

    while cursor < total_size {
        let Some((range_start, range_end)) = next_data_range(file, cursor, total_size)? else {
            hole_bytes_skipped = hole_bytes_skipped.saturating_add(total_size - cursor);
            break;
        };
        hole_bytes_skipped = hole_bytes_skipped.saturating_add(range_start - cursor);

        let mut pos = range_start;
        while pos < range_end {
            let chunk = usize::try_from((range_end - pos).min(options.window_bytes as u64))
                .expect("chunk fits in usize");
            if buf.len() < chunk {
                buf.resize(chunk, 0);
            }
            file.read_exact_at(&mut buf[..chunk], pos)?;
            writer.write_range(pos, &buf[..chunk])?;
            data_bytes_read = data_bytes_read.saturating_add(chunk as u64);
            pos += chunk as u64;
        }
        cursor = range_end;
    }

    let zero_data_bytes_skipped = writer.zero_pages_skipped().saturating_mul(EXTENT_PAGE_SIZE);
    let (tree, extent) = writer.finish()?;
    let stats = DiskTreeWriteStats {
        total_bytes: total_size,
        hole_bytes_skipped,
        data_bytes_read,
        zero_data_bytes_skipped,
        extent,
    };
    Ok((tree, stats))
}

/// Copy `len` bytes from `src` at `src_offset` into `dst` at `dst_offset` without mutating either
/// file descriptor's seek cursor.
///
/// On Linux, uses `copy_file_range(2)` for in-kernel copying (and range cloning where supported by
/// the filesystem), falling back to bounded `pread`/`pwrite` if `copy_file_range` is unsupported
/// for the file pair.
fn copy_file_slice(
    src: &File,
    mut src_offset: u64,
    dst: &File,
    mut dst_offset: u64,
    mut remaining: u64,
    use_cfr: &mut bool,
    fallback_buf: &mut Vec<u8>,
) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    if *use_cfr {
        while remaining > 0 {
            // Cap each syscall chunk to 1 GiB (fits in usize on 32/64-bit and below Linux's
            // MAX_RW_COUNT limit of ~2 GiB - 4 KiB).
            let to_copy = usize::try_from(remaining.min(1024 * 1024 * 1024)).unwrap_or(usize::MAX);
            match rustix::fs::copy_file_range(
                src,
                Some(&mut src_offset),
                dst,
                Some(&mut dst_offset),
                to_copy,
            ) {
                Ok(0) => {
                    return Err(io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "copy_file_range reached unexpected EOF",
                    ));
                }
                Ok(n) => {
                    remaining -= n as u64;
                }
                Err(Errno::INTR) => continue,
                Err(
                    Errno::XDEV
                    | Errno::NOSYS
                    | Errno::OPNOTSUPP
                    | Errno::INVAL
                    | Errno::PERM
                    | Errno::BADF,
                ) => {
                    *use_cfr = false;
                    break;
                }
                Err(err) => return Err(io::Error::from(err)),
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    let _ = use_cfr;

    if remaining == 0 {
        return Ok(());
    }

    let buf_len = usize::try_from(remaining.min(COPY_FALLBACK_BUF_BYTES as u64))
        .expect("fallback chunk fits in usize");
    if fallback_buf.len() < buf_len {
        fallback_buf.resize(buf_len, 0);
    }

    while remaining > 0 {
        let chunk = usize::try_from(remaining.min(fallback_buf.len() as u64))
            .expect("fallback chunk fits in usize");
        src.read_exact_at(&mut fallback_buf[..chunk], src_offset)?;
        dst.write_all_at(&fallback_buf[..chunk], dst_offset)?;
        src_offset += chunk as u64;
        dst_offset += chunk as u64;
        remaining -= chunk as u64;
    }
    Ok(())
}

/// Try to reflink the entire `src` file into freshly created `dst` using Linux `FICLONE`.
///
/// Returns `Ok(true)` if the reflink succeeded, `Ok(false)` if the filesystem/pair does not
/// support `FICLONE`, or `Err(io::Error)` on a fatal I/O failure.
fn try_reflink_whole_file(src: &File, dst: &File) -> io::Result<bool> {
    #[cfg(target_os = "linux")]
    {
        match rustix::fs::ioctl_ficlone(dst, src) {
            Ok(()) => Ok(true),
            Err(
                Errno::OPNOTSUPP
                | Errno::XDEV
                | Errno::INVAL
                | Errno::NOSYS
                | Errno::NOTTY
                | Errno::PERM
                | Errno::TXTBSY,
            ) => Ok(false),
            Err(err) => Err(io::Error::from(err)),
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = (src, dst);
        Ok(false)
    }
}

/// Materialise a disk [`ExtentTree`] into a sparse local file at `dst_path`, fetching non-zero
/// runs through `source`.
///
/// - Zero runs are never written and remain filesystem holes.
/// - Bytes are written into a unique temporary file in the same directory as `dst_path`, marked
///   read-only (`0o444` on Unix), synced with `sync_all`, and atomically renamed into place so
///   crashes never leave a partial file at `dst_path` and concurrent materialisations of the same
///   tree are harmless.
/// - Any error removes the temporary file created by this call before returning; pre-existing
///   temporary files are skipped and left untouched.
pub fn materialize<S: BlobRangeSource + ?Sized>(
    tree: &ExtentTree,
    source: &mut S,
    dst_path: impl AsRef<Path>,
) -> Result<MaterializeStats, PagerError> {
    let dst_path = dst_path.as_ref();
    let total_size = tree.total_size();
    validate_disk_len(total_size, "disk tree")?;

    let runs = tree.all_runs();
    validate_no_peer_runs(&runs)?;

    let parent = dst_path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = dst_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            PagerError::InvalidRequest(format!(
                "materialize destination path has no valid file name: {}",
                dst_path.display()
            ))
        })?;
    if !parent.as_os_str().is_empty() {
        fs::create_dir_all(parent)?;
    }

    let pid = std::process::id();
    let (tmp_file, tmp_path, mut guard) = loop {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".{file_name}.tmp.{pid}.{seq}"));
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(file) => {
                let guard = TempFileGuard::new(tmp_path.clone());
                break (file, tmp_path, guard);
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(PagerError::Io(err)),
        }
    };
    tmp_file.set_len(total_size)?;

    let mut data_bytes_written: u64 = 0;
    let mut runs_written: usize = 0;
    let mut range_fetches: u64 = 0;
    let mut use_cfr = true;
    let mut fallback_buf = Vec::new();
    let mut cached_span: Option<(BlobId, File, u64, u64)> = None;

    for run in runs {
        let ExtentSource::Blob {
            blob_id,
            blob_offset,
        } = run.source
        else {
            continue;
        };

        let run_blob_start = u64::from(blob_offset);
        let run_blob_end = run_blob_start.checked_add(run.len).ok_or_else(|| {
            PagerError::InvalidRequest("extent blob_offset + len overflow".into())
        })?;
        let run_dst_end = run.guest_offset.checked_add(run.len).ok_or_else(|| {
            PagerError::InvalidRequest("extent guest_offset + len overflow".into())
        })?;
        if run_dst_end > total_size {
            return Err(PagerError::OutOfBounds {
                offset: run.guest_offset,
                len: run.len,
                total: total_size,
            });
        }

        let reuse = matches!(
            cached_span.as_ref(),
            Some((id, _, span_start, span_end))
                if *id == blob_id && *span_start <= run_blob_start && run_blob_end <= *span_end
        );
        if !reuse {
            range_fetches = range_fetches.saturating_add(1);
            let resolved = source.resolve_range(blob_id, run_blob_start, run.len)?;
            let span_start = resolved.present_offset;
            let span_end = resolved
                .present_offset
                .checked_add(resolved.present_len)
                .ok_or_else(|| {
                    PagerError::Protocol("resolve_range returned overflowing present span".into())
                })?;
            if span_end > resolved.total_len {
                return Err(PagerError::Protocol(format!(
                    "resolve_range returned span [{span_start}..{span_end}) past blob total_len ({})",
                    resolved.total_len
                )));
            }
            if span_start > run_blob_start || span_end < run_blob_end {
                return Err(PagerError::Protocol(format!(
                    "resolve_range returned span [{span_start}..{span_end}) that does not cover requested [{run_blob_start}..{run_blob_end})"
                )));
            }
            cached_span = Some((blob_id, resolved.file, span_start, span_end));
        }

        let (_, src_file, _, _) = cached_span.as_ref().expect("cached span populated above");
        copy_file_slice(
            src_file,
            run_blob_start,
            &tmp_file,
            run.guest_offset,
            run.len,
            &mut use_cfr,
            &mut fallback_buf,
        )?;
        data_bytes_written = data_bytes_written.saturating_add(run.len);
        runs_written += 1;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp_file.set_permissions(fs::Permissions::from_mode(0o444))?;
    }
    tmp_file.sync_all()?;
    drop(tmp_file);
    fs::rename(&tmp_path, dst_path)?;
    guard.disarm();

    Ok(MaterializeStats {
        total_bytes: total_size,
        data_bytes_written,
        zero_bytes_skipped: total_size.saturating_sub(data_bytes_written),
        runs_written,
        range_fetches,
    })
}

/// Directory-backed cache of materialised read-only sparse base disk files, keyed by each disk
/// tree's root [`BlobId`] and its length.
///
/// # Trust Model and Lifecycle
///
/// - A cached file already present at the canonical path is trusted by its byte length alone (its
///   contents are not re-hashed on open).
/// - Because present files are trusted by length, `dir` MUST be writable only by the worker.
///   Materialised base files are marked read-only (`0o444` on Unix) before being renamed into
///   place.
/// - Leftover staging temporary files (`.<name>.tmp.<pid>.<seq>`) from a crashed process are
///   never opened as a base and are not swept by [`BaseDiskCache`].
/// - This first slice performs **no eviction**; cached base files remain in `dir` until removed
///   externally.
#[derive(Clone, Debug)]
pub struct BaseDiskCache {
    dir: PathBuf,
}

impl BaseDiskCache {
    /// Create a [`BaseDiskCache`] rooted at `dir`. The directory is created on demand if absent.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Return the root directory holding materialised base disk files.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Return the canonical file path for a materialised base disk with root `root_id` and
    /// length `len`. A root does not fix the length: disks that differ only by trailing zero
    /// pages can share one.
    pub fn path_for(&self, root_id: BlobId, len: u64) -> Result<PathBuf, PagerError> {
        Ok(self
            .dir
            .join(format!("{}-{len}.img", format_blob_filename(&root_id)?)))
    }

    /// Return an open read-only [`File`] for the base disk identified by `root_id` and
    /// `tree`'s length, materialising `tree` through `source` if it is not yet present on disk.
    ///
    /// Refuses calls where `root_id != tree.root_blob()`. Concurrent calls for the same `root_id`
    /// are safe because [`materialize`] stages into a unique temporary file and atomically renames
    /// it into place.
    pub fn ensure<S: BlobRangeSource + ?Sized>(
        &self,
        root_id: BlobId,
        tree: &ExtentTree,
        source: &mut S,
    ) -> Result<File, PagerError> {
        if root_id != tree.root_blob() {
            return Err(PagerError::InvalidRequest(format!(
                "BaseDiskCache::ensure root_id ({root_id:?}) does not match tree root ({:?})",
                tree.root_blob()
            )));
        }
        let path = self.path_for(root_id, tree.total_size())?;
        match File::open(&path) {
            Ok(file) => {
                let actual_len = file.metadata()?.len();
                if actual_len != tree.total_size() {
                    return Err(PagerError::Protocol(format!(
                        "cached base disk {} length {actual_len} does not match tree size {}",
                        path.display(),
                        tree.total_size()
                    )));
                }
                Ok(file)
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                materialize(tree, source, &path)?;
                Ok(File::open(&path)?)
            }
            Err(err) => Err(PagerError::Io(err)),
        }
    }
}

/// One bit per 4 KiB page of a disk: set without a lock, never cleared.
#[derive(Debug)]
pub(crate) struct PageBitmap {
    words: Box<[AtomicU64]>,
    page_count: u64,
}

impl PageBitmap {
    pub(crate) fn new(page_count: u64) -> Result<Self, PagerError> {
        let word_count = usize::try_from(page_count.div_ceil(64)).map_err(|_| {
            PagerError::InvalidRequest("disk page bitmap exceeds platform usize".into())
        })?;
        Ok(Self {
            words: (0..word_count).map(|_| AtomicU64::new(0)).collect(),
            page_count,
        })
    }

    /// The number of set pages.
    pub(crate) fn count(&self) -> u64 {
        self.words
            .iter()
            .map(|w| u64::from(w.load(Ordering::Acquire).count_ones()))
            .sum()
    }

    #[inline]
    pub(crate) fn get(&self, page: u64) -> bool {
        self.words[(page / 64) as usize].load(Ordering::Acquire) & (1 << (page % 64)) != 0
    }

    /// The first page after `page`, at most `limit`, whose bit is not `set`.
    pub(crate) fn run_end(&self, page: u64, set: bool, limit: u64) -> u64 {
        let mut next = page + 1;
        while next < limit {
            let word = self.words[(next / 64) as usize].load(Ordering::Acquire);
            // The bits that are not `set`, from `next` up.
            let differ = (if set { !word } else { word }) >> (next % 64);
            if differ != 0 {
                return (next + u64::from(differ.trailing_zeros())).min(limit);
            }
            next = (next / 64 + 1) * 64;
        }
        limit
    }

    /// Whether every page of `first_page..=last_page` is set.
    pub(crate) fn all_set(&self, first_page: u64, last_page: u64) -> bool {
        self.get(first_page) && self.run_end(first_page, true, last_page + 1) > last_page
    }

    /// Set the bits of pages `first_page..=last_page`.
    #[inline]
    pub(crate) fn set(&self, first_page: u64, last_page: u64) {
        let first_word = (first_page / 64) as usize;
        let last_word = (last_page / 64) as usize;
        let first_bit = (first_page % 64) as u32;
        let last_bit = (last_page % 64) as u32;

        if first_word == last_word {
            let span = last_bit - first_bit;
            let mask = (!0u64 >> (63 - span)) << first_bit;
            let word = &self.words[first_word];
            if (word.load(Ordering::Relaxed) & mask) != mask {
                word.fetch_or(mask, Ordering::Release);
            }
            return;
        }

        let head_mask = !0u64 << first_bit;
        let head = &self.words[first_word];
        if (head.load(Ordering::Relaxed) & head_mask) != head_mask {
            head.fetch_or(head_mask, Ordering::Release);
        }

        for word in &self.words[first_word + 1..last_word] {
            if word.load(Ordering::Relaxed) != !0u64 {
                word.store(!0u64, Ordering::Release);
            }
        }

        let tail_mask = !0u64 >> (63 - last_bit);
        let tail = &self.words[last_word];
        if (tail.load(Ordering::Relaxed) & tail_mask) != tail_mask {
            tail.fetch_or(tail_mask, Ordering::Release);
        }
    }

    /// The set pages as ascending half-open `(start_page, end_page)` ranges.
    pub(crate) fn ranges(&self) -> Vec<(u64, u64)> {
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        let mut cur_start: Option<u64> = None;
        let mut cur_end: u64 = 0;

        for (word_idx, atom) in self.words.iter().enumerate() {
            let mut bits = atom.load(Ordering::Acquire);
            if bits == 0 {
                if let Some(s) = cur_start.take() {
                    ranges.push((s, cur_end));
                }
                continue;
            }
            let base_page = (word_idx as u64) * 64;
            if bits == !0u64 {
                let run_end = (base_page + 64).min(self.page_count);
                match cur_start {
                    Some(_) if cur_end == base_page => cur_end = run_end,
                    Some(s) => {
                        ranges.push((s, cur_end));
                        cur_start = Some(base_page);
                        cur_end = run_end;
                    }
                    None => {
                        cur_start = Some(base_page);
                        cur_end = run_end;
                    }
                }
                continue;
            }
            while bits != 0 {
                let tz = u64::from(bits.trailing_zeros());
                let ones = u64::from((bits >> tz).trailing_ones());
                let page_start = base_page + tz;
                let page_end = (page_start + ones).min(self.page_count);
                if page_start < page_end {
                    match cur_start {
                        Some(_) if cur_end == page_start => cur_end = page_end,
                        Some(s) => {
                            ranges.push((s, cur_end));
                            cur_start = Some(page_start);
                            cur_end = page_end;
                        }
                        None => {
                            cur_start = Some(page_start);
                            cur_end = page_end;
                        }
                    }
                }
                if tz + ones >= 64 {
                    break;
                }
                bits &= !((!0u64 >> (64 - ones)) << tz);
            }
        }
        if let Some(s) = cur_start {
            ranges.push((s, cur_end));
        }
        ranges
    }
}

/// Store the pages set in `pages`, read from `file`, as a tree sharing every other run with
/// `base_tree`.
///
/// Each newly written data blob also stores its leaf manifest sidecar when `store` supports
/// sidecars.
pub(crate) fn capture_pages<S: PagerBlobStore + ?Sized>(
    base_tree: &ExtentTree,
    pages: &PageBitmap,
    file: &File,
    store: &S,
    options: DiskTreeWriteOptions,
) -> Result<(ExtentTree, ExtentWriteStats), PagerError> {
    validate_write_options(options)?;
    let dirty_ranges = pages.ranges();
    if dirty_ranges.is_empty() {
        return Ok((
            base_tree.clone(),
            ExtentWriteStats {
                subtrees_reused: base_tree.leaf_count(),
                ..ExtentWriteStats::default()
            },
        ));
    }

    let store = DiskTreeStore(store);
    let mut writer = base_tree.delta_writer(&store, options.blob_cap)?;
    let mut buf: Vec<u8> = Vec::new();
    for (start_page, end_page) in dirty_ranges {
        let mut pos = start_page * EXTENT_PAGE_SIZE;
        let range_end = end_page * EXTENT_PAGE_SIZE;
        while pos < range_end {
            let chunk = usize::try_from((range_end - pos).min(options.window_bytes as u64))
                .expect("chunk fits in usize");
            if buf.len() < chunk {
                buf.resize(chunk, 0);
            }
            file.read_exact_at(&mut buf[..chunk], pos)?;
            writer.write_range(pos, &buf[..chunk])?;
            pos += chunk as u64;
        }
    }
    Ok(writer.finish()?)
}

/// One Vivid job's private, writable disk image.
///
/// Created as a private copy of a materialised base file (via `FICLONE` reflink where supported,
/// or a sparse copy of only the base tree's non-zero runs otherwise). Exposes the exact
/// `BlockBackend` surface (`len`, `is_empty`, `read_at`, `write_at`, `flush`), records written
/// 4 KiB pages in a lock-free atomic bitmap on the write path, and produces an incremental delta
/// [`ExtentTree`] sharing every unwritten run with its base via [`Self::capture`].
///
/// The private disk file at `path` is unlinked on [`Drop`] unless [`Self::keep`] has been called.
#[derive(Debug)]
pub struct JobDisk {
    file: File,
    len: u64,
    path: PathBuf,
    keep_on_drop: AtomicBool,
    base_tree: ExtentTree,
    dirty: PageBitmap,
    reflinked: bool,
}

impl JobDisk {
    /// Create a private writable job disk at `path` copied from `base_file` (whose contents match
    /// `base_tree`).
    ///
    /// - Refuses a `base_file` whose byte length differs from `base_tree.total_size()`, a
    ///   non-4 KiB-aligned disk length, or any [`ExtentSource::Peer`] run in `base_tree`.
    /// - Fails if `path` already exists (`create_new`), and removes any partial file on error.
    /// - Reflinks the file via Linux `FICLONE` when the filesystem supports it; otherwise creates
    ///   a sparse file of `base_tree.total_size()` bytes and copies only `base_tree`'s non-zero
    ///   runs (using `copy_file_range` on Linux with bounded `pread`/`pwrite` fallback).
    pub fn create(
        base_file: &File,
        base_tree: ExtentTree,
        path: impl Into<PathBuf>,
    ) -> Result<Self, PagerError> {
        let total_size = base_tree.total_size();
        validate_disk_len(total_size, "base disk")?;
        let base_len = base_file.metadata()?.len();
        if base_len != total_size {
            return Err(PagerError::InvalidRequest(format!(
                "base file length {base_len} does not match base_tree total_size {total_size}"
            )));
        }
        let runs = base_tree.all_runs();
        validate_no_peer_runs(&runs)?;

        let path = path.into();
        let dst_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)?;
        let mut guard = TempFileGuard::new(path.clone());

        let reflinked = if try_reflink_whole_file(base_file, &dst_file)? {
            true
        } else {
            dst_file.set_len(total_size)?;
            let mut use_cfr = true;
            let mut fallback_buf = Vec::new();
            for run in &runs {
                if matches!(run.source, ExtentSource::Blob { .. }) {
                    copy_file_slice(
                        base_file,
                        run.guest_offset,
                        &dst_file,
                        run.guest_offset,
                        run.len,
                        &mut use_cfr,
                        &mut fallback_buf,
                    )?;
                }
            }
            false
        };

        let dirty = PageBitmap::new(total_size / EXTENT_PAGE_SIZE)?;

        guard.disarm();
        Ok(Self {
            file: dst_file,
            len: total_size,
            path,
            keep_on_drop: AtomicBool::new(false),
            base_tree,
            dirty,
            reflinked,
        })
    }

    /// Return the logical disk length in bytes.
    #[inline]
    pub const fn len(&self) -> u64 {
        self.len
    }

    /// Return `true` if the disk has zero length.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Return the local filesystem path of this job's private disk file.
    #[inline]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Borrow the base [`ExtentTree`] this disk was created from.
    #[inline]
    pub fn base_tree(&self) -> &ExtentTree {
        &self.base_tree
    }

    /// Return `true` if [`Self::create`] cloned the base file with a filesystem reflink (`FICLONE`).
    #[inline]
    pub const fn was_reflinked(&self) -> bool {
        self.reflinked
    }

    /// Return the number of distinct 4 KiB pages written since creation.
    pub fn dirty_page_count(&self) -> u64 {
        self.dirty.count()
    }

    /// Prevent [`Drop`] from unlinking the private disk file at [`Self::path`].
    pub fn keep(&self) {
        self.keep_on_drop.store(true, Ordering::Release);
    }

    #[inline]
    fn check_bounds(&self, offset: u64, buf_len: usize) -> io::Result<u64> {
        let len = u64::try_from(buf_len)
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "buffer length overflows u64"))?;
        let end = offset.checked_add(len).ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidInput,
                format!("disk offset {offset} + len {len} overflows u64"),
            )
        })?;
        if end > self.len {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "disk range [{offset}..{end}) exceeds disk length {}",
                    self.len
                ),
            ));
        }
        Ok(end)
    }

    /// Read `buf.len()` bytes starting at byte `offset` (`BlockBackend::read_at` contract).
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let _end = self.check_bounds(offset, buf.len())?;
        if buf.is_empty() {
            return Ok(());
        }
        self.file.read_exact_at(buf, offset)
    }

    /// Write all of `buf` starting at byte `offset` (`BlockBackend::write_at` contract), marking
    /// every touched 4 KiB page dirty in the lock-free bitmap.
    ///
    /// Out-of-range writes fail before touching the file or dirty bitmap.
    pub fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        let end = self.check_bounds(offset, buf.len())?;
        if buf.is_empty() {
            return Ok(());
        }
        let first_page = offset / EXTENT_PAGE_SIZE;
        let last_page = (end - 1) / EXTENT_PAGE_SIZE;
        let res = self.file.write_all_at(buf, offset);
        // Mark touched pages even on a partial I/O failure so a subsequent capture cannot miss
        // bytes that already landed on disk; bounds errors returned above leave the bitmap clean.
        self.dirty.set(first_page, last_page);
        res
    }

    /// Flush prior writes to durable storage via `sync_data` (`BlockBackend::flush` contract).
    pub fn flush(&self) -> io::Result<()> {
        self.file.sync_data()
    }

    /// Capture the current disk contents into `store` as an [`ExtentTree`] sharing every unwritten
    /// run with the base tree, using default [`DiskTreeWriteOptions`].
    ///
    /// Does not clear the dirty bitmap: calling `capture` again with no intervening writes produces
    /// the same tree relative to the base. Pages overwritten with all zeros become zero runs and
    /// store no data blobs. Each newly written data blob also stores its leaf manifest sidecar
    /// when `store` supports sidecars.
    pub fn capture<S: PagerBlobStore + ?Sized>(
        &self,
        store: &S,
    ) -> Result<(ExtentTree, ExtentWriteStats), PagerError> {
        self.capture_with_options(store, DiskTreeWriteOptions::default())
    }

    /// Capture the current disk contents into `store` with explicit [`DiskTreeWriteOptions`].
    ///
    /// Each newly written data blob also stores its leaf manifest sidecar when `store` supports
    /// sidecars.
    pub fn capture_with_options<S: PagerBlobStore + ?Sized>(
        &self,
        store: &S,
        options: DiskTreeWriteOptions,
    ) -> Result<(ExtentTree, ExtentWriteStats), PagerError> {
        capture_pages(&self.base_tree, &self.dirty, &self.file, store, options)
    }
}

impl Drop for JobDisk {
    fn drop(&mut self) {
        if !self.keep_on_drop.load(Ordering::Acquire) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    use rvisor_blob::{ExtentTreeNode, LocalDirStore};
    use rvisor_protocol::{JobId, PlacementEpoch};

    use crate::client::ResolvedRange;

    struct UnitTempDir {
        path: PathBuf,
    }

    impl UnitTempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rvisor-job-disk-unit-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create unit temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for UnitTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    struct LocalDirSource<'a>(&'a LocalDirStore);

    impl BlobRangeSource for LocalDirSource<'_> {
        fn query_present(
            &mut self,
            blob_id: BlobId,
            offset: u64,
            len: u64,
        ) -> Result<Option<ResolvedRange>, PagerError> {
            let _ = (offset, len);
            let path = self.0.blob_path(&blob_id)?;
            match File::open(&path) {
                Ok(file) => {
                    let total_len = file.metadata()?.len();
                    Ok(Some(ResolvedRange {
                        file,
                        present_offset: 0,
                        present_len: total_len,
                        total_len,
                    }))
                }
                Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
                Err(err) => Err(PagerError::Io(err)),
            }
        }

        fn resolve_range(
            &mut self,
            blob_id: BlobId,
            _offset: u64,
            _len: u64,
        ) -> Result<ResolvedRange, PagerError> {
            let path = self.0.blob_path(&blob_id)?;
            let file = File::open(&path)?;
            let total_len = file.metadata()?.len();
            Ok(ResolvedRange {
                file,
                present_offset: 0,
                present_len: total_len,
                total_len,
            })
        }
    }

    #[test]
    fn job_disk_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<JobDisk>();
    }

    #[test]
    fn dirty_bitmap_handles_word_boundaries_and_multiword_runs() {
        let tmp = UnitTempDir::new("bitmap");
        let store = LocalDirStore::open(tmp.path().join("store")).unwrap();
        let pages: u64 = 200; // spans 4 u64 words (0..64, 64..128, 128..192, 192..200)
        let total = pages * EXTENT_PAGE_SIZE;
        let base_path = tmp.path().join("base.img");
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&base_path)
            .unwrap();
        f.set_len(total).unwrap();
        let (tree, _) = write_disk_tree(&store, &f, DiskTreeWriteOptions::default()).unwrap();

        let disk = JobDisk::create(&f, tree, tmp.path().join("job.img")).unwrap();
        assert_eq!(disk.dirty_page_count(), 0);
        assert!(disk.dirty.ranges().is_empty());

        // Single byte in page 0 and single byte straddling page 63 -> 64.
        disk.write_at(10, &[1]).unwrap();
        disk.write_at(63 * EXTENT_PAGE_SIZE + 4095, &[2, 3])
            .unwrap();
        // Multi-word contiguous write covering pages 70..=195.
        let big = vec![0x7au8; (126 * EXTENT_PAGE_SIZE) as usize];
        disk.write_at(70 * EXTENT_PAGE_SIZE, &big).unwrap();
        // Last byte of the disk (page 199).
        disk.write_at(total - 1, &[0xff]).unwrap();
        // Duplicate write to page 0 is idempotent.
        disk.write_at(20, &[9]).unwrap();

        assert_eq!(
            disk.dirty.ranges(),
            vec![(0, 1), (63, 65), (70, 196), (199, 200)]
        );
        assert_eq!(disk.dirty_page_count(), 1 + 2 + 126 + 1);
    }

    #[test]
    fn rejects_peer_runs_mismatched_base_len_and_root_id_mismatch() {
        let tmp = UnitTempDir::new("validation");
        let store = LocalDirStore::open(tmp.path().join("store")).unwrap();
        let mut src = LocalDirSource(&store);

        // Build a tree with a Peer run.
        let peer_leaf = ExtentTreeNode::Leaf {
            bucket_index: 0,
            runs: vec![ExtentRun {
                guest_offset: 0,
                len: EXTENT_PAGE_SIZE,
                source: ExtentSource::Peer {
                    worker_id: 1,
                    job_id: JobId::new(1, 1),
                    placement_epoch: PlacementEpoch(1),
                    src_offset: 0,
                },
            }],
        };
        let (peer_root, _) = store.put_index(&peer_leaf.to_envelope().unwrap()).unwrap();
        let peer_tree = ExtentTree::load(&store, peer_root, EXTENT_PAGE_SIZE).unwrap();

        let mat_dst = tmp.path().join("peer.img");
        assert!(matches!(
            materialize(&peer_tree, &mut src, &mat_dst),
            Err(PagerError::InvalidRequest(ref msg)) if msg.contains("Peer")
        ));
        assert!(!mat_dst.exists());

        // Mismatched base_file length vs base_tree.
        let base_path = tmp.path().join("base.img");
        let base_f = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&base_path)
            .unwrap();
        base_f.set_len(2 * EXTENT_PAGE_SIZE).unwrap();
        let (tree, _) = write_disk_tree(&store, &base_f, DiskTreeWriteOptions::default()).unwrap();

        let wrong_path = tmp.path().join("wrong.img");
        let wrong_f = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&wrong_path)
            .unwrap();
        wrong_f.set_len(EXTENT_PAGE_SIZE).unwrap();

        let job_path = tmp.path().join("job.img");
        assert!(matches!(
            JobDisk::create(&wrong_f, tree.clone(), &job_path),
            Err(PagerError::InvalidRequest(_))
        ));
        assert!(!job_path.exists());

        // BaseDiskCache::ensure refuses mismatched root_id.
        let cache = BaseDiskCache::new(tmp.path().join("cache"));
        assert!(matches!(
            cache.ensure(peer_root, &tree, &mut src),
            Err(PagerError::InvalidRequest(_))
        ));
    }

    #[test]
    fn concurrent_write_during_capture_is_safe() {
        let tmp = UnitTempDir::new("concurrent-capture");
        let store = Arc::new(LocalDirStore::open(tmp.path().join("store")).unwrap());
        let total = 256 * 1024u64;
        let base_path = tmp.path().join("base.img");
        let base_f = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&base_path)
            .unwrap();
        base_f.set_len(total).unwrap();
        let (tree, _) =
            write_disk_tree(store.as_ref(), &base_f, DiskTreeWriteOptions::default()).unwrap();
        let disk = Arc::new(JobDisk::create(&base_f, tree, tmp.path().join("job.img")).unwrap());

        let writer_disk = Arc::clone(&disk);
        let writer = thread::spawn(move || {
            let page = [0x5au8; 4096];
            for iter in 0..200u64 {
                let off = ((iter * 7) % 64) * 4096;
                writer_disk.write_at(off, &page).unwrap();
            }
        });

        for _ in 0..10 {
            let (captured, _) = disk.capture(store.as_ref()).unwrap();
            assert_eq!(captured.total_size(), total);
            let bytes = captured
                .read_bytes(store.as_ref(), 0, total as usize)
                .unwrap();
            assert_eq!(bytes.len(), total as usize);
        }
        writer.join().expect("writer thread panicked");
    }

    #[test]
    fn materialize_skips_leftover_tmp_file_without_removing_or_reusing_it() {
        let tmp = UnitTempDir::new("leftover-tmp");
        let store = LocalDirStore::open(tmp.path().join("store")).unwrap();
        let src_path = tmp.path().join("src.img");
        let src_f = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&src_path)
            .unwrap();
        let expected = vec![0x3cu8; 16 * 1024];
        src_f.write_all_at(&expected, 0).unwrap();
        let (tree, _) = write_disk_tree(&store, &src_f, DiskTreeWriteOptions::default()).unwrap();

        let out_dir = tmp.path().join("out");
        fs::create_dir_all(&out_dir).unwrap();
        let dst_path = out_dir.join("base.img");

        // Pre-create the exact first staging filename `materialize` would pick.
        let next_seq = TMP_SEQ.load(Ordering::Relaxed);
        let leftover_path =
            out_dir.join(format!(".base.img.tmp.{}.{next_seq}", std::process::id()));
        let sentinel = b"leftover-staging-file-must-survive";
        fs::write(&leftover_path, sentinel).unwrap();

        let mut src = LocalDirSource(&store);
        materialize(&tree, &mut src, &dst_path)
            .expect("materialize must retry past an existing temporary file");

        let mut got = vec![0u8; expected.len()];
        File::open(&dst_path)
            .unwrap()
            .read_exact_at(&mut got, 0)
            .unwrap();
        assert_eq!(got, expected);

        assert!(
            leftover_path.exists(),
            "materialize must not remove a pre-existing leftover temporary file"
        );
        assert_eq!(
            fs::read(&leftover_path).unwrap(),
            sentinel,
            "materialize must not reuse or modify a pre-existing leftover temporary file"
        );
    }

    #[test]
    fn capture_with_options_validates_blob_cap_before_clean_fast_path() {
        let tmp = UnitTempDir::new("clean-opts");
        let store = LocalDirStore::open(tmp.path().join("store")).unwrap();
        let base_path = tmp.path().join("base.img");
        let base_f = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&base_path)
            .unwrap();
        base_f.set_len(16 * 1024).unwrap();
        let (tree, _) = write_disk_tree(&store, &base_f, DiskTreeWriteOptions::default()).unwrap();

        let disk = JobDisk::create(&base_f, tree.clone(), tmp.path().join("job.img")).unwrap();
        assert_eq!(disk.dirty_page_count(), 0);

        for bad_cap in [1usize, 512, 4095, 4097] {
            let err = disk
                .capture_with_options(
                    &store,
                    DiskTreeWriteOptions {
                        blob_cap: bad_cap,
                        window_bytes: EXTENT_PAGE_SIZE as usize,
                    },
                )
                .expect_err("invalid blob_cap must fail even when no pages are dirty");
            assert!(
                matches!(err, PagerError::InvalidRequest(_)),
                "unexpected error for bad_cap {bad_cap}: {err}"
            );
        }

        // blob_cap == 0 selects DEFAULT_BLOB_CAP and succeeds on the clean fast path.
        let (cap, stats) = disk
            .capture_with_options(
                &store,
                DiskTreeWriteOptions {
                    blob_cap: 0,
                    window_bytes: EXTENT_PAGE_SIZE as usize,
                },
            )
            .expect("blob_cap == 0 must succeed");
        assert_eq!(cap.root_blob(), tree.root_blob());
        assert_eq!(stats.total_bytes_written(), 0);
    }
}
