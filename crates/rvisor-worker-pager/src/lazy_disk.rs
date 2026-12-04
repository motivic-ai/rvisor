//! A Vivid job disk whose base is fetched on first touch.
//!
//! [`JobDisk`](crate::JobDisk) gives every job a private copy of the whole materialised base.
//! [`LazyJobDisk`] is the same surface (`len`, `read_at`, `write_at`, `flush`, `capture`) with
//! nothing copied when the job starts: the job owns a sparse **upper** file and a bitmap of the
//! 4 KiB pages it has written. A written page is read from the upper; any other page is read from
//! the image's disk tree through a [`BlobRangeSource`], so the base is shared by every job on the
//! worker through the pager cache and only the blobs a job touches are fetched.
//!
//! The first write to a page that covers only part of it copies that one page from the base. A
//! write that covers whole pages copies nothing.
//!
//! # Not Implemented Yet
//!
//! - **One resolve at a time.** A page of a blob the disk holds no descriptor for is resolved
//!   under one lock, so cold reads of different blobs queue behind each other.
//! - **The descriptor cache is emptied when full**, not aged: past [`SPAN_CACHE_BLOBS`] blobs
//!   every held descriptor is dropped and resolved again on its next use.

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use rvisor_blob::{
    BlobId, EXTENT_PAGE_SIZE, ExtentRun, ExtentSource, ExtentTree, ExtentWriteStats,
};

use crate::cache::PagerBlobStore;
use crate::error::PagerError;
use crate::job_disk::{
    DiskTreeWriteOptions, PageBitmap, capture_pages, validate_disk_len, validate_no_peer_runs,
};
use crate::ram_restore::BlobRangeSource;

const PAGE: u64 = EXTENT_PAGE_SIZE;

/// First writes are serialised per this many pages (2 MiB) of disk.
const STRIPE_PAGES: u64 = 512;
const STRIPES: u64 = 64;

/// The most blobs a [`LazyJobDisk`] keeps an open descriptor for.
pub const SPAN_CACHE_BLOBS: usize = 256;

/// What a [`LazyJobDisk`] has done since it was created.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct LazyDiskStats {
    /// Calls to [`BlobRangeSource::resolve_range`].
    pub base_resolves: u64,
    /// Bytes read from the base's blobs, by reads and by copied pages.
    pub base_bytes_read: u64,
    /// Bytes of the disk's blob-backed pages read from the base at least once.
    pub base_bytes_touched: u64,
    /// Bytes read from the upper.
    pub upper_bytes_read: u64,
    /// Bytes written.
    pub bytes_written: u64,
    /// Pages copied from the base because their first write covered only part of them.
    pub pages_copied_up: u64,
}

#[derive(Default)]
struct Counters {
    base_resolves: AtomicU64,
    base_bytes_read: AtomicU64,
    upper_bytes_read: AtomicU64,
    bytes_written: AtomicU64,
    pages_copied_up: AtomicU64,
}

/// One blob's cache file and the parts of it known to be present.
struct Span {
    file: File,
    /// The file's device and inode: ranges are kept only while resolves return this file.
    identity: (u64, u64),
    /// Ascending, and neither overlapping nor touching.
    present: Vec<(u64, u64)>,
}

impl Span {
    fn covers(&self, offset: u64, len: u64) -> bool {
        self.present
            .iter()
            .any(|&(start, end)| start <= offset && offset + len <= end)
    }
}

/// One Vivid job's disk: a private upper over a base tree read through `S`.
///
/// The upper file at `path` is unlinked on [`Drop`] unless [`Self::keep`] has been called.
pub struct LazyJobDisk<S> {
    upper: File,
    len: u64,
    path: PathBuf,
    keep_on_drop: AtomicBool,
    base_tree: ExtentTree,
    /// The base's runs in ascending order; what lies between them is zeros.
    runs: Vec<ExtentRun>,
    written: PageBitmap,
    touched: PageBitmap,
    first_writes: Box<[Mutex<()>]>,
    source: Mutex<S>,
    spans: RwLock<HashMap<BlobId, Arc<Span>>>,
    counters: Counters,
}

impl<S> fmt::Debug for LazyJobDisk<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LazyJobDisk")
            .field("path", &self.path)
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

impl<S: BlobRangeSource> LazyJobDisk<S> {
    /// Create a job disk over `base_tree` with an empty upper at `path`.
    ///
    /// Refuses a disk length that is not a multiple of 4 KiB and any [`ExtentSource::Peer`] run,
    /// and fails if `path` already exists. Nothing is read from `source` until the first read.
    pub fn create(
        base_tree: ExtentTree,
        source: S,
        path: impl Into<PathBuf>,
    ) -> Result<Self, PagerError> {
        let len = base_tree.total_size();
        validate_disk_len(len, "base disk")?;
        let runs = base_tree.all_runs();
        validate_no_peer_runs(&runs)?;
        let written = PageBitmap::new(len / PAGE)?;
        let touched = PageBitmap::new(len / PAGE)?;

        let path = path.into();
        let upper = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)?;
        if let Err(err) = upper.set_len(len) {
            let _ = fs::remove_file(&path);
            return Err(PagerError::Io(err));
        }
        Ok(Self {
            upper,
            len,
            path,
            keep_on_drop: AtomicBool::new(false),
            base_tree,
            runs,
            written,
            touched,
            first_writes: (0..STRIPES).map(|_| Mutex::new(())).collect(),
            source: Mutex::new(source),
            spans: RwLock::new(HashMap::new()),
            counters: Counters::default(),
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

    /// Return the local filesystem path of this job's upper file.
    #[inline]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Borrow the base [`ExtentTree`] this disk reads unwritten pages from.
    #[inline]
    pub fn base_tree(&self) -> &ExtentTree {
        &self.base_tree
    }

    /// Return the number of distinct 4 KiB pages written since creation.
    pub fn dirty_page_count(&self) -> u64 {
        self.written.count()
    }

    /// Prevent [`Drop`] from unlinking the upper file at [`Self::path`].
    pub fn keep(&self) {
        self.keep_on_drop.store(true, Ordering::Release);
    }

    /// What the disk has done so far.
    pub fn stats(&self) -> LazyDiskStats {
        let c = &self.counters;
        LazyDiskStats {
            base_resolves: c.base_resolves.load(Ordering::Relaxed),
            base_bytes_read: c.base_bytes_read.load(Ordering::Relaxed),
            base_bytes_touched: self.touched.count() * PAGE,
            upper_bytes_read: c.upper_bytes_read.load(Ordering::Relaxed),
            bytes_written: c.bytes_written.load(Ordering::Relaxed),
            pages_copied_up: c.pages_copied_up.load(Ordering::Relaxed),
        }
    }

    fn check_bounds(&self, offset: u64, buf_len: usize) -> io::Result<u64> {
        match offset.checked_add(buf_len as u64) {
            Some(end) if end <= self.len => Ok(end),
            _ => Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "disk range of {buf_len} bytes at {offset} exceeds disk length {}",
                    self.len
                ),
            )),
        }
    }

    /// A descriptor for `blob_id` whose present part covers `[offset, offset + len)`.
    fn span(&self, blob_id: BlobId, offset: u64, len: u64) -> io::Result<Arc<Span>> {
        let held = || {
            let spans = self.spans.read().unwrap_or_else(|e| e.into_inner());
            spans
                .get(&blob_id)
                .filter(|span| span.covers(offset, len))
                .cloned()
        };
        if let Some(span) = held() {
            return Ok(span);
        }
        let mut source = self.source.lock().unwrap_or_else(|e| e.into_inner());
        // Another reader may have resolved it while this one waited for the source.
        if let Some(span) = held() {
            return Ok(span);
        }
        let resolved = source
            .resolve_range(blob_id, offset, len)
            .map_err(io::Error::other)?;
        self.counters.base_resolves.fetch_add(1, Ordering::Relaxed);
        let (start, end) = (
            resolved.present_offset,
            resolved.present_offset.saturating_add(resolved.present_len),
        );
        if start > offset || offset + len > end {
            return Err(io::Error::other(format!(
                "resolve_range returned [{start}..{end}) for [{offset}..{})",
                offset + len
            )));
        }
        let meta = resolved.file.metadata()?;
        let identity = (meta.dev(), meta.ino());

        let mut spans = self.spans.write().unwrap_or_else(|e| e.into_inner());
        // What earlier resolves found present in the same file still is.
        let mut ranges = match spans.get(&blob_id) {
            Some(held) if held.identity == identity => held.present.clone(),
            _ => Vec::new(),
        };
        ranges.push((start, end));
        ranges.sort_unstable();
        let mut present: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
        for (start, end) in ranges {
            match present.last_mut() {
                Some(last) if start <= last.1 => last.1 = last.1.max(end),
                _ => present.push((start, end)),
            }
        }
        let span = Arc::new(Span {
            file: resolved.file,
            identity,
            present,
        });
        if spans.len() >= SPAN_CACHE_BLOBS && !spans.contains_key(&blob_id) {
            spans.clear();
        }
        spans.insert(blob_id, Arc::clone(&span));
        Ok(span)
    }

    /// Read `dst` from the base at disk offset `pos`.
    fn read_base(&self, pos: u64, dst: &mut [u8]) -> io::Result<()> {
        let end = pos + dst.len() as u64;
        dst.fill(0);
        let first = self.runs.partition_point(|run| run.end() <= pos);
        for run in &self.runs[first..] {
            if run.guest_offset >= end {
                break;
            }
            let ExtentSource::Blob {
                blob_id,
                blob_offset,
            } = run.source
            else {
                continue;
            };
            let (from, to) = (pos.max(run.guest_offset), end.min(run.end()));
            let piece = &mut dst[(from - pos) as usize..(to - pos) as usize];
            let at = u64::from(blob_offset) + (from - run.guest_offset);
            self.span(blob_id, at, to - from)?
                .file
                .read_exact_at(piece, at)?;
            self.counters
                .base_bytes_read
                .fetch_add(to - from, Ordering::Relaxed);
            self.touched.set(from / PAGE, (to - 1) / PAGE);
        }
        Ok(())
    }

    /// Read `buf.len()` bytes starting at byte `offset` (`BlockBackend::read_at` contract).
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let end = self.check_bounds(offset, buf.len())?;
        let end_page = end.div_ceil(PAGE);
        let mut pos = offset;
        while pos < end {
            let page = pos / PAGE;
            let written = self.written.get(page);
            let piece_end = end.min(self.written.run_end(page, written, end_page) * PAGE);
            let dst = &mut buf[(pos - offset) as usize..(piece_end - offset) as usize];
            if written {
                self.upper.read_exact_at(dst, pos)?;
                self.counters
                    .upper_bytes_read
                    .fetch_add(piece_end - pos, Ordering::Relaxed);
            } else {
                self.read_base(pos, dst)?;
            }
            pos = piece_end;
        }
        Ok(())
    }

    /// The locks of the stripes that hold pages `first..=last`, taken in ascending order.
    fn lock_first_writes(&self, first: u64, last: u64) -> Vec<MutexGuard<'_, ()>> {
        let (lo, hi) = (first / STRIPE_PAGES, last / STRIPE_PAGES);
        let mut stripes: Vec<u64> = if hi - lo >= STRIPES {
            (0..STRIPES).collect()
        } else {
            (lo..=hi).map(|stripe| stripe % STRIPES).collect()
        };
        stripes.sort_unstable();
        stripes
            .into_iter()
            .map(|i| {
                self.first_writes[i as usize]
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
            })
            .collect()
    }

    fn copy_up(&self, page: u64) -> io::Result<()> {
        let mut bytes = [0u8; PAGE as usize];
        self.read_base(page * PAGE, &mut bytes)?;
        self.upper.write_all_at(&bytes, page * PAGE)?;
        self.counters
            .pages_copied_up
            .fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Write all of `buf` starting at byte `offset` (`BlockBackend::write_at` contract).
    ///
    /// A page is marked written only once its bytes are in the upper, so a failed write leaves
    /// the pages it was the first to touch reading from the base.
    pub fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        let end = self.check_bounds(offset, buf.len())?;
        if buf.is_empty() {
            return Ok(());
        }
        let (first, last) = (offset / PAGE, (end - 1) / PAGE);
        if self.written.all_set(first, last) {
            self.upper.write_all_at(buf, offset)?;
        } else {
            // A first write is alone in its stripes until its pages are marked: a page copied
            // from the base cannot land on top of another first write to the same page.
            let _alone = self.lock_first_writes(first, last);
            let head_partial = !offset.is_multiple_of(PAGE) || end < (first + 1) * PAGE;
            let tail_partial = last != first && !end.is_multiple_of(PAGE);
            if head_partial && !self.written.get(first) {
                self.copy_up(first)?;
            }
            if tail_partial && !self.written.get(last) {
                self.copy_up(last)?;
            }
            self.upper.write_all_at(buf, offset)?;
            self.written.set(first, last);
        }
        self.counters
            .bytes_written
            .fetch_add(buf.len() as u64, Ordering::Relaxed);
        Ok(())
    }

    /// Flush prior writes to durable storage via `sync_data` (`BlockBackend::flush` contract).
    pub fn flush(&self) -> io::Result<()> {
        self.upper.sync_data()
    }

    /// Capture the current disk contents into `store` as an [`ExtentTree`] sharing every unwritten
    /// run with the base tree, using default [`DiskTreeWriteOptions`].
    ///
    /// Only written pages are read, and only from the upper. Each newly written data blob also
    /// stores its leaf manifest sidecar when `store` supports sidecars.
    pub fn capture<B: PagerBlobStore + ?Sized>(
        &self,
        store: &B,
    ) -> Result<(ExtentTree, ExtentWriteStats), PagerError> {
        self.capture_with_options(store, DiskTreeWriteOptions::default())
    }

    /// Capture the current disk contents into `store` with explicit [`DiskTreeWriteOptions`].
    ///
    /// Each newly written data blob also stores its leaf manifest sidecar when `store` supports
    /// sidecars.
    pub fn capture_with_options<B: PagerBlobStore + ?Sized>(
        &self,
        store: &B,
        options: DiskTreeWriteOptions,
    ) -> Result<(ExtentTree, ExtentWriteStats), PagerError> {
        capture_pages(&self.base_tree, &self.written, &self.upper, store, options)
    }
}

impl<S> Drop for LazyJobDisk<S> {
    fn drop(&mut self) {
        if !self.keep_on_drop.load(Ordering::Acquire) {
            let _ = fs::remove_file(&self.path);
        }
    }
}
