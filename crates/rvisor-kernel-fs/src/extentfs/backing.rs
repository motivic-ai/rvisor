use super::OVERLAY_INO_BASE;
use super::file::{
    ExtentFileBacking, ExtentFileHandle, ExtentFileStore, ExtentFileWriteState, ExtentFsConfig,
    ExtentFsCounters, normalize_copyup_units, validate_and_sort_extents, validate_base_ino,
};
use super::host::FileContentHost;
use super::image::ExtentImageSource;
use crate::abi::{Dirent, S_IFREG, is_dir, is_reg, is_symlink};
use crate::fs::{
    BackingEntry, BackingMetaExtra, CreateInodeSpec, Filesystem, FsBacking, InodeMeta,
};
use crate::ops::FileKind;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::host;
use rvisor_kernel_core::kind::{Dentry, FileContent, Inode};
use rvisor_kernel_mm::FileBacking;
use rvisor_kernel_table::{Handle, OnlinePin, RegisteredThread};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex};

// ---------------------------------------------------------------------------
// Per-FS overlay state & `FsBacking` implementation
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug)]
pub(super) struct OverlayInodeMeta {
    pub(super) mode: u32,
    pub(super) uid: u32,
    pub(super) gid: u32,
    pub(super) size: u64,
    pub(super) atime_ns: u64,
    pub(super) mtime_ns: u64,
    pub(super) ctime_ns: u64,
    pub(super) meta_copied_up: bool,
}

#[derive(Clone)]
pub(super) struct LiveFileEntry {
    pub(super) backend_id: u64,
    pub(super) fh: Arc<ExtentFileHandle>,
    /// Currently materialized `Handle<Inode>` owning this live file entry, if any.
    pub(super) active_inode: Option<Handle<Inode>>,
    /// Number of in-flight `lookup_child_pinned` calls currently holding `(backend_id, fc)`
    /// between `lookup_with_thread` and `on_lookup_complete`.
    pub(super) in_flight_lookups: u32,
    /// Set when `on_inode_free_with_thread` observed `nlink == 0` while `in_flight_lookups > 0`,
    /// deferring teardown of a dirty unlinked base file until the final racing lookup exits.
    pub(super) pending_unlink_reclaim: bool,
}

type DirOverlayEntries = HashMap<Vec<u8>, (u64, Handle<Inode>)>;

#[derive(Default)]
pub(super) struct OverlayState {
    /// Whiteouts per directory `dir_ino`: child names hidden from the base image.
    pub(super) whiteouts: HashMap<u64, HashSet<Vec<u8>>>,
    /// Entries the overlay holds per directory `dir_ino` (created, linked or renamed there):
    /// `name -> (child ino, child inode)`, for [`ExtentFs::overlay_changes`].
    pub(super) entries: HashMap<u64, DirOverlayEntries>,
    /// Known base `(dir_ino, name)` entries discovered outside kernel locks so
    /// `on_entry_removed` / `on_entry_renamed` can check base presence with zero I/O.
    pub(super) known_base_entries: HashSet<(u64, Vec<u8>)>,
    /// Cached base child names per base directory `dir_ino` (populated outside `DentryRow` lock).
    pub(super) base_dir_names: HashMap<u64, Arc<Vec<Vec<u8>>>>,
    /// Live `Handle<Inode>` map for base inodes (preserves hardlink sharing).
    pub(super) base_inode_handles: HashMap<u64, Handle<Inode>>,
    /// Copied-up overlay metadata keyed by `ino`.
    pub(super) overlay_meta: HashMap<u64, OverlayInodeMeta>,
    /// Live regular-file handles keyed by `ino`.
    pub(super) live_files: HashMap<u64, LiveFileEntry>,
    /// Visited or overlay-created directory parent links: `dir_ino -> (parent_ino, name)`.
    pub(super) dir_parents: HashMap<u64, (u64, Vec<u8>)>,
    /// Materialized/touched non-directory base inode parent links:
    /// `base_ino -> {(parent_ino, name)}` (pruned on clean non-dirty eviction).
    pub(super) base_parents: HashMap<u64, BTreeSet<(u64, Vec<u8>)>>,
    /// Inode numbers whose `FileContent` is currently undergoing lock-free teardown
    /// (`destroy_file_content`); concurrent lookups/teardowns wait on `overlay_cv`.
    pub(super) tearing_down: HashSet<u64>,
    /// Unlinked (`nlink == 0`) or overlay `FileContent` handles that returned `EBUSY`
    /// because an active `mmap` still held a reverse-map reference; retried on subsequent
    /// teardowns and `ExtentFs::unmount`.
    pub(super) orphaned_fcs: Vec<Handle<FileContent>>,
}

impl OverlayState {
    fn take_entry(&mut self, dir_ino: u64, name: &[u8]) -> Option<(u64, Handle<Inode>)> {
        let names = self.entries.get_mut(&dir_ino)?;
        let entry = names.remove(name);
        if names.is_empty() {
            self.entries.remove(&dir_ino);
        }
        entry
    }
}

pub(super) struct ExtentFsBacking {
    pub(super) image: Arc<dyn ExtentImageSource>,
    pub(super) store: Arc<ExtentFileStore>,
    pub(super) content_host: Arc<dyn FileContentHost>,
    pub(super) counters: Arc<ExtentFsCounters>,
    pub(super) config: ExtentFsConfig,
    pub(super) next_prepared_ino: AtomicU64,
    pub(super) overlay: Mutex<OverlayState>,
    pub(super) overlay_cv: Condvar,
}

impl ExtentFsBacking {
    #[inline]
    pub(super) fn is_base_ino(ino: u64) -> bool {
        ino < OVERLAY_INO_BASE
    }

    pub(super) fn is_whiteout(&self, dir_ino: u64, name: &[u8]) -> bool {
        self.overlay
            .lock()
            .unwrap()
            .whiteouts
            .get(&dir_ino)
            .is_some_and(|s| s.contains(name))
    }

    pub(super) fn ensure_base_dir_names(&self, dir_ino: u64) -> Result<Arc<Vec<Vec<u8>>>, Errno> {
        if !Self::is_base_ino(dir_ino) {
            return Ok(Arc::new(Vec::new()));
        }
        if let Some(cached) = self.overlay.lock().unwrap().base_dir_names.get(&dir_ino) {
            return Ok(Arc::clone(cached));
        }
        let entries = self.image.readdir(dir_ino)?;
        for e in &entries {
            let _ = validate_base_ino(e.inode_id)?;
        }
        let names: Vec<Vec<u8>> = entries.iter().map(|e| e.name.clone()).collect();
        let arc = Arc::new(names);
        let mut ov = self.overlay.lock().unwrap();
        for e in &entries {
            ov.known_base_entries.insert((dir_ino, e.name.clone()));
        }
        ov.base_dir_names.insert(dir_ino, Arc::clone(&arc));
        Ok(arc)
    }

    pub(super) fn get_or_create_base_file(
        &self,
        thread: &RegisteredThread,
        ino: u64,
        base_size: u64,
    ) -> Result<(u64, Handle<FileContent>, bool), Errno> {
        {
            let mut ov = self.overlay.lock().unwrap();
            while ov.tearing_down.contains(&ino) {
                ov = self.overlay_cv.wait(ov).unwrap();
            }
            if let Some(entry) = ov.live_files.get_mut(&ino) {
                entry.in_flight_lookups = entry.in_flight_lookups.saturating_add(1);
                let dirty = entry.fh.is_dirty();
                return Ok((entry.backend_id, entry.fh.fc, dirty));
            }
        }

        // Load and defensively sort/validate base extents and construct `FileContent`
        // strictly outside `overlay` lock!
        let base_extents = validate_and_sort_extents(self.image.file_extents(ino)?)?;
        let units = normalize_copyup_units(&base_extents, self.config.max_copyup_extent_size);
        let backing: Arc<dyn FileBacking> = Arc::new(ExtentFileBacking {
            image: Arc::clone(&self.image),
            counters: Arc::clone(&self.counters),
            base_size,
            base_extents: base_extents.into(),
            readahead_pages: self.config.readahead_pages,
        });
        let fc = self
            .content_host
            .create_file_content(thread, base_size, Some(backing))?;

        let fh = Arc::new(ExtentFileHandle {
            is_base_file: true,
            fc,
            content_host: Arc::clone(&self.content_host),
            image: Arc::clone(&self.image),
            counters: Arc::clone(&self.counters),
            units,
            dirty: AtomicBool::new(false),
            write_state: Mutex::new(ExtentFileWriteState {
                copied_up_units: BTreeSet::new(),
                seen_writable: Vec::new(),
                base_valid_bytes: base_size,
            }),
        });

        let mut ov = self.overlay.lock().unwrap();
        while ov.tearing_down.contains(&ino) {
            ov = self.overlay_cv.wait(ov).unwrap();
        }
        if let Some(existing) = ov.live_files.get_mut(&ino) {
            existing.in_flight_lookups = existing.in_flight_lookups.saturating_add(1);
            let res = (existing.backend_id, existing.fh.fc, existing.fh.is_dirty());
            drop(ov);
            let _ = self.content_host.destroy_file_content(thread, fc);
            return Ok(res);
        }
        let backend_id = self.store.register(Arc::clone(&fh));
        ov.live_files.insert(
            ino,
            LiveFileEntry {
                backend_id,
                fh,
                active_inode: None,
                in_flight_lookups: 1,
                pending_unlink_reclaim: false,
            },
        );
        Ok((backend_id, fc, false))
    }

    pub(super) fn finish_teardown_entry(
        &self,
        thread: &RegisteredThread,
        ino: u64,
        entry: LiveFileEntry,
        extra_backend_id: u64,
        keep_on_ebusy: bool,
    ) {
        let bid = entry.backend_id;
        let fc = entry.fh.fc;
        match self.content_host.destroy_file_content(thread, fc) {
            Ok(()) => {
                {
                    let mut ov = self.overlay.lock().unwrap();
                    if Self::is_base_ino(ino) && !ov.overlay_meta.contains_key(&ino) {
                        ov.base_parents.remove(&ino);
                    }
                    ov.tearing_down.remove(&ino);
                }
                self.overlay_cv.notify_all();
                let _ = self.store.unregister(bid);
                if extra_backend_id != 0 && extra_backend_id != bid {
                    let _ = self.store.unregister(extra_backend_id);
                }
            }
            Err(Errno::EBUSY) => {
                if keep_on_ebusy {
                    // Still actively mapped via `mmap` in an AddressSpace and still linked
                    // in the base image: restore `live_files` entry so re-opening shares `fc`.
                    {
                        let mut ov = self.overlay.lock().unwrap();
                        ov.live_files.insert(ino, entry);
                        ov.tearing_down.remove(&ino);
                    }
                    self.overlay_cv.notify_all();
                } else {
                    // Unlinked (`nlink == 0`) or overlay file still mapped via `mmap`:
                    // no open FD or inode references `bid` anymore, so unregister `bid`
                    // and defer `fc` destruction until `munmap` + next teardown/unmount.
                    {
                        let mut ov = self.overlay.lock().unwrap();
                        ov.orphaned_fcs.push(fc);
                        ov.tearing_down.remove(&ino);
                    }
                    self.overlay_cv.notify_all();
                    let _ = self.store.unregister(bid);
                    if extra_backend_id != 0 && extra_backend_id != bid {
                        let _ = self.store.unregister(extra_backend_id);
                    }
                }
            }
            Err(_) => {
                {
                    let mut ov = self.overlay.lock().unwrap();
                    ov.tearing_down.remove(&ino);
                }
                self.overlay_cv.notify_all();
                let _ = self.store.unregister(bid);
                if extra_backend_id != 0 && extra_backend_id != bid {
                    let _ = self.store.unregister(extra_backend_id);
                }
            }
        }
    }

    pub(super) fn drain_orphaned_fcs(&self, thread: &RegisteredThread) -> usize {
        let fcs = {
            let mut ov = self.overlay.lock().unwrap();
            if ov.orphaned_fcs.is_empty() {
                return 0;
            }
            core::mem::take(&mut ov.orphaned_fcs)
        };
        let mut still_busy = Vec::new();
        for fc in fcs {
            if matches!(
                self.content_host.destroy_file_content(thread, fc),
                Err(Errno::EBUSY)
            ) {
                still_busy.push(fc);
            }
        }
        let rem = still_busy.len();
        if !still_busy.is_empty() {
            self.overlay.lock().unwrap().orphaned_fcs.extend(still_busy);
        }
        rem
    }

    pub(super) fn unmount_all(&self, thread: &RegisteredThread) -> Result<(), Errno> {
        let (drained, mut orphan_fcs) = {
            let mut ov = self.overlay.lock().unwrap();
            while !ov.tearing_down.is_empty() {
                ov = self.overlay_cv.wait(ov).unwrap();
            }
            ov.base_inode_handles.clear();
            ov.overlay_meta.clear();
            ov.entries.clear();
            ov.dir_parents.clear();
            ov.base_parents.clear();
            let live: Vec<LiveFileEntry> = ov.live_files.drain().map(|(_, v)| v).collect();
            let orphans = core::mem::take(&mut ov.orphaned_fcs);
            (live, orphans)
        };

        let mut still_busy = Vec::new();
        for entry in drained {
            let _ = self.store.unregister(entry.backend_id);
            if matches!(
                self.content_host.destroy_file_content(thread, entry.fh.fc),
                Err(Errno::EBUSY)
            ) {
                still_busy.push(entry.fh.fc);
            }
        }
        for fc in orphan_fcs.drain(..) {
            if matches!(
                self.content_host.destroy_file_content(thread, fc),
                Err(Errno::EBUSY)
            ) {
                still_busy.push(fc);
            }
        }
        if !still_busy.is_empty() {
            self.overlay.lock().unwrap().orphaned_fcs.extend(still_busy);
            return Err(Errno::EBUSY);
        }
        Ok(())
    }

    pub(super) fn cleanup_all_registered(&self) {
        let drained: Vec<LiveFileEntry> = {
            let mut ov = self.overlay.lock().unwrap();
            ov.live_files.drain().map(|(_, v)| v).collect()
        };
        for entry in drained {
            let _ = self.store.unregister(entry.backend_id);
        }
    }
}

impl FsBacking for ExtentFsBacking {
    fn usage(&self) -> crate::fs::FsUsage {
        // ExtentFs has a writable copy-on-write overlay without a hard disk quota;
        // report 256 MiB / 65,536 inodes free (matching unlimited TmpFs) so tools
        // like `apt-get` that check `statfs` free space before downloading succeed.
        crate::fs::FsUsage {
            total_bytes: 256 * 1024 * 1024,
            free_bytes: 256 * 1024 * 1024,
            total_inodes: 65_536,
            free_inodes: 65_536,
        }
    }

    fn supports_lookup_miss(&self) -> bool {
        true
    }

    fn lookup_with_thread(
        &self,
        thread: &RegisteredThread,
        parent_ino: u64,
        name: &[u8],
    ) -> Result<Option<(BackingEntry, BackingMetaExtra)>, Errno> {
        if !Self::is_base_ino(parent_ino) || self.is_whiteout(parent_ino, name) {
            return Ok(None);
        }

        let Some(child_id) = self.image.lookup_child(parent_ino, name)? else {
            return Ok(None);
        };
        let child_id = validate_base_ino(child_id)?;

        let Some(info) = self.image.inode_info(child_id)? else {
            return Ok(None);
        };
        let _ = validate_base_ino(info.id)?;
        if info.id != child_id {
            return Err(Errno::EIO);
        }

        let (existing_inode, meta_override) = {
            let mut ov = self.overlay.lock().unwrap();
            ov.known_base_entries.insert((parent_ino, name.to_vec()));
            if is_dir(info.mode) {
                ov.dir_parents.insert(child_id, (parent_ino, name.to_vec()));
            } else {
                ov.base_parents
                    .entry(child_id)
                    .or_default()
                    .insert((parent_ino, name.to_vec()));
            }
            (
                ov.base_inode_handles.get(&child_id).copied(),
                ov.overlay_meta.get(&child_id).copied(),
            )
        };

        let (file_kind, backend_id, content, symlink_target, is_dirty_file) = if is_reg(info.mode) {
            let (bid, fc, dirty) = self.get_or_create_base_file(thread, child_id, info.size)?;
            (FileKind::EXTENT_FILE, bid, fc, None, dirty)
        } else if is_dir(info.mode) {
            (FileKind::DIRECTORY, 0, Handle::INVALID, None, false)
        } else if is_symlink(info.mode) {
            let target = self.image.read_symlink(child_id)?;
            (FileKind::SYMLINK, 0, Handle::INVALID, Some(target), false)
        } else {
            (FileKind::CHAR_DEV, 0, Handle::INVALID, None, false)
        };

        let (mode, uid, gid, size, atime_ns, mtime_ns, ctime_ns, evictable) = match meta_override {
            Some(om) => {
                let cur_size = if is_reg(info.mode) && content.is_valid() {
                    self.content_host.file_size(content).unwrap_or(om.size)
                } else {
                    om.size
                };
                (
                    om.mode,
                    om.uid,
                    om.gid,
                    cur_size,
                    Some(om.atime_ns),
                    Some(om.mtime_ns),
                    Some(om.ctime_ns),
                    Some(false),
                )
            }
            None => {
                let ts = if info.mtime_ns != 0 {
                    Some(info.mtime_ns)
                } else {
                    None
                };
                let cur_size = if is_reg(info.mode) && content.is_valid() {
                    self.content_host.file_size(content).unwrap_or(info.size)
                } else {
                    info.size
                };
                (
                    info.mode,
                    info.uid,
                    info.gid,
                    cur_size,
                    ts,
                    ts,
                    ts,
                    Some(!is_dirty_file),
                )
            }
        };

        let entry = BackingEntry {
            ino: child_id,
            mode,
            uid,
            gid,
            nlink: info.nlink.max(1),
            size,
            rdev: info.rdev,
            file_kind,
            backend_id,
            symlink_target,
        };
        let extra = BackingMetaExtra {
            atime_ns,
            mtime_ns,
            ctime_ns,
            content,
            existing_inode,
            evictable,
        };
        Ok(Some((entry, extra)))
    }

    fn is_hidden_in_backing(&self, parent_ino: u64, name: &[u8]) -> bool {
        Self::is_base_ino(parent_ino) && self.is_whiteout(parent_ino, name)
    }

    fn register_or_get_inode(
        &self,
        pin: &OnlinePin<'_>,
        fs: &Filesystem,
        ino: u64,
        candidate: Handle<Inode>,
    ) -> Option<Handle<Inode>> {
        if !Self::is_base_ino(ino) {
            return None;
        }
        let mut ov = self.overlay.lock().unwrap();
        if let Some(&existing) = ov.base_inode_handles.get(&ino)
            && fs.try_pin_inode(pin, existing)
        {
            return Some(existing);
        }
        ov.base_inode_handles.insert(ino, candidate);
        if let Some(entry) = ov.live_files.get_mut(&ino) {
            entry.active_inode = Some(candidate);
            entry.pending_unlink_reclaim = false;
        }
        None
    }

    fn on_lookup_complete(&self, thread: &RegisteredThread, ino: u64, file_kind: FileKind) {
        if file_kind != FileKind::EXTENT_FILE || !Self::is_base_ino(ino) {
            return;
        }
        let aborted_entry = {
            let mut ov = self.overlay.lock().unwrap();
            if let Some(entry) = ov.live_files.get_mut(&ino) {
                entry.in_flight_lookups = entry.in_flight_lookups.saturating_sub(1);
                let pending_unlink = entry.pending_unlink_reclaim;
                if entry.in_flight_lookups == 0
                    && entry.active_inode.is_none()
                    && (pending_unlink || !entry.fh.is_dirty())
                    && !ov.tearing_down.contains(&ino)
                {
                    if pending_unlink {
                        ov.overlay_meta.remove(&ino);
                    }
                    let removed = ov.live_files.remove(&ino);
                    if removed.is_some() {
                        ov.tearing_down.insert(ino);
                    }
                    removed.map(|e| (e, pending_unlink))
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some((entry, pending_unlink)) = aborted_entry {
            self.finish_teardown_entry(thread, ino, entry, 0, !pending_unlink);
            let _ = self.drain_orphaned_fcs(thread);
        }
    }

    fn readdir_entries(
        &self,
        _thread: &RegisteredThread,
        dir_ino: u64,
        cached: &[Dirent],
    ) -> Result<Option<Vec<Dirent>>, Errno> {
        if !Self::is_base_ino(dir_ino) {
            return Ok(None);
        }
        let base_entries = self.image.readdir(dir_ino)?;
        for e in &base_entries {
            let _ = validate_base_ino(e.inode_id)?;
        }
        let mut seen: HashSet<Vec<u8>> = cached.iter().map(|d| d.name.clone()).collect();
        let mut merged: Vec<Dirent> = cached.to_vec();

        let whiteouts_copy: HashSet<Vec<u8>> = {
            let mut ov = self.overlay.lock().unwrap();
            let names: Vec<Vec<u8>> = base_entries.iter().map(|e| e.name.clone()).collect();
            for e in &base_entries {
                ov.known_base_entries.insert((dir_ino, e.name.clone()));
            }
            ov.base_dir_names.insert(dir_ino, Arc::new(names));
            ov.whiteouts.get(&dir_ino).cloned().unwrap_or_default()
        };

        for entry in base_entries {
            if whiteouts_copy.contains(&entry.name) || !seen.insert(entry.name.clone()) {
                continue;
            }
            merged.push(Dirent {
                ino: entry.inode_id,
                d_type: entry.d_type,
                name: entry.name,
            });
        }
        Ok(Some(merged))
    }

    fn prepare_regular_file(
        &self,
        thread: &RegisteredThread,
        mode_perms: u32,
    ) -> Result<Option<(CreateInodeSpec, Handle<FileContent>)>, Errno> {
        let ino = self.next_prepared_ino.fetch_add(1, Ordering::Relaxed);
        let fc = self.content_host.create_file_content(thread, 0, None)?;
        let fh = Arc::new(ExtentFileHandle {
            is_base_file: false,
            fc,
            content_host: Arc::clone(&self.content_host),
            image: Arc::clone(&self.image),
            counters: Arc::clone(&self.counters),
            units: Arc::from([]),
            dirty: AtomicBool::new(true),
            write_state: Mutex::new(ExtentFileWriteState {
                copied_up_units: BTreeSet::new(),
                seen_writable: Vec::new(),
                base_valid_bytes: 0,
            }),
        });
        let backend_id = self.store.register(Arc::clone(&fh));
        self.overlay.lock().unwrap().live_files.insert(
            ino,
            LiveFileEntry {
                backend_id,
                fh,
                active_inode: None,
                in_flight_lookups: 0,
                pending_unlink_reclaim: false,
            },
        );

        let spec = CreateInodeSpec {
            mode: S_IFREG | (mode_perms & 0o7777),
            uid: 0,
            gid: 0,
            rdev: 0,
            file_kind: FileKind::EXTENT_FILE,
            backend_id,
            size: 0,
            symlink_target: None,
            evictable: Some(false),
            explicit_ino: Some(ino),
            content: fc,
        };
        Ok(Some((spec, fc)))
    }

    fn abort_regular_file(
        &self,
        thread: &RegisteredThread,
        spec: &CreateInodeSpec,
        content: Handle<FileContent>,
    ) {
        if let Some(ino) = spec.explicit_ino {
            self.overlay.lock().unwrap().live_files.remove(&ino);
        }
        let _ = self.store.unregister(spec.backend_id);
        if content.is_valid() {
            let _ = self.content_host.destroy_file_content(thread, content);
        }
    }

    fn exists_in_backing(&self, parent_ino: u64, name: &[u8]) -> Result<bool, Errno> {
        if !Self::is_base_ino(parent_ino) || self.is_whiteout(parent_ino, name) {
            return Ok(false);
        }
        if let Some(child_id) = self.image.lookup_child(parent_ino, name)? {
            let _ = validate_base_ino(child_id)?;
            self.overlay
                .lock()
                .unwrap()
                .known_base_entries
                .insert((parent_ino, name.to_vec()));
            return Ok(true);
        }
        Ok(false)
    }

    fn prepare_dir_emptiness(&self, dir_ino: u64) -> Result<(), Errno> {
        if Self::is_base_ino(dir_ino) {
            let _ = self.ensure_base_dir_names(dir_ino)?;
        }
        Ok(())
    }

    fn dir_has_live_backing_children(&self, dir_ino: u64) -> Result<bool, Errno> {
        if !Self::is_base_ino(dir_ino) {
            return Ok(false);
        }
        let ov = self.overlay.lock().unwrap();
        let Some(names) = ov.base_dir_names.get(&dir_ino) else {
            return Ok(false);
        };
        let whiteouts = ov.whiteouts.get(&dir_ino);
        for name in names.iter() {
            if !whiteouts.is_some_and(|w| w.contains(name)) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn on_entry_created(
        &self,
        parent_ino: u64,
        name: &[u8],
        child_ino: u64,
        child_inode: Handle<Inode>,
        mode: u32,
        _backend_id: u64,
    ) {
        let mut ov = self.overlay.lock().unwrap();
        if let Some(wset) = ov.whiteouts.get_mut(&parent_ino) {
            wset.remove(name);
            if wset.is_empty() {
                ov.whiteouts.remove(&parent_ino);
            }
        }
        ov.entries
            .entry(parent_ino)
            .or_default()
            .insert(name.to_vec(), (child_ino, child_inode));
        if is_dir(mode) {
            ov.dir_parents
                .insert(child_ino, (parent_ino, name.to_vec()));
        } else if Self::is_base_ino(child_ino) {
            ov.base_parents
                .entry(child_ino)
                .or_default()
                .insert((parent_ino, name.to_vec()));
        }
        if !Self::is_base_ino(child_ino)
            && let Some(entry) = ov.live_files.get_mut(&child_ino)
        {
            entry.active_inode = Some(child_inode);
        }
    }

    fn on_entry_removed(&self, parent_ino: u64, name: &[u8], child_ino: u64, is_dir_flag: bool) {
        let mut ov = self.overlay.lock().unwrap();
        ov.take_entry(parent_ino, name);
        if is_dir_flag {
            if ov
                .dir_parents
                .get(&child_ino)
                .is_some_and(|(p, n)| *p == parent_ino && n.as_slice() == name)
            {
                ov.dir_parents.remove(&child_ino);
            }
        } else if Self::is_base_ino(child_ino)
            && let Some(parents) = ov.base_parents.get_mut(&child_ino)
        {
            parents.remove(&(parent_ino, name.to_vec()));
            if parents.is_empty() {
                ov.base_parents.remove(&child_ino);
            }
        }
        if !Self::is_base_ino(parent_ino) {
            return;
        }
        if ov.known_base_entries.contains(&(parent_ino, name.to_vec())) {
            let inserted = ov
                .whiteouts
                .entry(parent_ino)
                .or_default()
                .insert(name.to_vec());
            if inserted {
                self.counters
                    .whiteouts_created
                    .fetch_add(1, Ordering::AcqRel);
            }
        }
    }

    fn on_entry_renamed(
        &self,
        old_parent_ino: u64,
        old_name: &[u8],
        new_parent_ino: u64,
        new_name: &[u8],
        moved_ino: u64,
        replaced_ino: Option<u64>,
        is_dir_flag: bool,
    ) {
        let mut ov = self.overlay.lock().unwrap();
        let moved = ov
            .take_entry(old_parent_ino, old_name)
            .map(|(_, h)| h)
            .or_else(|| ov.base_inode_handles.get(&moved_ino).copied())
            .unwrap_or(Handle::INVALID);
        ov.entries
            .entry(new_parent_ino)
            .or_default()
            .insert(new_name.to_vec(), (moved_ino, moved));
        if is_dir_flag {
            ov.dir_parents
                .insert(moved_ino, (new_parent_ino, new_name.to_vec()));
            if let Some(rep) = replaced_ino
                && ov
                    .dir_parents
                    .get(&rep)
                    .is_some_and(|(p, n)| *p == new_parent_ino && n.as_slice() == new_name)
            {
                ov.dir_parents.remove(&rep);
            }
        } else {
            if Self::is_base_ino(moved_ino) {
                if let Some(parents) = ov.base_parents.get_mut(&moved_ino) {
                    parents.remove(&(old_parent_ino, old_name.to_vec()));
                }
                ov.base_parents
                    .entry(moved_ino)
                    .or_default()
                    .insert((new_parent_ino, new_name.to_vec()));
            }
            if let Some(rep) = replaced_ino
                && Self::is_base_ino(rep)
                && let Some(parents) = ov.base_parents.get_mut(&rep)
            {
                parents.remove(&(new_parent_ino, new_name.to_vec()));
                if parents.is_empty() {
                    ov.base_parents.remove(&rep);
                }
            }
        }
        // Record whiteout at source if `(old_parent_ino, old_name)` belongs to the base image.
        if Self::is_base_ino(old_parent_ino)
            && ov
                .known_base_entries
                .contains(&(old_parent_ino, old_name.to_vec()))
        {
            let inserted = ov
                .whiteouts
                .entry(old_parent_ino)
                .or_default()
                .insert(old_name.to_vec());
            if inserted {
                self.counters
                    .whiteouts_created
                    .fetch_add(1, Ordering::AcqRel);
            }
        }
        // Clear any whiteout at destination since a live non-evictable dentry now sits there.
        if let Some(wset) = ov.whiteouts.get_mut(&new_parent_ino) {
            wset.remove(new_name);
            if wset.is_empty() {
                ov.whiteouts.remove(&new_parent_ino);
            }
        }
    }

    fn on_metadata_changed(
        &self,
        thread: &RegisteredThread,
        fs: &Filesystem,
        ino: u64,
        dentry: Option<Handle<Dentry>>,
        meta: &InodeMeta,
    ) {
        let mut ov = self.overlay.lock().unwrap();
        let entry = ov.overlay_meta.entry(ino).or_insert(OverlayInodeMeta {
            mode: meta.mode,
            uid: meta.uid,
            gid: meta.gid,
            size: meta.size,
            atime_ns: meta.atime_ns,
            mtime_ns: meta.mtime_ns,
            ctime_ns: meta.ctime_ns,
            meta_copied_up: false,
        });
        entry.mode = meta.mode;
        entry.uid = meta.uid;
        entry.gid = meta.gid;
        entry.size = meta.size;
        entry.atime_ns = meta.atime_ns;
        entry.mtime_ns = meta.mtime_ns;
        entry.ctime_ns = meta.ctime_ns;
        if Self::is_base_ino(ino) && !entry.meta_copied_up {
            entry.meta_copied_up = true;
            self.counters
                .metadata_copyups
                .fetch_add(1, Ordering::AcqRel);
        }
        drop(ov);

        if let Some(d) = dentry {
            fs.set_dentry_evictable(thread, d, false);
        }
    }

    fn truncate_inode(
        &self,
        _thread: &RegisteredThread,
        fs: &Filesystem,
        inode: Handle<Inode>,
        ino: u64,
        backend_id: u64,
        new_len: u64,
    ) -> Result<bool, Errno> {
        let Some(fh) = self.store.get(backend_id) else {
            return Ok(false);
        };
        fh.truncate(new_len)?;
        let now = host().realtime_nanos();
        let meta = fs.update_inode_meta(inode, |m| {
            m.size = fh.file_size().unwrap_or(new_len);
            m.mtime_ns = now;
            m.ctime_ns = now;
            *m
        })?;
        let mut ov = self.overlay.lock().unwrap();
        let entry = ov.overlay_meta.entry(ino).or_insert(OverlayInodeMeta {
            mode: meta.mode,
            uid: meta.uid,
            gid: meta.gid,
            size: meta.size,
            atime_ns: meta.atime_ns,
            mtime_ns: meta.mtime_ns,
            ctime_ns: meta.ctime_ns,
            meta_copied_up: false,
        });
        entry.size = meta.size;
        entry.mtime_ns = now;
        entry.ctime_ns = now;
        Ok(true)
    }

    fn on_inode_free_with_thread(
        &self,
        thread: &RegisteredThread,
        ino: u64,
        inode: Handle<Inode>,
        _file_kind: FileKind,
        backend_id: u64,
        nlink: u32,
    ) {
        let is_base = Self::is_base_ino(ino);
        let keep_on_ebusy = is_base && nlink > 0;
        let maybe_destroy = {
            let mut ov = self.overlay.lock().unwrap();
            while ov.tearing_down.contains(&ino) {
                ov = self.overlay_cv.wait(ov).unwrap();
            }
            if ov.base_inode_handles.get(&ino) == Some(&inode) {
                ov.base_inode_handles.remove(&ino);
            }
            if !is_base || nlink == 0 {
                ov.overlay_meta.remove(&ino);
            }
            let should_reclaim = if let Some(entry) = ov.live_files.get_mut(&ino) {
                if entry.active_inode == Some(inode) {
                    entry.active_inode = None;
                }
                if entry.active_inode.is_some() || entry.in_flight_lookups > 0 {
                    if nlink == 0 && entry.active_inode.is_none() {
                        entry.pending_unlink_reclaim = true;
                    }
                    false
                } else if is_base && nlink > 0 {
                    // Cache eviction of a still-linked base file: reclaim ONLY if clean
                    // (consulting both `ExtentFileHandle::dirty` and `has_dirty_pages`!).
                    !entry.fh.is_dirty()
                } else {
                    // Permanently unlinked (`nlink == 0`, including modified base files!)
                    // or freed overlay file: always reclaim!
                    true
                }
            } else {
                false
            };
            // Prune `base_parents` only when permanently unlinked (`nlink == 0`) or
            // when a clean non-file/non-live base inode is evicted immediately. For
            // live base files undergoing `finish_teardown_entry`, wait until
            // `destroy_file_content` succeeds so an `EBUSY` (`MAP_SHARED`-mapped)
            // eviction preserves `base_parents` for future mmap dirty writes.
            if is_base {
                let has_live = ov.live_files.contains_key(&ino);
                let has_overlay_meta = ov.overlay_meta.contains_key(&ino);
                if nlink == 0 || (!has_live && !has_overlay_meta) {
                    ov.base_parents.remove(&ino);
                }
            }

            if should_reclaim {
                let removed = ov.live_files.remove(&ino);
                if removed.is_some() {
                    ov.tearing_down.insert(ino);
                }
                removed
            } else {
                None
            }
        };

        if let Some(entry) = maybe_destroy {
            self.finish_teardown_entry(thread, ino, entry, backend_id, keep_on_ebusy);
        }
        let _ = self.drain_orphaned_fcs(thread);
    }
}

impl Drop for ExtentFsBacking {
    fn drop(&mut self) {
        self.cleanup_all_registered();
    }
}
