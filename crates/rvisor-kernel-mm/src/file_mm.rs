#![forbid(unsafe_code)]

//! `FileContent` table operations, extent-backed page cache I/O, reverse-map
//! maintenance, file-backed `mmap`, file page-fault resolution (`SIGBUS` / CoW /
//! copy-up), synchronous `truncate` invalidation, and snapshot write-protection
//! on [`MmManager`] (Package F3).

use core::sync::atomic::Ordering;
use std::collections::BTreeSet;
use std::sync::Arc;

use rvisor_kernel_abi::mm::{
    MAP_ANONYMOUS, MAP_FIXED, MAP_FIXED_NOREPLACE, MAP_PRIVATE, MAP_SHARED, MAP_STACK,
};
use rvisor_kernel_core::kind::{AddressSpace, FileContent, Mapping};
use rvisor_kernel_core::{Access, GuestRange, Platform, Prot};
use rvisor_kernel_frames::{ExtentSlice, PAGE_SIZE};
use rvisor_kernel_table::{Handle, RegisteredThread, RowReadGuard, held_lock_count};

use crate::active::ActiveRun;
use crate::error::{FaultError, FaultResolution, MmError};
use crate::file_content::{
    FileBacking, FileContentInfo, FileContentSlot, FileExtent, FileExtentInit, PageInOutcome,
    PendingRmapUnpin, RmapEntry, valid_file_pages,
};
use crate::space::{
    MAX_COW_BATCH_PAGES, MmManager, PAGE_SIZE_U64, SpaceSlot, ZERO_PAGE, prot_allows_read,
    prot_satisfies_access, ro_prot_needs_write,
};
use crate::types::{FileContentMeta, MappingFlags, VmaOrigin, align_down, prot_from_abi};
use crate::vma::{VmaEntry, validate_and_align_len, validate_user_range};

const FC_FLAG_HAS_BACKING: u32 = 1 << 0;

enum BackingPopulateResult {
    /// Backing supplied an extent (or another thread populated `file_page` concurrently)
    /// and it is now cached in `FileContent`.
    Populated,
    /// Backing confirmed `[file_page_start, file_page_start + page_count)` is a contiguous
    /// zero-filled run containing the requested `file_page` (`page_count >= 1`).
    ZeroRun {
        file_page_start: u64,
        page_count: u32,
        direct_private: bool,
    },
}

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

    // =========================================================================
    // FileContent byte I/O: read_file / write_file / truncate_file
    // =========================================================================

    /// Read up to `dst.len()` bytes starting at `offset` from `fc`'s extent page cache.
    ///
    /// Sparse holes read as zero bytes without allocating frames; lazily backed pages are
    /// populated via [`FileBacking::page_in`] with zero kernel locks held. Returns the
    /// number of bytes read (`0` at or past EOF).
    pub fn read_file(
        &self,
        fc: Handle<FileContent>,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<usize, MmError> {
        let fc_slot = self.get_fc_slot(fc)?;
        if dst.is_empty() {
            let _fc_r = self
                .fc_lock
                .read(&self.fc_table, fc)
                .ok_or(MmError::InvalidFileContent)?;
            if fc_slot
                .state
                .try_read()
                .expect("fc_lock guarantees reader safety")
                .destroyed
            {
                return Err(MmError::InvalidFileContent);
            }
            return Ok(0);
        }

        let mut read_total = 0usize;
        while read_total < dst.len() {
            let Some(cur_off) = offset.checked_add(read_total as u64) else {
                break;
            };

            enum ReadAction {
                Done,
                Advanced(usize),
                NeedPageIn(u64),
            }

            let action = {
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

                if cur_off >= st.size {
                    ReadAction::Done
                } else {
                    let avail = (st.size - cur_off).min((dst.len() - read_total) as u64) as usize;
                    let file_page = cur_off / PAGE_SIZE_U64;
                    let page_off = cur_off % PAGE_SIZE_U64;

                    if let Some(ext) = st.extents.find(file_page) {
                        let rel_page = file_page - ext.file_page;
                        let ext_avail = ((ext.page_count as u64 - rel_page) * PAGE_SIZE_U64
                            - page_off) as usize;
                        let n = avail.min(ext_avail);
                        let ext_byte_off =
                            ext.slice.byte_offset() + rel_page * PAGE_SIZE_U64 + page_off;
                        self.pool
                            .copy_from_guest(
                                ext.slice.extent,
                                ext_byte_off,
                                &mut dst[read_total..read_total + n],
                            )
                            .map_err(|_| MmError::BackingIo)?;
                        ReadAction::Advanced(n)
                    } else if fc_slot.backing.is_some()
                        && file_page < valid_file_pages(st.backing_valid_bytes)
                    {
                        ReadAction::NeedPageIn(file_page)
                    } else {
                        // Sparse hole with no lazy backing: fill zeros up to next cached extent or EOF.
                        let next_ext_byte = st
                            .extents
                            .next_extent_start_after(file_page)
                            .and_then(|p| p.checked_mul(PAGE_SIZE_U64))
                            .unwrap_or(u64::MAX);
                        let hole_avail =
                            next_ext_byte.saturating_sub(cur_off).min(avail as u64) as usize;
                        dst[read_total..read_total + hole_avail].fill(0);
                        ReadAction::Advanced(hole_avail)
                    }
                }
            };

            match action {
                ReadAction::Done => break,
                ReadAction::Advanced(n) => read_total += n,
                ReadAction::NeedPageIn(file_page) => {
                    let populated = matches!(
                        self.populate_backing_page_unlocked(fc, &fc_slot, file_page)?,
                        BackingPopulateResult::Populated
                    );
                    if !populated {
                        // Backing reported sparse hole for `file_page`: re-check under fc_lock
                        // in case a concurrent writer filled it, otherwise zero this page portion.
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
                        if cur_off >= st.size {
                            break;
                        }
                        if st.extents.find(file_page).is_none() {
                            let avail =
                                (st.size - cur_off).min((dst.len() - read_total) as u64) as usize;
                            let page_rem = (PAGE_SIZE_U64 - (cur_off % PAGE_SIZE_U64)) as usize;
                            let n = avail.min(page_rem);
                            dst[read_total..read_total + n].fill(0);
                            read_total += n;
                        }
                    }
                }
            }
        }

        Ok(read_total)
    }

    /// Write `src` bytes starting at `offset` into `fc`'s extent page cache, extending the
    /// file size if `offset + src.len() > size`.
    ///
    /// Guarantees:
    /// - Extent-level copy-on-write: when writing to a `cow_on_write` (or externally shared)
    ///   extent, copies up ONLY the affected page subrange into a fresh writable extent,
    ///   leaving untouched pages of the original extent zero-copy shared.
    /// - Synchronous invalidation (Hazard A:F6): when an extent is replaced by copy-up,
    ///   synchronously invalidates every overlapping clean/shared mapping in `rmap`
    ///   (`LockLevel::FileContent (50)` -> `LockLevel::AddressSpaceActive (100)`) BEFORE
    ///   returning.
    /// - Marks every written 4 KiB page in `rvisor-kernel-frames`'s R2 software `DirtyPageSet`.
    pub fn write_file(
        &self,
        fc: Handle<FileContent>,
        offset: u64,
        src: &[u8],
    ) -> Result<usize, MmError> {
        let fc_slot = self.get_fc_slot(fc)?;
        if src.is_empty() {
            let _fc_r = self
                .fc_lock
                .read(&self.fc_table, fc)
                .ok_or(MmError::InvalidFileContent)?;
            if fc_slot
                .state
                .try_read()
                .expect("fc_lock guarantees reader safety")
                .destroyed
            {
                return Err(MmError::InvalidFileContent);
            }
            return Ok(0);
        }
        offset
            .checked_add(src.len() as u64)
            .ok_or(MmError::InvalidArgument)?;

        // If writing strictly past an existing non-page-aligned EOF, zero the old EOF page's
        // tail bytes first so stale MAP_SHARED bytes past old EOF never leak into the gap.
        self.zero_old_eof_tail_if_extending(fc, &fc_slot, offset)?;

        let mut written = 0usize;
        while written < src.len() {
            let cur_off = offset + (written as u64);
            let remaining = src.len() - written;
            let file_page = cur_off / PAGE_SIZE_U64;
            let page_off = (cur_off % PAGE_SIZE_U64) as usize;

            enum WriteStep {
                Advanced(usize, Vec<ExtentSlice>),
                NeedPageIn(u64),
                Failed(MmError, Vec<ExtentSlice>),
            }

            let step = {
                let mut fc_w = self
                    .fc_lock
                    .write(&self.fc_table, fc)
                    .ok_or(MmError::InvalidFileContent)?;

                let (existing_opt, backing_valid_bytes, rmap_empty, next_ext_page) = {
                    let st = fc_slot
                        .state
                        .try_read()
                        .expect("fc_lock guarantees exclusivity");
                    if st.destroyed {
                        return Err(MmError::InvalidFileContent);
                    }
                    (
                        st.extents.find(file_page),
                        st.backing_valid_bytes,
                        st.rmap.is_empty(),
                        st.extents.next_extent_start_after(file_page),
                    )
                };

                match existing_opt {
                    Some(ext) => {
                        let rel_start = (file_page - ext.file_page) as u32;
                        let max_pages_in_ext =
                            (ext.page_count - rel_start).min(MAX_COW_BATCH_PAGES);
                        let max_bytes = (max_pages_in_ext as usize) * PAGE_SIZE - page_off;
                        let n = remaining.min(max_bytes);
                        let touched_pages = ((page_off + n).div_ceil(PAGE_SIZE)) as u32;
                        let sub_slice = ext
                            .slice
                            .subrange(rel_start, touched_pages)
                            .map_err(MmError::from)?;

                        let needs_cow =
                            ext.cow_on_write || (rmap_empty && self.pool.is_shared(sub_slice));

                        if !needs_cow {
                            // Writable in-place extent: copy directly (marks R2 dirty!).
                            let ext_byte_off = sub_slice.byte_offset() + (page_off as u64);
                            self.pool
                                .copy_to_guest(
                                    sub_slice.extent,
                                    ext_byte_off,
                                    &src[written..written + n],
                                )
                                .map_err(|_| MmError::BackingIo)?;
                            fc_slot.dirty.store(true, Ordering::Release);

                            let new_end = cur_off + (n as u64);
                            let (new_size, cached_pages) = {
                                let mut st = fc_slot
                                    .state
                                    .try_write()
                                    .expect("fc_lock guarantees exclusivity");
                                if new_end > st.size {
                                    st.size = new_end;
                                }
                                (st.size, st.extents.cached_pages())
                            };
                            self.commit_fc_meta(&mut fc_w, fc, new_size, cached_pages);
                            WriteStep::Advanced(n, Vec::new())
                        } else {
                            // Extent copy-up on ONLY the affected `touched_pages` subrange!
                            let full_page_overwrite =
                                page_off == 0 && n == (touched_pages as usize) * PAGE_SIZE;
                            let new_slice = if full_page_overwrite {
                                self.pool.alloc_extent(touched_pages)?
                            } else {
                                self.pool.duplicate_slice(sub_slice)?
                            };
                            if let Err(_e) = self.pool.copy_to_guest(
                                new_slice.extent,
                                page_off as u64,
                                &src[written..written + n],
                            ) {
                                let _ = self.pool.release_range(new_slice);
                                return Err(MmError::BackingIo);
                            }

                            let new_end = cur_off + (n as u64);
                            let page_end = file_page + (touched_pages as u64);
                            let (mut displaced, overlapping_rmap, new_size, cached_pages) = {
                                let mut st = fc_slot
                                    .state
                                    .try_write()
                                    .expect("fc_lock guarantees exclusivity");
                                let disp = st
                                    .extents
                                    .replace_range(FileExtent::new(file_page, new_slice, false));
                                if new_end > st.size {
                                    st.size = new_end;
                                }
                                let ov = st.rmap.overlapping(file_page, page_end);
                                (disp, ov, st.size, st.extents.cached_pages())
                            };
                            fc_slot.dirty.store(true, Ordering::Release);
                            self.commit_fc_meta(&mut fc_w, fc, new_size, cached_pages);

                            // Synchronously invalidate all clean/shared mappers in `rmap`
                            // (`FileContent (50)` -> `AddressSpaceActive (100)`) BEFORE returning!
                            let (as_displaced, inv_err) = self.invalidate_rmap_entries_locked(
                                fc,
                                &overlapping_rmap,
                                file_page,
                                page_end,
                                false,
                            );
                            displaced.extend(as_displaced);
                            if let Some(err) = inv_err {
                                WriteStep::Failed(err, displaced)
                            } else {
                                WriteStep::Advanced(n, displaced)
                            }
                        }
                    }
                    None => {
                        // Missing from extent cache. If lazily backed and this is a partial-page
                        // overwrite within valid backing range, page-in first with ZERO locks held!
                        let is_partial = page_off != 0 || remaining < PAGE_SIZE;
                        if fc_slot.backing.is_some()
                            && is_partial
                            && file_page < valid_file_pages(backing_valid_bytes)
                        {
                            WriteStep::NeedPageIn(file_page)
                        } else {
                            // Allocate a fresh contiguous writable extent up to the next cached
                            // extent (or MAX_COW_BATCH_PAGES).
                            let gap_pages = match next_ext_page {
                                Some(next_p) if next_p > file_page => {
                                    (next_p - file_page).min(MAX_COW_BATCH_PAGES as u64) as u32
                                }
                                _ => MAX_COW_BATCH_PAGES,
                            };
                            let max_bytes = (gap_pages as usize) * PAGE_SIZE - page_off;
                            let n = remaining.min(max_bytes);
                            let alloc_pages = ((page_off + n).div_ceil(PAGE_SIZE)) as u32;

                            // If backing exists and the tail page of this multi-page write is
                            // partial and within valid backing bytes, clamp before that tail page
                            // so the next iteration pages it in cleanly.
                            let end_page_partial = !(page_off + n).is_multiple_of(PAGE_SIZE)
                                && (file_page + (alloc_pages as u64) - 1)
                                    < valid_file_pages(backing_valid_bytes);
                            let (actual_n, actual_pages) =
                                if fc_slot.backing.is_some() && end_page_partial && alloc_pages > 1
                                {
                                    let full_pages = alloc_pages - 1;
                                    let full_bytes = (full_pages as usize) * PAGE_SIZE - page_off;
                                    (full_bytes, full_pages)
                                } else {
                                    (n, alloc_pages)
                                };

                            let new_slice = self.pool.alloc_extent(actual_pages)?;
                            if let Err(_e) = self.pool.copy_to_guest(
                                new_slice.extent,
                                page_off as u64,
                                &src[written..written + actual_n],
                            ) {
                                let _ = self.pool.release_range(new_slice);
                                return Err(MmError::BackingIo);
                            }

                            let new_end = cur_off + (actual_n as u64);
                            let (new_size, cached_pages) = {
                                let mut st = fc_slot
                                    .state
                                    .try_write()
                                    .expect("fc_lock guarantees exclusivity");
                                st.extents
                                    .insert(FileExtent::new(file_page, new_slice, false));
                                if new_end > st.size {
                                    st.size = new_end;
                                }
                                (st.size, st.extents.cached_pages())
                            };
                            fc_slot.dirty.store(true, Ordering::Release);
                            self.commit_fc_meta(&mut fc_w, fc, new_size, cached_pages);
                            WriteStep::Advanced(actual_n, Vec::new())
                        }
                    }
                }
            };

            match step {
                WriteStep::Advanced(n, displaced) => {
                    self.release_slices(displaced);
                    written += n;
                }
                WriteStep::Failed(err, displaced) => {
                    self.release_slices(displaced);
                    return Err(err);
                }
                WriteStep::NeedPageIn(page) => {
                    let populated = matches!(
                        self.populate_backing_page_unlocked(fc, &fc_slot, page)?,
                        BackingPopulateResult::Populated
                    );
                    if !populated {
                        // Backing reported sparse hole: allocate a zero page directly so next
                        // iteration hits the resident writable branch without looping!
                        let zero_slice = self.pool.alloc_extent(1)?;
                        let (res, discard) = {
                            let Some(mut fc_w) = self.fc_lock.write(&self.fc_table, fc) else {
                                let _ = self.pool.release_range(zero_slice);
                                return Err(MmError::InvalidFileContent);
                            };
                            let (res, disc, sz, cp) = {
                                let mut st = fc_slot
                                    .state
                                    .try_write()
                                    .expect("fc_lock guarantees exclusivity");
                                if st.destroyed {
                                    (Err(MmError::InvalidFileContent), vec![zero_slice], 0, 0)
                                } else {
                                    let d = st.extents.insert_missing_only(FileExtent::new(
                                        page, zero_slice, false,
                                    ));
                                    (Ok(()), d, st.size, st.extents.cached_pages())
                                }
                            };
                            if res.is_ok() {
                                self.commit_fc_meta(&mut fc_w, fc, sz, cp);
                            }
                            (res, disc)
                        };
                        self.release_slices(discard);
                        res?;
                    }
                }
            }
        }

        Ok(written)
    }

    /// Resize `fc` to `new_size` bytes with synchronous reverse-map invalidation (Hazard A:F6).
    ///
    /// Lock order: acquires `LockLevel::FileContent (50)` (write) -> each overlapping
    /// `AddressSpace`'s `LockLevel::AddressSpaceActive (100)` (write) -> calls `Platform::unmap`
    /// synchronously -> drops truncated extent references -> updates `file_size`.
    ///
    /// Guarantees:
    /// - Returns ONLY AFTER every address space mapping truncated pages (`>= align_up(new_size)`)
    ///   has been unmapped from both `ActiveState` and `Platform`.
    /// - Subsequent guest access to any truncated page in ANY address space faults with
    ///   [`FaultError::SigBus`].
    /// - Shrinking mid-page zeroes tail bytes `(new_size % 4096)..4096` in the page-cache
    ///   extent (breaking `cow_on_write` + invalidating clean/shared mappers if needed).
    /// - Growing past a partial EOF page zeroes the old partial tail bytes so stale bytes
    ///   written past the old EOF via `MAP_SHARED` are never exposed.
    pub fn truncate_file(&self, fc: Handle<FileContent>, new_size: u64) -> Result<(), MmError> {
        let fc_slot = self.get_fc_slot(fc)?;

        let (slices_to_release, op_err) = {
            let mut fc_w = self
                .fc_lock
                .write(&self.fc_table, fc)
                .ok_or(MmError::InvalidFileContent)?;

            let (destroyed, old_size) = {
                let st = fc_slot
                    .state
                    .try_read()
                    .expect("fc_lock guarantees exclusivity");
                (st.destroyed, st.size)
            };
            if destroyed {
                return Err(MmError::InvalidFileContent);
            }

            if new_size == old_size {
                return Ok(());
            }

            let mut to_release: Vec<ExtentSlice> = Vec::new();
            let mut first_err: Option<MmError> = None;

            if new_size > old_size {
                // Growing: if old_size ended mid-page, zero the old EOF tail bytes.
                if !old_size.is_multiple_of(PAGE_SIZE_U64) {
                    let tail_page = old_size / PAGE_SIZE_U64;
                    let tail_off = (old_size % PAGE_SIZE_U64) as usize;
                    let (extra, err) =
                        self.zero_page_tail_locked(fc, &fc_slot, tail_page, tail_off);
                    to_release.extend(extra);
                    if first_err.is_none() {
                        first_err = err;
                    }
                }
                let (commit_size, cached_pages) = {
                    let mut st = fc_slot
                        .state
                        .try_write()
                        .expect("fc_lock guarantees exclusivity");
                    if first_err.is_none() {
                        st.size = new_size;
                        fc_slot.dirty.store(true, Ordering::Release);
                    }
                    (st.size, st.extents.cached_pages())
                };
                self.commit_fc_meta(&mut fc_w, fc, commit_size, cached_pages);
            } else {
                // Shrinking:
                // 1. If new_size lands mid-page, zero bytes `(new_size % 4096)..4096` in that page.
                if !new_size.is_multiple_of(PAGE_SIZE_U64) {
                    let tail_page = new_size / PAGE_SIZE_U64;
                    let tail_off = (new_size % PAGE_SIZE_U64) as usize;
                    let (extra, err) =
                        self.zero_page_tail_locked(fc, &fc_slot, tail_page, tail_off);
                    to_release.extend(extra);
                    if first_err.is_none() {
                        first_err = err;
                    }
                }

                // 2. Synchronously invalidate ALL mappings (MAP_SHARED + MAP_PRIVATE, including
                //    already-CoW-broken private pages!) covering pages `>= keep_pages`.
                let keep_pages = valid_file_pages(new_size);
                let overlapping_rmap = {
                    let st = fc_slot
                        .state
                        .try_read()
                        .expect("fc_lock guarantees exclusivity");
                    st.rmap.overlapping(keep_pages, u64::MAX)
                };
                let (as_displaced, inv_err) = self.invalidate_rmap_entries_locked(
                    fc,
                    &overlapping_rmap,
                    keep_pages,
                    u64::MAX,
                    true,
                );
                to_release.extend(as_displaced);
                if first_err.is_none() {
                    first_err = inv_err;
                }

                // 3. Drop truncated extents from page cache, record shrink epoch for fork_cow
                //    ABA detection, and update file size + backing bound.
                let (dropped_cache, cached_pages, new_shrink_seq) = {
                    let mut st = fc_slot
                        .state
                        .try_write()
                        .expect("fc_lock guarantees exclusivity");
                    let dropped = st.extents.truncate_from(keep_pages);
                    st.size = new_size;
                    st.backing_valid_bytes = st.backing_valid_bytes.min(new_size);
                    fc_slot.dirty.store(true, Ordering::Release);
                    let seq = st.record_shrink(keep_pages);
                    (dropped, st.extents.cached_pages(), seq)
                };
                to_release.extend(dropped_cache);
                if let Some(cell) = self.fc_trunc_seq.get_guarded(&self.fc_table, fc) {
                    cell.store(new_shrink_seq, Ordering::Release);
                }
                self.commit_fc_meta(&mut fc_w, fc, new_size, cached_pages);
            }

            (to_release, first_err)
        };

        self.release_slices(slices_to_release);
        if let Some(err) = op_err {
            return Err(err);
        }
        Ok(())
    }

    // =========================================================================
    // Snapshot write-protection helpers
    // =========================================================================

    /// Mark all cached extents of `fc` as copy-on-write (`cow_on_write = true`) and
    /// synchronously write-protect every writable `MAP_SHARED` mapping in `fc`'s `rmap`
    /// (`LockLevel::FileContent (50)` -> `LockLevel::AddressSpaceActive (100)`).
    ///
    /// A subsequent guest write (or `copy_out` / `write_file`) through any `MAP_SHARED`
    /// mapping will perform extent copy-up and synchronously invalidate every other
    /// mapping in `rmap` before returning.
    pub fn write_protect_file_content(&self, fc: Handle<FileContent>) -> Result<(), MmError> {
        let fc_slot = self.get_fc_slot(fc)?;
        let mut fc_w = self
            .fc_lock
            .write(&self.fc_table, fc)
            .ok_or(MmError::InvalidFileContent)?;

        let shared_rmap = {
            let mut st = fc_slot
                .state
                .try_write()
                .expect("fc_lock guarantees exclusivity");
            if st.destroyed {
                return Err(MmError::InvalidFileContent);
            }
            st.extents.mark_all_cow();
            st.rmap.shared_entries()
        };

        self.write_protect_rmap_entries_locked(fc, &shared_rmap)?;

        let meta = fc_w.write(&self.fc_meta);
        meta.content_seq = meta.content_seq.wrapping_add(1);
        Ok(())
    }

    /// Synchronously write-protect all writable mappings in `as_handle` (for M3 snapshots
    /// and Hazard A:F6 testing).
    ///
    /// For every file mapping in `as_handle` (shared or private), also marks the underlying
    /// `FileContent` copy-on-write and write-protects every `MAP_SHARED` mapper via
    /// [`Self::write_protect_file_content`], so a later `write_file` copies up instead of
    /// changing a clean page a snapshot still reads (issue 347). Strictly preserves lock
    /// order and never holds `AddressSpaceMapping (40)` across `Platform::protect`.
    pub fn write_protect_address_space(
        &self,
        as_handle: Handle<AddressSpace>,
    ) -> Result<(), MmError> {
        let slot = self.get_slot(as_handle)?;
        self.platform_agrees(&slot)?;

        // Step 1: Under AddressSpaceMapping (40, read), collect all distinct mapped FileContents.
        let mapped_fcs: BTreeSet<Handle<FileContent>> = {
            let _map_r = self
                .mapping_lock
                .read(&self.as_table, as_handle)
                .ok_or(MmError::InvalidAddressSpace)?;
            let idx = slot
                .vma_index
                .try_read()
                .expect("mapping_lock guarantees reader safety");
            idx.entries()
                .iter()
                .filter(|e| e.is_file_backed())
                .map(|e| e.file_content)
                .collect()
        };

        // Step 2: With Level 40 dropped, write-protect every referenced FileContent
        // (strictly Level 50 -> Level 100 across all mappers).
        for fc in mapped_fcs {
            match self.write_protect_file_content(fc) {
                Ok(()) | Err(MmError::InvalidFileContent) => {}
                Err(e) => return Err(e),
            }
        }

        // Step 3: Under AddressSpaceActive (100, write), strip WRITE from all remaining
        // non-immutable installed runs in `as_handle`.
        let mut active_w = self
            .active_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;

        let protect_ops: Vec<(usize, GuestRange, Prot)> = {
            let active = slot
                .active
                .try_read()
                .expect("active_lock guarantees exclusivity");
            let mut ops = Vec::new();
            for (i, run) in active.runs().iter().enumerate() {
                if !run.flags.is_immutable()
                    && let Some(cur) = run.installed_prot
                    && cur.write()
                {
                    ops.push((i, run.guest_range(), Prot(cur.0 & !Prot::WRITE.0)));
                }
            }
            ops
        };

        for &(_, guest_range, ro_prot) in &protect_ops {
            self.platform
                .protect(slot.platform_space, guest_range, ro_prot)?;
        }

        if !protect_ops.is_empty() {
            let (backed, installed) = {
                let mut active = slot
                    .active
                    .try_write()
                    .expect("active_lock guarantees exclusivity");
                let total = active.runs().len();
                for (i, _, ro_prot) in protect_ops {
                    active.runs_mut()[i].installed_prot = Some(ro_prot);
                }
                active.finish_bulk_update(0..total);
                (active.backed_pages(), active.installed_pages())
            };
            self.bump_active_meta(&mut active_w, backed, installed);
        }

        Ok(())
    }

    // =========================================================================
    // File-backed mmap (MAP_SHARED and MAP_PRIVATE)
    // =========================================================================

    /// Linux file-backed `mmap(2)` accepting kernel [`Prot`], UAPI `MAP_*` `flags`,
    /// a [`FileContent`] handle, and page-aligned `file_offset`.
    ///
    /// - Validates `file_offset & 4095 == 0`, no offset overflow, Rule H2 reserved holes,
    ///   and trampoline immutability.
    /// - Supports `MAP_SHARED`, `MAP_PRIVATE`, `MAP_FIXED`, `MAP_FIXED_NOREPLACE`, and
    ///   hint / top-down VA placement.
    /// - Registers the mapping in `file_content`'s reverse map under
    ///   `AddressSpaceMapping (40)` -> `FileContent (50)` and cleanly removes superseded
    ///   rmap entries on `MAP_FIXED` replacement.
    #[allow(clippy::too_many_arguments)]
    pub fn mmap_file(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot: Prot,
        flags: u32,
        file_content: Handle<FileContent>,
        file_offset: u64,
    ) -> Result<u64, MmError> {
        self.mmap_file_ext(
            thread,
            as_handle,
            addr,
            len,
            prot,
            flags,
            file_content,
            file_offset,
            MappingFlags::default(),
        )
    }

    /// [`Self::mmap_file`] recording `extra` VMA flags (e.g. [`MappingFlags::NO_MAYWRITE`]).
    #[allow(clippy::too_many_arguments)]
    pub fn mmap_file_ext(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot: Prot,
        flags: u32,
        file_content: Handle<FileContent>,
        file_offset: u64,
        extra: MappingFlags,
    ) -> Result<u64, MmError> {
        self.mmap_file_ext_with_origin(
            thread,
            as_handle,
            addr,
            len,
            prot,
            flags,
            file_content,
            file_offset,
            extra,
            None,
        )
    }

    /// [`Self::mmap_file_ext`] attaching optional `/proc/<pid>/maps` [`VmaOrigin`] metadata.
    #[allow(clippy::too_many_arguments)]
    pub fn mmap_file_ext_with_origin(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot: Prot,
        flags: u32,
        file_content: Handle<FileContent>,
        file_offset: u64,
        extra: MappingFlags,
        origin: Option<Arc<VmaOrigin>>,
    ) -> Result<u64, MmError> {
        if extra.contains(MappingFlags::NO_MAYWRITE) && prot.write() && flags & MAP_SHARED != 0 {
            return Err(MmError::PermissionDenied);
        }
        let aligned_len = validate_and_align_len(&self.layout, len)?;

        if !file_offset.is_multiple_of(self.layout.page_size) {
            return Err(MmError::InvalidArgument);
        }
        if file_offset.checked_add(aligned_len).is_none() {
            return Err(MmError::InvalidArgument);
        }

        let is_private = (flags & MAP_PRIVATE) != 0;
        let is_shared = (flags & MAP_SHARED) != 0;
        if is_private == is_shared {
            return Err(MmError::InvalidArgument);
        }
        if (flags & MAP_ANONYMOUS) != 0 {
            return Err(MmError::InvalidArgument);
        }
        let allowed_flags = MAP_PRIVATE | MAP_SHARED | MAP_FIXED | MAP_FIXED_NOREPLACE | MAP_STACK;
        if (flags & !allowed_flags) != 0 {
            return Err(MmError::InvalidArgument);
        }

        // Validate FileContent handle up front before acquiring address-space locks.
        let fc_slot = self.get_fc_slot(file_content)?;

        let is_fixed_noreplace = (flags & MAP_FIXED_NOREPLACE) != 0;
        let is_fixed = (flags & MAP_FIXED) != 0;

        let mut vma_flags = MappingFlags::FILE.union(extra);
        if is_private {
            vma_flags = vma_flags.union(MappingFlags::PRIVATE);
        } else {
            vma_flags = vma_flags.union(MappingFlags::SHARED);
        }
        if (flags & MAP_STACK) != 0 {
            vma_flags = vma_flags.union(MappingFlags::STACK);
        }

        let slot = self.get_slot(as_handle)?;
        let mut map_w = self
            .mapping_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;

        if is_fixed || is_fixed_noreplace {
            let range = validate_user_range(&self.layout, addr, aligned_len)?;
            let start = range.start;
            let end = start + range.len;

            if is_fixed_noreplace {
                let overlaps = slot
                    .vma_index
                    .try_read()
                    .expect("mapping_lock guarantees exclusivity")
                    .overlaps_any(start, end);
                if overlaps {
                    return Err(MmError::Exists);
                }
                let vma_h = self.insert_file_vma_locked(
                    thread,
                    &mut map_w,
                    &slot,
                    start,
                    end,
                    prot,
                    vma_flags,
                    file_content,
                    file_offset,
                    origin,
                )?;
                if let Err(e) = self.rmap_insert_under_mapping_lock(
                    file_content,
                    &fc_slot,
                    RmapEntry::new(as_handle, vma_h, start, end - start, file_offset, is_shared),
                ) {
                    self.remove_single_vma_locked(thread, &mut map_w, &slot, vma_h);
                    return Err(e);
                }
                map_w.write(&self.mapping_meta).mapping_seq =
                    map_w.read(&self.mapping_meta).mapping_seq.wrapping_add(1);
                return Ok(start);
            }

            // MAP_FIXED: check immutable overlaps and verify FileContent is still live before unmapping.
            let has_overlap = {
                let idx = slot
                    .vma_index
                    .try_read()
                    .expect("mapping_lock guarantees exclusivity");
                if idx.overlaps_immutable(start, end) {
                    return Err(MmError::ImmutableMapping);
                }
                idx.overlaps_any(start, end)
            };
            if !self.fc_table.is_live(file_content) {
                return Err(MmError::InvalidFileContent);
            }
            let (had_overlap, pending_unpins) = if has_overlap {
                self.unmap_vmas_locked(thread, as_handle, &mut map_w, &slot, start, end)?
            } else {
                (false, Vec::new())
            };
            let vma_h = match self.insert_file_vma_locked(
                thread,
                &mut map_w,
                &slot,
                start,
                end,
                prot,
                vma_flags,
                file_content,
                file_offset,
                origin,
            ) {
                Ok(h) => h,
                Err(e) => {
                    if had_overlap {
                        self.finish_fixed_unmap_on_error(
                            thread,
                            as_handle,
                            &slot,
                            map_w,
                            start,
                            end,
                            pending_unpins,
                        );
                    }
                    return Err(e);
                }
            };
            if let Err(e) = self.rmap_insert_under_mapping_lock(
                file_content,
                &fc_slot,
                RmapEntry::new(as_handle, vma_h, start, end - start, file_offset, is_shared),
            ) {
                self.remove_single_vma_locked(thread, &mut map_w, &slot, vma_h);
                if had_overlap {
                    self.finish_fixed_unmap_on_error(
                        thread,
                        as_handle,
                        &slot,
                        map_w,
                        start,
                        end,
                        pending_unpins,
                    );
                }
                return Err(e);
            }
            map_w.write(&self.mapping_meta).mapping_seq =
                map_w.read(&self.mapping_meta).mapping_seq.wrapping_add(1);

            if had_overlap {
                let Some(active_w) = self.active_lock.write(&self.as_table, as_handle) else {
                    drop(map_w);
                    self.release_pending_rmap_unpins(thread, &pending_unpins);
                    return Err(MmError::InvalidAddressSpace);
                };
                drop(map_w);
                let unmap_res = self.unmap_active_range_locked(active_w, &slot, start, end);
                self.release_pending_rmap_unpins(thread, &pending_unpins);
                let released = unmap_res?;
                self.release_slices(released);
            }
            return Ok(start);
        }

        // Non-fixed file mmap: try page-aligned hint if valid & free, else top-down gap.
        let mut used_hint = false;
        let chosen_start = {
            let idx = slot
                .vma_index
                .try_read()
                .expect("mapping_lock guarantees exclusivity");
            let mut found = None;
            if addr != 0 {
                let hint = align_down(addr, self.layout.page_size);
                if let Some(hint_end) = hint.checked_add(aligned_len)
                    && self.layout.is_user_mappable(hint, aligned_len)
                    && !self.layout.overlaps_reserved(hint, aligned_len)
                    && !idx.overlaps_any(hint, hint_end)
                {
                    found = Some(hint);
                    used_hint = true;
                }
            }
            if found.is_none() {
                let cursor = map_w.read(&self.mapping_meta).mmap_cursor;
                let floor = self.layout.user_mappable.start;
                found = idx
                    .find_top_down_gap(cursor, floor, aligned_len)
                    .or_else(|| {
                        if cursor < self.layout.default_mmap_top {
                            idx.find_top_down_gap(self.layout.default_mmap_top, floor, aligned_len)
                        } else {
                            None
                        }
                    });
            }
            found.ok_or(MmError::OutOfMemory)?
        };

        let chosen_end = chosen_start + aligned_len;
        let vma_h = self.insert_file_vma_locked(
            thread,
            &mut map_w,
            &slot,
            chosen_start,
            chosen_end,
            prot,
            vma_flags,
            file_content,
            file_offset,
            origin,
        )?;
        if let Err(e) = self.rmap_insert_under_mapping_lock(
            file_content,
            &fc_slot,
            RmapEntry::new(
                as_handle,
                vma_h,
                chosen_start,
                aligned_len,
                file_offset,
                is_shared,
            ),
        ) {
            self.remove_single_vma_locked(thread, &mut map_w, &slot, vma_h);
            return Err(e);
        }

        let meta = map_w.write(&self.mapping_meta);
        if !used_hint {
            meta.mmap_cursor = chosen_start;
        }
        meta.mapping_seq = meta.mapping_seq.wrapping_add(1);
        Ok(chosen_start)
    }

    /// Convenience wrapper over [`Self::mmap_file`] accepting raw Linux `PROT_*` bits.
    #[allow(clippy::too_many_arguments)]
    pub fn mmap_file_abi(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot_bits: u32,
        flags: u32,
        file_content: Handle<FileContent>,
        file_offset: u64,
    ) -> Result<u64, MmError> {
        let prot = prot_from_abi(prot_bits)?;
        self.mmap_file(
            thread,
            as_handle,
            addr,
            len,
            prot,
            flags,
            file_content,
            file_offset,
        )
    }

    // =========================================================================
    // File-backed page-fault resolution (SIGBUS / MAP_SHARED / MAP_PRIVATE / ptrace)
    // =========================================================================

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn handle_file_fault(
        &self,
        as_handle: Handle<AddressSpace>,
        slot: &SpaceSlot,
        addr: u64,
        page_va: u64,
        access: Access,
        initial_map_r: RowReadGuard<'_, AddressSpace>,
        initial_vma: VmaEntry,
    ) -> Result<FaultResolution, FaultError> {
        let page_range = GuestRange::new(page_va, self.layout.page_size);
        let mut did_cow_up = false;
        let mut first_attempt = Some((initial_map_r, initial_vma));

        loop {
            let (map_r, vma) = match first_attempt.take() {
                Some(pair) => pair,
                None => {
                    let map_r = self
                        .mapping_lock
                        .read(&self.as_table, as_handle)
                        .ok_or(FaultError::InvalidAddressSpace)?;
                    let Some(vma) = slot
                        .vma_index
                        .try_read()
                        .expect("mapping_lock guarantees reader safety")
                        .lookup(addr)
                    else {
                        return Err(FaultError::map_error(addr));
                    };
                    if vma.prot == Prot::NONE
                        || (access == Access::READ && !prot_allows_read(vma.prot))
                        || (access == Access::WRITE && !vma.prot.write())
                        || (access == Access::EXEC && !vma.prot.exec())
                    {
                        return Err(FaultError::access_error(addr));
                    }
                    if !vma.is_file_backed() {
                        drop(map_r);
                        return self.handle_fault(as_handle, addr, access);
                    }
                    (map_r, vma)
                }
            };

            let fc = vma.file_content;
            let file_page = vma.file_offset_at(page_va) / PAGE_SIZE_U64;
            let fc_slot = self
                .get_fc_slot(fc)
                .map_err(|_| FaultError::bus_error(addr))?;

            // Acquire FileContent (50, read) strictly AFTER AddressSpaceMapping (40, read).
            let fc_r = self
                .fc_lock
                .read(&self.fc_table, fc)
                .ok_or_else(|| FaultError::bus_error(addr))?;

            let (file_size, backing_valid_bytes, fc_ext_opt) = {
                let st = fc_slot
                    .state
                    .try_read()
                    .expect("fc_lock guarantees reader safety");
                if st.destroyed {
                    return Err(FaultError::bus_error(addr));
                }
                (st.size, st.backing_valid_bytes, st.extents.find(file_page))
            };

            // Linux SIGBUS check: page completely beyond align_up(file_size, PAGE_SIZE).
            if file_page >= valid_file_pages(file_size) {
                return Err(FaultError::bus_error(addr));
            }

            // Acquire AddressSpaceActive (100, write) strictly AFTER Level 40 & Level 50,
            // then IMMEDIATELY drop AddressSpaceMapping (40) BEFORE any Platform call!
            let mut active_w = self
                .active_lock
                .write(&self.as_table, as_handle)
                .ok_or(FaultError::InvalidAddressSpace)?;
            drop(map_r);

            let existing = {
                let active = slot
                    .active
                    .try_read()
                    .expect("active_lock guarantees exclusivity");
                active.find(page_va).map(|r| {
                    (
                        r.slice_for_page(page_va),
                        r.installed_prot,
                        r.is_cow_private,
                    )
                })
            };

            // Fast path 1: Already-CoW-broken MAP_PRIVATE page (e.g., inherited across fork_cow
            // or previously broken on a sparse hole) — resolve without touching FileContent cache!
            if let Some((cur_slice, installed_opt, true)) = existing {
                drop(fc_r);
                let mut slice_to_release: Option<ExtentSlice> = None;
                let res = self.resolve_cow_private_file_page(
                    slot,
                    &mut active_w,
                    vma,
                    addr,
                    page_va,
                    page_range,
                    access,
                    cur_slice,
                    installed_opt,
                    &mut slice_to_release,
                )?;
                drop(active_w);
                if let Some(old) = slice_to_release {
                    let _ = self.pool.release_range(old);
                }
                return Ok(res);
            }

            // Fast path 2: Page is missing from FileContent cache (hole or lazy backing).
            let Some(fc_ext) = fc_ext_opt else {
                let has_valid_backing =
                    fc_slot.backing.is_some() && file_page < valid_file_pages(backing_valid_bytes);
                let ro_prot = Prot(vma.prot.0 & !Prot::WRITE.0);
                // Direct explicit WRITE on a MAP_PRIVATE sparse hole with no valid lazy backing:
                // allocate a private zero page directly without populating FileContent's cache.
                if vma.flags.is_private()
                    && !has_valid_backing
                    && vma.prot.write()
                    && (access == Access::WRITE || ro_prot_needs_write(ro_prot, access))
                {
                    let new_slice = self.pool.alloc_extent(1)?;
                    let extent_run = match self.pool.extent_run(new_slice) {
                        Ok(r) => r,
                        Err(e) => {
                            let _ = self.pool.release_range(new_slice);
                            return Err(FaultError::from(e));
                        }
                    };
                    if vma.prot.write() {
                        let _ = self.pool.mark_slice_dirty(new_slice);
                    }
                    if let Err(e) = self.platform.map_extent(
                        slot.platform_space,
                        page_range,
                        extent_run,
                        vma.prot,
                    ) {
                        let _ = self.pool.release_range(new_slice);
                        return Err(FaultError::from(e));
                    }
                    let (backed, installed, old) = self.commit_file_active_page(
                        slot,
                        page_va,
                        new_slice,
                        vma.prot,
                        Some(vma.prot),
                        vma.flags,
                        fc,
                        file_page,
                        true,
                    );
                    self.bump_active_meta(&mut active_w, backed, installed);
                    drop(active_w);
                    drop(fc_r);
                    if let Some(s) = old {
                        let _ = self.pool.release_range(s);
                    }
                    return Ok(FaultResolution::CowBroken {
                        page_va,
                        installed_prot: vma.prot,
                    });
                }

                // Drop ALL locks before lazy backing page-in or zero-page cache population!
                drop(active_w);
                drop(fc_r);
                debug_assert_eq!(
                    held_lock_count(),
                    0,
                    "must hold zero locks before populating missing file page"
                );

                if has_valid_backing {
                    match self
                        .populate_backing_page_unlocked(fc, &fc_slot, file_page)
                        .map_err(|e| match e {
                            MmError::OutOfMemory => FaultError::OutOfMemory,
                            MmError::Frame(fe) => FaultError::from(fe),
                            _ => FaultError::bus_error(addr),
                        })? {
                        BackingPopulateResult::Populated => {}
                        BackingPopulateResult::ZeroRun {
                            file_page_start,
                            page_count,
                            direct_private,
                        } => {
                            let wants_write = vma.prot.write()
                                && (access == Access::WRITE
                                    || ro_prot_needs_write(ro_prot, access));
                            if vma.flags.is_private() && direct_private {
                                if let Some(res) = self.map_direct_private_zero_run(
                                    as_handle,
                                    slot,
                                    addr,
                                    page_va,
                                    access,
                                    fc,
                                    &fc_slot,
                                    file_page,
                                    file_page_start,
                                    page_count,
                                )? {
                                    return Ok(res);
                                }
                            } else if vma.flags.is_private() && wants_write {
                                if let Some(res) = self.map_direct_private_zero_run(
                                    as_handle, slot, addr, page_va, access, fc, &fc_slot,
                                    file_page, file_page, 1,
                                )? {
                                    return Ok(res);
                                }
                            } else {
                                self.populate_zero_file_run_unlocked(
                                    fc,
                                    &fc_slot,
                                    file_page,
                                    file_page_start,
                                    page_count,
                                    addr,
                                )?;
                            }
                        }
                    }
                } else {
                    self.populate_zero_file_run_unlocked(
                        fc, &fc_slot, file_page, file_page, 1, addr,
                    )?;
                }
                continue;
            };

            // Page IS resident in FileContent's cache (`fc_ext`).
            // Hold `fc_r (50)` + `active_w (100)` with `AddressSpaceMapping (40)` dropped.
            // Always drop `fc_r` right after acquiring/copying the backing slice so `FileContent`
            // is never held across `Platform::map`.
            let fc_slice = fc_ext.slice_for_page(file_page);
            let cow_on_write = fc_ext.cow_on_write;
            if vma.flags.is_private() {
                // MAP_PRIVATE clean page.
                let ro_prot = Prot(vma.prot.0 & !Prot::WRITE.0);
                let wants_write = match existing {
                    Some((_, Some(cur_prot), false)) => {
                        vma.prot.write()
                            && !cur_prot.write()
                            && (access == Access::WRITE
                                || access.is_imprecise()
                                || ro_prot_needs_write(ro_prot, access))
                    }
                    _ => {
                        vma.prot.write()
                            && (access == Access::WRITE || ro_prot_needs_write(ro_prot, access))
                    }
                };

                if wants_write {
                    // Break CoW into a private extent without mutating FileContent!
                    let (new_slice, new_run) = self.alloc_cow_copy(fc_slice)?;
                    drop(fc_r);
                    // Ensure partial EOF tail is zeroed on the private copy per Linux semantics.
                    let eof_page = file_size / PAGE_SIZE_U64;
                    let eof_off = (file_size % PAGE_SIZE_U64) as usize;
                    if file_page == eof_page && eof_off != 0 {
                        let _ = self.pool.copy_to_guest(
                            new_slice.extent,
                            eof_off as u64,
                            &ZERO_PAGE[..PAGE_SIZE - eof_off],
                        );
                    }
                    if let Err(e) =
                        self.platform
                            .map_extent(slot.platform_space, page_range, new_run, vma.prot)
                    {
                        let _ = self.pool.release_range(new_slice);
                        return Err(FaultError::from(e));
                    }
                    let (backed, installed, old) = self.commit_file_active_page(
                        slot,
                        page_va,
                        new_slice,
                        vma.prot,
                        Some(vma.prot),
                        vma.flags,
                        fc,
                        file_page,
                        true,
                    );
                    self.bump_active_meta(&mut active_w, backed, installed);
                    drop(active_w);
                    if let Some(s) = old {
                        let _ = self.pool.release_range(s);
                    }
                    return Ok(FaultResolution::CowBroken {
                        page_va,
                        installed_prot: vma.prot,
                    });
                }

                // Read/exec fault (or first imprecise Access::UNKNOWN) on MAP_PRIVATE: map RO!
                if let Some((cur_slice, Some(cur_prot), false)) = existing
                    && cur_slice == fc_slice
                {
                    drop(fc_r);
                    if !cur_prot.contains(ro_prot) {
                        self.platform
                            .protect(slot.platform_space, page_range, ro_prot)?;
                        let (backed, installed) = {
                            let mut active = slot
                                .active
                                .try_write()
                                .expect("active_lock guarantees exclusivity");
                            active.set_page_installed_prot(page_va, Some(ro_prot));
                            (active.backed_pages(), active.installed_pages())
                        };
                        self.bump_active_meta(&mut active_w, backed, installed);
                        return Ok(FaultResolution::Upgraded {
                            page_va,
                            installed_prot: ro_prot,
                        });
                    } else if !access.is_imprecise() && prot_satisfies_access(cur_prot, access) {
                        return Ok(FaultResolution::AlreadyMapped {
                            page_va,
                            installed_prot: cur_prot,
                        });
                    } else {
                        return Err(FaultError::access_error(addr));
                    }
                }

                if existing.is_none() {
                    let (run_start_va, run_file_page, sub_slice) = self
                        .compute_file_fault_around_window(
                            slot, vma, page_va, file_page, file_size, fc_ext,
                        );
                    let mapped_slice = self.pool.share_range(sub_slice)?;
                    drop(fc_r);
                    let extent_run = match self.pool.extent_run(mapped_slice) {
                        Ok(r) => r,
                        Err(e) => {
                            let _ = self.pool.release_range(mapped_slice);
                            return Err(FaultError::from(e));
                        }
                    };
                    let run_range = GuestRange::new(
                        run_start_va,
                        (mapped_slice.page_count as u64) * PAGE_SIZE_U64,
                    );
                    if let Err(e) = self.platform.map_extent(
                        slot.platform_space,
                        run_range,
                        extent_run,
                        ro_prot,
                    ) {
                        let _ = self.pool.release_range(mapped_slice);
                        return Err(FaultError::from(e));
                    }
                    let (backed, installed) = {
                        let mut active = slot
                            .active
                            .try_write()
                            .expect("active_lock guarantees exclusivity");
                        active.insert(ActiveRun::new_file(
                            run_start_va,
                            mapped_slice,
                            vma.prot,
                            Some(ro_prot),
                            vma.flags,
                            fc,
                            run_file_page,
                            false,
                        ));
                        (active.backed_pages(), active.installed_pages())
                    };
                    self.bump_active_meta(&mut active_w, backed, installed);
                    drop(active_w);
                    return Ok(FaultResolution::Mapped {
                        page_va,
                        installed_prot: ro_prot,
                    });
                }

                let mapped_slice = self.pool.share_range(fc_slice)?;
                drop(fc_r);
                let extent_run = match self.pool.extent_run(mapped_slice) {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = self.pool.release_range(mapped_slice);
                        return Err(FaultError::from(e));
                    }
                };
                if let Err(e) =
                    self.platform
                        .map_extent(slot.platform_space, page_range, extent_run, ro_prot)
                {
                    let _ = self.pool.release_range(mapped_slice);
                    return Err(FaultError::from(e));
                }
                let (backed, installed, old) = self.commit_file_active_page(
                    slot,
                    page_va,
                    mapped_slice,
                    vma.prot,
                    Some(ro_prot),
                    vma.flags,
                    fc,
                    file_page,
                    false,
                );
                self.bump_active_meta(&mut active_w, backed, installed);
                drop(active_w);
                if let Some(s) = old {
                    let _ = self.pool.release_range(s);
                }
                return Ok(FaultResolution::Mapped {
                    page_va,
                    installed_prot: ro_prot,
                });
            }

            // MAP_SHARED file page.
            let ro_prot = Prot(vma.prot.0 & !Prot::WRITE.0);
            let wants_write = match existing {
                Some((_, Some(cur_prot), _)) => {
                    vma.prot.write()
                        && !cur_prot.write()
                        && (access == Access::WRITE
                            || access.is_imprecise()
                            || ro_prot_needs_write(ro_prot, access))
                }
                _ => {
                    vma.prot.write()
                        && (access == Access::WRITE || ro_prot_needs_write(ro_prot, access))
                }
            };

            if wants_write && cow_on_write {
                // Drop active_w (100) and fc_r (50) -> perform copy-up under fc_lock (50) write
                // with synchronous rmap invalidation (`50 -> 100`), then retry from top!
                drop(active_w);
                drop(fc_r);
                debug_assert_eq!(
                    held_lock_count(),
                    0,
                    "must hold zero locks before MAP_SHARED copy-up escalation"
                );
                if self.copy_up_file_page_unlocked(fc, &fc_slot, file_page, addr)? {
                    did_cow_up = true;
                }
                continue;
            }

            let target_prot = if vma.prot.write() && cow_on_write {
                ro_prot
            } else {
                vma.prot
            };

            if let Some((cur_slice, Some(cur_prot), false)) = existing
                && cur_slice == fc_slice
            {
                drop(fc_r);
                if !cur_prot.contains(target_prot) {
                    if target_prot.write() {
                        fc_slot.dirty.store(true, Ordering::Release);
                        let _ = self.pool.mark_slice_dirty(fc_slice);
                    }
                    self.platform
                        .protect(slot.platform_space, page_range, target_prot)?;
                    let (backed, installed) = {
                        let mut active = slot
                            .active
                            .try_write()
                            .expect("active_lock guarantees exclusivity");
                        active.set_page_installed_prot(page_va, Some(target_prot));
                        (active.backed_pages(), active.installed_pages())
                    };
                    self.bump_active_meta(&mut active_w, backed, installed);
                    return Ok(if did_cow_up {
                        FaultResolution::CowBroken {
                            page_va,
                            installed_prot: target_prot,
                        }
                    } else {
                        FaultResolution::Upgraded {
                            page_va,
                            installed_prot: target_prot,
                        }
                    });
                } else if !access.is_imprecise() && prot_satisfies_access(cur_prot, access) {
                    return Ok(FaultResolution::AlreadyMapped {
                        page_va,
                        installed_prot: cur_prot,
                    });
                } else {
                    return Err(FaultError::access_error(addr));
                }
            }

            if !wants_write && !target_prot.write() && existing.is_none() {
                let (run_start_va, run_file_page, sub_slice) = self
                    .compute_file_fault_around_window(
                        slot, vma, page_va, file_page, file_size, fc_ext,
                    );
                let mapped_slice = self.pool.share_range(sub_slice)?;
                drop(fc_r);
                let extent_run = match self.pool.extent_run(mapped_slice) {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = self.pool.release_range(mapped_slice);
                        return Err(FaultError::from(e));
                    }
                };
                let run_range = GuestRange::new(
                    run_start_va,
                    (mapped_slice.page_count as u64) * PAGE_SIZE_U64,
                );
                if let Err(e) = self.platform.map_extent(
                    slot.platform_space,
                    run_range,
                    extent_run,
                    target_prot,
                ) {
                    let _ = self.pool.release_range(mapped_slice);
                    return Err(FaultError::from(e));
                }
                let (backed, installed) = {
                    let mut active = slot
                        .active
                        .try_write()
                        .expect("active_lock guarantees exclusivity");
                    active.insert(ActiveRun::new_file(
                        run_start_va,
                        mapped_slice,
                        vma.prot,
                        Some(target_prot),
                        vma.flags,
                        fc,
                        run_file_page,
                        false,
                    ));
                    (active.backed_pages(), active.installed_pages())
                };
                self.bump_active_meta(&mut active_w, backed, installed);
                drop(active_w);
                return Ok(FaultResolution::Mapped {
                    page_va,
                    installed_prot: target_prot,
                });
            }

            let mapped_slice = self.pool.share_range(fc_slice)?;
            drop(fc_r);
            let extent_run = match self.pool.extent_run(mapped_slice) {
                Ok(r) => r,
                Err(e) => {
                    let _ = self.pool.release_range(mapped_slice);
                    return Err(FaultError::from(e));
                }
            };
            if target_prot.write() {
                fc_slot.dirty.store(true, Ordering::Release);
                let _ = self.pool.mark_slice_dirty(mapped_slice);
            }
            if let Err(e) =
                self.platform
                    .map_extent(slot.platform_space, page_range, extent_run, target_prot)
            {
                let _ = self.pool.release_range(mapped_slice);
                return Err(FaultError::from(e));
            }
            let (backed, installed, old) = self.commit_file_active_page(
                slot,
                page_va,
                mapped_slice,
                vma.prot,
                Some(target_prot),
                vma.flags,
                fc,
                file_page,
                false,
            );
            self.bump_active_meta(&mut active_w, backed, installed);
            drop(active_w);
            if let Some(s) = old {
                let _ = self.pool.release_range(s);
            }
            return Ok(if did_cow_up {
                FaultResolution::CowBroken {
                    page_va,
                    installed_prot: target_prot,
                }
            } else {
                FaultResolution::Mapped {
                    page_va,
                    installed_prot: target_prot,
                }
            });
        }
    }

    /// Compute the resident contiguous file fault-around window `(run_start_va, run_file_page, sub_slice)`
    /// containing unbacked `page_va`, clamped to:
    /// 1. `[vma.start, vma.end)`
    /// 2. `file_page < valid_file_pages(file_size)` (preserving `SIGBUS` past EOF)
    /// 3. The single already-resident contiguous [`FileExtent`] containing `file_page`
    ///    (never invoking `FileBacking::page_in` and always mapping in one `Platform::map`)
    /// 4. The unoccupied gap in `ActiveState` (never overwriting any existing run or CoW page)
    /// 5. An aligned `self.file_fault_around_pages` window around `page_va`.
    ///
    /// Caller holds `active_lock` exclusively and has verified `page_va` is not in `ActiveState`.
    fn compute_file_fault_around_window(
        &self,
        slot: &SpaceSlot,
        vma: VmaEntry,
        page_va: u64,
        file_page: u64,
        file_size: u64,
        fc_ext: FileExtent,
    ) -> (u64, u64, ExtentSlice) {
        if self.file_fault_around_pages <= 1 {
            return (page_va, file_page, fc_ext.slice_for_page(file_page));
        }

        let valid_pages = valid_file_pages(file_size);
        let fc_valid_end = fc_ext.end_page().min(valid_pages);
        let ext_below = file_page - fc_ext.file_page;
        let ext_above = fc_valid_end - file_page;
        let vma_below = (page_va - vma.start) / PAGE_SIZE_U64;
        let vma_above = (vma.end - page_va) / PAGE_SIZE_U64;

        let lo_va = page_va - ext_below.min(vma_below) * PAGE_SIZE_U64;
        let hi_va = page_va + ext_above.min(vma_above) * PAGE_SIZE_U64;

        let (gap_lo, gap_hi) = {
            let active = slot
                .active
                .try_read()
                .expect("active_lock guarantees exclusivity");
            active.unbacked_span(page_va, lo_va, hi_va)
        };

        let window_bytes = u64::from(self.file_fault_around_pages) * PAGE_SIZE_U64;
        let win_lo = (page_va / window_bytes) * window_bytes;
        let win_hi = win_lo.saturating_add(window_bytes);
        let run_start_va = gap_lo.max(win_lo);
        let run_end_va = gap_hi.min(win_hi);
        let run_pages = ((run_end_va - run_start_va) / PAGE_SIZE_U64) as u32;
        debug_assert!(run_pages >= 1 && run_pages <= self.file_fault_around_pages);

        let run_file_page = vma.file_offset_at(run_start_va) / PAGE_SIZE_U64;
        let rel_start = (run_file_page - fc_ext.file_page) as u32;
        let sub_slice = fc_ext
            .slice
            .subrange(rel_start, run_pages)
            .expect("fault-around run clamped within fc_ext");
        (run_start_va, run_file_page, sub_slice)
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_cow_private_file_page(
        &self,
        slot: &SpaceSlot,
        active_w: &mut rvisor_kernel_table::RowWriteGuard<'_, AddressSpace>,
        vma: VmaEntry,
        addr: u64,
        page_va: u64,
        page_range: GuestRange,
        access: Access,
        page_slice: ExtentSlice,
        installed_opt: Option<Prot>,
        slice_to_release: &mut Option<ExtentSlice>,
    ) -> Result<FaultResolution, FaultError> {
        let fc = vma.file_content;
        let file_page = vma.file_offset_at(page_va) / PAGE_SIZE_U64;
        match installed_opt {
            None => {
                let shared = self.pool.is_shared(page_slice);
                if shared && vma.prot.write() {
                    let ro_prot = Prot(vma.prot.0 & !Prot::WRITE.0);
                    if access == Access::WRITE || ro_prot_needs_write(ro_prot, access) {
                        let (new_slice, new_run) = self.alloc_cow_copy(page_slice)?;
                        if let Err(e) = self.platform.map_extent(
                            slot.platform_space,
                            page_range,
                            new_run,
                            vma.prot,
                        ) {
                            let _ = self.pool.release_range(new_slice);
                            return Err(FaultError::from(e));
                        }
                        let (backed, installed, old) = self.commit_file_active_page(
                            slot,
                            page_va,
                            new_slice,
                            vma.prot,
                            Some(vma.prot),
                            vma.flags,
                            fc,
                            file_page,
                            true,
                        );
                        self.bump_active_meta(active_w, backed, installed);
                        *slice_to_release = old;
                        Ok(FaultResolution::CowBroken {
                            page_va,
                            installed_prot: vma.prot,
                        })
                    } else {
                        let extent_run = self.pool.extent_run(page_slice)?;
                        self.platform.map_extent(
                            slot.platform_space,
                            page_range,
                            extent_run,
                            ro_prot,
                        )?;
                        let (backed, installed) = {
                            let mut active = slot
                                .active
                                .try_write()
                                .expect("active_lock guarantees exclusivity");
                            active.set_page_installed_prot(page_va, Some(ro_prot));
                            (active.backed_pages(), active.installed_pages())
                        };
                        self.bump_active_meta(active_w, backed, installed);
                        Ok(FaultResolution::Mapped {
                            page_va,
                            installed_prot: ro_prot,
                        })
                    }
                } else {
                    let extent_run = self.pool.extent_run(page_slice)?;
                    if vma.prot.write() {
                        let _ = self.pool.mark_slice_dirty(page_slice);
                    }
                    self.platform.map_extent(
                        slot.platform_space,
                        page_range,
                        extent_run,
                        vma.prot,
                    )?;
                    let (backed, installed) = {
                        let mut active = slot
                            .active
                            .try_write()
                            .expect("active_lock guarantees exclusivity");
                        active.set_page_installed_prot(page_va, Some(vma.prot));
                        (active.backed_pages(), active.installed_pages())
                    };
                    self.bump_active_meta(active_w, backed, installed);
                    Ok(FaultResolution::Mapped {
                        page_va,
                        installed_prot: vma.prot,
                    })
                }
            }
            Some(cur_prot) => {
                let ro_prot = Prot(vma.prot.0 & !Prot::WRITE.0);
                let wants_write = vma.prot.write()
                    && !cur_prot.write()
                    && (access == Access::WRITE
                        || access.is_imprecise()
                        || ro_prot_needs_write(ro_prot, access));
                if wants_write {
                    if self.pool.is_shared(page_slice) {
                        let (new_slice, new_run) = self.alloc_cow_copy(page_slice)?;
                        if let Err(e) = self.platform.map_extent(
                            slot.platform_space,
                            page_range,
                            new_run,
                            vma.prot,
                        ) {
                            let _ = self.pool.release_range(new_slice);
                            return Err(FaultError::from(e));
                        }
                        let (backed, installed, old) = self.commit_file_active_page(
                            slot,
                            page_va,
                            new_slice,
                            vma.prot,
                            Some(vma.prot),
                            vma.flags,
                            fc,
                            file_page,
                            true,
                        );
                        self.bump_active_meta(active_w, backed, installed);
                        *slice_to_release = old;
                        Ok(FaultResolution::CowBroken {
                            page_va,
                            installed_prot: vma.prot,
                        })
                    } else {
                        let _ = self.pool.mark_slice_dirty(page_slice);
                        self.platform
                            .protect(slot.platform_space, page_range, vma.prot)?;
                        let (backed, installed) = {
                            let mut active = slot
                                .active
                                .try_write()
                                .expect("active_lock guarantees exclusivity");
                            active.set_page_installed_prot(page_va, Some(vma.prot));
                            (active.backed_pages(), active.installed_pages())
                        };
                        self.bump_active_meta(active_w, backed, installed);
                        Ok(FaultResolution::Upgraded {
                            page_va,
                            installed_prot: vma.prot,
                        })
                    }
                } else {
                    let safe_prot = self.safe_installed_prot(slot, vma.prot, vma.flags, page_slice);
                    if !cur_prot.contains(safe_prot) {
                        if safe_prot.write() {
                            let _ = self.pool.mark_slice_dirty(page_slice);
                        }
                        self.platform
                            .protect(slot.platform_space, page_range, safe_prot)?;
                        let (backed, installed) = {
                            let mut active = slot
                                .active
                                .try_write()
                                .expect("active_lock guarantees exclusivity");
                            active.set_page_installed_prot(page_va, Some(safe_prot));
                            (active.backed_pages(), active.installed_pages())
                        };
                        self.bump_active_meta(active_w, backed, installed);
                        Ok(FaultResolution::Upgraded {
                            page_va,
                            installed_prot: safe_prot,
                        })
                    } else if !access.is_imprecise() && prot_satisfies_access(cur_prot, access) {
                        Ok(FaultResolution::AlreadyMapped {
                            page_va,
                            installed_prot: cur_prot,
                        })
                    } else {
                        Err(FaultError::access_error(addr))
                    }
                }
            }
        }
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
    fn commit_fc_meta(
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

    #[allow(clippy::too_many_arguments)]
    fn commit_file_active_page(
        &self,
        slot: &SpaceSlot,
        page_va: u64,
        new_slice: ExtentSlice,
        vma_prot: Prot,
        installed_prot: Option<Prot>,
        flags: MappingFlags,
        file_content: Handle<FileContent>,
        file_page: u64,
        is_cow_private: bool,
    ) -> (u64, u64, Option<ExtentSlice>) {
        let mut active = slot
            .active
            .try_write()
            .expect("active_lock guarantees exclusivity");
        let displaced = active.replace_range(ActiveRun::new_file(
            page_va,
            new_slice,
            vma_prot,
            installed_prot,
            flags,
            file_content,
            file_page,
            is_cow_private,
        ));
        debug_assert!(displaced.len() <= 1);
        let old = displaced.into_iter().next().map(|r| r.slice);
        (active.backed_pages(), active.installed_pages(), old)
    }

    /// Invoke `FileBacking::page_in` strictly with ZERO kernel locks held, then cache
    /// only the still-missing in-bounds subranges under `LockLevel::FileContent (50)`.
    ///
    /// Returns [`BackingPopulateResult::Populated`] if the backing supplied an extent
    /// (or another thread populated `file_page` concurrently), or
    /// [`BackingPopulateResult::ZeroRun`] if the backing reported a contiguous zero run.
    fn populate_backing_page_unlocked(
        &self,
        fc: Handle<FileContent>,
        fc_slot: &FileContentSlot,
        file_page: u64,
    ) -> Result<BackingPopulateResult, MmError> {
        debug_assert_eq!(
            held_lock_count(),
            0,
            "FileBacking::page_in MUST be invoked with zero kernel locks held"
        );
        let Some(backing) = fc_slot.backing.as_ref() else {
            return Ok(BackingPopulateResult::ZeroRun {
                file_page_start: file_page,
                page_count: 1,
                direct_private: false,
            });
        };
        let loaded = match backing.page_in(file_page, &self.pool)? {
            PageInOutcome::Loaded(ext) => ext,
            PageInOutcome::ZeroRun {
                file_page_start,
                page_count,
                direct_private,
            } => {
                let Some(zero_end) = file_page_start.checked_add(u64::from(page_count)) else {
                    return Err(MmError::BackingIo);
                };
                if page_count == 0 || file_page < file_page_start || file_page >= zero_end {
                    return Err(MmError::BackingIo);
                }
                return Ok(BackingPopulateResult::ZeroRun {
                    file_page_start,
                    page_count,
                    direct_private,
                });
            }
        };
        let Some(loaded_end) = loaded
            .file_page_start
            .checked_add(loaded.slice.page_count as u64)
        else {
            let _ = self.pool.release_range(loaded.slice);
            return Err(MmError::BackingIo);
        };
        if loaded.slice.page_count == 0
            || file_page < loaded.file_page_start
            || file_page >= loaded_end
        {
            let _ = self.pool.release_range(loaded.slice);
            return Err(MmError::BackingIo);
        }

        let (result, discarded) = {
            let Some(mut fc_w) = self.fc_lock.write(&self.fc_table, fc) else {
                let _ = self.pool.release_range(loaded.slice);
                return Err(MmError::InvalidFileContent);
            };
            let (res, disc, size, cached_pages, commit) = {
                let mut st = fc_slot
                    .state
                    .try_write()
                    .expect("fc_lock guarantees exclusivity");
                if st.destroyed {
                    (
                        Err(MmError::InvalidFileContent),
                        vec![loaded.slice],
                        0,
                        0,
                        false,
                    )
                } else {
                    let max_backing_pages = valid_file_pages(st.backing_valid_bytes);
                    let max_pages = max_backing_pages.min(valid_file_pages(st.size));
                    let mut disc = Vec::new();
                    if loaded.file_page_start >= max_pages {
                        // File was truncated below this page while page_in ran!
                        disc.push(loaded.slice);
                        (
                            Ok(BackingPopulateResult::ZeroRun {
                                file_page_start: file_page,
                                page_count: 1,
                                direct_private: false,
                            }),
                            disc,
                            st.size,
                            st.extents.cached_pages(),
                            true,
                        )
                    } else {
                        let clipped_slice = if loaded_end > max_pages {
                            let keep = (max_pages - loaded.file_page_start) as u32;
                            let (l, r) = loaded
                                .slice
                                .split_at(keep)
                                .expect("clipped split in bounds");
                            disc.push(r);
                            l
                        } else {
                            loaded.slice
                        };
                        let clipped_end =
                            loaded.file_page_start + (clipped_slice.page_count as u64);
                        let cow = loaded.cow_on_write || self.pool.is_shared(clipped_slice);
                        let mut partial_err: Option<MmError> = None;

                        // If `backing_valid_bytes` ends mid-page inside `clipped_slice`, zero
                        // the tail of that partial page (copying up just that single page if `cow`)
                        // so truncated pre-shrink backing bytes can never resurface.
                        let partial_off = (st.backing_valid_bytes % PAGE_SIZE_U64) as usize;
                        let partial_page = st.backing_valid_bytes / PAGE_SIZE_U64;
                        if partial_off != 0
                            && partial_page >= loaded.file_page_start
                            && partial_page < clipped_end
                        {
                            let prefix_pages = (partial_page - loaded.file_page_start) as u32;
                            let (prefix_opt, tail_slice) = if prefix_pages > 0 {
                                let (l, r) = clipped_slice
                                    .split_at(prefix_pages)
                                    .expect("partial split in bounds");
                                (Some(l), r)
                            } else {
                                (None, clipped_slice)
                            };
                            if let Some(prefix) = prefix_opt {
                                disc.extend(st.extents.insert_missing_only(FileExtent::new(
                                    loaded.file_page_start,
                                    prefix,
                                    cow,
                                )));
                            }
                            // `tail_slice` is exactly 1 page (`partial_page == max_backing_pages - 1`).
                            if st.extents.find(partial_page).is_none() {
                                if cow {
                                    match self.pool.alloc_extent(1) {
                                        Ok(fresh) => {
                                            if self
                                                .pool
                                                .copy_extent(
                                                    tail_slice.extent,
                                                    tail_slice.byte_offset(),
                                                    fresh.extent,
                                                    0,
                                                    partial_off,
                                                )
                                                .is_ok()
                                            {
                                                st.extents.insert(FileExtent::new(
                                                    partial_page,
                                                    fresh,
                                                    cow,
                                                ));
                                            } else {
                                                disc.push(fresh);
                                                partial_err = Some(MmError::BackingIo);
                                            }
                                            disc.push(tail_slice);
                                        }
                                        Err(e) => {
                                            disc.push(tail_slice);
                                            partial_err = Some(MmError::from(e));
                                        }
                                    }
                                } else if self
                                    .pool
                                    .copy_to_guest(
                                        tail_slice.extent,
                                        tail_slice.byte_offset() + (partial_off as u64),
                                        &ZERO_PAGE[..PAGE_SIZE - partial_off],
                                    )
                                    .is_ok()
                                {
                                    st.extents.insert(FileExtent::new(
                                        partial_page,
                                        tail_slice,
                                        false,
                                    ));
                                } else {
                                    disc.push(tail_slice);
                                    partial_err = Some(MmError::BackingIo);
                                }
                            } else {
                                disc.push(tail_slice);
                            }
                        } else {
                            disc.extend(st.extents.insert_missing_only(FileExtent::new(
                                loaded.file_page_start,
                                clipped_slice,
                                cow,
                            )));
                        }
                        let res = match partial_err {
                            Some(err) => Err(err),
                            None if file_page < clipped_end => Ok(BackingPopulateResult::Populated),
                            None => Ok(BackingPopulateResult::ZeroRun {
                                file_page_start: file_page,
                                page_count: 1,
                                direct_private: false,
                            }),
                        };
                        (res, disc, st.size, st.extents.cached_pages(), true)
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

    /// Directly allocate and map a contiguous private zero run in `ActiveState` without
    /// populating `FileContent`, avoiding interleaved 1-page `FileContent` + `alloc_cow_copy`
    /// allocations that prevent Linux `vma_merge`.
    ///
    /// Called with ZERO kernel locks held. Acquires locks in strict order
    /// `AddressSpaceMapping (40) -> FileContent (50) -> AddressSpaceActive (100)` and drops
    /// `40` and `50` before `ExtentPool::alloc_extent` and `Platform::map_extent`.
    ///
    /// Returns `Ok(None)` if the VMA, `FileContent`, or `ActiveState` changed while unlocked
    /// so the caller should retry its fault loop.
    #[allow(clippy::too_many_arguments)]
    fn map_direct_private_zero_run(
        &self,
        as_handle: Handle<AddressSpace>,
        slot: &SpaceSlot,
        addr: u64,
        page_va: u64,
        access: Access,
        fc: Handle<FileContent>,
        fc_slot: &FileContentSlot,
        file_page: u64,
        zero_start: u64,
        zero_count: u32,
    ) -> Result<Option<FaultResolution>, FaultError> {
        debug_assert_eq!(held_lock_count(), 0);
        debug_assert!(zero_count >= 1);

        let map_r = self
            .mapping_lock
            .read(&self.as_table, as_handle)
            .ok_or(FaultError::InvalidAddressSpace)?;
        let Some(vma) = slot
            .vma_index
            .try_read()
            .expect("mapping_lock guarantees reader safety")
            .lookup(addr)
        else {
            return Ok(None);
        };
        if !vma.is_file_backed()
            || !vma.flags.is_private()
            || vma.file_content != fc
            || vma.file_offset_at(page_va) / PAGE_SIZE_U64 != file_page
        {
            return Ok(None);
        }
        if vma.prot == Prot::NONE
            || (access == Access::READ && !prot_allows_read(vma.prot))
            || (access == Access::WRITE && !vma.prot.write())
            || (access == Access::EXEC && !vma.prot.exec())
        {
            return Err(FaultError::access_error(addr));
        }

        let fc_r = self
            .fc_lock
            .read(&self.fc_table, fc)
            .ok_or_else(|| FaultError::bus_error(addr))?;

        let (fc_gap_lo, fc_gap_hi) = {
            let st = fc_slot
                .state
                .try_read()
                .expect("fc_lock guarantees reader safety");
            if st.destroyed {
                return Err(FaultError::bus_error(addr));
            }
            let valid_pages = valid_file_pages(st.size);
            if file_page >= valid_pages {
                return Err(FaultError::bus_error(addr));
            }
            if st.extents.find(file_page).is_some() {
                // Another thread populated `file_page` into `FileContent` while unlocked.
                return Ok(None);
            }
            let zero_end = zero_start
                .saturating_add(u64::from(zero_count))
                .min(valid_pages);
            st.extents.uncached_span(file_page, zero_start, zero_end)
        };

        let mut active_w = self
            .active_lock
            .write(&self.as_table, as_handle)
            .ok_or(FaultError::InvalidAddressSpace)?;
        // Drop AddressSpaceMapping (40) and FileContent (50) BEFORE ExtentPool / Platform calls.
        drop(map_r);
        drop(fc_r);

        let already_mapped = {
            let active = slot
                .active
                .try_read()
                .expect("active_lock guarantees exclusivity");
            active.find(page_va).is_some()
        };
        if already_mapped {
            return Ok(None);
        }

        let (run_start_va, run_pages) = if zero_count <= 1 {
            (page_va, 1u32)
        } else {
            let (win_va, win_pages) = self.fault_around_window(slot, &vma, page_va);
            let win_end_va = win_va.saturating_add(u64::from(win_pages) * PAGE_SIZE_U64);
            let vma_below = (page_va - vma.start) / PAGE_SIZE_U64;
            let vma_above = (vma.end - page_va) / PAGE_SIZE_U64;
            let max_below = (file_page - fc_gap_lo).min(vma_below);
            let max_above = (fc_gap_hi - file_page).min(vma_above);
            let gap_lo_va = page_va - max_below * PAGE_SIZE_U64;
            let gap_hi_va = page_va + max_above * PAGE_SIZE_U64;
            let run_start_va = win_va.max(gap_lo_va);
            let run_end_va = win_end_va.min(gap_hi_va);
            let run_pages = ((run_end_va - run_start_va) / PAGE_SIZE_U64) as u32;
            debug_assert!(run_pages >= 1);
            (run_start_va, run_pages)
        };

        let new_slice = self.pool.alloc_extent(run_pages)?;
        let extent_run = match self.pool.extent_run(new_slice) {
            Ok(r) => r,
            Err(e) => {
                let _ = self.pool.release_range(new_slice);
                return Err(FaultError::from(e));
            }
        };
        if vma.prot.write() {
            let _ = self.pool.mark_slice_dirty(new_slice);
        }
        let run_range = GuestRange::new(run_start_va, u64::from(run_pages) * PAGE_SIZE_U64);
        if let Err(e) =
            self.platform
                .map_extent(slot.platform_space, run_range, extent_run, vma.prot)
        {
            let _ = self.pool.release_range(new_slice);
            return Err(FaultError::from(e));
        }
        let run_file_page = vma.file_offset_at(run_start_va) / PAGE_SIZE_U64;
        let (backed, installed) = {
            let mut active = slot
                .active
                .try_write()
                .expect("active_lock guarantees exclusivity");
            active.insert(ActiveRun::new_file(
                run_start_va,
                new_slice,
                vma.prot,
                Some(vma.prot),
                vma.flags,
                fc,
                run_file_page,
                true,
            ));
            (active.backed_pages(), active.installed_pages())
        };
        self.bump_active_meta(&mut active_w, backed, installed);
        drop(active_w);

        let ro_prot = Prot(vma.prot.0 & !Prot::WRITE.0);
        let is_write_cow =
            vma.prot.write() && (access == Access::WRITE || ro_prot_needs_write(ro_prot, access));
        Ok(Some(if is_write_cow {
            FaultResolution::CowBroken {
                page_va,
                installed_prot: vma.prot,
            }
        } else {
            FaultResolution::Mapped {
                page_va,
                installed_prot: vma.prot,
            }
        }))
    }

    /// Allocate a contiguous zeroed extent (clamped to `file_fault_around_pages` and file size)
    /// with zero locks held and install only the still-missing subranges into `fc`.
    fn populate_zero_file_run_unlocked(
        &self,
        fc: Handle<FileContent>,
        fc_slot: &FileContentSlot,
        file_page: u64,
        zero_start: u64,
        zero_count: u32,
        fault_addr: u64,
    ) -> Result<(), FaultError> {
        debug_assert_eq!(held_lock_count(), 0);
        let max_run = u64::from(self.file_fault_around_pages.max(1));
        let zero_end = zero_start.saturating_add(u64::from(zero_count.max(1)));
        let win_lo = (file_page / max_run) * max_run;
        let win_hi = win_lo.saturating_add(max_run);
        let run_start = zero_start.max(win_lo).min(file_page);
        let run_end = zero_end.min(win_hi).max(file_page.saturating_add(1));
        let run_pages = (run_end - run_start) as u32;

        let zero_slice = self.pool.alloc_extent(run_pages)?;

        let (result, discarded) = {
            let Some(mut fc_w) = self.fc_lock.write(&self.fc_table, fc) else {
                let _ = self.pool.release_range(zero_slice);
                return Err(FaultError::bus_error(fault_addr));
            };
            let (res, disc, size, cached_pages, commit) = {
                let mut st = fc_slot
                    .state
                    .try_write()
                    .expect("fc_lock guarantees exclusivity");
                if st.destroyed {
                    (
                        Err(FaultError::bus_error(fault_addr)),
                        vec![zero_slice],
                        0,
                        0,
                        false,
                    )
                } else {
                    let valid_pages = valid_file_pages(st.size);
                    if file_page >= valid_pages {
                        (
                            Err(FaultError::bus_error(fault_addr)),
                            vec![zero_slice],
                            st.size,
                            st.extents.cached_pages(),
                            true,
                        )
                    } else {
                        let mut disc = Vec::new();
                        let clipped_slice = if run_end > valid_pages {
                            let keep = (valid_pages - run_start) as u32;
                            let (l, r) = zero_slice
                                .split_at(keep)
                                .expect("zero run clipped split in bounds");
                            disc.push(r);
                            l
                        } else {
                            zero_slice
                        };
                        disc.extend(st.extents.insert_missing_only(FileExtent::new(
                            run_start,
                            clipped_slice,
                            false,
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

    /// Copy up a single `cow_on_write` file page at `file_page` under `LockLevel::FileContent (50)`
    /// (write), replacing `[file_page, file_page + 1)` in `fc`'s extent cache with a fresh
    /// writable extent and synchronously invalidating EVERY clean/shared mapping in `rmap`
    /// (`50 -> 100`) BEFORE returning.
    ///
    /// Returns `Ok(true)` if this call performed the copy-up, or `Ok(false)` if another thread
    /// had already copied up the page.
    fn copy_up_file_page_unlocked(
        &self,
        fc: Handle<FileContent>,
        fc_slot: &FileContentSlot,
        file_page: u64,
        fault_addr: u64,
    ) -> Result<bool, FaultError> {
        debug_assert_eq!(held_lock_count(), 0);

        let (res, slices_to_release) = {
            let mut fc_w = self
                .fc_lock
                .write(&self.fc_table, fc)
                .ok_or_else(|| FaultError::bus_error(fault_addr))?;

            let (file_size, page_opt) = {
                let st = fc_slot
                    .state
                    .try_read()
                    .expect("fc_lock guarantees exclusivity");
                if st.destroyed {
                    return Err(FaultError::bus_error(fault_addr));
                }
                (st.size, st.extents.find_page_slice(file_page))
            };

            if file_page >= valid_file_pages(file_size) {
                return Err(FaultError::bus_error(fault_addr));
            }
            let Some((old_slice, true)) = page_opt else {
                return Ok(false);
            };

            let new_slice = self.pool.duplicate_slice(old_slice)?;
            let (mut displaced, overlapping_rmap, cached_pages) = {
                let mut st = fc_slot
                    .state
                    .try_write()
                    .expect("fc_lock guarantees exclusivity");
                let disp = st
                    .extents
                    .replace_range(FileExtent::new(file_page, new_slice, false));
                let ov = st.rmap.overlapping(file_page, file_page + 1);
                (disp, ov, st.extents.cached_pages())
            };
            fc_slot.dirty.store(true, Ordering::Release);
            self.commit_fc_meta(&mut fc_w, fc, file_size, cached_pages);

            let (as_displaced, inv_err) = self.invalidate_rmap_entries_locked(
                fc,
                &overlapping_rmap,
                file_page,
                file_page + 1,
                false,
            );
            displaced.extend(as_displaced);
            let res = match inv_err {
                None => Ok(true),
                Some(e) => Err(match e {
                    MmError::Platform(pe) => FaultError::Platform(pe),
                    MmError::OutOfMemory => FaultError::OutOfMemory,
                    MmError::Frame(fe) => FaultError::Frame(fe),
                    _ => FaultError::bus_error(fault_addr),
                }),
            };
            (res, displaced)
        };

        self.release_slices(slices_to_release);
        res
    }

    /// Zero bytes `tail_off..PAGE_SIZE` on `tail_page` while holding `fc_lock (50)` write,
    /// copying up + invalidating clean/shared mappers if the cached extent is `cow_on_write`.
    ///
    /// Always returns ALL displaced [`ExtentSlice`]s alongside any error so callers release
    /// every refcount cleanly with zero locks held.
    fn zero_page_tail_locked(
        &self,
        fc: Handle<FileContent>,
        fc_slot: &FileContentSlot,
        tail_page: u64,
        tail_off: usize,
    ) -> (Vec<ExtentSlice>, Option<MmError>) {
        debug_assert!(tail_off > 0 && tail_off < PAGE_SIZE);
        let (page_opt, rmap_empty) = {
            let st = fc_slot
                .state
                .try_read()
                .expect("fc_lock guarantees exclusivity");
            (st.extents.find_page_slice(tail_page), st.rmap.is_empty())
        };
        let Some((page_slice, cow)) = page_opt else {
            return (Vec::new(), None);
        };

        let zero_len = PAGE_SIZE - tail_off;
        let needs_cow = cow || (rmap_empty && self.pool.is_shared(page_slice));
        if !needs_cow {
            if self
                .pool
                .copy_to_guest(
                    page_slice.extent,
                    page_slice.byte_offset() + (tail_off as u64),
                    &ZERO_PAGE[..zero_len],
                )
                .is_err()
            {
                return (Vec::new(), Some(MmError::BackingIo));
            }
            fc_slot.dirty.store(true, Ordering::Release);
            return (Vec::new(), None);
        }

        // Copy up the partial tail page: allocate fresh zeroed page and copy ONLY `0..tail_off`!
        let new_slice = match self.pool.alloc_extent(1) {
            Ok(s) => s,
            Err(e) => return (Vec::new(), Some(MmError::from(e))),
        };
        if self
            .pool
            .copy_extent(
                page_slice.extent,
                page_slice.byte_offset(),
                new_slice.extent,
                0,
                tail_off,
            )
            .is_err()
        {
            return (vec![new_slice], Some(MmError::BackingIo));
        }
        // Mark the newly allocated page dirty even if `tail_off == 0` (already guarded > 0 above).
        let (mut displaced, overlapping_rmap) = {
            let mut st = fc_slot
                .state
                .try_write()
                .expect("fc_lock guarantees exclusivity");
            let disp = st
                .extents
                .replace_range(FileExtent::new(tail_page, new_slice, false));
            fc_slot.dirty.store(true, Ordering::Release);
            let ov = st.rmap.overlapping(tail_page, tail_page + 1);
            (disp, ov)
        };
        let (as_displaced, inv_err) = self.invalidate_rmap_entries_locked(
            fc,
            &overlapping_rmap,
            tail_page,
            tail_page + 1,
            false,
        );
        displaced.extend(as_displaced);
        (displaced, inv_err)
    }

    /// If `write_offset` starts strictly beyond an existing partial-page EOF, zero the old
    /// partial EOF tail bytes so extending via `write_file` never exposes stale bytes past EOF.
    fn zero_old_eof_tail_if_extending(
        &self,
        fc: Handle<FileContent>,
        fc_slot: &FileContentSlot,
        write_offset: u64,
    ) -> Result<(), MmError> {
        let fast_size = self.file_content_size(fc)?;
        if write_offset <= fast_size || fast_size.is_multiple_of(PAGE_SIZE_U64) {
            return Ok(());
        }
        let (displaced, tail_err) = {
            let mut fc_w = self
                .fc_lock
                .write(&self.fc_table, fc)
                .ok_or(MmError::InvalidFileContent)?;
            let (destroyed, old_size) = {
                let st = fc_slot
                    .state
                    .try_read()
                    .expect("fc_lock guarantees exclusivity");
                (st.destroyed, st.size)
            };
            if destroyed {
                return Err(MmError::InvalidFileContent);
            }
            if write_offset <= old_size || old_size.is_multiple_of(PAGE_SIZE_U64) {
                return Ok(());
            }
            let tail_page = old_size / PAGE_SIZE_U64;
            let tail_off = (old_size % PAGE_SIZE_U64) as usize;
            let (disp, err) = self.zero_page_tail_locked(fc, fc_slot, tail_page, tail_off);
            let cached_pages = fc_slot
                .state
                .try_read()
                .expect("fc_lock guarantees exclusivity")
                .extents
                .cached_pages();
            self.commit_fc_meta(&mut fc_w, fc, old_size, cached_pages);
            (disp, err)
        };
        self.release_slices(displaced);
        if let Some(err) = tail_err {
            return Err(err);
        }
        Ok(())
    }

    /// Synchronously invalidate every `AddressSpace` in `entries` overlapping
    /// `[file_page_start, file_page_end)` while holding `LockLevel::FileContent (50)` (write).
    ///
    /// - When `include_cow_private == true` (`truncate_file`): removes BOTH clean/shared runs
    ///   AND already-CoW-broken `MAP_PRIVATE` runs belonging to `fc`.
    /// - When `include_cow_private == false` (`replace_extent` / copy-up): removes ONLY
    ///   clean/shared runs (`!run.is_cow_private`), preserving private CoW copies untouched.
    ///
    /// Always processes all remaining runs/entries and returns every extracted [`ExtentSlice`]
    /// alongside the first `Platform::unmap` error so callers NEVER leak extent refcounts.
    ///
    /// Strictly obeys `FileContent (50)` -> `AddressSpaceActive (100)` with zero
    /// `AddressSpaceMapping (40)` held!
    fn invalidate_rmap_entries_locked(
        &self,
        fc: Handle<FileContent>,
        entries: &[RmapEntry],
        file_page_start: u64,
        file_page_end: u64,
        include_cow_private: bool,
    ) -> (Vec<ExtentSlice>, Option<MmError>) {
        let mut slices_to_release = Vec::new();
        let mut first_err: Option<MmError> = None;
        for entry in entries {
            let Some((va_start, va_end)) =
                entry.overlap_guest_range(file_page_start, file_page_end)
            else {
                continue;
            };
            let Ok(as_slot) = self.get_slot(entry.as_handle) else {
                continue;
            };
            let Some(mut active_w) = self.active_lock.write(&self.as_table, entry.as_handle) else {
                continue;
            };

            let removed = {
                let mut active = as_slot
                    .active
                    .try_write()
                    .expect("active_lock guarantees exclusivity");
                let extracted = active.extract_range_matching(va_start, va_end, |run| {
                    let expected_file_page =
                        entry.file_page_start + (run.start_va - entry.guest_start) / PAGE_SIZE_U64;
                    run.file_content == fc
                        && run.file_page == expected_file_page
                        && (include_cow_private || !run.is_cow_private)
                });
                if !extracted.is_empty() {
                    let backed = active.backed_pages();
                    let installed = active.installed_pages();
                    drop(active);
                    self.bump_active_meta(&mut active_w, backed, installed);
                }
                extracted
            };

            for run in removed {
                if run.installed_prot.is_some()
                    && let Err(e) = self
                        .platform
                        .unmap(as_slot.platform_space, run.guest_range())
                {
                    first_err.get_or_insert(MmError::from(e));
                    as_slot.hold_unconfirmed(run.slice);
                } else {
                    slices_to_release.push(run.slice);
                }
            }
            drop(active_w);
        }
        (slices_to_release, first_err)
    }

    /// Synchronously downgrade `installed_prot` (stripping `Prot::WRITE`) on every writable
    /// `MAP_SHARED` `ActiveRun` belonging to `fc` across `entries`, while holding
    /// `LockLevel::FileContent (50)` (write) -> `LockLevel::AddressSpaceActive (100)` (write).
    fn write_protect_rmap_entries_locked(
        &self,
        fc: Handle<FileContent>,
        entries: &[RmapEntry],
    ) -> Result<(), MmError> {
        for entry in entries {
            if !entry.is_shared {
                continue;
            }
            let Ok(as_slot) = self.get_slot(entry.as_handle) else {
                continue;
            };
            let Some(mut active_w) = self.active_lock.write(&self.as_table, entry.as_handle) else {
                continue;
            };

            let va_start = entry.guest_start;
            let va_end = entry.guest_end();
            let (idx_range, protect_ops): (
                core::ops::Range<usize>,
                Vec<(usize, GuestRange, Prot)>,
            ) = {
                let mut active = as_slot
                    .active
                    .try_write()
                    .expect("active_lock guarantees exclusivity");
                let range = active.split_boundaries(va_start, va_end);
                let mut ops = Vec::new();
                for i in range.clone() {
                    let run = active.runs()[i];
                    let expected_file_page =
                        entry.file_page_start + (run.start_va - entry.guest_start) / PAGE_SIZE_U64;
                    if run.file_content == fc
                        && run.file_page == expected_file_page
                        && !run.is_cow_private
                        && run.flags.is_shared()
                        && let Some(cur) = run.installed_prot
                        && cur.write()
                    {
                        ops.push((i, run.guest_range(), Prot(cur.0 & !Prot::WRITE.0)));
                    }
                }
                (range, ops)
            };

            for &(_, guest_range, ro_prot) in &protect_ops {
                self.platform
                    .protect(as_slot.platform_space, guest_range, ro_prot)?;
            }

            if !protect_ops.is_empty() {
                let (backed, installed) = {
                    let mut active = as_slot
                        .active
                        .try_write()
                        .expect("active_lock guarantees exclusivity");
                    for (i, _, ro_prot) in protect_ops {
                        active.runs_mut()[i].installed_prot = Some(ro_prot);
                    }
                    active.finish_bulk_update(idx_range);
                    (active.backed_pages(), active.installed_pages())
                };
                self.bump_active_meta(&mut active_w, backed, installed);
            }
            drop(active_w);
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Reverse-map update helpers (called strictly under AddressSpaceMapping 40 -> 50,
    // except `release_pending_rmap_unpins` which runs with ZERO locks held)
    // -------------------------------------------------------------------------

    fn rmap_insert_under_mapping_lock(
        &self,
        fc: Handle<FileContent>,
        fc_slot: &FileContentSlot,
        entry: RmapEntry,
    ) -> Result<(), MmError> {
        let mut fc_w = self
            .fc_lock
            .write(&self.fc_table, fc)
            .ok_or(MmError::InvalidFileContent)?;
        let rmap_len = {
            let mut st = fc_slot
                .state
                .try_write()
                .expect("fc_lock guarantees exclusivity");
            if st.destroyed {
                return Err(MmError::InvalidFileContent);
            }
            st.rmap.insert(entry);
            st.rmap.len()
        };
        fc_w.write(&self.fc_meta).rmap_count = rmap_len as u32;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn rmap_replace_with_unpin_under_mapping_lock(
        &self,
        fc: Handle<FileContent>,
        old_file_page_start: u64,
        as_handle: Handle<AddressSpace>,
        vma_handle: Handle<Mapping>,
        unmapped_va_start: u64,
        unmapped_len: u64,
        unmapped_file_offset: u64,
        is_shared: bool,
    ) -> Option<PendingRmapUnpin> {
        let Ok(fc_slot) = self.get_fc_slot(fc) else {
            return None;
        };
        let mut fc_w = self.fc_lock.write(&self.fc_table, fc)?;
        let token_handle = self.alloc_unmap_token_handle();
        let unpin_entry = RmapEntry::new(
            as_handle,
            token_handle,
            unmapped_va_start,
            unmapped_len,
            unmapped_file_offset,
            is_shared,
        );
        let unpin_page_start = unpin_entry.file_page_start;
        let rmap_len = {
            let mut st = fc_slot
                .state
                .try_write()
                .expect("fc_lock guarantees exclusivity");
            if st.destroyed {
                return None;
            }
            st.rmap.remove(old_file_page_start, as_handle, vma_handle);
            st.rmap.insert(unpin_entry);
            st.rmap.len()
        };
        fc_w.write(&self.fc_meta).rmap_count = rmap_len as u32;
        Some(PendingRmapUnpin {
            file_content: fc,
            file_page_start: unpin_page_start,
            as_handle,
            token_handle,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn rmap_update_with_unpin_under_mapping_lock(
        &self,
        fc: Handle<FileContent>,
        old_file_page_start: u64,
        as_handle: Handle<AddressSpace>,
        updated_vma: VmaEntry,
        unmapped_va_start: u64,
        unmapped_len: u64,
        unmapped_file_offset: u64,
    ) -> Option<PendingRmapUnpin> {
        let Ok(fc_slot) = self.get_fc_slot(fc) else {
            return None;
        };
        let mut fc_w = self.fc_lock.write(&self.fc_table, fc)?;
        let token_handle = self.alloc_unmap_token_handle();
        let unpin_entry = RmapEntry::new(
            as_handle,
            token_handle,
            unmapped_va_start,
            unmapped_len,
            unmapped_file_offset,
            updated_vma.flags.is_shared(),
        );
        let unpin_page_start = unpin_entry.file_page_start;
        let rmap_len = {
            let mut st = fc_slot
                .state
                .try_write()
                .expect("fc_lock guarantees exclusivity");
            if st.destroyed {
                return None;
            }
            st.rmap.update(
                old_file_page_start,
                RmapEntry::new(
                    as_handle,
                    updated_vma.handle,
                    updated_vma.start,
                    updated_vma.len(),
                    updated_vma.file_offset,
                    updated_vma.flags.is_shared(),
                ),
            );
            st.rmap.insert(unpin_entry);
            st.rmap.len()
        };
        fc_w.write(&self.fc_meta).rmap_count = rmap_len as u32;
        Some(PendingRmapUnpin {
            file_content: fc,
            file_page_start: unpin_page_start,
            as_handle,
            token_handle,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn rmap_split_with_unpin_under_mapping_lock(
        &self,
        fc: Handle<FileContent>,
        old_file_page_start: u64,
        as_handle: Handle<AddressSpace>,
        left_vma: VmaEntry,
        right_vma: VmaEntry,
        unmapped_va_start: u64,
        unmapped_len: u64,
        unmapped_file_offset: u64,
    ) -> Option<PendingRmapUnpin> {
        let Ok(fc_slot) = self.get_fc_slot(fc) else {
            return None;
        };
        let mut fc_w = self.fc_lock.write(&self.fc_table, fc)?;
        let token_handle = self.alloc_unmap_token_handle();
        let unpin_entry = RmapEntry::new(
            as_handle,
            token_handle,
            unmapped_va_start,
            unmapped_len,
            unmapped_file_offset,
            left_vma.flags.is_shared(),
        );
        let unpin_page_start = unpin_entry.file_page_start;
        let rmap_len = {
            let mut st = fc_slot
                .state
                .try_write()
                .expect("fc_lock guarantees exclusivity");
            if st.destroyed {
                return None;
            }
            st.rmap.update(
                old_file_page_start,
                RmapEntry::new(
                    as_handle,
                    left_vma.handle,
                    left_vma.start,
                    left_vma.len(),
                    left_vma.file_offset,
                    left_vma.flags.is_shared(),
                ),
            );
            st.rmap.insert(RmapEntry::new(
                as_handle,
                right_vma.handle,
                right_vma.start,
                right_vma.len(),
                right_vma.file_offset,
                right_vma.flags.is_shared(),
            ));
            st.rmap.insert(unpin_entry);
            st.rmap.len()
        };
        fc_w.write(&self.fc_meta).rmap_count = rmap_len as u32;
        Some(PendingRmapUnpin {
            file_content: fc,
            file_page_start: unpin_page_start,
            as_handle,
            token_handle,
        })
    }

    /// Remove temporary `PendingRmapUnpin` entries after `Platform::unmap` completes,
    /// acquiring `fc_lock (50)` with ZERO other locks held.
    pub(crate) fn release_pending_rmap_unpins(
        &self,
        thread: &RegisteredThread,
        unpins: &[PendingRmapUnpin],
    ) {
        if unpins.is_empty() {
            return;
        }
        debug_assert_eq!(
            held_lock_count(),
            0,
            "release_pending_rmap_unpins must be invoked with zero kernel locks held"
        );
        let mut unmapped_orphans = Vec::new();
        for unpin in unpins {
            let Ok(fc_slot) = self.get_fc_slot(unpin.file_content) else {
                continue;
            };
            let Some(mut fc_w) = self.fc_lock.write(&self.fc_table, unpin.file_content) else {
                continue;
            };
            let rmap_len = {
                let mut st = fc_slot
                    .state
                    .try_write()
                    .expect("fc_lock guarantees exclusivity");
                if st.destroyed {
                    continue;
                }
                st.rmap
                    .remove(unpin.file_page_start, unpin.as_handle, unpin.token_handle);
                if st.orphaned && st.rmap.is_empty() {
                    unmapped_orphans.push(unpin.file_content);
                }
                st.rmap.len()
            };
            fc_w.write(&self.fc_meta).rmap_count = rmap_len as u32;
        }
        for fc in unmapped_orphans {
            let _ = self.destroy_file_content(thread, fc);
        }
    }

    pub(crate) fn rmap_split_under_mapping_lock(
        &self,
        fc: Handle<FileContent>,
        old_file_page_start: u64,
        as_handle: Handle<AddressSpace>,
        left_vma: VmaEntry,
        right_vma: VmaEntry,
    ) {
        let Ok(fc_slot) = self.get_fc_slot(fc) else {
            return;
        };
        let Some(mut fc_w) = self.fc_lock.write(&self.fc_table, fc) else {
            return;
        };
        let rmap_len = {
            let mut st = fc_slot
                .state
                .try_write()
                .expect("fc_lock guarantees exclusivity");
            if st.destroyed {
                return;
            }
            st.rmap.update(
                old_file_page_start,
                RmapEntry::new(
                    as_handle,
                    left_vma.handle,
                    left_vma.start,
                    left_vma.len(),
                    left_vma.file_offset,
                    left_vma.flags.is_shared(),
                ),
            );
            st.rmap.insert(RmapEntry::new(
                as_handle,
                right_vma.handle,
                right_vma.start,
                right_vma.len(),
                right_vma.file_offset,
                right_vma.flags.is_shared(),
            ));
            st.rmap.len()
        };
        fc_w.write(&self.fc_meta).rmap_count = rmap_len as u32;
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

    /// Bulk-install guest page-table mappings for already-resident [`FileContent`]
    /// extents overlapping `[start_va, start_va + len)` in `as_handle`.
    ///
    /// - Installs one `Platform::map` per contiguous resident extent sub-run that is
    ///   not yet backed in `as_handle`'s `ActiveState`.
    /// - Respects VMA protections and copy-on-write invariants:
    ///   - `MAP_PRIVATE` VMAs are installed read-only (`vma.prot & !Prot::WRITE`) so
    ///     subsequent writes still fault and copy-on-write without mutating `FileContent`.
    ///   - `MAP_SHARED` VMAs backed by `cow_on_write` extents are installed read-only
    ///     so subsequent writes still trigger copy-up and dirty tracking.
    ///   - VMAs whose effective install protection is `Prot::NONE` (including write-only
    ///     writable VMAs) are skipped so writes fault normally.
    /// - Never triggers lazy `FileBacking::page_in` for non-resident gaps; missing pages
    ///   continue to demand-fault on first guest access.
    ///
    /// Returns the number of 4 KiB pages newly installed into `Platform`.
    pub fn prefault_file_range(
        &self,
        as_handle: Handle<AddressSpace>,
        start_va: u64,
        len: u64,
    ) -> Result<u64, MmError> {
        debug_assert_eq!(
            held_lock_count(),
            0,
            "prefault_file_range must be invoked with zero kernel locks held"
        );
        if len == 0 {
            return Ok(0);
        }
        if !start_va.is_multiple_of(PAGE_SIZE_U64) || !len.is_multiple_of(PAGE_SIZE_U64) {
            return Err(MmError::InvalidArgument);
        }
        let end_va = start_va.checked_add(len).ok_or(MmError::InvalidArgument)?;
        let slot = self.get_slot(as_handle)?;

        let mut total_installed = 0u64;
        let mut cursor = start_va;

        while cursor < end_va {
            let map_r = self
                .mapping_lock
                .read(&self.as_table, as_handle)
                .ok_or(MmError::InvalidAddressSpace)?;

            let next_vma = {
                let idx = slot
                    .vma_index
                    .try_read()
                    .expect("mapping_lock guarantees reader safety");
                let entries = idx.entries();
                let pos = entries.partition_point(|e| e.end <= cursor);
                entries.get(pos).copied().filter(|e| e.start < end_va)
            };
            let Some(vma) = next_vma else {
                break;
            };

            let ov_start = cursor.max(vma.start);
            let ov_end = end_va.min(vma.end);
            cursor = ov_end;

            if !vma.is_file_backed() || vma.prot == Prot::NONE {
                continue;
            }
            let ro_prot = Prot(vma.prot.0 & !Prot::WRITE.0);
            if vma.flags.is_private() && ro_prot == Prot::NONE {
                continue;
            }

            let fc = vma.file_content;
            let Ok(fc_slot) = self.get_fc_slot(fc) else {
                continue;
            };

            // Lock hierarchy: AddressSpaceMapping (40, read) -> FileContent (50, read)
            // -> AddressSpaceActive (100, write), then DROP Level 40 before Platform::map!
            let Some(fc_r) = self.fc_lock.read(&self.fc_table, fc) else {
                continue;
            };
            let mut active_w = self
                .active_lock
                .write(&self.as_table, as_handle)
                .ok_or(MmError::InvalidAddressSpace)?;
            drop(map_r);

            let vma_fp_start = vma.file_offset_at(ov_start) / PAGE_SIZE_U64;
            let vma_fp_end = vma.file_offset_at(ov_end) / PAGE_SIZE_U64;

            let resident_extents: Vec<(u64, ExtentSlice, bool)> = {
                let st = fc_slot
                    .state
                    .try_read()
                    .expect("fc_lock guarantees reader safety");
                if st.destroyed {
                    Vec::new()
                } else {
                    let eof_pages = valid_file_pages(st.size);
                    let clamped_fp_end = vma_fp_end.min(eof_pages);
                    if vma_fp_start >= clamped_fp_end {
                        Vec::new()
                    } else {
                        let exts = st.extents.extents();
                        let lo = exts.partition_point(|e| e.end_page() <= vma_fp_start);
                        let mut out = Vec::new();
                        for ext in &exts[lo..] {
                            if ext.file_page >= clamped_fp_end {
                                break;
                            }
                            let s = ext.file_page.max(vma_fp_start);
                            let e = ext.end_page().min(clamped_fp_end);
                            if s < e {
                                let rel = (s - ext.file_page) as u32;
                                let cnt = (e - s) as u32;
                                if let Ok(sub) = ext.slice.subrange(rel, cnt) {
                                    out.push((s, sub, ext.cow_on_write));
                                }
                            }
                        }
                        out
                    }
                }
            };

            if resident_extents.is_empty() {
                drop(active_w);
                drop(fc_r);
                continue;
            }

            let unbacked_gaps = {
                let active = slot
                    .active
                    .try_read()
                    .expect("active_lock guarantees exclusivity");
                active.unbacked_gaps(ov_start, ov_end)
            };

            if unbacked_gaps.is_empty() {
                drop(active_w);
                drop(fc_r);
                continue;
            }

            let mut ei = 0usize;
            let mut gi = 0usize;
            let mut newly_installed_in_vma = 0u64;
            let mut map_err: Option<MmError> = None;

            while ei < resident_extents.len() && gi < unbacked_gaps.len() {
                let (ext_fp, ext_slice, cow_on_write) = resident_extents[ei];
                let ext_va_start = ov_start + (ext_fp - vma_fp_start) * PAGE_SIZE_U64;
                let ext_va_end = ext_va_start + (ext_slice.page_count as u64) * PAGE_SIZE_U64;

                let (gap_va_start, gap_pages) = unbacked_gaps[gi];
                let gap_va_end = gap_va_start + (gap_pages as u64) * PAGE_SIZE_U64;

                let run_va_start = ext_va_start.max(gap_va_start);
                let run_va_end = ext_va_end.min(gap_va_end);

                if run_va_start < run_va_end {
                    let target_prot =
                        if vma.flags.is_private() || (vma.prot.write() && cow_on_write) {
                            ro_prot
                        } else {
                            vma.prot
                        };
                    if target_prot != Prot::NONE {
                        let rel_pages = ((run_va_start - ext_va_start) / PAGE_SIZE_U64) as u32;
                        let run_pages = ((run_va_end - run_va_start) / PAGE_SIZE_U64) as u32;
                        let sub_slice = ext_slice
                            .subrange(rel_pages, run_pages)
                            .expect("prefault intersection subrange in bounds");
                        let run_file_page = ext_fp + u64::from(rel_pages);

                        match self.pool.share_range(sub_slice) {
                            Ok(mapped_slice) => {
                                let extent_run = match self.pool.extent_run(mapped_slice) {
                                    Ok(r) => r,
                                    Err(e) => {
                                        let _ = self.pool.release_range(mapped_slice);
                                        map_err = Some(MmError::from(e));
                                        break;
                                    }
                                };
                                if target_prot.write() {
                                    fc_slot.dirty.store(true, Ordering::Release);
                                    let _ = self.pool.mark_slice_dirty(mapped_slice);
                                }
                                let guest_range = GuestRange::new(
                                    run_va_start,
                                    (run_pages as u64) * PAGE_SIZE_U64,
                                );
                                if let Err(e) = self.platform.map_extent(
                                    slot.platform_space,
                                    guest_range,
                                    extent_run,
                                    target_prot,
                                ) {
                                    let _ = self.pool.release_range(mapped_slice);
                                    map_err = Some(MmError::from(e));
                                    break;
                                }
                                let mut active = slot
                                    .active
                                    .try_write()
                                    .expect("active_lock guarantees exclusivity");
                                active.insert(ActiveRun::new_file(
                                    run_va_start,
                                    mapped_slice,
                                    vma.prot,
                                    Some(target_prot),
                                    vma.flags,
                                    fc,
                                    run_file_page,
                                    false,
                                ));
                                newly_installed_in_vma += u64::from(run_pages);
                            }
                            Err(e) => {
                                map_err = Some(MmError::from(e));
                                break;
                            }
                        }
                    }
                }

                if ext_va_end <= gap_va_end {
                    ei += 1;
                } else {
                    gi += 1;
                }
            }

            if newly_installed_in_vma > 0 {
                let (backed, installed) = {
                    let active = slot
                        .active
                        .try_read()
                        .expect("active_lock guarantees exclusivity");
                    (active.backed_pages(), active.installed_pages())
                };
                self.bump_active_meta(&mut active_w, backed, installed);
                total_installed += newly_installed_in_vma;
            }
            drop(active_w);
            drop(fc_r);

            if let Some(err) = map_err {
                return Err(err);
            }
        }

        Ok(total_installed)
    }
}
