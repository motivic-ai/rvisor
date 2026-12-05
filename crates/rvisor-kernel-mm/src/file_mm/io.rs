//! `FileContent` byte I/O (`read_file`, `write_file`, `truncate_file`) and
//! partial-page tail-zeroing helpers on [`MmManager`].

use core::sync::atomic::Ordering;

use rvisor_kernel_core::Platform;
use rvisor_kernel_core::kind::FileContent;
use rvisor_kernel_frames::{ExtentSlice, PAGE_SIZE};
use rvisor_kernel_table::Handle;

use crate::error::MmError;
use crate::file_content::{FileContentSlot, FileExtent, valid_file_pages};
use crate::space::{MAX_COW_BATCH_PAGES, MmManager, PAGE_SIZE_U64, ZERO_PAGE};

use super::page_in::BackingPopulateResult;

impl<P: Platform> MmManager<P> {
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

                        let has_exec_rmap = !rmap_empty && {
                            let st = fc_slot
                                .state
                                .try_read()
                                .expect("fc_lock guarantees exclusivity");
                            st.rmap
                                .has_exec_overlapping(file_page, file_page + (touched_pages as u64))
                        };
                        let needs_cow = ext.cow_on_write
                            || has_exec_rmap
                            || (rmap_empty && self.pool.is_shared(sub_slice));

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
        let (page_opt, rmap_empty, has_exec_rmap) = {
            let st = fc_slot
                .state
                .try_read()
                .expect("fc_lock guarantees exclusivity");
            (
                st.extents.find_page_slice(tail_page),
                st.rmap.is_empty(),
                st.rmap.has_exec_overlapping(tail_page, tail_page + 1),
            )
        };
        let Some((page_slice, cow)) = page_opt else {
            return (Vec::new(), None);
        };

        let zero_len = PAGE_SIZE - tail_off;
        let needs_cow = cow || has_exec_rmap || (rmap_empty && self.pool.is_shared(page_slice));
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
}
