//! Read-only image filesystem with writable extent-level copy-up overlay (`ExtentFs`, Package F2).
//!
//! # Architecture
//! - **Image-local inode IDs (Hazard A:F7.1):** [`ExtentImageSource`] uses image-local `u64`
//!   inode IDs (`1` = root). Each mounted [`ExtentFs`] owns its own per-FS [`Filesystem`]
//!   `TableSet`, so mounting multiple images side-by-side in one [`crate::Vfs`] never collides.
//! - **Lazy dentry materialization & eviction:** Integrates with [`Filesystem`] via [`FsBacking`].
//!   Clean base dentries are materialized lazily on cold cache misses with `DENTRY_FLAG_EVICTABLE`
//!   so `walk::lookup_path` walks lock-free once warm and `Filesystem::evict_to_budget` reclaims
//!   cold base entries safely.
//! - **Metadata-only copy-up:** `chmod`, `chown`, and `utimensat` mutate ONLY the overlay inode
//!   metadata — zero data extents and zero data bytes are copied.
//! - **Extent-level data copy-up:** Writing to a read-only base file copies up **only** the
//!   single touched logical extent (never the whole file!), keeping all untouched extents shared
//!   read-only from [`ExtentImageSource`].
//! - **F3 `FileContent` integration:** Every regular file exposes a real `Handle<FileContent>`
//!   attached via `InodeMeta::content` / `Filesystem::file_content_of`, bridged cleanly to
//!   `rvisor-kernel-mm`'s [`MmManager`] (via [`FileContentHost`]) for `MAP_SHARED`/`MAP_PRIVATE`
//!   `mmap`, `write` coherence, and synchronous `truncate` invalidation (`SIGBUS`).

mod backing;
mod file;
mod host;
mod image;
#[cfg(test)]
mod overlay_paths_test;

use crate::abi::{S_IFDIR, is_dir, is_reg, is_symlink};
use crate::fs::{Filesystem, FilesystemConfig, FsBacking};
use crate::ops::FileKind;
use backing::{ExtentFsBacking, OverlayInodeMeta, OverlayState};
use core::sync::atomic::AtomicU64;
use file::{ExtentFileHandle, ExtentFsCounters, validate_and_sort_extents, validate_base_ino};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{FileContent, Inode};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Condvar, Mutex};

pub use file::{
    ExtentDataChange, ExtentDirChange, ExtentFileStore, ExtentFsConfig, ExtentFsStats,
    ExtentInodeChange, ExtentOverlayChanges, ExtentOverlayPaths,
};
pub use host::{FileContentHost, StandaloneFileContentHost};
pub use image::{
    ExtentImageSource, ImageBlobId, ImageDirEntry, ImageExtentDesc, ImageInodeInfo,
    MemoryImageBuilder, MemoryImageSource,
};

/// Conventional root directory image-local inode ID (`1`).
pub const EXTENT_ROOT_INO: u64 = 1;

/// Default maximum extent copy-up unit size (`2 MiB`).
pub const DEFAULT_MAX_COPYUP_EXTENT_SIZE: u64 = 2 * 1024 * 1024;

/// Default lazy read-ahead page count per base-image page-in (`16` pages = `64 KiB`).
pub const DEFAULT_READAHEAD_PAGES: u32 = 16;

/// Base inode number for newly created overlay inodes (strictly disjoint from image-local IDs).
const OVERLAY_INO_BASE: u64 = 1u64 << 48;

/// Sub-range inside overlay inodes reserved for `prepare_regular_file` allocations.
const OVERLAY_PREPARED_INO_BASE: u64 = OVERLAY_INO_BASE + (1u64 << 32);

const PAGE_SIZE_U64: u64 = PAGE_SIZE as u64;

// ---------------------------------------------------------------------------
// Public `ExtentFs` mountable filesystem façade
// ---------------------------------------------------------------------------

/// Mountable read-only base image with writable extent-level copy-up overlay (`ExtentFs`).
pub struct ExtentFs {
    fs: Arc<Filesystem>,
    backing: Arc<ExtentFsBacking>,
}

impl ExtentFs {
    /// Construct a new [`ExtentFs`] wired into an `rvisor-kernel-mm` [`FileContentHost`]
    /// (typically `Arc<MmManager<P>>`) and [`ExtentFileStore`] (typically `vfs.extent_store()`).
    pub fn new(
        quiescence: Arc<QuiescenceDomain>,
        thread: &RegisteredThread,
        image: Arc<dyn ExtentImageSource>,
        store: Arc<ExtentFileStore>,
        content_host: Arc<dyn FileContentHost>,
        config: ExtentFsConfig,
    ) -> Result<Self, Errno> {
        let root_id = validate_base_ino(image.root_inode())?;
        let root_info = image.inode_info(root_id)?;
        if let Some(ri) = root_info {
            let _ = validate_base_ino(ri.id)?;
            if ri.id != root_id {
                return Err(Errno::EIO);
            }
        }

        let counters = ExtentFsCounters::new();
        let backing = Arc::new(ExtentFsBacking {
            image: Arc::clone(&image),
            store,
            content_host,
            counters,
            config: config.clone(),
            next_prepared_ino: AtomicU64::new(OVERLAY_PREPARED_INO_BASE),
            overlay: Mutex::new(OverlayState::default()),
            overlay_cv: Condvar::new(),
        });

        let table_cfg = config.table_config.unwrap_or_default();
        let fs_cfg = FilesystemConfig {
            fs_type: "extentfs",
            dentry_table: table_cfg,
            inode_table: table_cfg,
            string_table: table_cfg,
            budget: config.budget,
            // Newly created overlay entries default to non-evictable; clean materialized
            // base entries explicitly set `evictable = true` in `lookup_with_thread`.
            default_evictable: false,
            ..FilesystemConfig::default()
        };
        let fs = Filesystem::new(
            quiescence,
            thread,
            fs_cfg,
            Some(Arc::clone(&backing) as Arc<dyn FsBacking>),
        )
        .map_err(HostError::to_errno)?;

        // Ensure overlay `mkdir`/`symlink` auto-allocated inodes never collide with image-local IDs.
        fs.ensure_next_ino_at_least(OVERLAY_INO_BASE);

        // Apply base image root directory attributes onto `fs.root_inode()`.
        if let Some(root_info) = root_info {
            let _ = fs.update_inode_meta(fs.root_inode(), |m| {
                m.ino = root_info.id;
                m.mode = S_IFDIR | (root_info.mode & 0o7777);
                m.uid = root_info.uid;
                m.gid = root_info.gid;
                m.nlink = root_info.nlink.max(2);
                if root_info.mtime_ns != 0 {
                    m.atime_ns = root_info.mtime_ns;
                    m.mtime_ns = root_info.mtime_ns;
                    m.ctime_ns = root_info.mtime_ns;
                }
            });
        }

        Ok(Self { fs, backing })
    }

    /// Convenience constructor using a standalone [`ExtentPool`]-backed [`StandaloneFileContentHost`]
    /// (for callers without an `MmManager<Platform>`).
    pub fn new_standalone(
        quiescence: Arc<QuiescenceDomain>,
        thread: &RegisteredThread,
        image: Arc<dyn ExtentImageSource>,
        store: Arc<ExtentFileStore>,
        pool: Arc<ExtentPool>,
        config: ExtentFsConfig,
    ) -> Result<Self, Errno> {
        let host = StandaloneFileContentHost::new(pool);
        Self::new(quiescence, thread, image, store, host, config)
    }

    /// Underlying per-FS [`Filesystem`] to mount in [`crate::Vfs`].
    #[inline]
    pub fn filesystem(&self) -> Arc<Filesystem> {
        Arc::clone(&self.fs)
    }

    /// Exact copy-up, base-read, and whiteout statistics snapshot.
    #[inline]
    pub fn stats(&self) -> ExtentFsStats {
        self.backing.counters.snapshot()
    }

    /// Returns `true` if `(parent_ino, name)` currently has a whiteout installed in the overlay.
    pub fn has_whiteout(&self, parent_ino: u64, name: &[u8]) -> bool {
        self.backing.is_whiteout(parent_ino, name)
    }

    /// `true` for an inode id of the base image, `false` for one the overlay created.
    pub const fn is_base_ino(ino: u64) -> bool {
        ino < OVERLAY_INO_BASE
    }

    /// Every directory and inode the overlay changed (read-only, apart from remembering which
    /// pages were seen written through a mapping). Call with the guest stopped: nothing may
    /// change this file system meanwhile. Only overlay state is visited, never the base image's
    /// untouched inodes, so the cost follows the size of the change.
    ///
    /// Note: `seen_writable` preserves pages already observed by an earlier `overlay_changes()`
    /// call across a later snapshot write-protect, but a `MAP_SHARED`-only dirty base page
    /// write-protected by a snapshot before the first `overlay_changes()` call will not be
    /// reported as writable by `resident_page_runs` and would not be in `seen_writable`.
    pub fn overlay_changes(
        &self,
        thread: &RegisteredThread,
    ) -> Result<ExtentOverlayChanges, Errno> {
        type Candidate = (
            u64,
            Handle<Inode>,
            Option<Arc<ExtentFileHandle>>,
            Option<OverlayInodeMeta>,
        );
        let mut dirs: BTreeMap<u64, ExtentDirChange> = BTreeMap::new();
        let candidates: Vec<Candidate> = {
            let ov = self.backing.overlay.lock().unwrap();
            let mut handles: BTreeMap<u64, Handle<Inode>> = BTreeMap::new();
            for (&ino, names) in &ov.whiteouts {
                let d = dirs.entry(ino).or_insert_with(|| ExtentDirChange {
                    ino,
                    ..ExtentDirChange::default()
                });
                d.removed = names.iter().cloned().collect();
                d.removed.sort_unstable();
            }
            for (&ino, names) in &ov.entries {
                let d = dirs.entry(ino).or_insert_with(|| ExtentDirChange {
                    ino,
                    ..ExtentDirChange::default()
                });
                d.entries = names.iter().map(|(n, &(c, _))| (n.clone(), c)).collect();
                d.entries.sort_unstable();
                for &(child, h) in names.values() {
                    if !Self::is_base_ino(child) {
                        handles.insert(child, h);
                    }
                }
            }
            for &ino in ov.overlay_meta.keys() {
                handles.entry(ino).or_insert(Handle::INVALID);
            }
            for (&ino, e) in &ov.live_files {
                if e.fh.is_dirty() {
                    handles.entry(ino).or_insert(Handle::INVALID);
                }
            }
            handles
                .into_iter()
                .map(|(ino, h)| {
                    let live = ov.live_files.get(&ino);
                    let h = [
                        Some(h),
                        ov.base_inode_handles.get(&ino).copied(),
                        live.and_then(|e| e.active_inode),
                    ]
                    .into_iter()
                    .flatten()
                    .find(|h| h.is_valid())
                    .unwrap_or(Handle::INVALID);
                    let fh = live.map(|e| Arc::clone(&e.fh));
                    (ino, h, fh, ov.overlay_meta.get(&ino).copied())
                })
                .collect()
        };

        let mut inodes = Vec::with_capacity(candidates.len());
        for (ino, h, fh, om) in candidates {
            let live = h
                .is_valid()
                .then(|| self.fs.read_inode_meta(h).ok())
                .flatten()
                .filter(|m| m.ino == ino);
            let base = if Self::is_base_ino(ino) {
                self.backing.image.inode_info(ino)?
            } else {
                None
            };
            let (mode, uid, gid, mut size, mtime_ns, rdev) = match (live, om, base) {
                (Some(m), _, _) => (m.mode, m.uid, m.gid, m.size, m.mtime_ns, m.rdev),
                (None, Some(om), b) => {
                    let rdev = b.map_or(0, |b| b.rdev);
                    (om.mode, om.uid, om.gid, om.size, om.mtime_ns, rdev)
                }
                (None, None, Some(b)) => (b.mode, b.uid, b.gid, b.size, b.mtime_ns, b.rdev),
                (None, None, None) => continue,
            };
            let symlink_target = if !Self::is_base_ino(ino) && is_symlink(mode) && h.is_valid() {
                Some(self.fs.readlink_inode(thread, h)?)
            } else {
                None
            };
            let data = match fh {
                Some(fh) if is_reg(mode) && fh.is_dirty() => {
                    size = fh.file_size()?;
                    Some(fh.changed_data()?)
                }
                _ => None,
            };
            inodes.push(ExtentInodeChange {
                ino,
                mode,
                uid,
                gid,
                size,
                mtime_ns,
                rdev,
                symlink_target,
                data,
            });
        }
        Ok(ExtentOverlayChanges {
            dirs: dirs.into_values().collect(),
            inodes,
        })
    }

    /// Like [`Self::overlay_changes`], plus the minimal `dir_parents` ancestor chains and
    /// `base_parents` parent links required to resolve canonical `/` paths for every changed
    /// directory and inode in `O(dirty_inodes * path_depth)` with zero reads of untouched
    /// base directories.
    pub fn overlay_changes_with_paths(
        &self,
        thread: &RegisteredThread,
    ) -> Result<ExtentOverlayPaths, Errno> {
        let changes = self.overlay_changes(thread)?;
        let ov = self.backing.overlay.lock().unwrap();
        let mut seed_dirs: BTreeSet<u64> = BTreeSet::new();
        let mut base_parents: BTreeMap<u64, Vec<(u64, Vec<u8>)>> = BTreeMap::new();

        for d in &changes.dirs {
            seed_dirs.insert(d.ino);
            for &(_, child) in &d.entries {
                if ov.dir_parents.contains_key(&child) {
                    seed_dirs.insert(child);
                }
            }
        }
        for ino_change in &changes.inodes {
            if Self::is_base_ino(ino_change.ino) {
                if is_dir(ino_change.mode) {
                    seed_dirs.insert(ino_change.ino);
                } else if let Some(parents) = ov.base_parents.get(&ino_change.ino)
                    && !parents.is_empty()
                {
                    let list: Vec<(u64, Vec<u8>)> = parents.iter().cloned().collect();
                    for (parent_ino, _) in &list {
                        seed_dirs.insert(*parent_ino);
                    }
                    base_parents.insert(ino_change.ino, list);
                }
            }
        }

        let mut dir_parents: BTreeMap<u64, (u64, Vec<u8>)> = BTreeMap::new();
        let mut stack: Vec<u64> = seed_dirs.into_iter().collect();
        while let Some(cur) = stack.pop() {
            if cur == EXTENT_ROOT_INO || dir_parents.contains_key(&cur) {
                continue;
            }
            if let Some((parent, name)) = ov.dir_parents.get(&cur) {
                dir_parents.insert(cur, (*parent, name.clone()));
                if *parent != EXTENT_ROOT_INO && !dir_parents.contains_key(parent) {
                    stack.push(*parent);
                }
            }
        }

        Ok(ExtentOverlayPaths {
            changes,
            dir_parents,
            base_parents,
        })
    }

    /// Read regular file `ino`'s current bytes (overlay and base alike) at `offset`.
    pub fn read_overlay_file(&self, ino: u64, offset: u64, dst: &mut [u8]) -> Result<usize, Errno> {
        let fh = self
            .backing
            .overlay
            .lock()
            .unwrap()
            .live_files
            .get(&ino)
            .map(|e| Arc::clone(&e.fh))
            .ok_or(Errno::ENOENT)?;
        fh.read_at(offset, dst)
    }

    /// Read regular file `ino`'s current bytes at `offset`, reading from live overlay state
    /// when present and falling back to the read-only [`ExtentImageSource`] for untouched
    /// base files.
    pub fn read_file_bytes(&self, ino: u64, offset: u64, dst: &mut [u8]) -> Result<usize, Errno> {
        if dst.is_empty() {
            return Ok(0);
        }
        let fh = self
            .backing
            .overlay
            .lock()
            .unwrap()
            .live_files
            .get(&ino)
            .map(|e| Arc::clone(&e.fh));
        if let Some(fh) = fh {
            return fh.read_at(offset, dst);
        }
        if !Self::is_base_ino(ino) {
            return Err(Errno::ENOENT);
        }
        let Some(info) = self.backing.image.inode_info(ino)? else {
            return Err(Errno::ENOENT);
        };
        if !is_reg(info.mode) {
            return Err(Errno::EINVAL);
        }
        if offset >= info.size {
            return Ok(0);
        }
        let len = usize::try_from(info.size.saturating_sub(offset))
            .map_or(dst.len(), |n| n.min(dst.len()));
        let out = &mut dst[..len];
        let end = offset.saturating_add(len as u64);
        let extents = validate_and_sort_extents(self.backing.image.file_extents(ino)?)?;
        let mut pos = offset;
        let first = extents.partition_point(|e| e.file_offset.saturating_add(e.len) <= offset);
        for ext in extents[first..].iter().take_while(|e| e.file_offset < end) {
            let start = ext.file_offset.max(pos);
            let stop = ext.file_offset.saturating_add(ext.len).min(end);
            out[(pos - offset) as usize..(start - offset) as usize].fill(0);
            let slice = &mut out[(start - offset) as usize..(stop - offset) as usize];
            let blob_off = ext.blob_offset + (start - ext.file_offset);
            let n = self
                .backing
                .image
                .read_blob_range(ext.blob_id, blob_off, slice)?
                .min(slice.len());
            slice[n..].fill(0);
            pos = stop;
        }
        out[(pos - offset) as usize..].fill(0);
        Ok(len)
    }

    /// File contents owned by this root, including mapped orphans without a linked image inode.
    pub fn snapshot_file_inodes(&self) -> Vec<(Handle<FileContent>, Option<u64>)> {
        let ov = self.backing.overlay.lock().unwrap();
        ov.live_files
            .iter()
            .map(|(&ino, e)| (e.fh.fc, Some(ino)))
            .chain(ov.orphaned_fcs.iter().map(|&fc| (fc, None)))
            .collect()
    }

    /// Hold a base inode's page cache through mapping installation, including the
    /// first restore lookup before a guest pathname or descriptor references it.
    pub fn with_image_file<T>(
        &self,
        thread: &RegisteredThread,
        ino: u64,
        map: impl FnOnce(Handle<FileContent>) -> T,
    ) -> Result<T, Errno> {
        let info = self
            .backing
            .image
            .inode_info(ino)?
            .filter(|i| i.nlink != 0 && is_reg(i.mode))
            .ok_or(Errno::ENOENT)?;
        let (_, fc, _) = self
            .backing
            .get_or_create_base_file(thread, ino, info.size)?;
        let result = map(fc);
        self.backing
            .on_lookup_complete(thread, ino, FileKind::EXTENT_FILE);
        Ok(result)
    }

    /// Return the `Handle<FileContent>` currently attached to image/overlay inode `ino`, if any.
    pub fn file_content_for_ino(&self, ino: u64) -> Option<Handle<FileContent>> {
        self.backing
            .overlay
            .lock()
            .unwrap()
            .live_files
            .get(&ino)
            .map(|e| e.fh.fc)
    }

    /// Explicitly tear down all remaining `FileContent` rows and `ExtentFileStore`
    /// registrations owned by this mount (call after unmounting from `Vfs` when sharing
    /// an `MmManager` across mounts).
    ///
    /// Returns `Err(Errno::EBUSY)` if any `FileContent` is still mapped in an `AddressSpace`
    /// (those handles remain tracked and can be reclaimed by retrying `unmount` after `munmap`).
    pub fn unmount(&self, thread: &RegisteredThread) -> Result<(), Errno> {
        self.backing.unmount_all(thread)
    }
}
