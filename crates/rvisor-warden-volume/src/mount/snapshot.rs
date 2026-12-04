use std::collections::HashSet;
use std::sync::{Condvar, Mutex};

use rvisor_protocol::{JobId, PlacementEpoch};

use crate::cache::{ActiveFileLease, DirtyPage, InodeCacheEntry, PAGE_SIZE, VolumeCacheState};
use crate::dir_lease::{DirLeaseManager, LocalLookupResult};
use crate::error::VolumeClientError;
use crate::proto::{DirBatchOp, HeldLease};
use crate::session::VolumeSession;
use crate::snapshot::{
    SnapshotDirtyExtent, SnapshotDirtyInode, SnapshotFileLease, SnapshotInodeLocks,
    SnapshotOpenHandle, VOLUME_SNAPSHOT_VERSION, VolumeMountSnapshot,
};
use crate::transport::{BlobReader, BlobUploader, VolumeTransport};

use super::recall_state::LeaseRecallState;
use super::{MountConfig, SharedVolumeMount, placeholder_regular_attr};

impl<T: VolumeTransport, U: BlobUploader, R: BlobReader> SharedVolumeMount<T, U, R> {
    // -----------------------------------------------------------------------
    // Clone & Resume snapshot state (`A:F9.4`, `contracts.md` section 3)
    // -----------------------------------------------------------------------

    /// Export volume reference, held lease epochs, local locks, open handles, and unpublished
    /// dirty deltas carrying their base extent versions for inclusion in a sandbox manifest.
    pub fn export_mount_state(&self) -> VolumeMountSnapshot {
        let session_info = self.session.info();
        let held_dir_leases = self.dir_leases.export_snapshot();

        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let mut held_file_leases = Vec::new();
        let mut dirty_inodes = Vec::new();
        let mut local_locks = Vec::new();

        for (&inode, entry) in &cache.inodes {
            if let Some(lease) = entry.lease {
                held_file_leases.push(SnapshotFileLease {
                    inode,
                    mode: lease.mode,
                    epoch: lease.epoch,
                });
            }
            if entry.needs_publish() {
                let dirty_extents = entry
                    .dirty_pages
                    .iter()
                    .map(|(&file_offset, p)| SnapshotDirtyExtent {
                        file_offset,
                        data: p.data.clone(),
                        valid_len: p.valid_len,
                        base_extent_version: p.base_version,
                        strict_version_check: p.strict_version_check,
                    })
                    .collect();
                dirty_inodes.push(SnapshotDirtyInode {
                    inode,
                    attr: entry.attr.clone(),
                    local_size: entry.local_size,
                    dirty_mtime_unix_ms: entry.dirty_mtime_unix_ms,
                    dirty_extents,
                });
            }
            if !entry.local_locks.is_empty() {
                local_locks.push(SnapshotInodeLocks {
                    inode,
                    locks: entry.local_locks.export_locks(),
                });
            }
        }

        held_file_leases.sort_by_key(|l| l.inode);
        dirty_inodes.sort_by_key(|d| d.inode);
        local_locks.sort_by_key(|l| l.inode);

        let mut open_handles: Vec<SnapshotOpenHandle> = cache
            .handles
            .iter()
            .map(|(&handle, open)| {
                let has_writable_shared_mmap = cache
                    .inodes
                    .get(&open.inode)
                    .is_some_and(|e| e.writable_shared_mmaps > 0);
                SnapshotOpenHandle {
                    handle,
                    inode: open.inode,
                    flags: open.flags,
                    has_writable_shared_mmap,
                }
            })
            .collect();
        open_handles.sort_by_key(|h| h.handle);

        VolumeMountSnapshot {
            version: VOLUME_SNAPSHOT_VERSION,
            volume_id: session_info.volume_id,
            job_id: session_info.job_id,
            placement_epoch: session_info.placement_epoch,
            next_seq: session_info.next_seq,
            fsync_mode: self.config.fsync_mode,
            held_file_leases,
            held_dir_leases,
            dirty_inodes,
            local_locks,
            open_handles,
            next_handle: cache.next_handle,
        }
    }

    /// Restore a mount in **Resume** mode (stop/resume, move, or warden upgrade).
    ///
    /// Keeps the sandbox's `job_id`, held file/directory leases, local locks, and unpublished
    /// dirty extents, opens a fresh session at `new_epoch`, and re-presents all held leases.
    /// Any leases the service reports as revoked are cleanly reconciled without losing dirty data.
    pub fn restore_resume(
        state: &VolumeMountSnapshot,
        new_epoch: PlacementEpoch,
        transport: T,
        uploader: U,
        reader: R,
    ) -> Result<(Self, Vec<HeldLease>), VolumeClientError> {
        let mut config = MountConfig::new(state.volume_id, state.job_id, new_epoch)
            .with_fsync_mode(state.fsync_mode);
        config.placement_epoch = new_epoch;

        let initial_leases = state.held_leases();
        let (session, revoked_leases) = VolumeSession::open_with_options(
            state.volume_id,
            state.job_id,
            new_epoch,
            initial_leases,
            transport,
            config.max_reconnect_retries,
            state.next_seq.max(1),
        )?;

        let mut revoked_files = HashSet::new();
        let mut revoked_dirs = HashSet::new();
        for r in &revoked_leases {
            match *r {
                HeldLease::File { inode, .. } => {
                    revoked_files.insert(inode);
                }
                HeldLease::Dir { dir_inode, .. } => {
                    revoked_dirs.insert(dir_inode);
                }
            }
        }

        let dir_leases = DirLeaseManager::new(config.dir_lease);
        dir_leases.restore_from_snapshot(&state.held_dir_leases, &revoked_dirs)?;

        let mut cache_state = VolumeCacheState::new();
        cache_state.next_handle = state.next_handle.max(1);

        // Seed pending names before restoring dirty inodes and opening handles.
        for dl in &state.held_dir_leases {
            if revoked_dirs.contains(&dl.root_dir) {
                continue;
            }
            for op in &dl.pending_ops {
                if let DirBatchOp::Symlink {
                    parent,
                    name,
                    inode,
                    ..
                }
                | DirBatchOp::Mkdir {
                    parent,
                    name,
                    inode,
                    ..
                }
                | DirBatchOp::CreateFile {
                    parent,
                    name,
                    inode,
                    ..
                } = op
                    && let LocalLookupResult::Hit(attr) = dir_leases.lookup_local(*parent, name)
                    && attr.inode == *inode
                {
                    cache_state
                        .inodes
                        .insert(*inode, InodeCacheEntry::new(attr, Vec::new()));
                }
            }
        }

        // Rebuild dirty inodes.
        let mut restored_dirty_inodes = HashSet::new();
        for di in &state.dirty_inodes {
            restored_dirty_inodes.insert(di.inode);
            let mut entry = InodeCacheEntry::new(di.attr.clone(), Vec::new());
            entry.local_size = di.local_size;
            entry.dirty_mtime_unix_ms = di.dirty_mtime_unix_ms;
            if di.dirty_extents.is_empty() {
                // `export_mount_state` emits a `SnapshotDirtyInode` only when
                // `entry.has_unpublished_state()`, so an empty `dirty_extents` list unambiguously
                // identifies a size-only unpublished inode even if its directory lease was
                // revoked before snapshot or during `restore_resume`.
                entry.unpublished_size = true;
            }
            for de in &di.dirty_extents {
                let mut page_buf = vec![0u8; PAGE_SIZE];
                let copy_len = de.data.len().min(PAGE_SIZE);
                page_buf[..copy_len].copy_from_slice(&de.data[..copy_len]);
                entry.dirty_pages.insert(
                    de.file_offset,
                    DirtyPage {
                        data: page_buf,
                        valid_len: de.valid_len.min(PAGE_SIZE as u32),
                        base_version: de.base_extent_version,
                        strict_version_check: de.strict_version_check,
                        write_gen: entry.next_page_gen,
                        dirty_ranges: Vec::new(),
                        subpage_ranges_exact: false,
                        last_snapshot_gen: 0,
                    },
                );
                entry.next_page_gen += 1;
            }
            cache_state.inodes.insert(di.inode, entry);
        }

        // Restore surviving file leases (and mark revoked ones cleanly).
        for fl in &state.held_file_leases {
            let entry = cache_state.inodes.entry(fl.inode).or_insert_with(|| {
                InodeCacheEntry::new(placeholder_regular_attr(fl.inode), Vec::new())
            });
            if revoked_files.contains(&fl.inode) {
                entry.mark_lease_revoked_preserve_dirty();
            } else {
                entry.lease = Some(ActiveFileLease {
                    mode: fl.mode,
                    epoch: fl.epoch,
                    recalling: false,
                });
            }
        }

        // Restore local locks on surviving exclusive leases.
        for ll in &state.local_locks {
            if !revoked_files.contains(&ll.inode)
                && let Some(entry) = cache_state.inodes.get_mut(&ll.inode)
                && entry.has_active_exclusive_lease()
            {
                entry.local_locks.import_locks(&ll.locks);
            }
        }

        // Restore open handles.
        for oh in &state.open_handles {
            cache_state.handles.insert(
                oh.handle,
                crate::cache::OpenFileEntry {
                    inode: oh.inode,
                    flags: oh.flags,
                },
            );
            let entry = cache_state.inodes.entry(oh.inode).or_insert_with(|| {
                InodeCacheEntry::new(placeholder_regular_attr(oh.inode), Vec::new())
            });
            if oh.flags.read {
                entry.open_read_handles += 1;
            }
            if oh.flags.write {
                entry.open_write_handles += 1;
            }
            if oh.has_writable_shared_mmap && entry.has_active_exclusive_lease() {
                entry.writable_shared_mmaps += 1;
            }
        }

        for dl in &state.held_dir_leases {
            if revoked_dirs.contains(&dl.root_dir) {
                continue;
            }
            for op in &dl.pending_ops {
                if let DirBatchOp::CreateFile { inode, .. } | DirBatchOp::Symlink { inode, .. } = op
                    && let Some(entry) = cache_state.inodes.get_mut(inode)
                {
                    entry.created_under_dir_lease = Some(dl.root_dir);
                    if restored_dirty_inodes.contains(inode) {
                        entry.unpublished_size = true;
                    }
                }
            }
        }

        let mount = Self {
            config,
            session,
            uploader,
            reader,
            cache: Mutex::new(cache_state),
            dir_leases,
            #[cfg(test)]
            before_cache_insert: Mutex::new(None),
            recall_state: Mutex::new(LeaseRecallState::default()),
            recall_done_cv: Condvar::new(),
        };
        Ok((mount, revoked_leases))
    }

    /// Restore a mount in **Clone** mode (create from template or fork, `A:F9.4`).
    ///
    /// - Assigns `new_job_id` and opens a fresh session at `new_epoch` with **NO** leases.
    /// - Strips ALL inherited file leases, directory leases, local locks, and writable shared
    ///   mappings (a clone NEVER inherits its parent's leases!).
    /// - Converts unpublished dirty deltas into ordinary unleased local dirty data keeping
    ///   their original `base_extent_version`s with `strict_version_check = true`, so any
    ///   later publish MUST acquire a fresh lease and fails cleanly with
    ///   [`VolumeClientError::ExtentVersionConflict`] if the underlying extent changed (`A:F9.4`).
    pub fn restore_clone(
        state: &VolumeMountSnapshot,
        new_job_id: JobId,
        new_epoch: PlacementEpoch,
        transport: T,
        uploader: U,
        reader: R,
    ) -> Result<Self, VolumeClientError> {
        let config = MountConfig::new(state.volume_id, new_job_id, new_epoch)
            .with_fsync_mode(state.fsync_mode);

        // Clone presents ZERO inherited leases to the volume service.
        let (session, _revoked) = VolumeSession::open_with_retries(
            state.volume_id,
            new_job_id,
            new_epoch,
            Vec::new(),
            transport,
            config.max_reconnect_retries,
        )?;

        let dir_leases = DirLeaseManager::new(config.dir_lease);
        let mut cache_state = VolumeCacheState::new();
        cache_state.next_handle = state.next_handle.max(1);

        // Convert all unpublished dirty extents into unleased dirty pages carrying strict
        // base-version guards (`A:F9.4`).
        for di in &state.dirty_inodes {
            let mut entry = InodeCacheEntry::new(di.attr.clone(), Vec::new());
            entry.local_size = di.local_size;
            entry.dirty_mtime_unix_ms = di.dirty_mtime_unix_ms;
            entry.lease = None;
            entry.lease_revoked = false;
            entry.created_under_dir_lease = None;
            entry.writable_shared_mmaps = 0;
            entry.local_locks.clear();

            for de in &di.dirty_extents {
                let mut page_buf = vec![0u8; PAGE_SIZE];
                let copy_len = de.data.len().min(PAGE_SIZE);
                page_buf[..copy_len].copy_from_slice(&de.data[..copy_len]);
                entry.dirty_pages.insert(
                    de.file_offset,
                    DirtyPage {
                        data: page_buf,
                        valid_len: de.valid_len.min(PAGE_SIZE as u32),
                        base_version: de.base_extent_version,
                        strict_version_check: true,
                        write_gen: entry.next_page_gen,
                        dirty_ranges: Vec::new(),
                        subpage_ranges_exact: false,
                        last_snapshot_gen: 0,
                    },
                );
                entry.next_page_gen += 1;
            }
            cache_state.inodes.insert(di.inode, entry);
        }

        // Restore open handles without inheriting leases or writable shared mappings.
        for oh in &state.open_handles {
            cache_state.handles.insert(
                oh.handle,
                crate::cache::OpenFileEntry {
                    inode: oh.inode,
                    flags: oh.flags,
                },
            );
            let entry = cache_state.inodes.entry(oh.inode).or_insert_with(|| {
                InodeCacheEntry::new(placeholder_regular_attr(oh.inode), Vec::new())
            });
            if oh.flags.read {
                entry.open_read_handles += 1;
            }
            if oh.flags.write {
                entry.open_write_handles += 1;
            }
        }

        Ok(Self {
            config,
            session,
            uploader,
            reader,
            cache: Mutex::new(cache_state),
            dir_leases,
            #[cfg(test)]
            before_cache_insert: Mutex::new(None),
            recall_state: Mutex::new(LeaseRecallState::default()),
            recall_done_cv: Condvar::new(),
        })
    }
}
