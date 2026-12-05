use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{Dentry, FileContent, Inode};
use rvisor_kernel_fs::abi::{is_dir, is_reg, is_symlink};
use rvisor_kernel_fs::{
    BackingAttrs, BackingEntry, BackingMetaExtra, BackingSetattr, CreateInodeSpec, Dirent,
    FileKind as FsFileKind, Filesystem, FsBacking, InodeMeta, RENAME_EXCHANGE, RENAME_NOREPLACE,
    Revalidated, S_IFREG, UtimeSpec,
};
use rvisor_kernel_table::{Handle, RegisteredThread};

use crate::error::VolumeClientError;
use crate::proto::{FileKind as VolFileKind, ROOT_INODE};

use super::file_ops::VolumeFsRegistry;
use super::state::{CachedEntryMeta, VolumeFsState};
use super::{
    LOCAL_INO_BASE, VOLUME_FILE_KIND, full_posix_mode, ms_to_ns, vol_kind_to_dtype,
    vol_kind_to_fs_file_kind, volume_err_to_errno,
};

pub(super) struct VolumeFsBacking {
    pub(super) state: Arc<VolumeFsState>,
    pub(super) registry: Arc<VolumeFsRegistry>,
}

impl Drop for VolumeFsBacking {
    fn drop(&mut self) {
        self.registry.unregister_mount(self.state.mount_id);
    }
}

impl FsBacking for VolumeFsBacking {
    fn supports_lookup_miss(&self) -> bool {
        true
    }

    fn allows_namespace_mutations(&self) -> bool {
        true
    }

    fn allows_hard_links(&self) -> bool {
        false
    }

    fn needs_revalidate(&self) -> bool {
        self.state.config.revalidate_dentries
    }

    fn revalidate(&self, _thread: &RegisteredThread, ino: u64) -> Revalidated {
        if ino == ROOT_INODE {
            return Revalidated::Valid;
        }
        let cached = {
            let guard = self.state.table.read().unwrap_or_else(|e| e.into_inner());
            guard.entry_meta.get(&ino).cloned()
        };
        let Some(cached) = cached else {
            return Revalidated::Stale;
        };
        let Ok(raw_fresh) = self.state.retry_on_pending_recall(|| {
            self.state.mount.lookup(cached.parent_vol_ino, &cached.name)
        }) else {
            return Revalidated::Stale;
        };
        let fresh = self.state.mount.effective_attr(raw_fresh);
        if fresh.inode != cached.vol_ino || fresh.kind != cached.attr.kind {
            return Revalidated::Stale;
        }
        if fresh.size == cached.attr.size
            && fresh.mtime_unix_ms == cached.attr.mtime_unix_ms
            && fresh.nlink == cached.attr.nlink
            && fresh.mode == cached.attr.mode
            && fresh.uid == cached.attr.uid
            && fresh.gid == cached.attr.gid
        {
            return Revalidated::Valid;
        }
        if fresh.kind != VolFileKind::Directory {
            return Revalidated::Stale;
        }
        // A directory's attributes change whenever an entry under it does, the mount's own
        // included. It is still the same directory and what is cached under it still holds,
        // so the kernel keeps it and takes the new attributes.
        let mtime_ns = ms_to_ns(fresh.mtime_unix_ms);
        let attrs = BackingAttrs {
            mode: fresh.mode,
            uid: fresh.uid,
            gid: fresh.gid,
            nlink: fresh.nlink,
            size: fresh.size,
            atime_ns: Some(ms_to_ns(fresh.atime_unix_ms)),
            mtime_ns: Some(mtime_ns),
            ctime_ns: Some(mtime_ns),
        };
        // A record that changed while the request was out was written by something newer than
        // this answer (the mount's own `chmod`), and the kernel already has those values.
        let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
        match guard.entry_meta.get_mut(&ino) {
            Some(meta)
                if meta.vol_ino == cached.vol_ino
                    && meta.parent_vol_ino == cached.parent_vol_ino
                    && meta.name == cached.name
                    && meta.attr == cached.attr =>
            {
                meta.attr = fresh;
                Revalidated::Fresh(attrs)
            }
            Some(_) => Revalidated::Valid,
            None => Revalidated::Stale,
        }
    }

    fn lookup_with_thread(
        &self,
        _thread: &RegisteredThread,
        parent_ino: u64,
        name: &[u8],
    ) -> Result<Option<(BackingEntry, BackingMetaExtra)>, Errno> {
        let Ok(name_str) = core::str::from_utf8(name) else {
            return Ok(None);
        };
        let Some(parent_vol_ino) = self.state.resolve_vol_ino(parent_ino) else {
            return Ok(None);
        };
        let attr = match self
            .state
            .retry_on_pending_recall(|| self.state.mount.lookup(parent_vol_ino, name_str))
        {
            Ok(a) => self.state.mount.effective_attr(a),
            Err(VolumeClientError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(volume_err_to_errno(e)),
        };

        let backend_id = {
            let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
            let backend_id = if attr.kind == VolFileKind::Regular {
                guard
                    .vol_to_backend
                    .get(&attr.inode)
                    .copied()
                    .unwrap_or_else(|| self.state.alloc_pending_backend_id())
            } else {
                0
            };
            // A directory the kernel cannot detach while it has cached children keeps its
            // dentry and this lookup is discarded. Refresh the attributes of the record that
            // already describes this same entry, or it would never revalidate again.
            if attr.kind == VolFileKind::Directory
                && let Some(meta) = guard.entry_meta.get_mut(&attr.inode)
                && meta.vol_ino == attr.inode
                && meta.parent_vol_ino == parent_vol_ino
                && meta.name == name_str
            {
                meta.attr = attr.clone();
            }
            guard.stage_pending_lookup(parent_vol_ino, name_str.to_owned(), attr.clone());
            backend_id
        };

        let entry = BackingEntry {
            ino: attr.inode,
            mode: full_posix_mode(attr.kind, attr.mode),
            uid: attr.uid,
            gid: attr.gid,
            nlink: attr.nlink,
            size: attr.size,
            rdev: 0,
            file_kind: vol_kind_to_fs_file_kind(attr.kind),
            backend_id,
            symlink_target: attr.symlink_target,
        };
        let atime_ns = ms_to_ns(attr.atime_unix_ms);
        let mtime_ns = ms_to_ns(attr.mtime_unix_ms);
        let extra = BackingMetaExtra {
            atime_ns: Some(atime_ns),
            mtime_ns: Some(mtime_ns),
            ctime_ns: Some(mtime_ns),
            content: Handle::INVALID,
            existing_inode: None,
            evictable: Some(true),
        };
        #[cfg(test)]
        VolumeFsState::fire_hook(&self.state.after_lookup_hook, entry.ino);
        Ok(Some((entry, extra)))
    }

    fn register_or_get_inode(
        &self,
        _pin: &rvisor_kernel_table::OnlinePin<'_>,
        fs: &Filesystem,
        ino: u64,
        candidate: Handle<Inode>,
    ) -> Option<Handle<Inode>> {
        if candidate.is_valid() {
            // Read the candidate's backend_id before acquiring `self.state.table` so
            // `table` stays a strict leaf lock (`DentryRow` 20 -> `FileContent` 50).
            let backend_id = fs
                .read_inode_meta(candidate)
                .ok()
                .filter(|m| m.file_kind == VOLUME_FILE_KIND.0)
                .map_or(0, |m| m.backend_id);
            let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
            if let Some(pending) = guard.pending_lookups.get(&ino).cloned() {
                let vol_ino = pending.attr.inode;
                guard.link_vfs_to_vol(ino, vol_ino);
                if backend_id != 0 {
                    guard.backend_to_vol.insert(backend_id, vol_ino);
                    guard.vol_to_backend.insert(vol_ino, backend_id);
                }
                guard.entry_meta.insert(
                    ino,
                    CachedEntryMeta {
                        inode: Some(candidate),
                        vol_ino,
                        parent_vol_ino: pending.parent_vol_ino,
                        name: pending.name,
                        attr: pending.attr,
                    },
                );
                guard.register_live_inode(vol_ino, candidate, backend_id);
            }
        }
        None
    }

    fn on_lookup_complete(&self, _thread: &RegisteredThread, ino: u64, _file_kind: FsFileKind) {
        {
            let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
            if let Some(pending) = guard.pending_lookups.get_mut(&ino) {
                pending.in_flight = pending.in_flight.saturating_sub(1);
                if pending.in_flight == 0 {
                    guard.pending_lookups.remove(&ino);
                }
            }
        }
        #[cfg(test)]
        VolumeFsState::fire_hook(&self.state.on_lookup_complete_hook, ino);
    }

    fn readdir_entries(
        &self,
        _thread: &RegisteredThread,
        dir_ino: u64,
        _cached: &[Dirent],
    ) -> Result<Option<Vec<Dirent>>, Errno> {
        let Some(dir_vol_ino) = self.state.resolve_vol_ino(dir_ino) else {
            return Ok(None);
        };
        let entries = self
            .state
            .retry_on_pending_recall(|| self.state.mount.readdir(dir_vol_ino))
            .map_err(volume_err_to_errno)?;
        let out: Vec<Dirent> = entries
            .into_iter()
            .map(|e| Dirent {
                ino: e.inode,
                d_type: vol_kind_to_dtype(e.kind),
                name: e.name.into_bytes(),
            })
            .collect();

        Ok(Some(out))
    }

    fn prepare_regular_file(
        &self,
        _thread: &RegisteredThread,
        mode_perms: u32,
    ) -> Result<Option<(CreateInodeSpec, Handle<FileContent>)>, Errno> {
        let backend_id = self.state.alloc_pending_backend_id();
        let spec = CreateInodeSpec {
            mode: S_IFREG | (mode_perms & 0o7777),
            uid: 0,
            gid: 0,
            rdev: 0,
            file_kind: VOLUME_FILE_KIND,
            backend_id,
            size: 0,
            symlink_target: None,
            evictable: Some(true),
            explicit_ino: None,
            content: Handle::INVALID,
        };
        Ok(Some((spec, Handle::INVALID)))
    }

    fn abort_regular_file(
        &self,
        _thread: &RegisteredThread,
        spec: &CreateInodeSpec,
        _content: Handle<FileContent>,
    ) {
        let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
        if let Some(vol_ino) = guard.backend_to_vol.remove(&spec.backend_id) {
            guard.vol_to_backend.remove(&vol_ino);
        }
    }

    fn exists_in_backing(&self, parent_ino: u64, name: &[u8]) -> Result<bool, Errno> {
        let Ok(name_str) = core::str::from_utf8(name) else {
            return Ok(false);
        };
        let Some(parent_vol_ino) = self.state.resolve_vol_ino(parent_ino) else {
            return Ok(false);
        };
        match self
            .state
            .retry_on_pending_recall(|| self.state.mount.lookup(parent_vol_ino, name_str))
        {
            Ok(_) => Ok(true),
            Err(VolumeClientError::NotFound(_)) => Ok(false),
            Err(e) => Err(volume_err_to_errno(e)),
        }
    }

    fn prepare_dir_emptiness(&self, dir_ino: u64) -> Result<(), Errno> {
        let Some(dir_vol_ino) = self.state.resolve_vol_ino(dir_ino) else {
            return Ok(());
        };
        let entries = self
            .state
            .retry_on_pending_recall(|| self.state.mount.readdir(dir_vol_ino))
            .map_err(volume_err_to_errno)?;
        let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
        guard.dir_non_empty.insert(dir_ino, !entries.is_empty());
        Ok(())
    }

    fn dir_has_live_backing_children(&self, dir_ino: u64) -> Result<bool, Errno> {
        let guard = self.state.table.read().unwrap_or_else(|e| e.into_inner());
        Ok(guard.dir_non_empty.get(&dir_ino).copied().unwrap_or(false))
    }

    fn has_backing_mutations(&self) -> bool {
        true
    }

    fn create_entry_in_backing(
        &self,
        _thread: &RegisteredThread,
        parent_ino: u64,
        name: &[u8],
        spec: &CreateInodeSpec,
    ) -> Result<Option<BackingEntry>, Errno> {
        if self.state.is_read_only() {
            return Err(Errno::EROFS);
        }
        let name_str = core::str::from_utf8(name).map_err(|_| Errno::EINVAL)?;
        let parent_vol_ino = self
            .state
            .resolve_vol_ino(parent_ino)
            .ok_or(Errno::ENOENT)?;
        let perms = spec.mode & 0o7777;

        let mount = &self.state.mount;
        let attr = if is_reg(spec.mode) {
            self.state.retry_on_pending_recall(|| {
                mount.create(parent_vol_ino, name_str, perms, spec.uid, spec.gid)
            })
        } else if is_dir(spec.mode) {
            self.state.retry_on_pending_recall(|| {
                mount.mkdir(parent_vol_ino, name_str, perms, spec.uid, spec.gid)
            })
        } else if is_symlink(spec.mode) {
            let target = spec.symlink_target.as_deref().ok_or(Errno::EINVAL)?;
            self.state.retry_on_pending_recall(|| {
                mount.symlink(parent_vol_ino, name_str, target, perms, spec.uid, spec.gid)
            })
        } else {
            return Err(Errno::EOPNOTSUPP);
        }
        .map_err(|e| self.state.map_err(e))?;
        let backend_id = if attr.kind == VolFileKind::Regular && spec.backend_id == 0 {
            self.state.get_or_alloc_backend_id(attr.inode)
        } else {
            spec.backend_id
        };
        let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
        guard.link_vfs_to_vol(attr.inode, attr.inode);
        if backend_id != 0 {
            guard.backend_to_vol.insert(backend_id, attr.inode);
            guard.vol_to_backend.insert(attr.inode, backend_id);
        }
        guard.entry_meta.insert(
            attr.inode,
            CachedEntryMeta {
                inode: None,
                vol_ino: attr.inode,
                parent_vol_ino,
                name: name_str.to_owned(),
                attr: attr.clone(),
            },
        );
        Ok(Some(BackingEntry {
            ino: attr.inode,
            mode: full_posix_mode(attr.kind, attr.mode),
            uid: attr.uid,
            gid: attr.gid,
            nlink: attr.nlink,
            size: attr.size,
            rdev: 0,
            file_kind: vol_kind_to_fs_file_kind(attr.kind),
            backend_id,
            symlink_target: attr.symlink_target,
        }))
    }

    fn remove_entry_in_backing(
        &self,
        _thread: &RegisteredThread,
        parent_ino: u64,
        name: &[u8],
        is_dir: bool,
    ) -> Result<(), Errno> {
        if self.state.is_read_only() {
            return Err(Errno::EROFS);
        }
        let name_str = core::str::from_utf8(name).map_err(|_| Errno::EINVAL)?;
        let parent_vol_ino = self
            .state
            .resolve_vol_ino(parent_ino)
            .ok_or(Errno::ENOENT)?;
        self.state
            .retry_on_pending_recall(|| self.state.mount.unlink(parent_vol_ino, name_str, is_dir))
            .map_err(|e| self.state.map_err(e))
    }

    fn rename_entry_in_backing(
        &self,
        _thread: &RegisteredThread,
        old_parent_ino: u64,
        old_name: &[u8],
        new_parent_ino: u64,
        new_name: &[u8],
        flags: u32,
    ) -> Result<(), Errno> {
        if self.state.is_read_only() {
            return Err(Errno::EROFS);
        }
        if (flags & RENAME_EXCHANGE) != 0 {
            return Err(Errno::EOPNOTSUPP);
        }
        if (flags & RENAME_NOREPLACE) != 0 && self.exists_in_backing(new_parent_ino, new_name)? {
            return Err(Errno::EEXIST);
        }
        let old_name_str = core::str::from_utf8(old_name).map_err(|_| Errno::EINVAL)?;
        let new_name_str = core::str::from_utf8(new_name).map_err(|_| Errno::EINVAL)?;
        let old_parent_vol = self
            .state
            .resolve_vol_ino(old_parent_ino)
            .ok_or(Errno::ENOENT)?;
        let new_parent_vol = self
            .state
            .resolve_vol_ino(new_parent_ino)
            .ok_or(Errno::ENOENT)?;
        let attr = self
            .state
            .retry_on_pending_recall(|| {
                self.state
                    .mount
                    .rename(old_parent_vol, old_name_str, new_parent_vol, new_name_str)
            })
            .map_err(volume_err_to_errno)?;
        let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
        guard.pending_rename_attrs.insert(
            (
                old_parent_ino,
                old_name.to_vec(),
                new_parent_ino,
                new_name.to_vec(),
            ),
            (new_parent_vol, attr),
        );
        Ok(())
    }

    fn setattr_in_backing(
        &self,
        _thread: &RegisteredThread,
        ino: u64,
        attr: &BackingSetattr,
    ) -> Result<(), Errno> {
        if self.state.is_read_only() {
            return Err(Errno::EROFS);
        }
        let vol_ino = self.state.resolve_vol_ino(ino).ok_or(Errno::ENOENT)?;
        let convert_time = |spec: UtimeSpec| -> Option<u64> {
            match spec {
                UtimeSpec::Omit => None,
                UtimeSpec::Now => Some(rvisor_kernel_core::host().realtime_nanos() / 1_000_000),
                UtimeSpec::Set(ns) => Some(ns / 1_000_000),
            }
        };
        let atime_unix_ms = convert_time(attr.atime);
        let mtime_unix_ms = convert_time(attr.mtime);

        let updated = if let Some(new_size) = attr.size
            && attr.mode.is_none()
            && attr.uid.is_none()
            && attr.gid.is_none()
            && atime_unix_ms.is_none()
            && mtime_unix_ms.is_none()
        {
            self.state
                .retry_on_pending_recall(|| self.state.mount.truncate(vol_ino, new_size))
                .map_err(volume_err_to_errno)?
        } else {
            self.state
                .retry_on_pending_recall(|| {
                    self.state.mount.setattr(
                        vol_ino,
                        attr.mode.map(|m| m & 0o7777),
                        attr.uid,
                        attr.gid,
                        attr.size,
                        mtime_unix_ms,
                        atime_unix_ms,
                    )
                })
                .map_err(volume_err_to_errno)?
        };
        self.state.update_cached_attr_for_vol_ino(vol_ino, &updated);
        Ok(())
    }

    /// Pure in-memory post-insert bookkeeping (zero volume RPCs under `DentryRow` lock).
    ///
    /// - Entries created via `create_entry_in_backing` attach their live `Handle<Inode>`.
    /// - If the volume inode is already attached (a create raced a concurrent rename or
    ///   unlink of the same name before `Filesystem::create_entry` re-acquired the parent
    ///   guard), record `VolumeClientError::InconsistentState` without mutating existing
    ///   volume mappings.
    fn on_entry_created(
        &self,
        _parent_ino: u64,
        _name: &[u8],
        child_ino: u64,
        child_inode: Handle<Inode>,
        _mode: u32,
        backend_id: u64,
    ) {
        let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
        if let Some(meta) = guard.entry_meta.get_mut(&child_ino) {
            if meta.inode.is_some() {
                let vol_ino = meta.vol_ino;
                drop(guard);
                self.state
                    .record_error(VolumeClientError::InconsistentState(format!(
                        "entry created for volume inode {vol_ino} that is already attached \
                         (create raced a rename or unlink of the same name)"
                    )));
                return;
            }
            meta.inode = child_inode.is_valid().then_some(child_inode);
            let vol_ino = meta.vol_ino;
            guard.register_live_inode(vol_ino, child_inode, backend_id);
        } else if let Some(vol_ino) = guard.vfs_to_vol.get(&child_ino).copied().or_else(|| {
            (backend_id != 0)
                .then(|| guard.backend_to_vol.get(&backend_id).copied())
                .flatten()
        }) {
            drop(guard);
            self.state
                .record_error(VolumeClientError::InconsistentState(format!(
                    "entry created for volume inode {vol_ino} that is already attached \
                     (create raced a rename or unlink of the same name)"
                )));
        }
    }

    /// Pure in-memory post-removal bookkeeping (zero volume RPCs under `DentryRow` lock).
    fn on_entry_removed(&self, _parent_ino: u64, _name: &[u8], child_ino: u64, _is_dir: bool) {
        let removed_vol_ino = {
            let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
            let removed_meta = guard.entry_meta.remove(&child_ino);
            guard.dir_non_empty.remove(&child_ino);
            removed_meta
                .map(|m| m.vol_ino)
                .or_else(|| guard.vfs_to_vol.get(&child_ino).copied())
                .or_else(|| (child_ino != 0 && child_ino < LOCAL_INO_BASE).then_some(child_ino))
        };
        if let Some(vol_ino) = removed_vol_ino {
            self.state.mount.mark_inode_unlinked(vol_ino);
        }
    }

    /// Pure in-memory post-rename bookkeeping (zero volume RPCs under `DentryRow` locks).
    fn on_entry_renamed(
        &self,
        old_parent_ino: u64,
        old_name: &[u8],
        new_parent_ino: u64,
        new_name: &[u8],
        moved_ino: u64,
        replaced_ino: Option<u64>,
        _is_dir: bool,
    ) {
        let replaced_vol_ino = {
            let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
            let replaced_vol_ino = if let Some(r_ino) = replaced_ino {
                let removed_meta = guard.entry_meta.remove(&r_ino);
                guard.dir_non_empty.remove(&r_ino);
                if r_ino != moved_ino {
                    removed_meta
                        .map(|m| m.vol_ino)
                        .or_else(|| guard.vfs_to_vol.get(&r_ino).copied())
                        .or_else(|| (r_ino != 0 && r_ino < LOCAL_INO_BASE).then_some(r_ino))
                } else {
                    None
                }
            } else {
                None
            };
            if let Some((new_parent_vol, attr)) = guard.pending_rename_attrs.remove(&(
                old_parent_ino,
                old_name.to_vec(),
                new_parent_ino,
                new_name.to_vec(),
            )) {
                let matches_moved = guard
                    .vfs_to_vol
                    .get(&moved_ino)
                    .is_none_or(|&existing_vol| existing_vol == attr.inode);
                if matches_moved {
                    let new_name_str = core::str::from_utf8(new_name)
                        .unwrap_or_default()
                        .to_owned();
                    let prev_inode = guard
                        .entry_meta
                        .get(&moved_ino)
                        .and_then(|e| e.inode)
                        .or_else(|| {
                            let live = guard.live_vol_inodes.get(&attr.inode)?;
                            if live.len() == 1 {
                                live.keys().next().copied()
                            } else {
                                None
                            }
                        });
                    guard.link_vfs_to_vol(moved_ino, attr.inode);
                    guard.entry_meta.insert(
                        moved_ino,
                        CachedEntryMeta {
                            inode: prev_inode,
                            vol_ino: attr.inode,
                            parent_vol_ino: new_parent_vol,
                            name: new_name_str,
                            attr,
                        },
                    );
                }
            }
            replaced_vol_ino
        };
        if let Some(vol_ino) = replaced_vol_ino {
            self.state.mount.mark_inode_unlinked(vol_ino);
        }
    }

    /// No-op: metadata mutations are already committed lock-free by [`Self::setattr_in_backing`].
    fn on_metadata_changed(
        &self,
        _thread: &RegisteredThread,
        _fs: &Filesystem,
        _ino: u64,
        _dentry: Option<Handle<Dentry>>,
        _meta: &InodeMeta,
    ) {
    }

    /// Sync local VFS `InodeMeta` after [`Self::setattr_in_backing`] already issued the single
    /// volume `Truncate` RPC (no second RPC!).
    fn truncate_inode(
        &self,
        _thread: &RegisteredThread,
        fs: &Filesystem,
        inode: Handle<Inode>,
        ino: u64,
        _backend_id: u64,
        new_len: u64,
    ) -> Result<bool, Errno> {
        let mtime_ns = {
            let guard = self.state.table.read().unwrap_or_else(|e| e.into_inner());
            if let Some(meta) = guard.entry_meta.get(&ino) {
                ms_to_ns(meta.attr.mtime_unix_ms)
            } else {
                rvisor_kernel_core::host().realtime_nanos()
            }
        };
        fs.update_inode_meta(inode, |m| {
            m.size = new_len;
            m.mtime_ns = mtime_ns;
            m.ctime_ns = mtime_ns;
        })?;
        Ok(true)
    }

    fn on_inode_free_with_thread(
        &self,
        _thread: &RegisteredThread,
        ino: u64,
        inode: Handle<Inode>,
        file_kind: FsFileKind,
        backend_id: u64,
        nlink: u32,
    ) {
        let prune_vol_ino = {
            let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());

            // Resolve `vol_ino` from `entry_meta`, `backend_to_vol`, or `vfs_to_vol` before
            // removing anything.
            let vol_ino = guard
                .entry_meta
                .get(&ino)
                .filter(|e| e.inode == Some(inode))
                .map(|e| e.vol_ino)
                .or_else(|| {
                    (backend_id != 0)
                        .then(|| guard.backend_to_vol.get(&backend_id).copied())
                        .flatten()
                })
                .or_else(|| guard.vfs_to_vol.get(&ino).copied());

            // Only remove `entry_meta[ino]` if `inode` is still the registered live owner;
            // never clobber a newly re-materialized inode sharing the same `ino` after a
            // `revalidate` purge.
            let owns_entry_meta = guard
                .entry_meta
                .get(&ino)
                .is_some_and(|e| e.inode == Some(inode));
            if owns_entry_meta {
                guard.entry_meta.remove(&ino);
                guard.dir_non_empty.remove(&ino);
            }
            // Check whether any other live VFS inode handle still references `vol_ino`
            // or carries `backend_id`.
            let (no_live_vol_handles, backend_id_still_live, replacement_backend_id) = match vol_ino
            {
                Some(v_ino) => guard.unregister_live_inode(v_ino, inode, backend_id),
                None => (true, false, None),
            };

            // Clean up `vfs_to_vol` / `vol_to_vfs` when this `ino` is no longer backed by
            // a live re-materialized entry (either we owned `entry_meta[ino]`, or `entry_meta`
            // is absent and no live handle owns it, or `ino` is a local-only inode).
            let entry_meta_owned_by_other = guard.entry_meta.contains_key(&ino);
            if !entry_meta_owned_by_other
                && (nlink == 0 || ino >= LOCAL_INO_BASE || no_live_vol_handles)
            {
                if let Some(removed_vol) = guard.vfs_to_vol.remove(&ino) {
                    guard.unlink_vol_to_vfs(removed_vol, ino);
                } else if let Some(v_ino) = vol_ino {
                    guard.unlink_vol_to_vfs(v_ino, ino);
                }
            }

            // Clean up `backend_to_vol` / `vol_to_backend` once no remaining live handle
            // carries `backend_id` (preserving shared IDs across revalidate overlap, while
            // reclaiming per-inode IDs and keeping `vol_to_backend` pointing at a live ID
            // when two live handles carry different IDs).
            if file_kind == VOLUME_FILE_KIND
                && backend_id != 0
                && !backend_id_still_live
                && let Some(mapped_vol) = guard.backend_to_vol.remove(&backend_id)
                && guard.vol_to_backend.get(&mapped_vol) == Some(&backend_id)
            {
                match replacement_backend_id {
                    Some(other_bid) => {
                        guard.vol_to_backend.insert(mapped_vol, other_bid);
                    }
                    None => {
                        guard.vol_to_backend.remove(&mapped_vol);
                    }
                }
            }

            if no_live_vol_handles { vol_ino } else { None }
        };

        if let Some(v_ino) = prune_vol_ino {
            self.state.prune_inode_io_lock(v_ino);
        }
    }
}

// ---------------------------------------------------------------------------
// Public VolumeFs & VolumeFsHandle API
// ---------------------------------------------------------------------------
