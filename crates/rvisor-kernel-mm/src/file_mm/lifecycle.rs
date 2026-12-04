//! `FileContent` lifecycle, creation, queries, resident extent inspection, and
//! slot/metadata helpers on [`MmManager`].

use core::sync::atomic::Ordering;
use std::sync::Arc;

use rvisor_kernel_core::Platform;
use rvisor_kernel_core::kind::FileContent;
use rvisor_kernel_frames::ExtentSlice;
use rvisor_kernel_table::{Handle, RegisteredThread, held_lock_count};

use crate::error::MmError;
use crate::file_content::{
    FileBacking, FileContentInfo, FileContentSlot, FileExtent, FileExtentInit, RmapEntry,
    valid_file_pages,
};
use crate::space::MmManager;
use crate::types::FileContentMeta;

const FC_FLAG_HAS_BACKING: u32 = 1 << 0;

impl<P: Platform> MmManager<P> {
    // =========================================================================
    // FileContent lifecycle & creation
    // =========================================================================

    /// Allocate an empty (`0`-byte) [`FileContent`] row (e.g., for tmpfs/memfs regular files).
    pub fn create_file_content(
        &self,
        thread: &RegisteredThread,
    ) -> Result<Handle<FileContent>, MmError> {
        self.create_file_content_inner(thread, 0, 0, None, Vec::new(), false)
    }

    /// Allocate a sparse [`FileContent`] of `size` bytes (holes fault to zero pages).
    pub fn create_file_content_with_size(
        &self,
        thread: &RegisteredThread,
        size: u64,
    ) -> Result<Handle<FileContent>, MmError> {
        self.create_file_content_inner(thread, size, 0, None, Vec::new(), false)
    }

    /// Allocate a [`FileContent`] initialized with `bytes` (copies bytes into newly
    /// allocated writable extents and marks them dirty in `ExtentPool`).
    pub fn create_file_content_from_bytes(
        &self,
        thread: &RegisteredThread,
        bytes: &[u8],
    ) -> Result<Handle<FileContent>, MmError> {
        let fc = self.create_file_content(thread)?;
        if !bytes.is_empty()
            && let Err(e) = self.write_file(fc, 0, bytes)
        {
            let _ = self.destroy_file_content(thread, fc);
            return Err(e);
        }
        Ok(fc)
    }

    /// Allocate a [`FileContent`] of `size` bytes pre-populated with caller-provided
    /// [`FileExtentInit`] runs (e.g., read-only base image extents from F2 extentfs).
    ///
    /// Extents must be non-overlapping and resident in `self.pool()`. Any extent with
    /// `share_ref == true` increments its `ExtentPool` range refcount so the caller keeps
    /// its reference, and is automatically marked `cow_on_write = true`.
    pub fn create_file_content_from_extents(
        &self,
        thread: &RegisteredThread,
        size: u64,
        extents: &[FileExtentInit],
    ) -> Result<Handle<FileContent>, MmError> {
        let mut acquired: Vec<FileExtent> = Vec::with_capacity(extents.len());
        let mut owned_slices: Vec<ExtentSlice> = Vec::with_capacity(extents.len());

        // Validate ordering/non-overlap and acquire references before publishing the row.
        let mut sorted_inits: Vec<FileExtentInit> = extents.to_vec();
        sorted_inits.sort_by_key(|e| e.file_page);

        let max_pages = valid_file_pages(size);
        let mut prev_end = 0u64;
        for (i, init) in sorted_inits.iter().enumerate() {
            if init.slice.page_count == 0 {
                for s in owned_slices {
                    let _ = self.pool.release_range(s);
                }
                return Err(MmError::InvalidArgument);
            }
            let Some(end_page) = init.file_page.checked_add(init.slice.page_count as u64) else {
                for s in owned_slices {
                    let _ = self.pool.release_range(s);
                }
                return Err(MmError::InvalidArgument);
            };
            if end_page > max_pages {
                for s in owned_slices {
                    let _ = self.pool.release_range(s);
                }
                return Err(MmError::InvalidArgument);
            }
            if i > 0 && init.file_page < prev_end {
                for s in owned_slices {
                    let _ = self.pool.release_range(s);
                }
                return Err(MmError::InvalidArgument);
            }
            prev_end = end_page;

            let slice = if init.share_ref {
                match self.pool.share_range(init.slice) {
                    Ok(s) => {
                        owned_slices.push(s);
                        s
                    }
                    Err(e) => {
                        for s in owned_slices {
                            let _ = self.pool.release_range(s);
                        }
                        return Err(MmError::from(e));
                    }
                }
            } else {
                if !self.pool.is_resident(init.slice) {
                    for s in owned_slices {
                        let _ = self.pool.release_range(s);
                    }
                    return Err(MmError::InvalidArgument);
                }
                init.slice
            };

            let cow = init.cow_on_write || init.share_ref || self.pool.is_shared(slice);
            acquired.push(FileExtent::new(init.file_page, slice, cow));
        }

        let initial_dirty = acquired.iter().any(|e| !e.cow_on_write);
        match self.create_file_content_inner(thread, size, 0, None, acquired, initial_dirty) {
            Ok(fc) => Ok(fc),
            Err(e) => {
                // Only release slices we newly shared; caller retains non-shared slices on error.
                for s in owned_slices {
                    let _ = self.pool.release_range(s);
                }
                Err(e)
            }
        }
    }

    /// Allocate a [`FileContent`] of `size` bytes backed by a pluggable lazy [`FileBacking`]
    /// (e.g., F2 extentfs or M4 pager). Missing pages are populated via
    /// [`FileBacking::page_in`] strictly with zero kernel locks held.
    pub fn create_file_content_with_backing(
        &self,
        thread: &RegisteredThread,
        size: u64,
        backing: Arc<dyn FileBacking>,
    ) -> Result<Handle<FileContent>, MmError> {
        self.create_file_content_inner(thread, size, size, Some(backing), Vec::new(), false)
    }

    /// Create an extent-level copy-on-write clone (reflink) of `src`:
    /// marks all cached extents of `src` as `cow_on_write = true`, synchronously
    /// write-protects `src`'s `MAP_SHARED` mappers, shares all cached extents into a
    /// fresh `FileContent`, and clones `src`'s lazy backing (if any).
    pub fn clone_file_content(
        &self,
        thread: &RegisteredThread,
        src: Handle<FileContent>,
    ) -> Result<Handle<FileContent>, MmError> {
        let src_slot = self.get_fc_slot(src)?;

        // Write-protect src and snapshot its size + shared extents under Level 50.
        let (size, backing_valid_bytes, cloned_extents) = {
            let mut fc_w = self
                .fc_lock
                .write(&self.fc_table, src)
                .ok_or(MmError::InvalidFileContent)?;

            let (size, backing_valid_bytes, shared_rmap, src_extents) = {
                let mut st = src_slot
                    .state
                    .try_write()
                    .expect("fc_lock guarantees exclusivity");
                if st.destroyed {
                    return Err(MmError::InvalidFileContent);
                }
                st.extents.mark_all_cow();
                (
                    st.size,
                    st.backing_valid_bytes,
                    st.rmap.shared_entries(),
                    st.extents.extents().to_vec(),
                )
            };

            // Synchronously write-protect every MAP_SHARED mapper of `src` (`50 -> 100`).
            self.write_protect_rmap_entries_locked(src, &shared_rmap)?;

            let mut cloned = Vec::with_capacity(src_extents.len());
            for ext in src_extents {
                match self.pool.share_range(ext.slice) {
                    Ok(shared_slice) => {
                        cloned.push(FileExtent::new(ext.file_page, shared_slice, true));
                    }
                    Err(e) => {
                        drop(fc_w);
                        for c in cloned {
                            let _ = self.pool.release_range(c.slice);
                        }
                        return Err(MmError::from(e));
                    }
                }
            }

            let meta = fc_w.write(&self.fc_meta);
            meta.content_seq = meta.content_seq.wrapping_add(1);
            (size, backing_valid_bytes, cloned)
        };

        let backing = src_slot.backing.as_ref().map(Arc::clone);
        let src_dirty = src_slot.dirty.load(Ordering::Acquire);
        match self.create_file_content_inner(
            thread,
            size,
            backing_valid_bytes,
            backing,
            cloned_extents.clone(),
            src_dirty,
        ) {
            Ok(dst) => Ok(dst),
            Err(e) => {
                for c in cloned_extents {
                    let _ = self.pool.release_range(c.slice);
                }
                Err(e)
            }
        }
    }

    /// Destroy a [`FileContent`] row and release all cached extents in `ExtentPool`.
    ///
    /// Returns [`MmError::Busy`] if any `AddressSpace` still maps this `FileContent`
    /// (reverse map non-empty).
    pub fn destroy_file_content(
        &self,
        thread: &RegisteredThread,
        fc: Handle<FileContent>,
    ) -> Result<(), MmError> {
        let fc_slot = self.get_fc_slot(fc)?;
        let slices_to_release = {
            let mut fc_w = self
                .fc_lock
                .write(&self.fc_table, fc)
                .ok_or(MmError::InvalidFileContent)?;
            let mut st = fc_slot
                .state
                .try_write()
                .expect("fc_lock guarantees exclusivity");
            if st.destroyed {
                return Err(MmError::InvalidFileContent);
            }
            if !st.rmap.is_empty() {
                return Err(MmError::Busy);
            }
            st.destroyed = true;
            let slices = st.extents.drain_all();
            st.size = 0;
            st.backing_valid_bytes = 0;
            drop(st);
            if let Some(cell) = self.fc_size.get_guarded(&self.fc_table, fc) {
                cell.store(0, Ordering::Release);
            }
            let meta = fc_w.write(&self.fc_meta);
            meta.size = 0;
            meta.cached_pages = 0;
            meta.rmap_count = 0;
            meta.content_seq = meta.content_seq.wrapping_add(1);
            // Detach slot from `fc_slots` BEFORE releasing `fc_w` so no concurrent caller
            // can clone `Arc<FileContentSlot>` after destruction commits.
            self.remove_fc_slot(fc);
            slices
        };

        self.fc_table.free(thread, fc);
        self.release_slices(slices_to_release);
        Ok(())
    }

    /// Drop the owner's reference to `fc` (an unlinked, closed file): destroy it now if
    /// nothing maps it, else when its last mapping goes away (`munmap`, exit), as a Linux
    /// VMA keeps its file alive.
    pub fn release_file_content(
        &self,
        thread: &RegisteredThread,
        fc: Handle<FileContent>,
    ) -> Result<(), MmError> {
        let fc_slot = self.get_fc_slot(fc)?;
        {
            let _fc_w = self
                .fc_lock
                .write(&self.fc_table, fc)
                .ok_or(MmError::InvalidFileContent)?;
            let mut st = fc_slot
                .state
                .try_write()
                .expect("fc_lock guarantees exclusivity");
            if st.destroyed {
                return Err(MmError::InvalidFileContent);
            }
            if !st.rmap.is_empty() {
                st.orphaned = true;
                return Ok(());
            }
        }
        match self.destroy_file_content(thread, fc) {
            Err(MmError::Busy) => self.release_file_content(thread, fc),
            other => other,
        }
    }

    fn create_file_content_inner(
        &self,
        thread: &RegisteredThread,
        size: u64,
        backing_valid_bytes: u64,
        backing: Option<Arc<dyn FileBacking>>,
        initial_extents: Vec<FileExtent>,
        initial_dirty: bool,
    ) -> Result<Handle<FileContent>, MmError> {
        let has_backing = backing.is_some();
        let mut draft = self.fc_table.alloc_draft(thread)?;

        let mut fc_slot =
            FileContentSlot::new(0, size, backing_valid_bytes, backing, initial_dirty);
        let cached_pages = {
            let st = fc_slot.state.get_mut().expect("fresh slot uncontended");
            for ext in initial_extents {
                st.extents.insert(ext);
            }
            st.extents.cached_pages()
        };

        self.fc_size
            .init(&draft, |c| c.store(size, Ordering::Relaxed));
        self.fc_trunc_seq
            .init(&draft, |c| c.store(0, Ordering::Relaxed));
        self.fc_meta.init(
            &mut draft,
            FileContentMeta {
                size,
                content_seq: 1,
                cached_pages,
                rmap_count: 0,
                flags: if has_backing { FC_FLAG_HAS_BACKING } else { 0 },
            },
        );
        let handle = draft.publish();
        fc_slot.generation = handle.generation;
        self.install_fc_slot(handle, Arc::new(fc_slot));
        Ok(handle)
    }

    // =========================================================================
    // FileContent queries & inspection
    // =========================================================================

    /// Lock-free atomic read of the exact byte length of `fc`.
    pub fn file_content_size(&self, fc: Handle<FileContent>) -> Result<u64, MmError> {
        let cell = self
            .fc_size
            .get_guarded(&self.fc_table, fc)
            .ok_or(MmError::InvalidFileContent)?;
        Ok(cell.load(Ordering::Acquire))
    }

    /// Query whether `fc` has ever been dirtied via `write_file`, `truncate_file`,
    /// writable `MAP_SHARED` fault/copy-up, or writable initial extents.
    ///
    /// Sticky across `write_protect_file_content` and never acquires `LockLevel::FileContent`.
    pub fn file_content_is_dirty(&self, fc: Handle<FileContent>) -> bool {
        let Ok(fc_slot) = self.get_fc_slot(fc) else {
            return false;
        };
        fc_slot.dirty.load(Ordering::Acquire)
    }

    /// Snapshot metadata and accounting counters of `fc`.
    pub fn file_content_info(&self, fc: Handle<FileContent>) -> Result<FileContentInfo, MmError> {
        let fc_slot = self.get_fc_slot(fc)?;
        let _fc_r = self
            .fc_lock
            .read(&self.fc_table, fc)
            .ok_or(MmError::InvalidFileContent)?;
        let st = fc_slot
            .state
            .try_read()
            .expect("fc_lock guarantees reader safety");
        if st.destroyed {
            return Err(MmError::InvalidFileContent);
        }
        Ok(FileContentInfo {
            size: st.size,
            cached_pages: st.extents.cached_pages(),
            extent_count: st.extents.extents().len(),
            rmap_count: st.rmap.len(),
            has_backing: fc_slot.backing.is_some(),
        })
    }

    /// Snapshot all reverse-map entries currently referencing `fc`.
    pub fn file_content_rmap_entries(
        &self,
        fc: Handle<FileContent>,
    ) -> Result<Vec<RmapEntry>, MmError> {
        let fc_slot = self.get_fc_slot(fc)?;
        let _fc_r = self
            .fc_lock
            .read(&self.fc_table, fc)
            .ok_or(MmError::InvalidFileContent)?;
        let st = fc_slot
            .state
            .try_read()
            .expect("fc_lock guarantees reader safety");
        if st.destroyed {
            return Err(MmError::InvalidFileContent);
        }
        Ok(st.rmap.overlapping(0, u64::MAX))
    }

    /// Inspect the 1-page [`ExtentSlice`] and `cow_on_write` flag currently cached at
    /// `file_page` inside `fc`, if resident.
    pub fn file_content_extent_for_page(
        &self,
        fc: Handle<FileContent>,
        file_page: u64,
    ) -> Result<Option<(ExtentSlice, bool)>, MmError> {
        let fc_slot = self.get_fc_slot(fc)?;
        let _fc_r = self
            .fc_lock
            .read(&self.fc_table, fc)
            .ok_or(MmError::InvalidFileContent)?;
        let st = fc_slot
            .state
            .try_read()
            .expect("fc_lock guarantees reader safety");
        if st.destroyed {
            return Err(MmError::InvalidFileContent);
        }
        Ok(st.extents.find_page_slice(file_page))
    }

    /// Snapshot all currently cached (resident) extents of `fc` in ascending
    /// `file_page` order as `(file_page, slice, cow_on_write)` tuples in
    /// `O(resident_extents)` time (never scanning sparse holes).
    pub fn file_content_resident_extents(
        &self,
        fc: Handle<FileContent>,
    ) -> Result<Vec<(u64, ExtentSlice, bool)>, MmError> {
        let fc_slot = self.get_fc_slot(fc)?;
        let _fc_r = self
            .fc_lock
            .read(&self.fc_table, fc)
            .ok_or(MmError::InvalidFileContent)?;
        let st = fc_slot
            .state
            .try_read()
            .expect("fc_lock guarantees reader safety");
        if st.destroyed {
            return Err(MmError::InvalidFileContent);
        }
        Ok(st
            .extents
            .extents()
            .iter()
            .map(|e| (e.file_page, e.slice, e.cow_on_write))
            .collect())
    }

    /// Return the current upper byte bound (`backing_valid_bytes`) up to which
    /// `fc`'s lazy [`FileBacking`] remains valid (clamped downward on
    /// `truncate_file` shrink so shrink+regrow never resurrects truncated bytes).
    pub fn file_content_backing_valid_bytes(
        &self,
        fc: Handle<FileContent>,
    ) -> Result<u64, MmError> {
        let fc_slot = self.get_fc_slot(fc)?;
        let _fc_r = self
            .fc_lock
            .read(&self.fc_table, fc)
            .ok_or(MmError::InvalidFileContent)?;
        let st = fc_slot
            .state
            .try_read()
            .expect("fc_lock guarantees reader safety");
        if st.destroyed {
            return Err(MmError::InvalidFileContent);
        }
        Ok(st.backing_valid_bytes)
    }

    /// Populate a caller-allocated resident [`ExtentSlice`] into `fc`'s page cache
    /// at `[file_page_start, file_page_start + slice.page_count)` for any still-missing
    /// in-bounds pages (without overwriting already-cached pages).
    ///
    /// Ownership of `slice`'s refcount transfers to `fc` (any out-of-bounds or
    /// already-resident subranges are released cleanly with zero locks held).
    pub fn insert_file_content_extent(
        &self,
        fc: Handle<FileContent>,
        file_page_start: u64,
        slice: ExtentSlice,
        cow_on_write: bool,
    ) -> Result<(), MmError> {
        debug_assert_eq!(
            held_lock_count(),
            0,
            "insert_file_content_extent must be invoked with zero kernel locks held"
        );
        if slice.page_count == 0 {
            return Ok(());
        }
        let Some(end_page) = file_page_start.checked_add(slice.page_count as u64) else {
            let _ = self.pool.release_range(slice);
            return Err(MmError::InvalidArgument);
        };
        let fc_slot = match self.get_fc_slot(fc) {
            Ok(s) => s,
            Err(e) => {
                let _ = self.pool.release_range(slice);
                return Err(e);
            }
        };

        let (result, discarded) = {
            let Some(mut fc_w) = self.fc_lock.write(&self.fc_table, fc) else {
                let _ = self.pool.release_range(slice);
                return Err(MmError::InvalidFileContent);
            };
            let (res, disc, size, cached_pages, commit) = {
                let mut st = fc_slot
                    .state
                    .try_write()
                    .expect("fc_lock guarantees exclusivity");
                if st.destroyed {
                    (Err(MmError::InvalidFileContent), vec![slice], 0, 0, false)
                } else {
                    let max_pages = valid_file_pages(st.size);
                    let mut disc = Vec::new();
                    if file_page_start >= max_pages {
                        disc.push(slice);
                        (Ok(()), disc, st.size, st.extents.cached_pages(), false)
                    } else {
                        let clipped = if end_page > max_pages {
                            let keep = (max_pages - file_page_start) as u32;
                            let (l, r) = slice.split_at(keep).expect("clipped split in bounds");
                            disc.push(r);
                            l
                        } else {
                            slice
                        };
                        let cow = cow_on_write || self.pool.is_shared(clipped);
                        disc.extend(st.extents.insert_missing_only(FileExtent::new(
                            file_page_start,
                            clipped,
                            cow,
                        )));
                        (Ok(()), disc, st.size, st.extents.cached_pages(), true)
                    }
                }
            };
            if commit {
                self.commit_fc_meta(&mut fc_w, fc, size, cached_pages);
            }
            (res, disc)
        };

        self.release_slices(discarded);
        result
    }

    // =========================================================================
    // Internal helpers for FileContent, rmap, invalidation, and lazy page-in
    // =========================================================================

    pub(crate) fn get_fc_slot(
        &self,
        fc: Handle<FileContent>,
    ) -> Result<Arc<FileContentSlot>, MmError> {
        if !fc.is_valid() {
            return Err(MmError::InvalidFileContent);
        }
        let slots = self.fc_slots.read().expect("fc_slots lock poisoned");
        let slot = slots
            .get(fc.index as usize)
            .and_then(|s| s.as_ref())
            .ok_or(MmError::InvalidFileContent)?;
        if slot.generation != fc.generation {
            return Err(MmError::InvalidFileContent);
        }
        Ok(Arc::clone(slot))
    }

    fn install_fc_slot(&self, fc: Handle<FileContent>, slot: Arc<FileContentSlot>) {
        let mut slots = self.fc_slots.write().expect("fc_slots lock poisoned");
        let idx = fc.index as usize;
        if slots.len() <= idx {
            slots.resize(idx + 1, None);
        }
        slots[idx] = Some(slot);
    }

    fn remove_fc_slot(&self, fc: Handle<FileContent>) {
        let mut slots = self.fc_slots.write().expect("fc_slots lock poisoned");
        let idx = fc.index as usize;
        if let Some(entry) = slots.get_mut(idx)
            && entry
                .as_ref()
                .is_some_and(|s| s.generation == fc.generation)
        {
            *entry = None;
        }
    }

    #[inline]
    pub(super) fn commit_fc_meta(
        &self,
        fc_w: &mut rvisor_kernel_table::RowWriteGuard<'_, FileContent>,
        fc: Handle<FileContent>,
        size: u64,
        cached_pages: u64,
    ) {
        if let Some(cell) = self.fc_size.get_guarded(&self.fc_table, fc) {
            cell.store(size, Ordering::Release);
        }
        let meta = fc_w.write(&self.fc_meta);
        meta.size = size;
        meta.cached_pages = cached_pages;
        meta.content_seq = meta.content_seq.wrapping_add(1);
    }
}
