//! Per-inode extent cache, 4 KiB-aligned local dirty overlay, and version tracking.
//!
//! All data writes under an active lease buffer locally in 4 KiB-aligned dirty pages
//! carrying each extent's `base_version`. Reads consult the dirty overlay first, then
//! cached clean extents, then the pluggable [`crate::BlobReader`] (zero-filling sparse holes).

use std::collections::{BTreeMap, HashMap};

use rvisor_protocol::WireError;

use crate::locks::LocalLockTable;
use crate::proto::{
    BlobSlice, EXTENT_ALIGN, Extent, ExtentBacking, ExtentVersion, ExternalExtentRef, InodeAttr,
    InodeId, LeaseEpoch, LeaseMode, OpenFlags, OpenHandle,
};

/// Extent page size in bytes (`4096`).
pub const PAGE_SIZE: usize = EXTENT_ALIGN as usize;

/// Maximum payload bytes packed into a single `BlobUploader::upload_extent_data` call,
/// matching `rvisor-worker-pager`'s default `max_upload_bytes` (`rvisor_blob::DEFAULT_BLOB_CAP`,
/// 8 MiB).
pub const MAX_EXTENT_UPLOAD_BYTES: usize = 8 * 1024 * 1024;

/// Tracks coalesced blob `ExtentDelta` runs across `MAX_EXTENT_UPLOAD_BYTES`-bounded upload
/// batches so framing calculations match `upload_dirty_snapshots` exactly.
#[derive(Copy, Clone, Default)]
struct CoalesceRunCounter {
    batch_bytes: usize,
    run_count: usize,
    cur_run: Option<(u64, u32)>,
}

impl CoalesceRunCounter {
    fn preview(self, file_offset: u64, len: usize) -> Self {
        let len_u32 = len as u32;
        let next_end = file_offset.checked_add(u64::from(len_u32));
        if self.batch_bytes > 0 && self.batch_bytes.saturating_add(len) > MAX_EXTENT_UPLOAD_BYTES {
            return Self {
                batch_bytes: len,
                run_count: self.run_count + 1,
                cur_run: next_end.map(|end| (end, len_u32)),
            };
        }
        let next_batch_bytes = self.batch_bytes.saturating_add(len);
        match self.cur_run {
            Some((expected_off, run_blob_len))
                if expected_off == file_offset && run_blob_len.checked_add(len_u32).is_some() =>
            {
                let new_blob_len = run_blob_len + len_u32;
                Self {
                    batch_bytes: next_batch_bytes,
                    run_count: self.run_count,
                    cur_run: next_end.map(|end| (end, new_blob_len)),
                }
            }
            _ => Self {
                batch_bytes: next_batch_bytes,
                run_count: self.run_count + 1,
                cur_run: next_end.map(|end| (end, len_u32)),
            },
        }
    }
}

/// Active file lease held locally on an inode.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ActiveFileLease {
    pub mode: LeaseMode,
    pub epoch: LeaseEpoch,
    pub recalling: bool,
}

/// Clean extent entry returned by the volume service with optional cached bytes in memory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CachedCleanExtent {
    pub extent: Extent,
    pub bytes: Option<Vec<u8>>,
}

/// Half-open locally dirtied byte interval `[start, end)` inside one 4 KiB [`DirtyPage`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DirtyRange {
    pub start: u16,
    pub end: u16,
    pub write_gen: u64,
}

/// Single 4 KiB-aligned locally dirtied page awaiting upload and publish.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirtyPage {
    /// 4 KiB-aligned page buffer (always `PAGE_SIZE` bytes; bytes beyond `valid_len` are zero).
    pub data: Vec<u8>,
    /// Number of valid logical bytes inside this page (`<= PAGE_SIZE as u32`).
    pub valid_len: u32,
    /// Extent version observed before this page was first dirtied (`0` for a sparse hole / new page).
    pub base_version: ExtentVersion,
    /// When `true`, publishing this page MUST assert `expected_base_versions` on the service
    /// and NEVER silently rebase across stale versions (always enabled for clone-inherited or
    /// post-revocation dirty pages, `A:F9.4`).
    pub strict_version_check: bool,
    /// Monotonic local write generation, preventing an in-flight publish from discarding
    /// concurrent writes that landed after the publish snapshot was taken.
    pub write_gen: u64,
    /// Sorted, non-overlapping half-open byte intervals `[start, end)` written locally inside
    /// this page since its last committed publish. Used by `ExtentConflictPolicy::RebaseSubPage`
    /// to merge disjoint concurrent writers inside one 4 KiB extent without clobbering.
    pub dirty_ranges: Vec<DirtyRange>,
    /// `true` when `dirty_ranges` tracks the exact set of locally modified bytes in this page;
    /// `false` for pages restored from mount snapshots where exact sub-page ranges were not
    /// persisted (which fail closed on version conflict instead of overwriting the whole page).
    pub subpage_ranges_exact: bool,
    /// Write generation captured by the most recent publish snapshot of this page (`0` before any
    /// publish snapshot), keeping post-snapshot concurrent local writes separated from ranges
    /// already included in the in-flight publish.
    pub last_snapshot_gen: u64,
}

impl DirtyPage {
    /// Returns `true` when this page is eligible for sub-page client rebase on a stale extent
    /// version (`!strict_version_check && subpage_ranges_exact`).
    pub const fn can_subpage_rebase(&self) -> bool {
        !self.strict_version_check && self.subpage_ranges_exact
    }

    /// Returns `true` when `dirty_ranges` contiguously cover the entire 4 KiB page `[0..4096)`,
    /// meaning a rebase can advance `base_version` without re-reading the server extent bytes.
    pub fn covers_full_page(&self) -> bool {
        if !self.subpage_ranges_exact || self.dirty_ranges.is_empty() {
            return false;
        }
        let mut covered_end = 0u16;
        for r in &self.dirty_ranges {
            if r.start != covered_end {
                return false;
            }
            covered_end = r.end;
        }
        covered_end as usize == PAGE_SIZE
    }
}

/// Immutable snapshot of one dirty page prepared for blob upload and publish outside locks.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirtyPageSnapshot {
    pub file_offset: u64,
    pub bytes: Vec<u8>,
    pub base_version: ExtentVersion,
    pub strict_version_check: bool,
    pub can_subpage_rebase: bool,
    pub write_gen: u64,
}

/// One committed extent produced by publishing one or more coalesced dirty pages, together with
/// its concatenated bytes and the `(file_offset, snap_write_gen)` of every constituent page.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommittedExtent {
    pub extent: Extent,
    pub bytes: Vec<u8>,
    pub pages: Vec<(u64, u64)>,
}

/// Open file descriptor state tracked by `SharedVolumeMount`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct OpenFileEntry {
    pub inode: InodeId,
    pub flags: OpenFlags,
}

/// Per-inode cached metadata, clean extents, dirty overlay, lease state, and local locks.
#[derive(Clone, Debug)]
pub struct InodeCacheEntry {
    pub attr: InodeAttr,
    pub local_size: u64,
    pub dirty_mtime_unix_ms: Option<u64>,
    pub clean_extents: BTreeMap<u64, CachedCleanExtent>,
    pub dirty_pages: BTreeMap<u64, DirtyPage>,
    pub lease: Option<ActiveFileLease>,
    pub lease_revoked: bool,
    /// `true` once this mount's `unlink` or replacing `rename` removed this inode (or a local
    /// unlink removed a never-published file under a directory lease). Dirty pages stay intact
    /// so still-open descriptors can read them back, while `sync_mount()` skips this inode.
    pub unlinked: bool,
    /// Root leased directory inode if this file was created under a directory lease and has
    /// not yet been published to the volume service.
    pub created_under_dir_lease: Option<InodeId>,
    /// `true` when the guest set this file's size locally (via local-only `truncate` on a file
    /// pending in a directory-lease batch) and no publish has carried that size yet.
    pub unpublished_size: bool,
    /// `true` ONLY after a split `CreateFile` actually committed on the service with size `0`
    /// while `local_size > attr.size`, authorizing `publish_inode_internal` to finish the
    /// trailing size extension via `VolumeRequest::Truncate` (kept separate from
    /// `unpublished_size` so a never-published file that lost its directory lease still fails
    /// closed with `InconsistentState` without issuing RPCs).
    pub pending_trailing_truncate: bool,
    pub writable_shared_mmaps: u32,
    pub shared_mmap_revoked: bool,
    pub open_read_handles: u32,
    pub open_write_handles: u32,
    pub local_locks: LocalLockTable,
    pub next_page_gen: u64,
}

impl InodeCacheEntry {
    /// Create a fresh cache entry from inode attributes and initial clean extents.
    pub fn new(attr: InodeAttr, extents: Vec<Extent>) -> Self {
        let local_size = attr.size;
        let mut entry = Self {
            attr,
            local_size,
            dirty_mtime_unix_ms: None,
            clean_extents: BTreeMap::new(),
            dirty_pages: BTreeMap::new(),
            lease: None,
            lease_revoked: false,
            unlinked: false,
            created_under_dir_lease: None,
            unpublished_size: false,
            pending_trailing_truncate: false,
            writable_shared_mmaps: 0,
            shared_mmap_revoked: false,
            open_read_handles: 0,
            open_write_handles: 0,
            local_locks: LocalLockTable::new(),
            next_page_gen: 1,
        };
        for ext in extents {
            entry.clean_extents.insert(
                ext.file_offset,
                CachedCleanExtent {
                    extent: ext,
                    bytes: None,
                },
            );
        }
        entry
    }

    /// Returns `true` if the client currently holds an active, non-recalling `Exclusive` lease.
    pub const fn has_active_exclusive_lease(&self) -> bool {
        matches!(
            self.lease,
            Some(ActiveFileLease {
                mode: LeaseMode::Exclusive,
                recalling: false,
                ..
            })
        )
    }

    /// Returns `true` if the client holds any active (non-recalling) lease on this inode.
    pub const fn has_active_lease(&self) -> bool {
        matches!(
            self.lease,
            Some(ActiveFileLease {
                recalling: false,
                ..
            })
        )
    }

    /// Returns `true` if there are unpublished dirty pages buffered for this inode.
    pub fn has_dirty_data(&self) -> bool {
        !self.dirty_pages.is_empty()
    }

    /// Returns `true` if this inode has any unpublished local state: either buffered dirty pages
    /// or an unpublished local size set by a local-only truncate on a directory-lease batch file.
    pub fn has_unpublished_state(&self) -> bool {
        !self.dirty_pages.is_empty() || self.unpublished_size
    }

    /// Returns `true` if this inode is live (not unlinked) and has unpublished local state.
    ///
    /// This is the single definition of "unpublished" used across `sync_mount`,
    /// `release_idle_leases`, `export_mount_state`, `close`, and `VolumeFs` flush.
    pub fn needs_publish(&self) -> bool {
        !self.unlinked && self.has_unpublished_state()
    }

    /// Returns `true` when no open handle and no writable shared mapping refers to this inode.
    pub const fn is_unreferenced(&self) -> bool {
        self.open_read_handles == 0
            && self.open_write_handles == 0
            && self.writable_shared_mmaps == 0
    }

    /// Drop buffered dirty pages and unpublished size markers for an unlinked inode once no open
    /// handle and no writable shared mapping refers to it.
    ///
    /// Keeps the cache entry clean (rather than removing it) so any still-held lease or local lock
    /// remains tracked until released and `flush_dir_batch` retries still observe `unlinked`.
    pub fn drop_unreferenced_unlinked_dirty(&mut self) -> bool {
        if self.unlinked && self.is_unreferenced() {
            let dropped = !self.dirty_pages.is_empty()
                || self.unpublished_size
                || self.pending_trailing_truncate
                || self.dirty_mtime_unix_ms.is_some();
            self.dirty_pages.clear();
            self.unpublished_size = false;
            self.pending_trailing_truncate = false;
            self.dirty_mtime_unix_ms = None;
            self.local_size = self.attr.size;
            dropped
        } else {
            false
        }
    }

    /// Total unpublished dirty bytes across all buffered dirty pages.
    pub fn dirty_bytes(&self) -> u64 {
        self.dirty_pages
            .iter()
            .map(|(&off, p)| self.effective_dirty_len(off, p) as u64)
            .sum()
    }

    /// Effective logical byte length of dirty page at `page_offset`.
    pub fn effective_dirty_len(&self, page_offset: u64, page: &DirtyPage) -> usize {
        let from_size = self
            .local_size
            .saturating_sub(page_offset)
            .min(EXTENT_ALIGN) as usize;
        (page.valid_len as usize).min(from_size).min(PAGE_SIZE)
    }

    /// Find the clean extent covering `file_offset`, if any.
    pub fn find_clean_extent_covering(&self, file_offset: u64) -> Option<&CachedCleanExtent> {
        let (_, ext) = self.clean_extents.range(..=file_offset).next_back()?;
        if file_offset < ext.extent.file_offset.saturating_add(ext.extent.len) {
            Some(ext)
        } else {
            None
        }
    }

    /// Look up the base extent version at `page_offset` (`0` if sparse hole / beyond EOF).
    pub fn base_version_at(&self, page_offset: u64) -> ExtentVersion {
        self.find_clean_extent_covering(page_offset)
            .map(|c| c.extent.version)
            .unwrap_or(0)
    }

    /// Revalidate attributes and clean extents from a service `Getattr` or `LeaseGranted` reply,
    /// preserving cached bytes for extents whose version and backing did not change.
    pub fn apply_revalidated(&mut self, attr: InodeAttr, extents: Vec<Extent>) {
        self.attr = attr;
        if !self.has_unpublished_state() {
            self.local_size = self.attr.size;
        } else {
            self.local_size = self.local_size.max(self.attr.size);
        }

        let mut old = std::mem::take(&mut self.clean_extents);
        let mut next = BTreeMap::new();
        for ext in extents {
            let reused_bytes = old.remove(&ext.file_offset).and_then(|prev| {
                if prev.extent.version == ext.version
                    && prev.extent.len == ext.len
                    && prev.extent.backing == ext.backing
                {
                    prev.bytes
                } else {
                    None
                }
            });
            next.insert(
                ext.file_offset,
                CachedCleanExtent {
                    extent: ext,
                    bytes: reused_bytes,
                },
            );
        }
        self.clean_extents = next;
    }

    /// Revalidate cached extent versions after a service-mediated `Lock` acquisition.
    ///
    /// Returns `true` if any extent changed or appeared on the service and a full `Getattr`
    /// refresh is required to load the updated extent descriptors.
    pub fn revalidate_versions(
        &mut self,
        revalidated_size: u64,
        extent_versions: &[(u64, u64)],
    ) -> bool {
        let mut needs_refresh = self.attr.size != revalidated_size;
        self.attr.size = revalidated_size;
        if !self.has_unpublished_state() {
            self.local_size = revalidated_size;
        } else {
            self.local_size = self.local_size.max(revalidated_size);
        }

        let mut server_map: HashMap<u64, u64> = HashMap::with_capacity(extent_versions.len());
        for &(off, ver) in extent_versions {
            server_map.insert(off, ver);
        }

        // Drop any cached clean extent that was removed or whose version changed.
        self.clean_extents.retain(|&off, cached| {
            let keep = server_map.get(&off).copied() == Some(cached.extent.version);
            if !keep {
                needs_refresh = true;
            }
            keep
        });

        // If the server has any extent offset we don't have cached yet, request refresh.
        for &(off, _) in extent_versions {
            if !self.clean_extents.contains_key(&off) {
                needs_refresh = true;
                break;
            }
        }

        needs_refresh
    }

    /// Store fetched clean bytes into the matching clean extent if its version still matches.
    pub fn populate_clean_bytes(
        &mut self,
        extent_offset: u64,
        expected_version: ExtentVersion,
        bytes: Vec<u8>,
    ) {
        if let Some(entry) = self.clean_extents.get_mut(&extent_offset)
            && entry.extent.version == expected_version
        {
            entry.bytes = Some(bytes);
        }
    }

    /// Write bytes into a single 4 KiB-aligned dirty page `page_offset`.
    ///
    /// If the page is not yet dirty and this is a partial-page write, `base_page_bytes`
    /// supplies the existing clean bytes of that page (zero-padded for holes) fetched prior
    /// to taking the cache lock.
    pub fn write_dirty_page(
        &mut self,
        page_offset: u64,
        in_page_start: usize,
        src: &[u8],
        base_page_bytes: Option<(&[u8], usize, ExtentVersion)>,
        now_unix_ms: u64,
    ) {
        debug_assert_eq!(page_offset % EXTENT_ALIGN, 0);
        debug_assert!(in_page_start + src.len() <= PAGE_SIZE);

        let write_gen = self.next_page_gen;
        self.next_page_gen = self.next_page_gen.wrapping_add(1);
        let write_end = in_page_start + src.len();
        let default_base_version = if base_page_bytes.is_none() {
            self.base_version_at(page_offset)
        } else {
            0
        };

        let page = self.dirty_pages.entry(page_offset).or_insert_with(|| {
            let mut buf = vec![0u8; PAGE_SIZE];
            let (existing_len, base_version) = match base_page_bytes {
                Some((existing, valid_len, ver)) => {
                    let copy_len = existing.len().min(PAGE_SIZE);
                    buf[..copy_len].copy_from_slice(&existing[..copy_len]);
                    (valid_len.min(PAGE_SIZE), ver)
                }
                None => (0, default_base_version),
            };
            DirtyPage {
                data: buf,
                valid_len: existing_len as u32,
                base_version,
                strict_version_check: false,
                write_gen,
                dirty_ranges: Vec::with_capacity(1),
                subpage_ranges_exact: true,
                last_snapshot_gen: 0,
            }
        });

        page.data[in_page_start..write_end].copy_from_slice(src);
        if write_end as u32 > page.valid_len {
            page.valid_len = write_end as u32;
        }
        page.write_gen = write_gen;
        if page.subpage_ranges_exact {
            record_dirty_range(
                &mut page.dirty_ranges,
                in_page_start as u16,
                write_end as u16,
                write_gen,
                page.last_snapshot_gen,
            );
        }

        let abs_end = page_offset + write_end as u64;
        if abs_end > self.local_size {
            self.local_size = abs_end;
        }
        self.dirty_mtime_unix_ms = Some(now_unix_ms);
    }

    /// Snapshot up to `max_bytes` of dirty pages (always taking at least one page when
    /// dirty pages exist) in ascending `file_offset` order.
    pub fn snapshot_dirty_chunk(&self, max_bytes: usize) -> Vec<DirtyPageSnapshot> {
        let mut out = Vec::new();
        let mut acc = 0usize;
        for (&file_offset, page) in &self.dirty_pages {
            let len = self.effective_dirty_len(file_offset, page);
            if len == 0 {
                continue;
            }
            if !out.is_empty() && acc.saturating_add(len) > max_bytes {
                break;
            }
            out.push(DirtyPageSnapshot {
                file_offset,
                bytes: page.data[..len].to_vec(),
                base_version: page.base_version,
                strict_version_check: page.strict_version_check,
                can_subpage_rebase: page.can_subpage_rebase(),
                write_gen: page.write_gen,
            });
            acc = acc.saturating_add(len);
        }
        out
    }

    /// Snapshot up to `max_bytes` of dirty pages for an outgoing `Publish` RPC, recording
    /// `last_snapshot_gen` on each snapshotted page so concurrent post-snapshot local writes
    /// remain cleanly separated from already-snapshotted dirty ranges.
    pub fn snapshot_dirty_chunk_for_publish(&mut self, max_bytes: usize) -> Vec<DirtyPageSnapshot> {
        let mut out = Vec::new();
        let mut acc = 0usize;
        let local_size = self.local_size;
        for (&file_offset, page) in &mut self.dirty_pages {
            let from_size = local_size.saturating_sub(file_offset).min(EXTENT_ALIGN) as usize;
            let len = (page.valid_len as usize).min(from_size).min(PAGE_SIZE);
            if len == 0 {
                continue;
            }
            if !out.is_empty() && acc.saturating_add(len) > max_bytes {
                break;
            }
            page.last_snapshot_gen = page.write_gen;
            out.push(DirtyPageSnapshot {
                file_offset,
                bytes: page.data[..len].to_vec(),
                base_version: page.base_version,
                strict_version_check: page.strict_version_check,
                can_subpage_rebase: page.can_subpage_rebase(),
                write_gen: page.write_gen,
            });
            acc = acc.saturating_add(len);
        }
        out
    }

    /// Count the number of coalesced blob `ExtentDelta` runs that all current non-empty dirty
    /// pages will produce when packed into `MAX_EXTENT_UPLOAD_BYTES`-bounded blob uploads.
    pub fn coalesced_dirty_run_count(&self) -> usize {
        let mut runs = CoalesceRunCounter::default();
        for (&file_offset, page) in &self.dirty_pages {
            let len = self.effective_dirty_len(file_offset, page);
            if len == 0 {
                continue;
            }
            runs = runs.preview(file_offset, len);
        }
        runs.run_count
    }

    /// Snapshot up to `max_bytes` of dirty pages for an outgoing `Publish` RPC, enforcing that
    /// the coalesced `ExtentDelta` list (plus optional `expected_base_versions` when
    /// `always_enforce_versions` is true or any included page has `strict_version_check`) fits
    /// within `max_frame_len`.
    ///
    /// Updates `last_snapshot_gen` ONLY for pages actually included in the returned chunk.
    /// Returns `Err(WireError::FrameTooLarge { .. })` when non-empty dirty pages exist but even
    /// a single page cannot fit in `max_frame_len`.
    pub fn snapshot_dirty_chunk_for_publish_bounded(
        &mut self,
        max_bytes: usize,
        always_enforce_versions: bool,
        max_frame_len: usize,
    ) -> Result<Vec<DirtyPageSnapshot>, WireError> {
        let mut out = Vec::new();
        let mut acc_bytes = 0usize;
        let mut runs = CoalesceRunCounter::default();
        let mut enforce_versions = always_enforce_versions;
        let local_size = self.local_size;

        for (&file_offset, page) in &mut self.dirty_pages {
            let from_size = local_size.saturating_sub(file_offset).min(EXTENT_ALIGN) as usize;
            let len = (page.valid_len as usize).min(from_size).min(PAGE_SIZE);
            if len == 0 {
                continue;
            }
            if !out.is_empty()
                && (acc_bytes.saturating_add(len) > max_bytes
                    || acc_bytes.saturating_add(len) > u32::MAX as usize)
            {
                break;
            }

            let next_runs = runs.preview(file_offset, len);
            let next_enforce_versions = enforce_versions || page.strict_version_check;
            let next_page_count = out.len() + 1;
            let frame_len = crate::proto::publish_request_frame_len(
                next_runs.run_count,
                next_enforce_versions.then_some(next_page_count),
            );
            if frame_len > max_frame_len {
                if out.is_empty() {
                    return Err(WireError::FrameTooLarge {
                        len: frame_len.try_into().unwrap_or(u32::MAX),
                        max: max_frame_len.try_into().unwrap_or(u32::MAX),
                    });
                }
                break;
            }

            page.last_snapshot_gen = page.write_gen;
            out.push(DirtyPageSnapshot {
                file_offset,
                bytes: page.data[..len].to_vec(),
                base_version: page.base_version,
                strict_version_check: page.strict_version_check,
                can_subpage_rebase: page.can_subpage_rebase(),
                write_gen: page.write_gen,
            });
            acc_bytes = acc_bytes.saturating_add(len);
            runs = next_runs;
            enforce_versions = next_enforce_versions;
        }
        Ok(out)
    }

    /// Snapshot all non-empty dirty pages for full publish or directory-batch creation.
    pub fn snapshot_all_dirty(&self) -> Vec<DirtyPageSnapshot> {
        self.snapshot_dirty_chunk(usize::MAX)
    }

    /// Apply successfully published extents to the cache, promoting unchanged dirty pages to
    /// clean extents while preserving any page that was written concurrently mid-publish.
    pub fn mark_published(
        &mut self,
        committed: Vec<CommittedExtent>,
        new_size: u64,
        mtime_unix_ms: u64,
    ) {
        self.attr.size = self.attr.size.max(new_size);
        self.local_size = self.local_size.max(self.attr.size);
        self.attr.mtime_unix_ms = self.attr.mtime_unix_ms.max(mtime_unix_ms);

        for item in committed {
            let new_ver = item.extent.version;
            self.insert_clean_extent_splitting(item.extent, Some(item.bytes));

            for (file_offset, snap_gen) in item.pages {
                let remove_dirty = match self.dirty_pages.get_mut(&file_offset) {
                    Some(dirty) if dirty.write_gen == snap_gen => true,
                    Some(dirty) => {
                        // Concurrent write landed while publish was in flight; advance base version
                        // monotonically and retain ONLY dirty ranges written after `snap_gen`.
                        dirty.base_version = dirty.base_version.max(new_ver);
                        dirty.dirty_ranges.retain(|r| r.write_gen > snap_gen);
                        false
                    }
                    None => false,
                };
                if remove_dirty {
                    self.dirty_pages.remove(&file_offset);
                }
            }
        }

        if new_size == self.local_size {
            self.unpublished_size = false;
            self.pending_trailing_truncate = false;
        }

        if !self.has_unpublished_state() {
            self.dirty_mtime_unix_ms = None;
        }
    }

    /// Rebase a single dirty page onto fresh server bytes for `new_base_version`, re-applying
    /// ONLY this client's recorded `dirty_ranges` so disjoint concurrent writers inside the same
    /// 4 KiB extent never clobber each other.
    ///
    /// Returns `true` if the page was rebased, or `false` if it was already published, already
    /// advanced past `expected_old_base_version`, or ineligible for sub-page rebase.
    pub fn rebase_dirty_page(
        &mut self,
        page_offset: u64,
        expected_old_base_version: ExtentVersion,
        server_page_bytes: &[u8],
        server_page_len: usize,
        new_base_version: ExtentVersion,
    ) -> bool {
        let Some(page) = self.dirty_pages.get_mut(&page_offset) else {
            return false;
        };
        if !page.can_subpage_rebase() || page.base_version != expected_old_base_version {
            return false;
        }

        if page.covers_full_page() {
            page.base_version = new_base_version;
            page.valid_len = PAGE_SIZE as u32;
        } else {
            let mut merged = vec![0u8; PAGE_SIZE];
            let copy_len = server_page_bytes.len().min(server_page_len).min(PAGE_SIZE);
            merged[..copy_len].copy_from_slice(&server_page_bytes[..copy_len]);
            for r in &page.dirty_ranges {
                let s = (r.start as usize).min(PAGE_SIZE);
                let e = (r.end as usize).min(PAGE_SIZE);
                if s < e {
                    merged[s..e].copy_from_slice(&page.data[s..e]);
                }
            }
            let max_dirty_end = page.dirty_ranges.last().map_or(0usize, |r| r.end as usize);
            page.data = merged;
            page.valid_len = copy_len.max(max_dirty_end).min(PAGE_SIZE) as u32;
            page.base_version = new_base_version;
        }

        let write_gen = self.next_page_gen;
        self.next_page_gen = self.next_page_gen.wrapping_add(1);
        page.write_gen = write_gen;

        self.recompute_local_size_from_dirty();
        true
    }

    /// Recompute `local_size` from authoritative `attr.size` and current dirty page extents.
    pub fn recompute_local_size_from_dirty(&mut self) {
        let max_dirty_end = self
            .dirty_pages
            .iter()
            .map(|(&off, p)| off.saturating_add(u64::from(p.valid_len)))
            .max()
            .unwrap_or(0);
        self.local_size = self.attr.size.max(max_dirty_end);
    }

    /// Insert a committed clean extent, trimming/splitting any older overlapping clean extents.
    pub fn insert_clean_extent_splitting(&mut self, new_ext: Extent, bytes: Option<Vec<u8>>) {
        let new_lo = new_ext.file_offset;
        let new_hi = new_ext.file_offset.saturating_add(new_ext.len);

        let overlapping: Vec<u64> = self
            .clean_extents
            .iter()
            .filter_map(|(&off, existing)| {
                let hi = existing
                    .extent
                    .file_offset
                    .saturating_add(existing.extent.len);
                if off < new_hi && hi > new_lo {
                    Some(off)
                } else {
                    None
                }
            })
            .collect();

        for off in overlapping {
            if let Some(existing) = self.clean_extents.remove(&off) {
                let e_lo = existing.extent.file_offset;
                let e_hi = e_lo.saturating_add(existing.extent.len);

                // Left remnant [e_lo .. new_lo)
                if e_lo < new_lo {
                    let left_len = new_lo - e_lo;
                    if let Some(left_backing) = slice_backing(&existing.extent.backing, 0, left_len)
                    {
                        let left_bytes = existing
                            .bytes
                            .as_ref()
                            .filter(|b| b.len() >= left_len as usize)
                            .map(|b| b[..left_len as usize].to_vec());
                        self.clean_extents.insert(
                            e_lo,
                            CachedCleanExtent {
                                extent: Extent {
                                    file_offset: e_lo,
                                    len: left_len,
                                    backing: left_backing,
                                    version: existing.extent.version,
                                },
                                bytes: left_bytes,
                            },
                        );
                    }
                }

                // Right remnant [new_hi .. e_hi)
                if e_hi > new_hi {
                    let right_rel = new_hi - e_lo;
                    let right_len = e_hi - new_hi;
                    if let Some(right_backing) =
                        slice_backing(&existing.extent.backing, right_rel, right_len)
                    {
                        let right_bytes = existing
                            .bytes
                            .as_ref()
                            .filter(|b| b.len() >= (right_rel + right_len) as usize)
                            .map(|b| {
                                b[right_rel as usize..(right_rel + right_len) as usize].to_vec()
                            });
                        self.clean_extents.insert(
                            new_hi,
                            CachedCleanExtent {
                                extent: Extent {
                                    file_offset: new_hi,
                                    len: right_len,
                                    backing: right_backing,
                                    version: existing.extent.version,
                                },
                                bytes: right_bytes,
                            },
                        );
                    }
                }
            }
        }

        self.clean_extents.insert(
            new_lo,
            CachedCleanExtent {
                extent: new_ext,
                bytes,
            },
        );
    }

    /// Apply a truncation to `new_size` across local dirty pages and cached clean extents.
    pub fn truncate_local(&mut self, new_size: u64) {
        self.local_size = new_size;
        self.attr.size = new_size;

        // Drop dirty pages entirely beyond new_size, and zero-trim any boundary page.
        self.dirty_pages.retain(|&off, page| {
            if off >= new_size {
                return false;
            }
            let max_len = (new_size - off).min(EXTENT_ALIGN) as usize;
            if (page.valid_len as usize) > max_len {
                page.data[max_len..].fill(0);
                page.valid_len = max_len as u32;
            }
            clip_dirty_ranges(&mut page.dirty_ranges, max_len as u16);
            true
        });

        // Trim clean extents beyond new_size.
        let keys: Vec<u64> = self.clean_extents.keys().copied().collect();
        for off in keys {
            if off >= new_size {
                self.clean_extents.remove(&off);
                continue;
            }
            if let Some(cached) = self.clean_extents.get_mut(&off) {
                let end = off.saturating_add(cached.extent.len);
                if end > new_size {
                    let keep = new_size - off;
                    if let Some(trimmed_backing) = slice_backing(&cached.extent.backing, 0, keep) {
                        cached.extent.len = keep;
                        cached.extent.backing = trimmed_backing;
                        if let Some(ref mut b) = cached.bytes {
                            b.truncate(keep as usize);
                        }
                    } else {
                        self.clean_extents.remove(&off);
                    }
                }
            }
        }
    }

    /// Mark the file lease as revoked after a partition or `StaleLeaseEpoch` rejection.
    ///
    /// Preserves every unpublished dirty page with its original `base_version` and enables
    /// `strict_version_check` so a future publish can never silently clobber newer data.
    pub fn mark_lease_revoked_preserve_dirty(&mut self) {
        self.lease = None;
        self.lease_revoked = true;
        self.local_locks.clear();
        if self.writable_shared_mmaps > 0 {
            self.writable_shared_mmaps = 0;
            self.shared_mmap_revoked = true;
        }
        for dirty in self.dirty_pages.values_mut() {
            dirty.strict_version_check = true;
        }
    }
}

/// Container holding all cached inodes and open file handles for a [`crate::SharedVolumeMount`].
#[derive(Debug, Default)]
pub struct VolumeCacheState {
    pub inodes: HashMap<InodeId, InodeCacheEntry>,
    pub handles: HashMap<OpenHandle, OpenFileEntry>,
    pub next_handle: OpenHandle,
}

impl VolumeCacheState {
    pub fn new() -> Self {
        Self {
            inodes: HashMap::new(),
            handles: HashMap::new(),
            next_handle: 1,
        }
    }

    pub fn alloc_handle(&mut self, inode: InodeId, flags: OpenFlags) -> OpenHandle {
        let h = self.next_handle;
        self.next_handle = self.next_handle.wrapping_add(1).max(1);
        self.handles.insert(h, OpenFileEntry { inode, flags });
        h
    }
}

/// Slice an [`ExtentBacking`] to subrange `[rel_offset .. rel_offset + new_len)`.
fn slice_backing(backing: &ExtentBacking, rel_offset: u64, new_len: u64) -> Option<ExtentBacking> {
    if new_len == 0 {
        return None;
    }
    match backing {
        ExtentBacking::Blob(slice) => {
            let rel_u32 = u32::try_from(rel_offset).ok()?;
            let len_u32 = u32::try_from(new_len).ok()?;
            let new_off = slice.offset.checked_add(rel_u32)?;
            if rel_u32.checked_add(len_u32)? > slice.len {
                return None;
            }
            Some(ExtentBacking::Blob(BlobSlice {
                blob_id: slice.blob_id,
                offset: new_off,
                len: len_u32,
            }))
        }
        ExtentBacking::External(ext) => {
            let new_off = ext.offset.checked_add(rel_offset)?;
            if rel_offset.checked_add(new_len)? > ext.len {
                return None;
            }
            Some(ExtentBacking::External(ExternalExtentRef {
                grant_id: ext.grant_id,
                bucket: ext.bucket.clone(),
                key: ext.key.clone(),
                pin: ext.pin.clone(),
                offset: new_off,
                len: new_len,
            }))
        }
    }
}

/// Insert `[start, end)` at `write_gen` into sorted non-overlapping `ranges`, splitting any
/// overlapping intervals and coalescing adjacent ranges only when both are strictly newer than
/// `snapshot_barrier_gen` (or carry the exact same `write_gen`), so distinct pre-barrier
/// snapshot generations can never merge and defeat `retain(|r| r.write_gen > snap_gen)`.
fn record_dirty_range(
    ranges: &mut Vec<DirtyRange>,
    start: u16,
    end: u16,
    write_gen: u64,
    snapshot_barrier_gen: u64,
) {
    if start >= end {
        return;
    }

    let can_coalesce = |a_gen: u64, b_gen: u64| -> bool {
        a_gen == b_gen || (a_gen > snapshot_barrier_gen && b_gen > snapshot_barrier_gen)
    };

    // Fast path 1: empty or pure tail append / coalesce (common sequential write case).
    if ranges.is_empty() {
        ranges.push(DirtyRange {
            start,
            end,
            write_gen,
        });
        return;
    }
    if let Some(last) = ranges.last_mut()
        && start >= last.end
    {
        if start == last.end && can_coalesce(last.write_gen, write_gen) {
            last.end = end;
            last.write_gen = last.write_gen.max(write_gen);
        } else {
            ranges.push(DirtyRange {
                start,
                end,
                write_gen,
            });
        }
        return;
    }

    // Fast path 2: full-page overwrite replaces all existing ranges with zero allocation.
    if start == 0 && end as usize == PAGE_SIZE {
        ranges.clear();
        ranges.push(DirtyRange {
            start,
            end,
            write_gen,
        });
        return;
    }

    let mut next = Vec::with_capacity(ranges.len() + 2);
    let mut inserted = false;
    for r in ranges.iter().copied() {
        if r.end <= start {
            next.push(r);
        } else if r.start >= end {
            if !inserted {
                next.push(DirtyRange {
                    start,
                    end,
                    write_gen,
                });
                inserted = true;
            }
            next.push(r);
        } else {
            if r.start < start {
                next.push(DirtyRange {
                    start: r.start,
                    end: start,
                    write_gen: r.write_gen,
                });
            }
            if !inserted {
                next.push(DirtyRange {
                    start,
                    end,
                    write_gen,
                });
                inserted = true;
            }
            if r.end > end {
                next.push(DirtyRange {
                    start: end,
                    end: r.end,
                    write_gen: r.write_gen,
                });
            }
        }
    }
    if !inserted {
        next.push(DirtyRange {
            start,
            end,
            write_gen,
        });
    }

    ranges.clear();
    for r in next {
        if let Some(prev) = ranges.last_mut()
            && prev.end == r.start
            && can_coalesce(prev.write_gen, r.write_gen)
        {
            prev.end = r.end;
            prev.write_gen = prev.write_gen.max(r.write_gen);
        } else {
            ranges.push(r);
        }
    }
}

/// Drop or clamp any dirty range extending beyond `max_len`.
fn clip_dirty_ranges(ranges: &mut Vec<DirtyRange>, max_len: u16) {
    ranges.retain_mut(|r| {
        if r.start >= max_len {
            return false;
        }
        if r.end > max_len {
            r.end = max_len;
        }
        r.start < r.end
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::FileKind;

    fn test_entry(size: u64) -> InodeCacheEntry {
        InodeCacheEntry::new(
            InodeAttr {
                symlink_target: None,
                inode: 42,
                parent: 1,
                kind: FileKind::Regular,
                mode: 0o644,
                uid: 0,
                gid: 0,
                size,
                mtime_unix_ms: 1,
                atime_unix_ms: 1,
                nlink: 1,
            },
            Vec::new(),
        )
    }

    #[test]
    fn dirty_ranges_coalesce_split_and_respect_snapshot_barrier() {
        let mut ranges = Vec::new();
        record_dirty_range(&mut ranges, 0, 128, 1, 0);
        record_dirty_range(&mut ranges, 128, 256, 2, 0);
        assert_eq!(
            ranges,
            vec![DirtyRange {
                start: 0,
                end: 256,
                write_gen: 2,
            }]
        );

        // Snapshot taken at gen=2; post-snapshot write at [256..384) stays separate,
        // and overlapping overwrite [64..192) splits the pre-snapshot range cleanly.
        record_dirty_range(&mut ranges, 256, 384, 3, 2);
        record_dirty_range(&mut ranges, 64, 192, 4, 2);
        assert_eq!(
            ranges,
            vec![
                DirtyRange {
                    start: 0,
                    end: 64,
                    write_gen: 2,
                },
                DirtyRange {
                    start: 64,
                    end: 192,
                    write_gen: 4,
                },
                DirtyRange {
                    start: 192,
                    end: 256,
                    write_gen: 2,
                },
                DirtyRange {
                    start: 256,
                    end: 384,
                    write_gen: 3,
                },
            ]
        );

        // Retaining only post-snapshot ranges (`> 2`) drops pre-snapshot committed bytes.
        ranges.retain(|r| r.write_gen > 2);
        assert_eq!(
            ranges,
            vec![
                DirtyRange {
                    start: 64,
                    end: 192,
                    write_gen: 4,
                },
                DirtyRange {
                    start: 256,
                    end: 384,
                    write_gen: 3,
                },
            ]
        );
    }

    #[test]
    fn rebase_dirty_page_preserves_server_bytes_and_local_subpage_ranges() {
        let mut entry = test_entry(512);
        let initial = vec![b'0'; 512];
        entry.write_dirty_page(0, 256, &vec![b'B'; 256], Some((&initial, 512, 1)), 10);

        // Another sandbox updated [0..256) to 'A' and extended [512..768) to 'C' at version 2.
        let mut server_v2 = vec![b'0'; 768];
        server_v2[0..256].fill(b'A');
        server_v2[512..768].fill(b'C');
        entry.attr.size = 768;

        assert!(entry.rebase_dirty_page(0, 1, &server_v2, server_v2.len(), 2));
        let page = entry.dirty_pages.get(&0).unwrap();
        assert_eq!(page.base_version, 2);
        assert_eq!(page.valid_len, 768);
        assert_eq!(&page.data[0..256], &vec![b'A'; 256][..]);
        assert_eq!(&page.data[256..512], &vec![b'B'; 256][..]);
        assert_eq!(&page.data[512..768], &vec![b'C'; 256][..]);
        assert_eq!(entry.local_size, 768);
    }

    #[test]
    fn rebase_dirty_page_refuses_strict_version_check_pages() {
        let mut entry = test_entry(512);
        entry.write_dirty_page(0, 0, b"clone-local", None, 10);
        entry.dirty_pages.get_mut(&0).unwrap().strict_version_check = true;
        assert!(!entry.rebase_dirty_page(0, 0, b"server-v2", 9, 2));
        assert_eq!(entry.dirty_pages.get(&0).unwrap().base_version, 0);
    }

    #[test]
    fn pre_barrier_ranges_from_distinct_snapshots_never_coalesce() {
        let mut entry = test_entry(0);

        // Write 1: [0..128) at gen=1, then snapshot A captures gen=1 (`last_snapshot_gen = 1`).
        entry.write_dirty_page(0, 0, &[b'1'; 128], None, 10);
        let snap_a = entry.snapshot_dirty_chunk_for_publish(usize::MAX);
        assert_eq!(snap_a.len(), 1);
        assert_eq!(snap_a[0].write_gen, 1);

        // Write 2: [128..256) at gen=2, then snapshot B captures gen=2 (`last_snapshot_gen = 2`).
        entry.write_dirty_page(0, 128, &[b'2'; 128], None, 11);
        let snap_b = entry.snapshot_dirty_chunk_for_publish(usize::MAX);
        assert_eq!(snap_b[0].write_gen, 2);

        // Write 3: [0..64) at gen=3 enters general overlap path with barrier=2.
        // Adjacent pre-barrier ranges {64..128, gen=1} and {128..256, gen=2} MUST NOT coalesce!
        entry.write_dirty_page(0, 0, &[b'3'; 64], None, 12);
        assert_eq!(
            entry.dirty_pages.get(&0).unwrap().dirty_ranges,
            vec![
                DirtyRange {
                    start: 0,
                    end: 64,
                    write_gen: 3,
                },
                DirtyRange {
                    start: 64,
                    end: 128,
                    write_gen: 1,
                },
                DirtyRange {
                    start: 128,
                    end: 256,
                    write_gen: 2,
                },
            ]
        );

        // Snapshot A (gen=1) commits v1 -> mark_published MUST drop {64..128, gen=1} while keeping
        // {0..64, gen=3} and {128..256, gen=2}, so a subsequent rebase onto another sandbox's v2
        // write to [64..128) NEVER clobbers [64..128)!
        entry.mark_published(
            vec![CommittedExtent {
                extent: Extent {
                    file_offset: 0,
                    len: 128,
                    backing: ExtentBacking::Blob(BlobSlice {
                        blob_id: rvisor_protocol::BlobId::new(
                            rvisor_protocol::BlobTag::new(
                                rvisor_protocol::HashAlgorithm::Sha256Leaf,
                                rvisor_protocol::BlobClass::Data,
                            ),
                            [1u8; 32],
                        ),
                        offset: 0,
                        len: 128,
                    }),
                    version: 1,
                },
                bytes: snap_a[0].bytes.clone(),
                pages: vec![(0, snap_a[0].write_gen)],
            }],
            128,
            10,
        );
        assert_eq!(
            entry.dirty_pages.get(&0).unwrap().dirty_ranges,
            vec![
                DirtyRange {
                    start: 0,
                    end: 64,
                    write_gen: 3,
                },
                DirtyRange {
                    start: 128,
                    end: 256,
                    write_gen: 2,
                },
            ]
        );

        // Remote sandbox updates [64..128) to 'R' at v2; local rebase MUST preserve 'R' in [64..128)!
        let mut server_v2 = vec![b'1'; 128];
        server_v2[64..128].fill(b'R');
        assert!(entry.rebase_dirty_page(0, 1, &server_v2, 128, 2));
        let page = entry.dirty_pages.get(&0).unwrap();
        assert_eq!(&page.data[0..64], &vec![b'3'; 64][..]);
        assert_eq!(&page.data[64..128], &vec![b'R'; 64][..]);
        assert_eq!(&page.data[128..256], &vec![b'2'; 128][..]);
    }

    #[test]
    fn has_unpublished_state_tracks_local_size_without_dirty_pages() {
        let mut entry = test_entry(0);
        assert!(!entry.has_dirty_data());
        assert!(!entry.has_unpublished_state());

        // `truncate_local` updates both `local_size` and `attr.size`; only the explicit
        // `unpublished_size` marker marks a size-only entry as having unpublished state.
        entry.truncate_local(4096);
        assert!(!entry.has_dirty_data());
        assert!(!entry.has_unpublished_state());
        assert_eq!(entry.attr.size, 4096);
        assert_eq!(entry.local_size, 4096);

        entry.unpublished_size = true;
        assert!(entry.has_unpublished_state());

        // Shrinking back to 0 while keeping the explicit marker remains unpublished (so a
        // retry after a failed batch flush overwrites prior non-empty CreateFile state).
        entry.truncate_local(0);
        assert!(entry.has_unpublished_state());
        assert_eq!(entry.attr.size, 0);
        assert_eq!(entry.local_size, 0);

        // Extending again and publishing clears `unpublished_size` when `new_size == local_size`.
        entry.truncate_local(5000);
        assert!(entry.has_unpublished_state());
        entry.mark_published(Vec::new(), 5000, 42);
        assert_eq!(entry.attr.size, 5000);
        assert_eq!(entry.local_size, 5000);
        assert!(!entry.unpublished_size);
        assert!(!entry.has_unpublished_state());
    }

    #[test]
    fn needs_publish_and_drop_unreferenced_unlinked_dirty() {
        let mut entry = test_entry(0);
        entry.open_write_handles = 1;
        entry.write_dirty_page(0, 0, b"hello", None, 10);
        entry.unpublished_size = true;
        assert!(entry.has_unpublished_state());
        assert!(entry.needs_publish());

        // Marking unlinked clears `needs_publish()`, but keeps dirty pages while referenced.
        entry.unlinked = true;
        assert!(!entry.needs_publish());
        assert!(!entry.drop_unreferenced_unlinked_dirty());
        assert!(entry.has_dirty_data());
        assert!(entry.unpublished_size);

        // Once the last handle and mapping are gone, dirty pages and size marker drop cleanly.
        entry.open_write_handles = 0;
        assert!(entry.is_unreferenced());
        assert!(entry.drop_unreferenced_unlinked_dirty());
        assert!(!entry.has_dirty_data());
        assert!(!entry.unpublished_size);
        assert!(!entry.has_unpublished_state());
        assert!(!entry.needs_publish());
        assert!(entry.dirty_mtime_unix_ms.is_none());
        assert_eq!(entry.local_size, entry.attr.size);
    }
}
