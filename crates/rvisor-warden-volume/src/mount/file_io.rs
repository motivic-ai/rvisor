use crate::cache::{ActiveFileLease, InodeCacheEntry, PAGE_SIZE};
use crate::error::VolumeClientError;
use crate::proto::{
    EXTENT_ALIGN, ExtentBacking, FileKind, InodeAttr, InodeId, LeaseMode, OpenFlags, OpenHandle,
    VolumeFsyncMode, VolumeRequest, VolumeResponse,
};
use crate::transport::{BlobReader, BlobUploader, VolumeTransport};

use super::recall_state::{InFlightAcquireGuard, LeaseTarget};
use super::{SharedVolumeMount, now_unix_ms};

impl<T: VolumeTransport, U: BlobUploader, R: BlobReader> SharedVolumeMount<T, U, R> {
    // -----------------------------------------------------------------------
    // File close-to-open open / read / write / close / fsync / truncate
    // -----------------------------------------------------------------------

    /// Open `inode` with `flags`.
    ///
    /// - Revalidates inode metadata and extent versions from the service unless already
    ///   holding a valid `Exclusive` lease (or opening an unpublished local dir-lease file).
    /// - Acquires an `Exclusive` or `SharedWrite` lease when opened for write.
    pub fn open(&self, inode: InodeId, flags: OpenFlags) -> Result<OpenHandle, VolumeClientError> {
        if flags.write || flags.truncate || flags.append {
            self.ensure_writable()?;
        }
        // Fast path: unpublished file created under our active directory lease, OR file on
        // which we already hold an active exclusive lease (no revalidation RPC needed!).
        {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cache.inodes.get_mut(&inode) {
                if entry.attr.kind == FileKind::Symlink {
                    return Err(VolumeClientError::InvalidArgument(
                        "cannot open symlink inode for data".into(),
                    ));
                }
                let fast_ok = entry.created_under_dir_lease.is_some()
                    || (entry.has_active_exclusive_lease()
                        && flags.requested_lease != Some(LeaseMode::SharedWrite));
                if fast_ok {
                    if flags.read {
                        entry.open_read_handles += 1;
                    }
                    if flags.write {
                        entry.open_write_handles += 1;
                    }
                    let handle = cache.alloc_handle(inode, flags);
                    drop(cache);
                    if flags.truncate && flags.write {
                        self.truncate(inode, 0)?;
                    }
                    return Ok(handle);
                }
            }
        }

        if flags.write {
            let handle = {
                let acquire_guard = InFlightAcquireGuard::try_enter(
                    &self.recall_state,
                    LeaseTarget::File(inode),
                    self.config.job_id,
                )?;
                let (mode, epoch, size, extents) =
                    match self.acquire_write_lease(inode, flags.requested_lease, &acquire_guard) {
                        Ok(res) => res,
                        Err(err) => {
                            drop(acquire_guard);
                            let _ = self.release_file_lease_guarded(inode, None, false, true);
                            let _ = self.maybe_release_idle_lease(inode);
                            return Err(err);
                        }
                    };

                let need_attr = {
                    let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                    !cache.inodes.contains_key(&inode)
                };
                let attr = if need_attr {
                    match self.fetch_getattr(inode) {
                        Ok((a, _)) => a,
                        Err(err) => {
                            drop(acquire_guard);
                            let _ = self.release_file_lease_if_idle(inode, Some(epoch));
                            return Err(err);
                        }
                    }
                } else {
                    let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                    let mut a = cache.inodes[&inode].attr.clone();
                    a.size = size;
                    a
                };

                let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                if cache
                    .inodes
                    .get(&inode)
                    .and_then(|e| e.lease)
                    .is_some_and(|l| l.recalling && l.epoch >= epoch)
                {
                    return Err(VolumeClientError::LeasePendingRecall {
                        inode,
                        holder_job_id: self.config.job_id,
                    });
                }
                let entry = cache
                    .inodes
                    .entry(inode)
                    .or_insert_with(|| InodeCacheEntry::new(attr.clone(), Vec::new()));
                entry.apply_revalidated(attr, extents);
                if entry.lease.is_none_or(|l| l.epoch < epoch) {
                    entry.lease = Some(ActiveFileLease {
                        mode,
                        epoch,
                        recalling: false,
                    });
                    entry.lease_revoked = false;
                }
                if flags.read {
                    entry.open_read_handles += 1;
                }
                entry.open_write_handles += 1;
                cache.alloc_handle(inode, flags)
            };

            self.notify_lease_waiter();
            if flags.truncate {
                self.truncate(inode, 0)?;
            }
            return Ok(handle);
        }

        // Read-only open without an exclusive lease: revalidate metadata & extents from service.
        let (attr, extents) = self.fetch_getattr(inode)?;
        if attr.kind == FileKind::Symlink {
            return Err(VolumeClientError::InvalidArgument(
                "cannot open symlink inode for data".into(),
            ));
        }
        let handle = {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            let entry = cache
                .inodes
                .entry(inode)
                .or_insert_with(|| InodeCacheEntry::new(attr.clone(), Vec::new()));
            entry.apply_revalidated(attr, extents);
            entry.open_read_handles += 1;
            cache.alloc_handle(inode, flags)
        };
        Ok(handle)
    }

    /// Read up to `len` bytes starting at `offset` from an open file handle.
    ///
    /// Consults the local dirty overlay first, then cached clean extents, then [`BlobReader`]
    /// (never holding cache locks across blob reads), zero-filling sparse holes.
    pub fn read(
        &self,
        handle: OpenHandle,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, VolumeClientError> {
        let (inode, effective_size) = {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            let open = cache
                .handles
                .get(&handle)
                .ok_or(VolumeClientError::InvalidHandle(handle))?;
            if !open.flags.read {
                return Err(VolumeClientError::PermissionDenied(
                    "handle not opened for read".into(),
                ));
            }
            let entry = cache
                .inodes
                .get(&open.inode)
                .ok_or_else(|| VolumeClientError::NotFound(format!("inode {}", open.inode)))?;
            (open.inode, entry.local_size)
        };

        if len == 0 || offset >= effective_size {
            return Ok(Vec::new());
        }
        let read_len = len.min((effective_size - offset) as usize);
        let mut out = vec![0u8; read_len];

        let mut cursor = 0usize;
        while cursor < read_len {
            let cur_off = offset + cursor as u64;
            let page_off = cur_off & !(EXTENT_ALIGN - 1);
            let in_page = (cur_off - page_off) as usize;
            let step = (PAGE_SIZE - in_page).min(read_len - cursor);

            enum PageLookup {
                Copied(usize),
                Hole(usize),
                NeedFetch {
                    ext_offset: u64,
                    ext_version: u64,
                    copy_n: usize,
                    backing: ExtentBacking,
                },
            }

            let action = {
                let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                let entry = cache
                    .inodes
                    .get(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {inode}")))?;
                if let Some(dirty) = entry.dirty_pages.get(&page_off) {
                    out[cursor..cursor + step]
                        .copy_from_slice(&dirty.data[in_page..in_page + step]);
                    PageLookup::Copied(step)
                } else if let Some(clean) = entry.find_clean_extent_covering(cur_off) {
                    let ext_rel = (cur_off - clean.extent.file_offset) as usize;
                    let ext_avail = (clean.extent.len as usize).saturating_sub(ext_rel);
                    let copy_n = step.min(ext_avail);
                    if let Some(ref bytes) = clean.bytes {
                        let actual_n = copy_n.min(bytes.len().saturating_sub(ext_rel));
                        out[cursor..cursor + actual_n]
                            .copy_from_slice(&bytes[ext_rel..ext_rel + actual_n]);
                        PageLookup::Copied(copy_n)
                    } else {
                        PageLookup::NeedFetch {
                            ext_offset: clean.extent.file_offset,
                            ext_version: clean.extent.version,
                            copy_n,
                            backing: clean.extent.backing.clone(),
                        }
                    }
                } else {
                    // Advance only up to the next clean extent within this page (if any), so a
                    // sub-page hole never skips a following extent inside the same 4 KiB page.
                    let hole_n = entry
                        .clean_extents
                        .range((cur_off + 1)..)
                        .next()
                        .map(|(&next_off, _)| (next_off - cur_off).min(step as u64) as usize)
                        .unwrap_or(step);
                    PageLookup::Hole(hole_n)
                }
            };

            let advance = match action {
                PageLookup::Copied(n) | PageLookup::Hole(n) => n,
                PageLookup::NeedFetch {
                    ext_offset,
                    ext_version,
                    copy_n,
                    backing,
                } => {
                    let fetched = self.read_backing(&backing)?;
                    let ext_rel = (cur_off - ext_offset) as usize;
                    let actual_n = copy_n.min(fetched.len().saturating_sub(ext_rel));
                    out[cursor..cursor + actual_n]
                        .copy_from_slice(&fetched[ext_rel..ext_rel + actual_n]);

                    let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(entry) = cache.inodes.get_mut(&inode) {
                        entry.populate_clean_bytes(ext_offset, ext_version, fetched);
                    }
                    copy_n
                }
            };

            cursor += advance.max(1);
        }

        Ok(out)
    }

    /// Write `data` at `offset` (or EOF when opened with `append`) through an open handle.
    ///
    /// Buffers 100% locally in 4 KiB-aligned dirty pages recording each extent's base version
    /// with ZERO service RPCs while holding an active lease (or under a directory lease).
    pub fn write(
        &self,
        handle: OpenHandle,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, VolumeClientError> {
        let (written, _) = self.write_impl(handle, offset, false, data)?;
        Ok(written)
    }

    /// Append `data` at the current local EOF of `handle`'s inode and return
    /// `(bytes_written, new_file_end)`.
    ///
    /// Acquires a write lease first if needed so the EOF reflects the latest server size,
    /// then writes at `local_size` and returns the post-write end offset. Callers wanting
    /// concurrent `O_APPEND` atomicity across threads serialize calls per inode (for example
    /// via `VolumeFsState::append_lock`) outside `self.cache` so no lock is held across RPCs.
    pub fn write_append(
        &self,
        handle: OpenHandle,
        data: &[u8],
    ) -> Result<(usize, u64), VolumeClientError> {
        self.write_impl(handle, 0, true, data)
    }

    pub(super) fn write_impl(
        &self,
        handle: OpenHandle,
        offset: u64,
        force_append: bool,
        data: &[u8],
    ) -> Result<(usize, u64), VolumeClientError> {
        self.ensure_writable()?;
        let (inode, append, is_recalling, needs_lease, initial_size) = {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            let open = cache
                .handles
                .get(&handle)
                .ok_or(VolumeClientError::InvalidHandle(handle))?;
            if !open.flags.write {
                return Err(VolumeClientError::PermissionDenied(
                    "handle not opened for write".into(),
                ));
            }
            let entry = cache
                .inodes
                .get(&open.inode)
                .ok_or_else(|| VolumeClientError::NotFound(format!("inode {}", open.inode)))?;
            let is_recalling =
                entry.created_under_dir_lease.is_none() && entry.lease.is_some_and(|l| l.recalling);
            let needs_lease = entry.created_under_dir_lease.is_none() && !entry.has_active_lease();
            (
                open.inode,
                force_append || open.flags.append,
                is_recalling,
                needs_lease,
                entry.local_size,
            )
        };

        if data.is_empty() {
            return Ok((0, if append { initial_size } else { offset }));
        }

        // Refuse writes while a recall is actively in progress on this inode so a concurrent
        // write cannot re-acquire the same epoch and clear `recalling`.
        if is_recalling {
            return Err(VolumeClientError::LeasePendingRecall {
                inode,
                holder_job_id: self.config.job_id,
            });
        }

        // If the lease was previously recalled or stripped (e.g. after a clone), acquire a
        // fresh write lease before buffering new writes.
        if needs_lease {
            let acquire_guard = InFlightAcquireGuard::try_enter(
                &self.recall_state,
                LeaseTarget::File(inode),
                self.config.job_id,
            )?;
            let (mode, epoch, size, extents) =
                match self.acquire_write_lease(inode, None, &acquire_guard) {
                    Ok(res) => res,
                    Err(err) => {
                        drop(acquire_guard);
                        let _ = self.release_file_lease_guarded(inode, None, false, true);
                        return Err(err);
                    }
                };
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cache.inodes.get_mut(&inode) {
                if entry.lease.is_some_and(|l| l.recalling && l.epoch >= epoch) {
                    return Err(VolumeClientError::LeasePendingRecall {
                        inode,
                        holder_job_id: self.config.job_id,
                    });
                }
                let mut attr = entry.attr.clone();
                attr.size = size;
                entry.apply_revalidated(attr, extents);
                if entry.lease.is_none_or(|l| l.epoch < epoch) {
                    entry.lease = Some(ActiveFileLease {
                        mode,
                        epoch,
                        recalling: false,
                    });
                    entry.lease_revoked = false;
                }
            }
        }

        let start_offset = if append {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache
                .inodes
                .get(&inode)
                .map(|e| e.local_size)
                .unwrap_or(offset)
        } else {
            offset
        };

        let now_ms = now_unix_ms();
        let mut cursor = 0usize;
        while cursor < data.len() {
            let cur_off = start_offset + cursor as u64;
            let page_off = cur_off & !(EXTENT_ALIGN - 1);
            let in_page = (cur_off - page_off) as usize;
            let step = (PAGE_SIZE - in_page).min(data.len() - cursor);
            let slice = &data[cursor..cursor + step];
            let full_page = in_page == 0 && step == PAGE_SIZE;

            // Fast path: page already dirty, full-page overwrite, cached clean extent, or hole.
            let need_fetch: Option<(u64, u64, ExtentBacking)> = {
                let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                let entry = cache
                    .inodes
                    .get_mut(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {inode}")))?;

                if entry.dirty_pages.contains_key(&page_off) || full_page {
                    entry.write_dirty_page(page_off, in_page, slice, None, now_ms);
                    None
                } else if let Some(clean) = entry.find_clean_extent_covering(page_off) {
                    let ext_off = clean.extent.file_offset;
                    let ext_ver = clean.extent.version;
                    let ext_len = clean.extent.len;
                    if let Some(ref bytes) = clean.bytes {
                        let rel = (page_off - ext_off) as usize;
                        let avail = (ext_len as usize)
                            .saturating_sub(rel)
                            .min(bytes.len().saturating_sub(rel))
                            .min(PAGE_SIZE);
                        let existing_copy = bytes[rel..rel + avail].to_vec();
                        entry.write_dirty_page(
                            page_off,
                            in_page,
                            slice,
                            Some((&existing_copy, avail, ext_ver)),
                            now_ms,
                        );
                        None
                    } else {
                        Some((ext_off, ext_ver, clean.extent.backing.clone()))
                    }
                } else {
                    // Sparse hole or beyond EOF: zero-initialized dirty page with base_version 0.
                    entry.write_dirty_page(page_off, in_page, slice, None, now_ms);
                    None
                }
            };

            if let Some((ext_off, ext_ver, backing)) = need_fetch {
                let fetched = self.read_backing(&backing)?;
                let rel = (page_off - ext_off) as usize;
                let avail = fetched.len().saturating_sub(rel).min(PAGE_SIZE);
                let page_bytes = &fetched[rel..rel + avail];

                let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                let entry = cache
                    .inodes
                    .get_mut(&inode)
                    .ok_or_else(|| VolumeClientError::NotFound(format!("inode {inode}")))?;
                entry.populate_clean_bytes(ext_off, ext_ver, fetched.clone());
                entry.write_dirty_page(
                    page_off,
                    in_page,
                    slice,
                    Some((page_bytes, avail, ext_ver)),
                    now_ms,
                );
            }

            cursor += step;
        }

        let new_end = start_offset.saturating_add(data.len() as u64);
        Ok((data.len(), new_end))
    }

    /// Close an open file handle.
    ///
    /// For files known to the service, publishes dirty extents and times (when dirty) and
    /// releases the file lease once no write handles, writable shared mappings, or local
    /// locks remain. For unpublished files created under an active directory lease, keeps
    /// dirty extents attached to the pending directory batch (zero per-file RPCs).
    pub fn close(&self, handle: OpenHandle) -> Result<(), VolumeClientError> {
        let (inode, was_write, is_unpublished_dir_file) = {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            let open = cache
                .handles
                .remove(&handle)
                .ok_or(VolumeClientError::InvalidHandle(handle))?;
            let is_unpublished = if let Some(entry) = cache.inodes.get_mut(&open.inode) {
                if open.flags.read {
                    entry.open_read_handles = entry.open_read_handles.saturating_sub(1);
                }
                if open.flags.write {
                    entry.open_write_handles = entry.open_write_handles.saturating_sub(1);
                }
                entry.drop_unreferenced_unlinked_dirty();
                entry.created_under_dir_lease.is_some()
            } else {
                false
            };
            (open.inode, open.flags.write, is_unpublished)
        };

        if is_unpublished_dir_file {
            // Stays batched inside the active directory lease until batch cap/age, fsync, or recall.
            return Ok(());
        }

        if was_write {
            let has_unpublished = {
                let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                cache
                    .inodes
                    .get(&inode)
                    .is_some_and(InodeCacheEntry::needs_publish)
            };
            if has_unpublished {
                let _ = self.publish_inode_internal(inode, usize::MAX, false)?;
            }
        }

        // Release file lease when no writers, writable shared mappings, or local locks remain.
        self.maybe_release_idle_lease(inode)?;
        Ok(())
    }

    /// Synchronize an open file handle to durable storage (`fsync`).
    ///
    /// Flushes parent directory creation if the file was created locally under an unpublished
    /// directory lease (`B:F15.2`), then publishes dirty extents and waits for durability
    /// according to [`VolumeFsyncMode`].
    pub fn fsync(&self, handle: OpenHandle) -> Result<(), VolumeClientError> {
        let inode = {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache
                .handles
                .get(&handle)
                .ok_or(VolumeClientError::InvalidHandle(handle))?
                .inode
        };
        self.fsync_file(inode)
    }

    /// Synchronize `inode` directly (`B:F15.2`).
    pub fn fsync_file(&self, inode: InodeId) -> Result<(), VolumeClientError> {
        // SQLite journal requirement (`B:F15.2`): if this file's creation is still pending in a
        // directory lease batch, flush that parent directory batch FIRST.
        if let Some(root_dir) = self.dir_leases.unpublished_file_root(inode) {
            self.flush_dir_batch(root_dir)?;
        }

        match self.config.fsync_mode {
            VolumeFsyncMode::RemoteDurable => {
                let _ = self.publish_inode_internal(inode, usize::MAX, false)?;
                self.uploader.sync_durable()?;
                Ok(())
            }
            VolumeFsyncMode::LocalOnly => {
                // Local-only fsync acknowledges without waiting for remote upload/publish.
                Ok(())
            }
        }
    }

    /// Explicitly publish all unpublished dirty extents for `inode` right now.
    pub fn publish_dirty(&self, inode: InodeId) -> Result<u64, VolumeClientError> {
        let stats = self.publish_inode_internal(inode, usize::MAX, false)?;
        Ok(stats.bytes_published)
    }

    /// Truncate `inode` to `new_size`.
    pub fn truncate(&self, inode: InodeId, new_size: u64) -> Result<InodeAttr, VolumeClientError> {
        self.ensure_writable()?;
        if let Some(res) = self
            .dir_leases
            .with_unpublished_file_unflushed(inode, |root| {
                // Locally created unpublished file with no in-flight batch flush: truncate directly
                // in cache and record the explicit unpublished-size marker.
                let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = cache.inodes.get_mut(&inode)
                    && entry.attr.kind == FileKind::Regular
                {
                    entry.truncate_local(new_size);
                    entry.unpublished_size = true;
                    let now = now_unix_ms();
                    entry.dirty_mtime_unix_ms = Some(now);
                    let mut attr = entry.attr.clone();
                    attr.size = entry.local_size;
                    attr.mtime_unix_ms = now;
                    Ok(attr)
                } else {
                    Err(root)
                }
            })
        {
            match res {
                Ok(attr) => return Ok(attr),
                Err(root) => {
                    self.flush_dir_batch(root)?;
                }
            }
        }

        // Read the active lease epoch without mutating local dirty pages/size yet so a
        // rejected Truncate RPC never corrupts cached file length or discards dirty data.
        let lease_epoch = {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache
                .inodes
                .get(&inode)
                .and_then(|entry| entry.lease.map(|l| l.epoch))
        };

        let resp = self.rpc(VolumeRequest::Truncate {
            inode,
            new_size,
            lease_epoch,
            mtime_unix_ms: now_unix_ms(),
        })?;
        match resp {
            VolumeResponse::Attr { attr } => {
                let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = cache.inodes.get_mut(&inode) {
                    entry.truncate_local(new_size);
                    entry.unpublished_size = false;
                    entry.pending_trailing_truncate = false;
                    entry.attr = attr.clone();
                    entry.local_size = new_size;
                }
                Ok(attr)
            }
            _ => Err(VolumeClientError::UnexpectedResponse("Attr")),
        }
    }

    // -----------------------------------------------------------------------
    // Writable shared mappings & msync/munmap_shared (`B:F14.3`)
    // -----------------------------------------------------------------------

    /// Gate creation of a writable shared mapping (`MAP_SHARED | PROT_WRITE`) on `inode`.
    ///
    /// Allowed ONLY when holding an active, non-recalling `Exclusive` lease on `inode`;
    /// returns `Err(VolumeClientError::SharedMmapRefused)` otherwise so SQLite WAL fails
    /// loudly instead of silently corrupting (`B:F14.3`).
    pub fn mmap_shared_writable(&self, inode: InodeId) -> Result<(), VolumeClientError> {
        self.ensure_writable()?;
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = cache.inodes.get_mut(&inode) else {
            return Err(VolumeClientError::SharedMmapRefused);
        };
        if !entry.has_active_exclusive_lease() {
            return Err(VolumeClientError::SharedMmapRefused);
        }
        entry.writable_shared_mmaps += 1;
        entry.shared_mmap_revoked = false;
        Ok(())
    }

    /// Synchronize dirty data for a shared mapping (`msync`) immediately.
    pub fn msync(&self, inode: InodeId) -> Result<(), VolumeClientError> {
        let _ = self.publish_inode_internal(inode, usize::MAX, false)?;
        Ok(())
    }

    /// Unmap a writable shared mapping (`munmap`), immediately publishing dirty data first.
    pub fn munmap_shared(&self, inode: InodeId) -> Result<(), VolumeClientError> {
        let _ = self.publish_inode_internal(inode, usize::MAX, false)?;
        {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cache.inodes.get_mut(&inode) {
                entry.writable_shared_mmaps = entry.writable_shared_mmaps.saturating_sub(1);
                entry.drop_unreferenced_unlinked_dirty();
            }
        }
        self.maybe_release_idle_lease(inode)?;
        Ok(())
    }
}
