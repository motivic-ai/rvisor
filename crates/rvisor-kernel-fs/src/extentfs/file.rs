use super::host::FileContentHost;
use super::image::{ExtentImageSource, ImageBlobId, ImageExtentDesc};
use super::{
    DEFAULT_MAX_COPYUP_EXTENT_SIZE, DEFAULT_READAHEAD_PAGES, OVERLAY_INO_BASE, PAGE_SIZE_U64,
};
use crate::abi::{Dirent, OpenFlags, PollEvents, SeekFrom, Stat};
use crate::fs::FsBudget;
use crate::ops::{FileOpContext, FileOps};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::host;
use rvisor_kernel_core::kind::FileContent;
use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_mm::{FileBacking, MmError, PageInExtent, PageInOutcome};
use rvisor_kernel_table::{Handle, TableConfig, held_lock_count};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, RwLock};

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

/// [`ExtentOverlayChanges`] paired with minimal parent-chain maps needed to reconstruct
/// canonical `/` paths for every changed directory and inode in `O(dirty_inodes * path_depth)`
/// without scanning untouched base directories.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExtentOverlayPaths {
    pub changes: ExtentOverlayChanges,
    /// Ancestor directory parent links (`dir_ino -> (parent_ino, name)`) covering ONLY
    /// the ancestor chains of dirty directories and dirty base inodes.
    pub dir_parents: BTreeMap<u64, (u64, Vec<u8>)>,
    /// Parent links (`base_ino -> sorted [(parent_ino, name)]`) for ONLY dirty base inodes
    /// present in `changes.inodes`.
    pub base_parents: BTreeMap<u64, Vec<(u64, Vec<u8>)>>,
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

pub(super) struct ExtentFsCounters {
    pub(super) metadata_copyups: AtomicU64,
    data_extents_copied_up: AtomicU64,
    data_bytes_copied_up: AtomicU64,
    base_bytes_read: AtomicU64,
    pub(super) whiteouts_created: AtomicU64,
}

impl ExtentFsCounters {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            metadata_copyups: AtomicU64::new(0),
            data_extents_copied_up: AtomicU64::new(0),
            data_bytes_copied_up: AtomicU64::new(0),
            base_bytes_read: AtomicU64::new(0),
            whiteouts_created: AtomicU64::new(0),
        })
    }

    pub(super) fn snapshot(&self) -> ExtentFsStats {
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
pub(super) struct CopyUpUnit {
    unit_id: u64,
    file_offset: u64,
    len: u64,
    blob_id: ImageBlobId,
    blob_offset: u64,
}

/// Defensively validate, filter zero-length entries, sort by `file_offset`, and verify
/// non-overlap / non-overflow on extents returned by an [`ExtentImageSource`].
pub(super) fn validate_and_sort_extents(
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
pub(super) fn validate_base_ino(ino: u64) -> Result<u64, Errno> {
    if ino == 0 || ino >= OVERLAY_INO_BASE {
        return Err(Errno::EIO);
    }
    Ok(ino)
}

pub(super) fn normalize_copyup_units(
    extents: &[ImageExtentDesc],
    max_unit_size: u64,
) -> Arc<[CopyUpUnit]> {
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
pub(super) struct ExtentFileBacking {
    pub(super) image: Arc<dyn ExtentImageSource>,
    pub(super) counters: Arc<ExtentFsCounters>,
    pub(super) base_size: u64,
    pub(super) base_extents: Arc<[ImageExtentDesc]>,
    pub(super) readahead_pages: u32,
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

pub(super) struct ExtentFileWriteState {
    pub(super) copied_up_units: BTreeSet<u64>,
    pub(super) base_valid_bytes: u64,
    /// Page runs below `base_valid_bytes` seen writable by [`ExtentFileHandle::changed_data`],
    /// kept so a later write-protect (snapshot capture) does not hide them.
    pub(super) seen_writable: Vec<(u64, u64)>,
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

pub(super) struct ExtentFileHandle {
    pub(super) is_base_file: bool,
    pub(super) fc: Handle<FileContent>,
    pub(super) content_host: Arc<dyn FileContentHost>,
    pub(super) image: Arc<dyn ExtentImageSource>,
    pub(super) counters: Arc<ExtentFsCounters>,
    pub(super) units: Arc<[CopyUpUnit]>,
    /// Wait-free dirty flag (never locks `write_state` under `overlay` lock).
    pub(super) dirty: AtomicBool,
    pub(super) write_state: Mutex<ExtentFileWriteState>,
}

impl ExtentFileHandle {
    #[inline]
    pub(super) fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Acquire) || self.content_host.has_dirty_pages(self.fc)
    }

    pub(super) fn read_at(&self, offset: u64, dst: &mut [u8]) -> Result<usize, Errno> {
        if self.is_base_file && self.image.direct_reads() && !self.is_dirty() {
            let n = self.read_base(offset, dst)?;
            if !self.is_dirty() {
                return Ok(n);
            }
        }
        self.content_host.read_file(self.fc, offset, dst)
    }

    /// [`Self::read_at`] of a file still equal to its base image, straight from the image.
    pub(super) fn read_base(&self, offset: u64, dst: &mut [u8]) -> Result<usize, Errno> {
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
    pub(super) fn changed_data(&self) -> Result<ExtentDataChange, Errno> {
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

    pub(super) fn file_size(&self) -> Result<u64, Errno> {
        self.content_host.file_size(self.fc)
    }

    /// Perform extent-level copy-up for any untouched base [`CopyUpUnit`]s overlapping
    /// `[offset, offset + src.len())`, then apply the write into `self.fc` (synchronously
    /// invalidating any `MAP_SHARED` mappers when replacing a read-only extent).
    pub(super) fn write_at(&self, offset: u64, src: &[u8]) -> Result<(usize, u64), Errno> {
        if src.is_empty() {
            return Ok((0, self.file_size()?));
        }
        let mut st = self.write_state.lock().unwrap();
        self.write_at_locked(&mut st, offset, src)
    }

    pub(super) fn write_at_locked(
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

    pub(super) fn write_append(&self, src: &[u8]) -> Result<(u64, usize, u64), Errno> {
        let mut st = self.write_state.lock().unwrap();
        let append_off = self.content_host.file_size(self.fc)?;
        let (n, new_size) = self.write_at_locked(&mut st, append_off, src)?;
        Ok((append_off, n, new_size))
    }

    pub(super) fn truncate(&self, new_len: u64) -> Result<(), Errno> {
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

    pub(super) fn register(&self, handle: Arc<ExtentFileHandle>) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.files.write().unwrap().insert(id, handle);
        id
    }

    pub(super) fn unregister(&self, backend_id: u64) -> Option<Arc<ExtentFileHandle>> {
        if backend_id == 0 {
            return None;
        }
        self.files.write().unwrap().remove(&backend_id)
    }

    pub(super) fn get(&self, backend_id: u64) -> Option<Arc<ExtentFileHandle>> {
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
