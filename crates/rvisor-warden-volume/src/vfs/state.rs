use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::Inode;
use rvisor_kernel_table::Handle;

use crate::error::VolumeClientError;
use crate::proto::{InodeAttr, InodeId, ROOT_INODE};

use super::mount_ops::VolumeMountOps;
use super::{
    LOCAL_INO_BASE, RECALL_WAIT_INITIAL_BACKOFF, RECALL_WAIT_MAX_BACKOFF, VolumeFsConfig,
    is_pending_recall, pack_backend_id, volume_err_to_errno,
};

#[derive(Clone, Debug)]
pub(super) struct CachedEntryMeta {
    /// Currently registered live VFS `Handle<Inode>` owning this `entry_meta` slot
    /// (`None` only between `create_entry_in_backing` and `on_entry_created`, or if
    /// `on_entry_renamed` cannot uniquely identify a live owner).
    pub(super) inode: Option<Handle<Inode>>,
    pub(super) vol_ino: InodeId,
    pub(super) parent_vol_ino: InodeId,
    pub(super) name: String,
    pub(super) attr: InodeAttr,
}

#[derive(Clone, Debug)]
pub(super) struct PendingLookup {
    pub(super) parent_vol_ino: InodeId,
    pub(super) name: String,
    pub(super) attr: InodeAttr,
    /// Number of `lookup_with_thread` calls for this `vol_ino` not yet paired with
    /// `on_lookup_complete`.
    pub(super) in_flight: u32,
}

pub(super) type PendingRenameKey = (u64, Vec<u8>, u64, Vec<u8>);

#[derive(Default)]
pub(super) struct InodeMapState {
    /// Maps VFS `InodeMeta::ino` -> volume `InodeId`.
    pub(super) vfs_to_vol: HashMap<u64, InodeId>,
    /// Reverse index of volume `InodeId` -> active VFS `InodeMeta::ino`s (typically 1;
    /// at most 2 briefly during a `revalidate` overlap between a locally-created inode
    /// and a re-materialized one). Enables O(1) updates in `update_cached_attr_for_vol_ino`.
    pub(super) vol_to_vfs: HashMap<InodeId, Vec<u64>>,
    /// Maps packed regular-file `InodeMeta::backend_id` -> volume `InodeId`.
    pub(super) backend_to_vol: HashMap<u64, InodeId>,
    /// Reverse cache of volume `InodeId` -> packed `backend_id` (for regular files).
    pub(super) vol_to_backend: HashMap<InodeId, u64>,
    /// Live materialized VFS `Handle<Inode>`s -> `backend_id` (`0` for non-regular) per
    /// volume `InodeId`. Prevents a stale purged inode's `on_inode_free_with_thread` from
    /// removing mappings still used by another live inode, ensures remotely-unlinked inodes
    /// (`nlink > 0` on purge) release their map entries once their last live handle frees,
    /// and cleans up per-inode `backend_id`s when two live handles carry different IDs.
    pub(super) live_vol_inodes: HashMap<InodeId, HashMap<Handle<Inode>, u64>>,
    /// Cached parent + name + last observed attributes per VFS `ino` (for `revalidate`).
    pub(super) entry_meta: HashMap<u64, CachedEntryMeta>,
    /// Staged lookup results keyed by volume `InodeId`, written by `lookup_with_thread`,
    /// committed by `register_or_get_inode`, and removed by `on_lookup_complete`.
    /// Two concurrent cold lookups of the same inode with a remote change between them
    /// overwrite the single staged entry, so the committed record can carry the later
    /// lookup's name and attributes while the accepted inode holds the earlier ones.
    pub(super) pending_lookups: HashMap<InodeId, PendingLookup>,
    /// Resulting `(new_parent_vol_ino, attr)` stashed by `rename_entry_in_backing` (keyed by
    /// `(old_parent_ino, old_name, new_parent_ino, new_name)` so concurrent lock-free renames
    /// to the same destination never collide) and consumed purely in memory by
    /// `on_entry_renamed` (zero RPCs under `DentryRow` locks).
    pub(super) pending_rename_attrs: HashMap<PendingRenameKey, (InodeId, InodeAttr)>,
    /// Prepared directory non-emptiness results for `rmdir` / dir-replacing `rename`.
    pub(super) dir_non_empty: HashMap<u64, bool>,
}

impl InodeMapState {
    pub(super) fn stage_pending_lookup(
        &mut self,
        parent_vol_ino: InodeId,
        name: String,
        attr: InodeAttr,
    ) {
        let vol_ino = attr.inode;
        if let Some(existing) = self.pending_lookups.get_mut(&vol_ino) {
            existing.parent_vol_ino = parent_vol_ino;
            existing.name = name;
            existing.attr = attr;
            existing.in_flight = existing.in_flight.saturating_add(1);
            return;
        }
        self.pending_lookups.insert(
            vol_ino,
            PendingLookup {
                parent_vol_ino,
                name,
                attr,
                in_flight: 1,
            },
        );
    }
    pub(super) fn link_vfs_to_vol(&mut self, vfs_ino: u64, vol_ino: InodeId) {
        if let Some(prev_vol) = self.vfs_to_vol.insert(vfs_ino, vol_ino)
            && prev_vol != vol_ino
        {
            self.unlink_vol_to_vfs(prev_vol, vfs_ino);
        }
        let entries = self.vol_to_vfs.entry(vol_ino).or_default();
        if !entries.contains(&vfs_ino) {
            entries.push(vfs_ino);
        }
    }

    pub(super) fn unlink_vol_to_vfs(&mut self, vol_ino: InodeId, vfs_ino: u64) {
        if let Some(entries) = self.vol_to_vfs.get_mut(&vol_ino) {
            entries.retain(|&id| id != vfs_ino);
            if entries.is_empty() {
                self.vol_to_vfs.remove(&vol_ino);
            }
        }
    }

    pub(super) fn register_live_inode(
        &mut self,
        vol_ino: InodeId,
        inode: Handle<Inode>,
        backend_id: u64,
    ) {
        if inode.is_valid() {
            self.live_vol_inodes
                .entry(vol_ino)
                .or_default()
                .insert(inode, backend_id);
        }
    }

    /// Remove `inode` from `live_vol_inodes[vol_ino]`; returns
    /// `(no_live_vol_handles, backend_id_still_live, replacement_backend_id)`.
    pub(super) fn unregister_live_inode(
        &mut self,
        vol_ino: InodeId,
        inode: Handle<Inode>,
        backend_id: u64,
    ) -> (bool, bool, Option<u64>) {
        let Some(handles) = self.live_vol_inodes.get_mut(&vol_ino) else {
            return (true, false, None);
        };
        handles.remove(&inode);
        if handles.is_empty() {
            self.live_vol_inodes.remove(&vol_ino);
            (true, false, None)
        } else {
            let still_live = backend_id != 0 && handles.values().any(|&b| b == backend_id);
            let replacement = handles.values().copied().find(|&b| b != 0);
            (false, still_live, replacement)
        }
    }
}

#[cfg(test)]
pub(super) type LookupHook = Arc<dyn Fn(u64) + Send + Sync>;

pub(super) struct VolumeFsState {
    pub(super) mount_id: u32,
    pub(super) config: VolumeFsConfig,
    pub(super) mount: Arc<dyn VolumeMountOps>,
    pub(super) next_local_token: AtomicU64,
    pub(super) table: RwLock<InodeMapState>,
    /// Per-`vol_ino` serialization locks for atomic `O_APPEND` writes and concurrent
    /// open/flush/release lease transitions on the same inode.
    /// Always acquired strictly outside `table`, `mounts`, `opens`, and
    /// `SharedVolumeMount::cache`.
    pub(super) inode_io_locks: Mutex<HashMap<InodeId, Arc<Mutex<()>>>>,
    pub(super) last_error: Mutex<Option<VolumeClientError>>,
    #[cfg(test)]
    pub(super) after_lookup_hook: Mutex<Option<LookupHook>>,
    #[cfg(test)]
    pub(super) on_lookup_complete_hook: Mutex<Option<LookupHook>>,
}

impl VolumeFsState {
    pub(super) fn new(
        mount_id: u32,
        config: VolumeFsConfig,
        mount: Arc<dyn VolumeMountOps>,
    ) -> Self {
        let mut table = InodeMapState::default();
        table.link_vfs_to_vol(ROOT_INODE, ROOT_INODE);
        Self {
            mount_id,
            config,
            mount,
            next_local_token: AtomicU64::new(1),
            table: RwLock::new(table),
            inode_io_locks: Mutex::new(HashMap::new()),
            last_error: Mutex::new(None),
            #[cfg(test)]
            after_lookup_hook: Mutex::new(None),
            #[cfg(test)]
            on_lookup_complete_hook: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub(super) fn fire_hook(slot: &Mutex<Option<LookupHook>>, ino: u64) {
        let hook = slot.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(hook) = hook {
            hook(ino);
        }
    }

    pub(super) fn inode_io_lock(&self, vol_ino: InodeId) -> Arc<Mutex<()>> {
        let mut guard = self
            .inode_io_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            guard
                .entry(vol_ino)
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    pub(super) fn prune_inode_io_lock(&self, vol_ino: InodeId) {
        let mut guard = self
            .inode_io_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard
            .get(&vol_ino)
            .is_some_and(|lock| Arc::strong_count(lock) == 1)
        {
            guard.remove(&vol_ino);
        }
    }

    pub(super) fn alloc_pending_backend_id(&self) -> u64 {
        let token = self.next_local_token.fetch_add(1, Ordering::Relaxed);
        pack_backend_id(self.mount_id, token)
    }

    pub(super) fn get_or_alloc_backend_id(&self, vol_ino: InodeId) -> u64 {
        {
            let guard = self.table.read().unwrap_or_else(|e| e.into_inner());
            if let Some(&bid) = guard.vol_to_backend.get(&vol_ino) {
                return bid;
            }
        }
        let mut guard = self.table.write().unwrap_or_else(|e| e.into_inner());
        if let Some(&bid) = guard.vol_to_backend.get(&vol_ino) {
            return bid;
        }
        let bid = self.alloc_pending_backend_id();
        guard.vol_to_backend.insert(vol_ino, bid);
        guard.backend_to_vol.insert(bid, vol_ino);
        bid
    }

    pub(super) fn resolve_vol_ino(&self, vfs_ino: u64) -> Option<InodeId> {
        if vfs_ino == ROOT_INODE {
            return Some(ROOT_INODE);
        }
        let guard = self.table.read().unwrap_or_else(|e| e.into_inner());
        if let Some(&vol_ino) = guard.vfs_to_vol.get(&vfs_ino) {
            return Some(vol_ino);
        }
        if vfs_ino < LOCAL_INO_BASE {
            Some(vfs_ino)
        } else {
            None
        }
    }

    pub(super) fn resolve_backend_id(&self, backend_id: u64) -> Option<InodeId> {
        let guard = self.table.read().unwrap_or_else(|e| e.into_inner());
        guard.backend_to_vol.get(&backend_id).copied()
    }

    pub(super) fn record_error(&self, err: VolumeClientError) {
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(err);
    }

    #[inline]
    pub(super) fn is_read_only(&self) -> bool {
        self.config.read_only || self.mount.is_read_only()
    }

    pub(super) fn map_err(&self, err: VolumeClientError) -> Errno {
        if self.is_read_only()
            && matches!(
                err,
                VolumeClientError::PermissionDenied(_)
                    | VolumeClientError::Remote {
                        code: crate::error::wire_code::PERMISSION_DENIED,
                        ..
                    }
            )
        {
            Errno::EROFS
        } else {
            volume_err_to_errno(err)
        }
    }

    /// Execute `op`, waiting and retrying with bounded exponential backoff (`2 ms`..=`25 ms`)
    /// up to `self.config.recall_wait_timeout` when `op` returns `LeasePendingRecall` or
    /// `DirLeasePendingRecall`.
    ///
    /// Callers MUST NOT hold any `VolumeFs` or `VolumeFsRegistry` lock (`table`, `mounts`,
    /// `opens`, `inode_io_locks`, or a per-inode `io_lock`) across `retry_on_pending_recall`
    /// so sleeping never blocks concurrent VFS operations or recall handlers.
    pub(super) fn retry_on_pending_recall<R>(
        &self,
        mut op: impl FnMut() -> Result<R, VolumeClientError>,
    ) -> Result<R, VolumeClientError> {
        let timeout = self.config.recall_wait_timeout;
        let mut last_err = match op() {
            Ok(v) => return Ok(v),
            Err(err) if !is_pending_recall(&err) || timeout.is_zero() => return Err(err),
            Err(err) => err,
        };
        let deadline = Instant::now().checked_add(timeout);
        let mut backoff = RECALL_WAIT_INITIAL_BACKOFF;
        loop {
            let sleep_for = match deadline {
                Some(dl) => {
                    let now = Instant::now();
                    if now >= dl {
                        return Err(last_err);
                    }
                    backoff.min(dl.saturating_duration_since(now))
                }
                None => backoff,
            };
            std::thread::sleep(sleep_for);
            match op() {
                Ok(v) => return Ok(v),
                Err(err) if !is_pending_recall(&err) => return Err(err),
                Err(err) => last_err = err,
            }
            backoff = backoff.saturating_mul(2).min(RECALL_WAIT_MAX_BACKOFF);
        }
    }

    pub(super) fn update_cached_attr_for_vol_ino(&self, vol_ino: InodeId, attr: &InodeAttr) {
        let mut guard = self.table.write().unwrap_or_else(|e| e.into_inner());
        let Some(vfs_inos) = guard.vol_to_vfs.get(&vol_ino).cloned() else {
            return;
        };
        for vfs_ino in vfs_inos {
            if let Some(entry) = guard.entry_meta.get_mut(&vfs_ino)
                && entry.vol_ino == vol_ino
            {
                entry.attr = attr.clone();
            }
        }
    }
}
