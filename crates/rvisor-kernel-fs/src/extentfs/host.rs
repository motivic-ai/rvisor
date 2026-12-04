use super::PAGE_SIZE_U64;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::Platform;
use rvisor_kernel_core::kind::FileContent;
use rvisor_kernel_frames::{ExtentPool, ExtentSlice, PAGE_SIZE};
use rvisor_kernel_mm::{FileBacking, MmError, MmManager, PageInOutcome};
use rvisor_kernel_table::{Handle, RegisteredThread};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};

// ---------------------------------------------------------------------------
// Object-safe `FileContentHost` seam to `rvisor-kernel-mm::MmManager<P>`
// ---------------------------------------------------------------------------

pub(super) fn mm_err_to_errno(e: MmError) -> Errno {
    match e {
        MmError::OutOfMemory => Errno::ENOMEM,
        MmError::InvalidArgument => Errno::EINVAL,
        MmError::Busy => Errno::EBUSY,
        MmError::InvalidFileContent => Errno::ENOENT,
        MmError::BackingIo => Errno::EIO,
        _ => Errno::EIO,
    }
}

/// Object-safe seam bridging [`ExtentFs`] to `rvisor-kernel-mm`'s `FileContent` page cache,
/// reverse map, and synchronous invalidation without making [`ExtentFs`] or [`crate::Vfs`]
/// generic over `Platform`.
///
/// Implemented automatically for [`MmManager<P>`] (any `P: Platform + 'static`) as well as
/// [`StandaloneFileContentHost`] (backed directly by `ExtentPool` for platform-free tests).
pub trait FileContentHost: Send + Sync + 'static {
    fn create_file_content(
        &self,
        thread: &RegisteredThread,
        size: u64,
        backing: Option<Arc<dyn FileBacking>>,
    ) -> Result<Handle<FileContent>, Errno>;

    fn read_file(
        &self,
        fc: Handle<FileContent>,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<usize, Errno>;

    fn write_file(&self, fc: Handle<FileContent>, offset: u64, src: &[u8]) -> Result<usize, Errno>;

    fn truncate_file(&self, fc: Handle<FileContent>, new_size: u64) -> Result<(), Errno>;

    fn file_size(&self, fc: Handle<FileContent>) -> Result<u64, Errno>;

    /// Returns `true` if `file_page` is currently resident in `fc`'s page cache as a writable
    /// (non-CoW) page (e.g. previously dirtied through a `MAP_SHARED` mapping).
    fn is_page_dirty_writable(&self, fc: Handle<FileContent>, file_page: u64) -> bool;

    /// Returns `true` if `fc` has ever been dirtied (via `write_file`, `truncate_file`,
    /// or a writable `MAP_SHARED` mapping/copy-up). Sticky across snapshot write-protection
    /// so modified base files are never evicted and discarded after `munmap`.
    fn has_dirty_pages(&self, fc: Handle<FileContent>) -> bool;

    /// Resident page runs of `fc` as `(first_page, page_count, writable)` in ascending order;
    /// a writable run is `fc`'s own copy, shared with neither the backing nor a snapshot.
    fn resident_page_runs(&self, fc: Handle<FileContent>) -> Result<Vec<(u64, u64, bool)>, Errno>;

    fn destroy_file_content(
        &self,
        thread: &RegisteredThread,
        fc: Handle<FileContent>,
    ) -> Result<(), Errno>;

    /// Drop the owner's reference to `fc`: destroy it now, or once nothing maps it.
    /// Required: falling back to `destroy_file_content` would leak a mapped file.
    ///
    /// ```compile_fail,E0046
    /// use std::sync::Arc;
    /// use rvisor_kernel_abi::errno::Errno;
    /// use rvisor_kernel_core::kind::FileContent;
    /// use rvisor_kernel_fs::FileContentHost;
    /// use rvisor_kernel_mm::FileBacking;
    /// use rvisor_kernel_table::{Handle, RegisteredThread};
    ///
    /// struct NoRelease;
    /// impl FileContentHost for NoRelease {
    ///     fn create_file_content(
    ///         &self,
    ///         _: &RegisteredThread,
    ///         _: u64,
    ///         _: Option<Arc<dyn FileBacking>>,
    ///     ) -> Result<Handle<FileContent>, Errno> {
    ///         unimplemented!()
    ///     }
    ///     fn read_file(&self, _: Handle<FileContent>, _: u64, _: &mut [u8]) -> Result<usize, Errno> {
    ///         unimplemented!()
    ///     }
    ///     fn write_file(&self, _: Handle<FileContent>, _: u64, _: &[u8]) -> Result<usize, Errno> {
    ///         unimplemented!()
    ///     }
    ///     fn truncate_file(&self, _: Handle<FileContent>, _: u64) -> Result<(), Errno> {
    ///         unimplemented!()
    ///     }
    ///     fn file_size(&self, _: Handle<FileContent>) -> Result<u64, Errno> {
    ///         unimplemented!()
    ///     }
    ///     fn is_page_dirty_writable(&self, _: Handle<FileContent>, _: u64) -> bool {
    ///         unimplemented!()
    ///     }
    ///     fn has_dirty_pages(&self, _: Handle<FileContent>) -> bool {
    ///         unimplemented!()
    ///     }
    ///     fn destroy_file_content(&self, _: &RegisteredThread, _: Handle<FileContent>) -> Result<(), Errno> {
    ///         unimplemented!()
    ///     }
    /// }
    /// ```
    fn release_file_content(&self, thread: &RegisteredThread, fc: Handle<FileContent>);
}

impl<P: Platform + 'static> FileContentHost for MmManager<P> {
    fn create_file_content(
        &self,
        thread: &RegisteredThread,
        size: u64,
        backing: Option<Arc<dyn FileBacking>>,
    ) -> Result<Handle<FileContent>, Errno> {
        match backing {
            Some(b) => self
                .create_file_content_with_backing(thread, size, b)
                .map_err(mm_err_to_errno),
            None => self
                .create_file_content_with_size(thread, size)
                .map_err(mm_err_to_errno),
        }
    }

    fn read_file(
        &self,
        fc: Handle<FileContent>,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<usize, Errno> {
        MmManager::read_file(self, fc, offset, dst).map_err(mm_err_to_errno)
    }

    fn write_file(&self, fc: Handle<FileContent>, offset: u64, src: &[u8]) -> Result<usize, Errno> {
        MmManager::write_file(self, fc, offset, src).map_err(mm_err_to_errno)
    }

    fn truncate_file(&self, fc: Handle<FileContent>, new_size: u64) -> Result<(), Errno> {
        MmManager::truncate_file(self, fc, new_size).map_err(mm_err_to_errno)
    }

    fn file_size(&self, fc: Handle<FileContent>) -> Result<u64, Errno> {
        self.file_content_size(fc).map_err(mm_err_to_errno)
    }

    fn is_page_dirty_writable(&self, fc: Handle<FileContent>, file_page: u64) -> bool {
        matches!(
            self.file_content_extent_for_page(fc, file_page),
            Ok(Some((_, false)))
        )
    }

    fn has_dirty_pages(&self, fc: Handle<FileContent>) -> bool {
        self.file_content_is_dirty(fc)
    }

    fn resident_page_runs(&self, fc: Handle<FileContent>) -> Result<Vec<(u64, u64, bool)>, Errno> {
        let runs = self
            .file_content_resident_extents(fc)
            .map_err(mm_err_to_errno)?;
        Ok(runs
            .into_iter()
            .map(|(page, slice, cow)| (page, u64::from(slice.page_count), !cow))
            .collect())
    }

    fn destroy_file_content(
        &self,
        thread: &RegisteredThread,
        fc: Handle<FileContent>,
    ) -> Result<(), Errno> {
        MmManager::destroy_file_content(self, thread, fc).map_err(mm_err_to_errno)
    }

    fn release_file_content(&self, thread: &RegisteredThread, fc: Handle<FileContent>) {
        let _ = MmManager::release_file_content(self, thread, fc);
    }
}

// ---------------------------------------------------------------------------
// Standalone `ExtentPool`-backed `FileContentHost` (no `Platform` required)
// ---------------------------------------------------------------------------

struct StandaloneFcSlot {
    backing: Option<Arc<dyn FileBacking>>,
    dirty: AtomicBool,
    state: RwLock<StandaloneFcState>,
}

struct StandaloneFcState {
    size: u64,
    backing_valid_bytes: u64,
    /// Per-page resident `(ExtentSlice (1 page), cow_on_write)` cache in `ExtentPool`.
    pages: BTreeMap<u64, (ExtentSlice, bool)>,
}

/// Lightweight [`FileContentHost`] backed directly by `rvisor-kernel-frames::ExtentPool`
/// for callers / tests that mount [`ExtentFs`] without an `MmManager<Platform>`.
pub struct StandaloneFileContentHost {
    pool: Arc<ExtentPool>,
    next_id: AtomicU64,
    slots: RwLock<HashMap<Handle<FileContent>, Arc<StandaloneFcSlot>>>,
}

impl StandaloneFileContentHost {
    pub fn new(pool: Arc<ExtentPool>) -> Arc<Self> {
        Arc::new(Self {
            pool,
            next_id: AtomicU64::new(1),
            slots: RwLock::new(HashMap::new()),
        })
    }

    pub fn pool(&self) -> &Arc<ExtentPool> {
        &self.pool
    }

    fn get_slot(&self, fc: Handle<FileContent>) -> Result<Arc<StandaloneFcSlot>, Errno> {
        self.slots
            .read()
            .unwrap()
            .get(&fc)
            .cloned()
            .ok_or(Errno::ENOENT)
    }

    fn page_in_unlocked(&self, slot: &StandaloneFcSlot, file_page: u64) -> Result<bool, Errno> {
        let Some(backing) = &slot.backing else {
            return Ok(false);
        };
        let PageInOutcome::Loaded(ext) = backing
            .page_in(file_page, &self.pool)
            .map_err(mm_err_to_errno)?
        else {
            return Ok(false);
        };

        let mut discarded = Vec::new();
        let mut partial_err: Option<Errno> = None;
        let loaded_requested = {
            let mut st = slot.state.write().unwrap();
            let valid_pages = st.backing_valid_bytes.div_ceil(PAGE_SIZE_U64);
            let partial_off = (st.backing_valid_bytes % PAGE_SIZE_U64) as usize;
            let partial_page = st.backing_valid_bytes / PAGE_SIZE_U64;
            for rel in 0..ext.slice.page_count {
                let p = ext.file_page_start + rel as u64;
                let sub = ext.slice.subrange(rel, 1).expect("page subrange in bounds");
                if p < valid_pages && !st.pages.contains_key(&p) {
                    if partial_off != 0 && p == partial_page {
                        // Mirror `MmManager::populate_backing_page_unlocked`: copy ONLY
                        // `0..partial_off` into a fresh zeroed page so pre-shrink backing
                        // bytes can never resurface after mid-page truncate + grow.
                        match self.pool.alloc_extent(1) {
                            Ok(fresh) => {
                                if self
                                    .pool
                                    .copy_extent(
                                        sub.extent,
                                        sub.byte_offset(),
                                        fresh.extent,
                                        0,
                                        partial_off,
                                    )
                                    .is_ok()
                                {
                                    st.pages.insert(p, (fresh, ext.cow_on_write));
                                } else {
                                    discarded.push(fresh);
                                    partial_err = Some(Errno::EIO);
                                }
                            }
                            Err(_) => {
                                partial_err = Some(Errno::ENOMEM);
                            }
                        }
                        discarded.push(sub);
                    } else {
                        st.pages.insert(p, (sub, ext.cow_on_write));
                    }
                } else {
                    discarded.push(sub);
                }
            }
            file_page < valid_pages
        };
        for s in discarded {
            let _ = self.pool.release_range(s);
        }
        if let Some(err) = partial_err {
            return Err(err);
        }
        Ok(loaded_requested)
    }
}

impl Drop for StandaloneFileContentHost {
    fn drop(&mut self) {
        let slots = core::mem::take(self.slots.get_mut().unwrap());
        for (_, slot) in slots {
            let pages = core::mem::take(&mut slot.state.write().unwrap().pages);
            for (_, (slice, _)) in pages {
                let _ = self.pool.release_range(slice);
            }
        }
    }
}

impl FileContentHost for StandaloneFileContentHost {
    fn create_file_content(
        &self,
        _thread: &RegisteredThread,
        size: u64,
        backing: Option<Arc<dyn FileBacking>>,
    ) -> Result<Handle<FileContent>, Errno> {
        let raw = self.next_id.fetch_add(1, Ordering::Relaxed);
        let handle = Handle::<FileContent>::from_u64((1u64 << 32) | (raw & 0xFFFF_FFFF));
        let backing_valid_bytes = if backing.is_some() { size } else { 0 };
        let slot = Arc::new(StandaloneFcSlot {
            backing,
            dirty: AtomicBool::new(false),
            state: RwLock::new(StandaloneFcState {
                size,
                backing_valid_bytes,
                pages: BTreeMap::new(),
            }),
        });
        self.slots.write().unwrap().insert(handle, slot);
        Ok(handle)
    }

    fn read_file(
        &self,
        fc: Handle<FileContent>,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<usize, Errno> {
        let slot = self.get_slot(fc)?;
        if dst.is_empty() {
            return Ok(0);
        }
        let mut done = 0usize;
        while done < dst.len() {
            let cur_off = offset.saturating_add(done as u64);
            let file_page = cur_off / PAGE_SIZE_U64;
            let page_off = cur_off % PAGE_SIZE_U64;

            enum Step {
                Eof,
                Copied(usize),
                PageIn,
            }

            let step = {
                let st = slot.state.read().unwrap();
                if cur_off >= st.size {
                    Step::Eof
                } else {
                    let avail = (st.size - cur_off)
                        .min((dst.len() - done) as u64)
                        .min(PAGE_SIZE_U64 - page_off) as usize;
                    if let Some(&(slice, _)) = st.pages.get(&file_page) {
                        self.pool
                            .copy_from_guest(
                                slice.extent,
                                slice.byte_offset() + page_off,
                                &mut dst[done..done + avail],
                            )
                            .map_err(|_| Errno::EIO)?;
                        Step::Copied(avail)
                    } else if slot.backing.is_some()
                        && file_page < st.backing_valid_bytes.div_ceil(PAGE_SIZE_U64)
                    {
                        Step::PageIn
                    } else {
                        dst[done..done + avail].fill(0);
                        Step::Copied(avail)
                    }
                }
            };

            match step {
                Step::Eof => break,
                Step::Copied(n) => done += n,
                Step::PageIn => {
                    if !self.page_in_unlocked(&slot, file_page)? {
                        let st = slot.state.read().unwrap();
                        if cur_off >= st.size {
                            break;
                        }
                        if !st.pages.contains_key(&file_page) {
                            let avail = (st.size - cur_off)
                                .min((dst.len() - done) as u64)
                                .min(PAGE_SIZE_U64 - page_off)
                                as usize;
                            dst[done..done + avail].fill(0);
                            done += avail;
                        }
                    }
                }
            }
        }
        Ok(done)
    }

    fn write_file(&self, fc: Handle<FileContent>, offset: u64, src: &[u8]) -> Result<usize, Errno> {
        let slot = self.get_slot(fc)?;
        if src.is_empty() {
            return Ok(0);
        }
        offset.checked_add(src.len() as u64).ok_or(Errno::EFBIG)?;

        let mut written = 0usize;
        while written < src.len() {
            let cur_off = offset + written as u64;
            let file_page = cur_off / PAGE_SIZE_U64;
            let page_off = (cur_off % PAGE_SIZE_U64) as usize;
            let n = (src.len() - written).min(PAGE_SIZE - page_off);

            let needs_page_in = {
                let st = slot.state.read().unwrap();
                let is_partial = page_off != 0 || n < PAGE_SIZE;
                !st.pages.contains_key(&file_page)
                    && is_partial
                    && slot.backing.is_some()
                    && file_page < st.backing_valid_bytes.div_ceil(PAGE_SIZE_U64)
            };
            if needs_page_in {
                let _ = self.page_in_unlocked(&slot, file_page)?;
            }

            let displaced = {
                let mut st = slot.state.write().unwrap();
                let (slice, displaced) = match st.pages.get(&file_page).copied() {
                    Some((existing, false)) => (existing, None),
                    Some((existing, true)) => {
                        let fresh = if page_off == 0 && n == PAGE_SIZE {
                            self.pool.alloc_extent(1).map_err(|_| Errno::ENOMEM)?
                        } else {
                            self.pool
                                .duplicate_slice(existing)
                                .map_err(|_| Errno::ENOMEM)?
                        };
                        st.pages.insert(file_page, (fresh, false));
                        (fresh, Some(existing))
                    }
                    None => {
                        let fresh = self.pool.alloc_extent(1).map_err(|_| Errno::ENOMEM)?;
                        st.pages.insert(file_page, (fresh, false));
                        (fresh, None)
                    }
                };
                self.pool
                    .copy_to_guest(
                        slice.extent,
                        slice.byte_offset() + page_off as u64,
                        &src[written..written + n],
                    )
                    .map_err(|_| Errno::EIO)?;
                slot.dirty.store(true, Ordering::Release);
                let new_end = cur_off + n as u64;
                if new_end > st.size {
                    st.size = new_end;
                }
                displaced
            };
            if let Some(old) = displaced {
                let _ = self.pool.release_range(old);
            }
            written += n;
        }
        Ok(written)
    }

    fn truncate_file(&self, fc: Handle<FileContent>, new_size: u64) -> Result<(), Errno> {
        let slot = self.get_slot(fc)?;
        let mut to_release = Vec::new();
        {
            let mut st = slot.state.write().unwrap();
            let old_size = st.size;
            if new_size < old_size {
                let keep_pages = new_size.div_ceil(PAGE_SIZE_U64);
                let tail: Vec<u64> = st.pages.range(keep_pages..).map(|(&k, _)| k).collect();
                for k in tail {
                    if let Some((s, _)) = st.pages.remove(&k) {
                        to_release.push(s);
                    }
                }
                if !new_size.is_multiple_of(PAGE_SIZE_U64) {
                    let last_p = new_size / PAGE_SIZE_U64;
                    let off = (new_size % PAGE_SIZE_U64) as usize;
                    if let Some((existing, cow)) = st.pages.get(&last_p).copied() {
                        let target = if cow {
                            let fresh = self
                                .pool
                                .duplicate_slice(existing)
                                .map_err(|_| Errno::ENOMEM)?;
                            st.pages.insert(last_p, (fresh, false));
                            to_release.push(existing);
                            fresh
                        } else {
                            existing
                        };
                        let zeros = vec![0u8; PAGE_SIZE - off];
                        let _ = self.pool.copy_to_guest(
                            target.extent,
                            target.byte_offset() + off as u64,
                            &zeros,
                        );
                    }
                }
                st.backing_valid_bytes = st.backing_valid_bytes.min(new_size);
            }
            if new_size != old_size {
                slot.dirty.store(true, Ordering::Release);
            }
            st.size = new_size;
        }
        for s in to_release {
            let _ = self.pool.release_range(s);
        }
        Ok(())
    }

    fn file_size(&self, fc: Handle<FileContent>) -> Result<u64, Errno> {
        let slot = self.get_slot(fc)?;
        Ok(slot.state.read().unwrap().size)
    }

    fn is_page_dirty_writable(&self, fc: Handle<FileContent>, file_page: u64) -> bool {
        let Ok(slot) = self.get_slot(fc) else {
            return false;
        };
        matches!(
            slot.state.read().unwrap().pages.get(&file_page),
            Some((_, false))
        )
    }

    fn has_dirty_pages(&self, fc: Handle<FileContent>) -> bool {
        let Ok(slot) = self.get_slot(fc) else {
            return false;
        };
        slot.dirty.load(Ordering::Acquire)
    }

    fn resident_page_runs(&self, fc: Handle<FileContent>) -> Result<Vec<(u64, u64, bool)>, Errno> {
        let slot = self.get_slot(fc)?;
        let st = slot.state.read().unwrap();
        let mut runs: Vec<(u64, u64, bool)> = Vec::new();
        for (&page, &(_, cow)) in &st.pages {
            match runs.last_mut() {
                Some((start, n, w)) if *start + *n == page && *w == !cow => *n += 1,
                _ => runs.push((page, 1, !cow)),
            }
        }
        Ok(runs)
    }

    fn destroy_file_content(
        &self,
        _thread: &RegisteredThread,
        fc: Handle<FileContent>,
    ) -> Result<(), Errno> {
        let Some(slot) = self.slots.write().unwrap().remove(&fc) else {
            return Ok(());
        };
        let pages = core::mem::take(&mut slot.state.write().unwrap().pages);
        for (_, (s, _)) in pages {
            let _ = self.pool.release_range(s);
        }
        Ok(())
    }

    fn release_file_content(&self, thread: &RegisteredThread, fc: Handle<FileContent>) {
        let _ = self.destroy_file_content(thread, fc);
    }
}
