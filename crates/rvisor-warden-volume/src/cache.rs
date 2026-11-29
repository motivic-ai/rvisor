//! Per-inode extent cache, 4 KiB-aligned local dirty overlay, and version tracking.
//!
//! All data writes under an active lease buffer locally in 4 KiB-aligned dirty pages
//! carrying each extent's `base_version`. Reads consult the dirty overlay first, then
//! cached clean extents, then the pluggable [`crate::BlobReader`] (zero-filling sparse holes).

use std::collections::{BTreeMap, HashMap};

use crate::locks::LocalLockTable;
use crate::proto::{
    BlobSlice, EXTENT_ALIGN, Extent, ExtentBacking, ExtentVersion, ExternalExtentRef, InodeAttr,
    InodeId, LeaseEpoch, LeaseMode, OpenFlags, OpenHandle,
};

/// Extent page size in bytes (`4096`).
pub const PAGE_SIZE: usize = EXTENT_ALIGN as usize;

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
    /// (always enabled for clone-inherited or post-revocation dirty pages).
    pub strict_version_check: bool,
    /// Monotonic local write generation, preventing an in-flight publish from discarding
    /// concurrent writes that landed after the publish snapshot was taken.
    pub write_gen: u64,
}

/// Immutable snapshot of one dirty page prepared for blob upload and publish outside locks.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirtyPageSnapshot {
    pub file_offset: u64,
    pub bytes: Vec<u8>,
    pub base_version: ExtentVersion,
    pub strict_version_check: bool,
    pub write_gen: u64,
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
    /// Root leased directory inode if this file was created under a directory lease and has
    /// not yet been published to the volume service.
    pub created_under_dir_lease: Option<InodeId>,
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
            created_under_dir_lease: None,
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
        if self.dirty_pages.is_empty() {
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
        if self.dirty_pages.is_empty() {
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
            }
        });

        page.data[in_page_start..write_end].copy_from_slice(src);
        if write_end as u32 > page.valid_len {
            page.valid_len = write_end as u32;
        }
        page.write_gen = write_gen;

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
                write_gen: page.write_gen,
            });
            acc = acc.saturating_add(len);
        }
        out
    }

    /// Snapshot all non-empty dirty pages for full publish or directory-batch creation.
    pub fn snapshot_all_dirty(&self) -> Vec<DirtyPageSnapshot> {
        self.snapshot_dirty_chunk(usize::MAX)
    }

    /// Apply successfully published extents to the cache, promoting unchanged dirty pages to
    /// clean extents while preserving any page that was written concurrently mid-publish.
    pub fn mark_published(
        &mut self,
        committed: Vec<(u64, u64, Extent, Vec<u8>)>,
        new_size: u64,
        mtime_unix_ms: u64,
    ) {
        self.attr.size = self.attr.size.max(new_size);
        self.local_size = self.local_size.max(self.attr.size);
        self.attr.mtime_unix_ms = self.attr.mtime_unix_ms.max(mtime_unix_ms);

        for (file_offset, snap_gen, ext, bytes) in committed {
            let new_ver = ext.version;
            self.insert_clean_extent_splitting(ext, Some(bytes));

            let remove_dirty = match self.dirty_pages.get_mut(&file_offset) {
                Some(dirty) if dirty.write_gen == snap_gen => true,
                Some(dirty) => {
                    // Concurrent write landed while publish was in flight; rebase its base version.
                    dirty.base_version = new_ver;
                    false
                }
                None => false,
            };
            if remove_dirty {
                self.dirty_pages.remove(&file_offset);
            }
        }

        if self.dirty_pages.is_empty() {
            self.dirty_mtime_unix_ms = None;
        }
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
