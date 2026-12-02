//! Owned host mapping of one guest RAM backing region.

use core::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::collections::BTreeMap;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock, Weak};

use rvisor_kernel_core::{PlatformError, RegionId};

use crate::host::BackingRegistry;

use super::missing::{MissingWatch, WatchInner, start_watch};
use super::sys::{
    EFAULT, EINVAL, MADV_POPULATE_READ, MAP_FAILED, MAP_PRIVATE, MAP_SHARED, PROT_READ, PROT_WRITE,
    alloc_anon_ram, errno_to_platform_error, last_errno, mmap, unmap_ram,
};

/// One bit per host page of a region that has had a [`MissingWatch`]. A set bit says the page
/// may be missing or refused, so an accessor asks the host for it before touching it. A bit is
/// set before a watch registers the page and cleared only once the page is in place, so a clear
/// bit is safe to act on without a lock.
#[derive(Clone)]
pub(super) struct Gate {
    bits: Arc<[AtomicU64]>,
    page_shift: u32,
}

// Calls `f` with each bitmap word holding a page of `first..=last` and the mask of those pages,
// until it returns `true`.
fn page_words(first: usize, last: usize, mut f: impl FnMut(usize, u64) -> bool) -> bool {
    for word in first / 64..=last / 64 {
        let lo = if word == first / 64 { first % 64 } else { 0 };
        let hi = if word == last / 64 { last % 64 } else { 63 };
        if f(word, (u64::MAX >> (63 - (hi - lo))) << lo) {
            return true;
        }
    }
    false
}

impl Gate {
    pub(super) fn close(&self, page: usize, count: usize) {
        if count != 0 {
            page_words(page, page + count - 1, |word, mask| {
                self.bits[word].fetch_or(mask, Ordering::SeqCst);
                false
            });
        }
    }

    pub(super) fn open(&self, page: usize, count: usize) {
        if count != 0 {
            page_words(page, page + count - 1, |word, mask| {
                self.bits[word].fetch_and(!mask, Ordering::SeqCst);
                false
            });
        }
    }

    fn closed(&self, first: usize, last: usize) -> bool {
        page_words(first, last, |word, mask| {
            self.bits[word].load(Ordering::SeqCst) & mask != 0
        })
    }

    /// `closed`, small enough to inline into every accessor: also `true` when the pages are
    /// not all in one word, which leaves the answer to `closed`.
    #[inline(always)]
    fn may_be_closed(&self, first: usize, last: usize) -> bool {
        first / 64 != last / 64
            || self.bits.get(first / 64).is_none_or(|word| {
                let mask = (u64::MAX >> (63 - (last % 64 - first % 64))) << (first % 64);
                word.load(Ordering::SeqCst) & mask != 0
            })
    }
}

pub(super) struct RamMapping {
    base: *mut u8,
    len: usize,
    reserved: bool,
    written: Box<[AtomicU64]>,
    gate: OnceLock<Gate>,
    watch: RwLock<Option<Weak<WatchInner>>>,
    // Ranges a file piece was mapped over, merged, start to end. Taken after `watch`.
    pieces: Mutex<BTreeMap<usize, usize>>,
}

impl RamMapping {
    fn note_piece(&self, start: usize, end: usize) {
        let mut pieces = self.pieces.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut start, mut end) = (start, end);
        while let Some((&s, &e)) = pieces.range(..=end).next_back() {
            if e < start {
                break;
            }
            start = start.min(s);
            end = end.max(e);
            pieces.remove(&s);
        }
        pieces.insert(start, end);
    }

    /// Whether any byte of `[start, end)` was ever given to [`GuestRam::map_piece`].
    pub(super) fn holds_piece(&self, start: usize, end: usize) -> bool {
        self.pieces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .range(..end)
            .next_back()
            .is_some_and(|(_, &e)| e > start)
    }

    #[inline]
    pub(super) fn len(&self) -> u64 {
        self.len as u64
    }

    #[inline]
    pub(super) fn userspace_addr(&self) -> u64 {
        self.base as usize as u64
    }

    #[inline]
    pub(super) fn is_reserved(&self) -> bool {
        self.reserved
    }

    pub(super) fn gate(&self) -> Gate {
        let gate = self.gate.get_or_init(|| {
            let page_size = crate::sys::host_page_size();
            Gate {
                bits: (0..(self.len / page_size).div_ceil(64))
                    .map(|_| AtomicU64::new(0))
                    .collect(),
                page_shift: page_size.trailing_zeros(),
            }
        });
        gate.clone()
    }

    pub(super) fn install_watch(
        &self,
        inner: &Arc<WatchInner>,
        register: impl FnOnce(usize) -> Result<(), PlatformError>,
    ) -> Result<(), PlatformError> {
        let mut guard = self
            .watch
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.as_ref().and_then(Weak::upgrade).is_some() {
            return Err(PlatformError::InvalidArgument);
        }
        register(self.base as usize)?;
        *guard = Some(Arc::downgrade(inner));
        Ok(())
    }

    pub(super) fn clear_watch(&self, inner: &Arc<WatchInner>) {
        let mut guard = self
            .watch
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = guard.as_ref().and_then(Weak::upgrade)
            && Arc::ptr_eq(&existing, inner)
        {
            *guard = None;
        }
    }

    fn active_watch(&self) -> Option<Arc<WatchInner>> {
        self.watch
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(Weak::upgrade)
    }

    pub(crate) fn take_written(&self, mut f: impl FnMut(u64)) {
        for (word_idx, word) in self.written.iter().enumerate() {
            if word.load(Ordering::SeqCst) == 0 {
                continue;
            }
            let mut bits = word.swap(0, Ordering::SeqCst);
            let base_page = (word_idx as u64) * 64;
            while bits != 0 {
                let bit = bits.trailing_zeros() as u64;
                f(base_page + bit);
                bits &= bits - 1;
            }
        }
    }
}

impl Drop for RamMapping {
    fn drop(&mut self) {
        unmap_ram(self.base as usize, self.len);
    }
}

// SAFETY: `base` points to a readable and writable mapping (`MAP_SHARED` memfd
// or `MAP_PRIVATE` reservation with optional `MAP_PRIVATE` file
// pieces) of `len` bytes that stays mapped for the lifetime of
// `Arc<RamMapping>`; it has no thread-local state. See `GuestRam` for the
// concurrent-access invariant.
unsafe impl Send for RamMapping {}
// SAFETY: `base` points to a readable and writable mapping (`MAP_SHARED` memfd
// or `MAP_PRIVATE` reservation with optional `MAP_PRIVATE` file
// pieces) of `len` bytes that stays mapped for the lifetime of
// `Arc<RamMapping>`, and every accessor checks bounds and alignment and forms
// only atomic references into guest memory, never `&u8` or `&mut`. See
// `GuestRam` for the concurrent-access invariant.
unsafe impl Sync for RamMapping {}

/// One region of guest RAM, mapped into this process.
///
/// Backed either by a shared memfd ([`GuestRam::map`], `MAP_SHARED`) or by a
/// private anonymous reservation ([`GuestRam::reserve`], `MAP_PRIVATE |
/// MAP_ANONYMOUS`) into which page-aligned file ranges may be mapped privately
/// via [`GuestRam::map_piece`].
///
/// [`read`](Self::read)/[`write`](Self::write) (which copy aligned 8-byte words
/// with 1-byte head and tail accesses, all relaxed) and the aligned 2-, 4-, and
/// 8-byte accessors may be used on overlapping bytes from different threads,
/// and the guest writes the same memory outside the language altogether. Rust's
/// atomic model, like C++'s, does not define racing atomic accesses of different
/// sizes; this type relies on what its two targets guarantee, that an aligned
/// 1-, 2-, 4-, or 8-byte load or store on x86-64 and aarch64 is a single access,
/// so a racing reader sees some mix of old and new bytes and nothing else, and
/// on the compiler lowering each atomic access to exactly that instruction.
/// During a [`write`](Self::write), a concurrent reader may observe any mix of
/// old and new bytes across the range; the copy as a whole is not atomic, and
/// relaxed word stores are not ordered against each other or against byte reads.
/// No non-atomic reference to guest memory is ever formed. Callers that need a
/// consistent multi-byte value use one aligned accessor of that width.
pub struct GuestRam {
    mapping: Arc<RamMapping>,
}

const _: () = {
    fn assert_send_sync<T: Send + Sync>() {}
    let _ = assert_send_sync::<GuestRam>;
    assert!(core::mem::size_of::<AtomicU8>() == 1);
    assert!(core::mem::align_of::<AtomicU8>() == 1);
    assert!(core::mem::size_of::<AtomicU16>() == 2);
    assert!(core::mem::align_of::<AtomicU16>() == 2);
    assert!(core::mem::size_of::<AtomicU32>() == 4);
    assert!(core::mem::align_of::<AtomicU32>() == 4);
    assert!(core::mem::size_of::<AtomicU64>() == 8);
    assert!(core::mem::align_of::<AtomicU64>() == 8);
};

#[inline]
fn check_load_ordering(order: Ordering) -> Result<(), PlatformError> {
    match order {
        Ordering::Relaxed | Ordering::Acquire | Ordering::SeqCst => Ok(()),
        _ => Err(PlatformError::InvalidArgument),
    }
}

#[inline]
fn check_store_ordering(order: Ordering) -> Result<(), PlatformError> {
    match order {
        Ordering::Relaxed | Ordering::Release | Ordering::SeqCst => Ok(()),
        _ => Err(PlatformError::InvalidArgument),
    }
}

impl GuestRam {
    /// Maps the whole of `region`, which must be a shareable backing region
    /// registered in `registry`.
    pub fn map(registry: &BackingRegistry, region: RegionId) -> Result<Self, PlatformError> {
        let page_size = crate::sys::host_page_size();
        let (dup_fd, len, fd_offset) = registry
            .dup_shared_memfd(region)
            .ok_or(PlatformError::InvalidArgument)?;
        if len == 0 || !len.is_multiple_of(page_size) || !fd_offset.is_multiple_of(page_size as u64)
        {
            return Err(PlatformError::InvalidArgument);
        }

        let file_off = i64::try_from(fd_offset).map_err(|_| PlatformError::InvalidArgument)?;
        let end = fd_offset
            .checked_add(len as u64)
            .ok_or(PlatformError::InvalidArgument)?;
        i64::try_from(end).map_err(|_| PlatformError::InvalidArgument)?;

        let file = std::fs::File::from(dup_fd);
        let meta = file.metadata().map_err(|e| {
            e.raw_os_error()
                .map_or(PlatformError::InvalidArgument, errno_to_platform_error)
        })?;
        if meta.len() < end {
            return Err(PlatformError::InvalidArgument);
        }

        // SAFETY: `file` owns a valid duplicated `SharedMemfd` descriptor of at
        // least `fd_offset + len` bytes, `len` is non-zero and page-aligned,
        // and `file_off` is non-negative and page-aligned.
        let ptr = unsafe {
            mmap(
                core::ptr::null_mut(),
                len,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                file.as_raw_fd(),
                file_off,
            )
        };
        if ptr == MAP_FAILED {
            return Err(errno_to_platform_error(last_errno()));
        }

        let num_pages = len / page_size;
        let num_words = num_pages.div_ceil(64);
        let written: Box<[AtomicU64]> = (0..num_words).map(|_| AtomicU64::new(0)).collect();

        Ok(Self {
            mapping: Arc::new(RamMapping {
                base: ptr.cast::<u8>(),
                len,
                reserved: false,
                written,
                gate: OnceLock::new(),
                watch: RwLock::new(None),
                pieces: Mutex::new(BTreeMap::new()),
            }),
        })
    }

    /// Reserves `len` bytes of private anonymous zero memory (`MAP_PRIVATE |
    /// MAP_ANONYMOUS`), readable and writable, page-aligned, and not backed by a
    /// memfd.
    ///
    /// Individual page-aligned ranges may then be backed by private file
    /// mappings via [`Self::map_piece`]. Uncovered ranges read as zero.
    pub fn reserve(len: u64) -> Result<Self, PlatformError> {
        let page_size = crate::sys::host_page_size();
        let len_usize = usize::try_from(len).map_err(|_| PlatformError::InvalidArgument)?;
        if len_usize == 0
            || !len_usize.is_multiple_of(page_size)
            || isize::try_from(len_usize).is_err()
        {
            return Err(PlatformError::InvalidArgument);
        }

        let base = alloc_anon_ram(len_usize)?;
        // A huge page faulted in by one write would make its neighbours present, and a range
        // watched afterwards would read as zeroes without its resolver being asked. `EINVAL`
        // is a kernel built without transparent huge pages.
        // SAFETY: `[base, base + len_usize)` was just mapped above.
        let advised =
            unsafe { crate::sys::madvise(base, len_usize, crate::sys::MADV_NOHUGEPAGE) };
        if let Err(errno) = advised
            && errno != EINVAL
        {
            unmap_ram(base, len_usize);
            return Err(errno_to_platform_error(errno));
        }
        let num_pages = len_usize / page_size;
        let num_words = num_pages.div_ceil(64);
        let written: Box<[AtomicU64]> = (0..num_words).map(|_| AtomicU64::new(0)).collect();

        Ok(Self {
            mapping: Arc::new(RamMapping {
                base: base as *mut u8,
                len: len_usize,
                reserved: true,
                written,
                gate: OnceLock::new(),
                watch: RwLock::new(None),
                pieces: Mutex::new(BTreeMap::new()),
            }),
        })
    }

    /// Replaces `[offset, offset + len)` of a reserved region with a private
    /// (`MAP_PRIVATE`) readable and writable mapping of
    /// `[file_offset, file_offset + len)` in `file`.
    ///
    /// Refuses, without mapping anything: a region not built by
    /// [`Self::reserve`]; a zero `len`; an `offset`, `file_offset`, or `len`
    /// that is not a multiple of the host page size; a range outside the
    /// region; a non-regular file; a `hugetlbfs` file (whose huge-page
    /// alignment could make `mremap` fail after unmapping); a file shorter
    /// than `file_offset + len`; or a file the kernel will not map for reading.
    ///
    /// While a [`MissingWatch`] is active on this region, `map_piece` maps only
    /// the sub-ranges that are still declared missing and leaves already-present
    /// pages untouched (ignoring them and returning `Ok(())`), then wakes any
    /// threads blocked in `handle_userfault` on the mapped sub-ranges via
    /// `UFFDIO_WAKE`. This makes `map_piece` idempotent with respect to
    /// concurrent faults and concurrent [`Self::fill`] calls so a second
    /// supply cannot discard guest writes. When no [`MissingWatch`] is active,
    /// the whole range is replaced with the private file mapping. A watch that
    /// has ended (stopped, or its watcher failed) but is still attached refuses
    /// with [`PlatformError::InvalidArgument`]: its unsupplied pages are
    /// inaccessible for good.
    ///
    /// This function is safe for callers without `unsafe`, including from a
    /// [`MissingWatch`] callback or any other thread concurrently with
    /// accessors, running vCPUs, [`Self::fill`], and other `map_piece` calls
    /// on overlapping ranges:
    ///
    /// - All [`GuestRam`] accessors form only atomic references
    ///   (`AtomicU8`/`AtomicU16`/`AtomicU32`/`AtomicU64`) inside `[base, base + len)`.
    /// - Under a [`MissingWatch`], an internal mutex serialises `map_piece` and
    ///   [`Self::fill`] against each other so only still-missing pages are
    ///   supplied, and the kernel serialises `mremap` under `mmap_write_lock`
    ///   against page faults (`mmap_read_lock`) and invalidates KVM mappings
    ///   via `mmu_notifier`. Because `handle_userfault` enqueues waiters before
    ///   releasing `mmap_read_lock`, calling `UFFDIO_WAKE` after `mremap`
    ///   releases every thread that faulted before the move without a
    ///   lost-wakeup window.
    /// - If another process or descriptor writes to `file` while mapped, pages
    ///   not yet copied-on-write here may expose updated bytes across atomic
    ///   accesses, which is not undefined behaviour under this type's
    ///   concurrent-access model.
    /// - If `file` is truncated below `file_offset + len` while mapped, a host
    ///   access to an uncopied page past EOF delivers `SIGBUS` (ending the
    ///   process) and a KVM guest access fails with `EFAULT`, neither of which
    ///   is undefined behaviour.
    /// - Each file range is first mapped at an address the kernel chooses, so
    ///   every refusal of the file leaves the region untouched, and is then
    ///   moved over the range with `mremap`. A failed move may have unmapped the
    ///   range already, where another thread's mapping could land; the process
    ///   aborts then, which only memory exhaustion or the process's limit on
    ///   mappings (`vm.max_map_count`) can cause.
    ///
    /// For the guest to observe a stable image, the caller must ensure `file`
    /// is neither modified nor truncated while this region or any KVM VM
    /// referencing it remains alive.
    pub fn map_piece(
        &self,
        offset: u64,
        file: BorrowedFd<'_>,
        file_offset: u64,
        len: u64,
    ) -> Result<(), PlatformError> {
        if !self.mapping.reserved {
            return Err(PlatformError::InvalidArgument);
        }
        let page_size = crate::sys::host_page_size() as u64;
        if len == 0
            || !offset.is_multiple_of(page_size)
            || !file_offset.is_multiple_of(page_size)
            || !len.is_multiple_of(page_size)
        {
            return Err(PlatformError::InvalidArgument);
        }
        let end = offset
            .checked_add(len)
            .ok_or(PlatformError::InvalidArgument)?;
        if end > self.len() {
            return Err(PlatformError::InvalidArgument);
        }
        let off_usize = usize::try_from(offset).map_err(|_| PlatformError::InvalidArgument)?;
        let len_usize = usize::try_from(len).map_err(|_| PlatformError::InvalidArgument)?;
        let file_off = i64::try_from(file_offset).map_err(|_| PlatformError::InvalidArgument)?;
        let file_end = file_offset
            .checked_add(len)
            .ok_or(PlatformError::InvalidArgument)?;
        i64::try_from(file_end).map_err(|_| PlatformError::InvalidArgument)?;

        let os_error = |e: std::io::Error| {
            e.raw_os_error()
                .map_or(PlatformError::InvalidArgument, errno_to_platform_error)
        };
        let meta = std::fs::File::from(file.try_clone_to_owned().map_err(os_error)?)
            .metadata()
            .map_err(os_error)?;
        if !meta.is_file() || meta.len() < file_end {
            return Err(PlatformError::InvalidArgument);
        }
        if crate::sys::fstatfs_type(file.as_raw_fd()).map_err(errno_to_platform_error)?
            == crate::sys::HUGETLBFS_MAGIC
        {
            return Err(PlatformError::InvalidArgument);
        }

        let watch_guard = self
            .mapping
            .watch
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(watch) = watch_guard.as_ref().and_then(Weak::upgrade) {
            // Noted under `watch` and before the call, so that no later watch can start between
            // the two; a call that then fails leaves the range noted.
            self.mapping.note_piece(off_usize, off_usize + len_usize);
            drop(watch_guard);
            return watch.map_piece_missing(
                self.mapping.base as usize,
                off_usize,
                file.as_raw_fd(),
                file_offset,
                len_usize,
            );
        }

        // SAFETY: a new mapping at an address the kernel chooses disturbs no existing one;
        // `file` is open for this call and the range is page-aligned and within the file.
        let staged = unsafe {
            mmap(
                core::ptr::null_mut(),
                len_usize,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE,
                file.as_raw_fd(),
                file_off,
            )
        };
        if staged == MAP_FAILED {
            return Err(errno_to_platform_error(last_errno()));
        }
        let addr = self.mapping.base as usize + off_usize;
        // SAFETY: `staged` is the `len_usize`-byte mapping made above and nothing else refers
        // to it. `reserved` is set and `off_usize + len_usize <= self.mapping.len`, so the
        // page-aligned destination lies within the reservation this region owns, and the
        // accessors form only atomic references into it.
        let moved = unsafe { crate::sys::mremap_fixed(staged as usize, len_usize, addr) };
        if moved != Ok(addr) {
            // The kernel unmaps the destination before the move can fail, and another thread's
            // `mmap` may then take the hole, so the region no longer owns its whole range.
            std::process::abort();
        }
        self.mapping.note_piece(off_usize, off_usize + len_usize);
        Ok(())
    }

    /// Declares page-aligned `(offset, len)` ranges of a reserved region
    /// missing and starts a `userfaultfd` watcher thread that invokes
    /// `on_fault(offset, len)` for each access to a missing page.
    ///
    /// Refuses a non-reserved region, a region that already has an active
    /// [`MissingWatch`], empty or unaligned or overlapping or out-of-bounds
    /// ranges (`InvalidArgument`), or a host where kernel-mode `userfaultfd`
    /// is unavailable (`Unsupported`). Ranges should not have been touched
    /// prior to watching, and the watch is started before anything else can
    /// touch them: an accessor that passed its check just before the watch
    /// began faults like any other touch. A range any part of which [`Self::map_piece`] has
    /// mapped a file over, whatever filesystem the file is on, is refused
    /// with `InvalidArgument` and the region stays unwatched. (The host
    /// itself refuses to watch a mapping of a disk file but accepts one of a
    /// tmpfs file or a memfd, whose pages would never fault and would be
    /// taken away when the watch ends.) So is a range an earlier watch on
    /// this region was asked to supply by `map_piece`.
    ///
    /// `on_fault` runs on the watcher's own thread, never on the faulting
    /// thread. The faulting access stays blocked until the page is supplied
    /// via [`Self::fill`] or [`Self::map_piece`]. If `on_fault` returns
    /// `Err(e)` (or `Ok(())` without supplying the faulting page), the page is
    /// marked `PROT_NONE`, waiters are woken (so KVM vCPUs exit `KVM_RUN` with
    /// `EFAULT` and this type's accessors return `Backend(EFAULT)`, without ever
    /// observing zero bytes), and the error is recorded on
    /// [`MissingWatch::error`]. An accessor does not fault on such a page: on a
    /// page a watch may still hold missing it first asks the host for it
    /// (`MADV_POPULATE_READ`, Linux 5.14), which waits for the resolver and
    /// comes back with an error where a touch would be killed by `SIGSEGV`.
    /// The host running out of memory there is `OutOfMemory`, not a refusal.
    /// A host older than Linux 5.14 is not supported: it does not know the
    /// call, so an accessor fails on a page that is only missing.
    pub fn watch_missing<F>(
        &self,
        ranges: &[(u64, u64)],
        on_fault: F,
    ) -> Result<MissingWatch, PlatformError>
    where
        F: FnMut(u64, u64) -> Result<(), PlatformError> + Send + 'static,
    {
        start_watch(Arc::clone(&self.mapping), ranges, on_fault)
    }

    /// Copies `bytes` into `[offset, offset + bytes.len())` of a reserved
    /// region for any pages still declared missing (via `UFFDIO_COPY`),
    /// releasing any guest vCPU or monitor thread blocked on them.
    ///
    /// Refuses a non-reserved region, an unaligned `offset`, a `bytes.len()`
    /// that is not a multiple of the host page size, a range outside the
    /// region, and a region with no active [`MissingWatch`] (none was started,
    /// or it has stopped): without one nothing is missing, and bytes copied
    /// in would overwrite the guest's. A zero-length slice at a valid
    /// page-aligned offset is a no-op.
    ///
    /// Idempotent: pages that are already present (previously filled, mapped
    /// via [`Self::map_piece`], or never declared missing) are left untouched
    /// and the call succeeds, so duplicate or overlapping resolutions cannot
    /// clobber guest writes. If it fails part way, the pages already copied
    /// stay in place and count as present. Does not mark pages in the
    /// monitor-written dirty bitmap.
    ///
    /// Safe to call from the [`MissingWatch`] callback or any other thread
    /// concurrently with accessors, running vCPUs, [`Self::map_piece`], and
    /// other `fill` calls on overlapping ranges: `bytes` cannot alias guest
    /// memory (no non-atomic reference into `GuestRam` is ever handed out),
    /// an internal mutex serialises `fill` against `map_piece` on the missing
    /// bitmap, and the kernel installs each page atomically into an empty PTE
    /// under the page-table lock without mutating already-present pages.
    pub fn fill(&self, offset: u64, bytes: &[u8]) -> Result<(), PlatformError> {
        if !self.mapping.reserved {
            return Err(PlatformError::InvalidArgument);
        }
        let page_size = crate::sys::host_page_size() as u64;
        let len = u64::try_from(bytes.len()).map_err(|_| PlatformError::InvalidArgument)?;
        if !offset.is_multiple_of(page_size) || !len.is_multiple_of(page_size) {
            return Err(PlatformError::InvalidArgument);
        }
        let end = offset
            .checked_add(len)
            .ok_or(PlatformError::InvalidArgument)?;
        if end > self.len() {
            return Err(PlatformError::InvalidArgument);
        }
        if bytes.is_empty() {
            return Ok(());
        }
        let off_usize = usize::try_from(offset).map_err(|_| PlatformError::InvalidArgument)?;
        let Some(watch) = self.mapping.active_watch() else {
            return Err(PlatformError::InvalidArgument);
        };
        watch.fill_range(self.mapping.base as usize, off_usize, bytes)
    }

    /// Populates host page-table entries for `[offset, offset + len)` for read
    /// access via `madvise(MADV_POPULATE_READ)` without triggering
    /// copy-on-write on private file mappings.
    ///
    /// Refuses an `offset` or `len` that is not a multiple of the host page
    /// size or a range outside the region. A zero `len` at a valid page-aligned
    /// offset is a no-op.
    pub fn populate_read(&self, offset: u64, len: u64) -> Result<(), PlatformError> {
        let page_size = crate::sys::host_page_size() as u64;
        if !offset.is_multiple_of(page_size) || !len.is_multiple_of(page_size) {
            return Err(PlatformError::InvalidArgument);
        }
        let end = offset
            .checked_add(len)
            .ok_or(PlatformError::InvalidArgument)?;
        if end > self.len() {
            return Err(PlatformError::InvalidArgument);
        }
        if len == 0 {
            return Ok(());
        }
        let off_usize = usize::try_from(offset).map_err(|_| PlatformError::InvalidArgument)?;
        let len_usize = usize::try_from(len).map_err(|_| PlatformError::InvalidArgument)?;
        let addr = (self.mapping.base as usize)
            .checked_add(off_usize)
            .ok_or(PlatformError::InvalidArgument)?;
        // SAFETY: `[addr, addr + len_usize)` lies wholly within `self.mapping`,
        // which stays mapped for `&self`'s lifetime, and `MADV_POPULATE_READ`
        // populates host PTEs for reading without mutating memory.
        unsafe { crate::sys::madvise(addr, len_usize, MADV_POPULATE_READ) }
            .map_err(errno_to_platform_error)
    }

    /// Page-aligned `(offset, len)` runs of the region, ascending and merged, whose pages
    /// belong to this process alone: pages written through the mapping by anyone (the guest,
    /// a device, the monitor) since a file piece was mapped there, and pages [`Self::fill`]
    /// copied in. A page still shared with the file its piece maps, or never touched, is in
    /// no run. Where no file piece is mapped, a page that was only read counts too; it holds
    /// zeroes.
    ///
    /// Read from `/proc/self/pagemap`. The answer is exact only if nothing writes the region
    /// meanwhile.
    pub fn private_runs(&self) -> Result<Vec<(u64, u64)>, PlatformError> {
        use std::os::unix::fs::FileExt as _;

        // Documentation/admin-guide/mm/pagemap.rst: present, swapped, file-page or shared.
        const PRESENT: u64 = 1 << 63;
        const SWAPPED: u64 = 1 << 62;
        const FILE_OR_SHARED: u64 = 1 << 61;
        const ENTRIES_PER_READ: usize = 8192;

        let io = |e: std::io::Error| errno_to_platform_error(e.raw_os_error().unwrap_or(5));
        let page = crate::sys::host_page_size();
        let pagemap = std::fs::File::open("/proc/self/pagemap").map_err(io)?;
        let first = self.mapping.base as usize / page;
        let pages = self.mapping.len / page;
        let mut runs: Vec<(u64, u64)> = Vec::new();
        let mut buf = vec![0u8; 8 * pages.min(ENTRIES_PER_READ)];
        let mut at = 0usize;
        while at < pages {
            let take = (pages - at).min(ENTRIES_PER_READ);
            let Some(raw) = buf.get_mut(..8 * take) else {
                return Err(PlatformError::InvalidArgument);
            };
            pagemap
                .read_exact_at(raw, ((first + at) * 8) as u64)
                .map_err(io)?;
            for (i, entry) in raw.as_chunks::<8>().0.iter().enumerate() {
                let entry = u64::from_ne_bytes(*entry);
                if entry & (PRESENT | SWAPPED) == 0 || entry & FILE_OR_SHARED != 0 {
                    continue;
                }
                let offset = ((at + i) * page) as u64;
                match runs.last_mut() {
                    Some((start, len)) if *start + *len == offset => *len += page as u64,
                    _ => runs.push((offset, page as u64)),
                }
            }
            at += take;
        }
        Ok(runs)
    }

    /// Returns the mapped length in bytes.
    #[inline]
    pub fn len(&self) -> u64 {
        self.mapping.len as u64
    }

    /// Returns `true` if the mapped region has zero length.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.mapping.len == 0
    }

    #[inline]
    fn checked_range(&self, offset: u64, len: usize) -> Result<usize, PlatformError> {
        let len_u64 = u64::try_from(len).map_err(|_| PlatformError::InvalidArgument)?;
        let end = offset
            .checked_add(len_u64)
            .ok_or(PlatformError::InvalidArgument)?;
        if end > self.len() {
            return Err(PlatformError::InvalidArgument);
        }
        let off = usize::try_from(offset).map_err(|_| PlatformError::InvalidArgument)?;
        self.ready(off, len)?;
        Ok(off)
    }

    /// What every accessor does before it touches `off..off + len`, which lies inside the
    /// mapping. Only a reserved region can be watched; one that never was costs one load here.
    #[inline]
    fn ready(&self, off: usize, len: usize) -> Result<(), PlatformError> {
        if self.mapping.reserved
            && len != 0
            && let Some(gate) = self.mapping.gate.get()
            && gate.may_be_closed(off >> gate.page_shift, (off + len - 1) >> gate.page_shift)
        {
            return self.ready_gated(gate, off, len);
        }
        Ok(())
    }

    // Out of line: inlined, the whole check costs every accessor registers and a stack frame,
    // on regions with no gate too (`benches/guest_ram_copy.rs` shows it on a 64-byte copy).
    #[cold]
    #[inline(never)]
    fn ready_gated(&self, gate: &Gate, off: usize, len: usize) -> Result<(), PlatformError> {
        let shift = gate.page_shift;
        let (first, last) = (off >> shift, (off + len - 1) >> shift);
        if !gate.closed(first, last) {
            return Ok(());
        }
        self.ask(first << shift, (last - first + 1) << shift)
    }

    // Has the host bring the pages in. Unlike a touch, the call comes back when it cannot: it
    // waits for a watch's resolver as a fault would, and fails where the fault would be fatal.
    #[cold]
    fn ask(&self, off: usize, len: usize) -> Result<(), PlatformError> {
        // SAFETY: `off..off + len` is whole pages inside `self.mapping`, which stays mapped for
        // `&self`'s lifetime, and `MADV_POPULATE_READ` populates page-table entries for reading
        // without changing memory.
        unsafe { crate::sys::madvise(self.mapping.base as usize + off, len, MADV_POPULATE_READ) }
            .map_err(|errno| match errno {
                EINVAL | EFAULT => PlatformError::Backend(EFAULT),
                other => errno_to_platform_error(other),
            })
    }

    /// # Safety
    ///
    /// `off + out.len() <= self.mapping.len`.
    #[inline]
    unsafe fn load_bytes(&self, off: usize, out: &mut [u8]) {
        // SAFETY: `self.mapping.base` points to a readable mapping of
        // `self.mapping.len` bytes kept mapped for the lifetime of
        // `self.mapping`, and the caller keeps `off + out.len()` within it.
        // `AtomicU8` has size and alignment 1, so each byte pointer is in
        // bounds and aligned. See `GuestRam` for concurrent access.
        unsafe {
            let src = self.mapping.base.add(off);
            for (i, dst) in out.iter_mut().enumerate() {
                *dst = AtomicU8::from_ptr(src.add(i)).load(Ordering::Relaxed);
            }
        }
    }

    /// # Safety
    ///
    /// `off + data.len() <= self.mapping.len`.
    #[inline]
    unsafe fn store_bytes(&self, off: usize, data: &[u8]) {
        // SAFETY: `self.mapping.base` points to a writable mapping
        // of `self.mapping.len` bytes kept mapped for the lifetime of
        // `self.mapping`, and the caller keeps `off + data.len()` within it.
        // `AtomicU8` has size and alignment 1, so each byte pointer is in
        // bounds and aligned. See `GuestRam` for concurrent access.
        unsafe {
            let dst = self.mapping.base.add(off);
            for (i, &byte) in data.iter().enumerate() {
                AtomicU8::from_ptr(dst.add(i)).store(byte, Ordering::Relaxed);
            }
        }
    }

    /// # Safety
    ///
    /// `off + 8 * out.len() <= self.mapping.len`, and `off` is a multiple of 8
    /// unless `out` is empty.
    #[inline]
    unsafe fn load_words(&self, off: usize, out: &mut [[u8; 8]]) {
        // SAFETY: `self.mapping.base` is page-aligned (from `mmap`) and kept
        // mapped for the lifetime of `self.mapping`. The caller keeps every
        // word within `self.mapping.len`, and where a word is loaded `off` is
        // a multiple of 8, so `base.add(off).cast::<u64>().add(i)` is in
        // bounds and 8-byte aligned, matching `AtomicU64`. See `GuestRam` for
        // concurrent access.
        unsafe {
            let src = self.mapping.base.add(off).cast::<u64>();
            for (i, dst) in out.iter_mut().enumerate() {
                *dst = AtomicU64::from_ptr(src.add(i))
                    .load(Ordering::Relaxed)
                    .to_ne_bytes();
            }
        }
    }

    /// # Safety
    ///
    /// `off + 8 * data.len() <= self.mapping.len`, and `off` is a multiple of 8
    /// unless `data` is empty.
    #[inline]
    unsafe fn store_words(&self, off: usize, data: &[[u8; 8]]) {
        // SAFETY: `self.mapping.base` is a writable page-aligned mapping
        // kept mapped for the lifetime of `self.mapping`. The caller
        // keeps every word within `self.mapping.len`, and where a word is
        // stored `off` is a multiple of 8, so
        // `base.add(off).cast::<u64>().add(i)` is in bounds and 8-byte
        // aligned, matching `AtomicU64`. See `GuestRam` for concurrent access.
        unsafe {
            let dst = self.mapping.base.add(off).cast::<u64>();
            for (i, &word) in data.iter().enumerate() {
                AtomicU64::from_ptr(dst.add(i)).store(u64::from_ne_bytes(word), Ordering::Relaxed);
            }
        }
    }

    /// Copies `out.len()` bytes starting at `offset` out of guest RAM.
    pub fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), PlatformError> {
        let off = self.checked_range(offset, out.len())?;
        let head = (off.wrapping_neg() & 7).min(out.len());
        let (head_bytes, rest) = out.split_at_mut(head);
        let (words, tail_bytes) = rest.as_chunks_mut::<8>();
        let tail_off = off + head + 8 * words.len();
        // SAFETY: the three pieces are consecutive and together cover
        // `off..off + out.len()`, which `checked_range` found inside the
        // mapping. If `words` is not empty, `head` was not cut short by
        // `min`, so `off + head` is a multiple of 8.
        unsafe {
            self.load_bytes(off, head_bytes);
            self.load_words(off + head, words);
            self.load_bytes(tail_off, tail_bytes);
        }
        Ok(())
    }

    /// Copies `data` into guest RAM starting at `offset`.
    pub fn write(&self, offset: u64, data: &[u8]) -> Result<(), PlatformError> {
        let off = self.checked_range(offset, data.len())?;
        let head = (off.wrapping_neg() & 7).min(data.len());
        let (head_bytes, rest) = data.split_at(head);
        let (words, tail_bytes) = rest.as_chunks::<8>();
        let tail_off = off + head + 8 * words.len();
        // SAFETY: the three pieces are consecutive and together cover
        // `off..off + data.len()`, which `checked_range` found inside the
        // mapping. If `words` is not empty, `head` was not cut short by
        // `min`, so `off + head` is a multiple of 8.
        unsafe {
            self.store_bytes(off, head_bytes);
            self.store_words(off + head, words);
            self.store_bytes(tail_off, tail_bytes);
        }
        self.mark_written(off, data.len());
        Ok(())
    }

    /// The byte-at-a-time copy `read` replaced, kept as the benchmark's baseline.
    #[doc(hidden)]
    pub fn read_bytewise(&self, offset: u64, out: &mut [u8]) -> Result<(), PlatformError> {
        let off = self.checked_range(offset, out.len())?;
        // SAFETY: `checked_range` found `off..off + out.len()` inside the mapping.
        unsafe { self.load_bytes(off, out) };
        Ok(())
    }

    /// The byte-at-a-time copy `write` replaced, kept as the benchmark's baseline.
    #[doc(hidden)]
    pub fn write_bytewise(&self, offset: u64, data: &[u8]) -> Result<(), PlatformError> {
        let off = self.checked_range(offset, data.len())?;
        // SAFETY: `checked_range` found `off..off + data.len()` inside the mapping.
        unsafe { self.store_bytes(off, data) };
        self.mark_written(off, data.len());
        Ok(())
    }

    // Unconditional SeqCst fetch_or (no pre-check, no tracking flag): testing a flag after storing
    // data races with clearing it before reading data (store buffering) and can lose the mark.
    fn mark_written(&self, offset: usize, len: usize) {
        if len == 0 {
            return;
        }
        let page_size = crate::sys::host_page_size();
        let first_page = offset / page_size;
        let last_page = (offset + len - 1) / page_size;
        let first_word = first_page / 64;
        let last_word = last_page / 64;
        for word_idx in first_word..=last_word {
            let lo = if word_idx == first_word {
                first_page % 64
            } else {
                0
            };
            let hi = if word_idx == last_word {
                last_page % 64
            } else {
                63
            };
            let count = hi - lo + 1;
            let mask = if count == 64 {
                u64::MAX
            } else {
                ((1u64 << count) - 1) << lo
            };
            self.mapping.written[word_idx].fetch_or(mask, Ordering::SeqCst);
        }
    }

    #[inline]
    fn checked_aligned_offset(&self, offset: u64, width: u64) -> Result<usize, PlatformError> {
        if !offset.is_multiple_of(width) {
            return Err(PlatformError::InvalidArgument);
        }
        let end = offset
            .checked_add(width)
            .ok_or(PlatformError::InvalidArgument)?;
        if end > self.len() {
            return Err(PlatformError::InvalidArgument);
        }
        let off = usize::try_from(offset).map_err(|_| PlatformError::InvalidArgument)?;
        self.ready(off, width as usize)?;
        Ok(off)
    }

    /// Atomically loads a little-endian `u16` from `offset`.
    ///
    /// Fails with [`PlatformError::InvalidArgument`] if `offset` is not 2-byte
    /// aligned, lies outside the mapped region, or `order` is invalid for a load.
    pub fn load_u16(&self, offset: u64, order: Ordering) -> Result<u16, PlatformError> {
        check_load_ordering(order)?;
        let off = self.checked_aligned_offset(offset, 2)?;
        // SAFETY: `self.mapping.base` is page-aligned (from `mmap`) and kept
        // mapped for the lifetime of `self.mapping`. `off` is a multiple of 2
        // and `off + 2 <= self.mapping.len`, so `base.add(off).cast::<u16>()`
        // is in bounds and 2-byte aligned, matching `AtomicU16`. `order` was
        // validated for loads. See `GuestRam` for concurrent access.
        let raw =
            unsafe { AtomicU16::from_ptr(self.mapping.base.add(off).cast::<u16>()).load(order) };
        Ok(u16::from_le(raw))
    }

    /// Atomically stores a little-endian `u16` at `offset`.
    ///
    /// Fails with [`PlatformError::InvalidArgument`] if `offset` is not 2-byte
    /// aligned, lies outside the mapped region, or `order` is invalid for a store.
    pub fn store_u16(&self, offset: u64, value: u16, order: Ordering) -> Result<(), PlatformError> {
        check_store_ordering(order)?;
        let off = self.checked_aligned_offset(offset, 2)?;
        // SAFETY: `self.mapping.base` is a writable page-aligned
        // mapping kept mapped for the lifetime of `self.mapping`. `off` is a
        // multiple of 2 and `off + 2 <= self.mapping.len`, so
        // `base.add(off).cast::<u16>()` is in bounds and 2-byte aligned,
        // matching `AtomicU16`. `order` was validated for stores. See
        // `GuestRam` for concurrent access.
        unsafe {
            AtomicU16::from_ptr(self.mapping.base.add(off).cast::<u16>())
                .store(value.to_le(), order);
        }
        self.mark_written(off, 2);
        Ok(())
    }

    /// Atomically loads a little-endian `u32` from `offset`.
    ///
    /// Fails with [`PlatformError::InvalidArgument`] if `offset` is not 4-byte
    /// aligned, lies outside the mapped region, or `order` is invalid for a load.
    pub fn load_u32(&self, offset: u64, order: Ordering) -> Result<u32, PlatformError> {
        check_load_ordering(order)?;
        let off = self.checked_aligned_offset(offset, 4)?;
        // SAFETY: `self.mapping.base` is page-aligned (from `mmap`) and kept
        // mapped for the lifetime of `self.mapping`. `off` is a multiple of 4
        // and `off + 4 <= self.mapping.len`, so `base.add(off).cast::<u32>()`
        // is in bounds and 4-byte aligned, matching `AtomicU32`. `order` was
        // validated for loads. See `GuestRam` for concurrent access.
        let raw =
            unsafe { AtomicU32::from_ptr(self.mapping.base.add(off).cast::<u32>()).load(order) };
        Ok(u32::from_le(raw))
    }

    /// Atomically stores a little-endian `u32` at `offset`.
    ///
    /// Fails with [`PlatformError::InvalidArgument`] if `offset` is not 4-byte
    /// aligned, lies outside the mapped region, or `order` is invalid for a store.
    pub fn store_u32(&self, offset: u64, value: u32, order: Ordering) -> Result<(), PlatformError> {
        check_store_ordering(order)?;
        let off = self.checked_aligned_offset(offset, 4)?;
        // SAFETY: `self.mapping.base` is a writable page-aligned
        // mapping kept mapped for the lifetime of `self.mapping`. `off` is a
        // multiple of 4 and `off + 4 <= self.mapping.len`, so
        // `base.add(off).cast::<u32>()` is in bounds and 4-byte aligned,
        // matching `AtomicU32`. `order` was validated for stores. See
        // `GuestRam` for concurrent access.
        unsafe {
            AtomicU32::from_ptr(self.mapping.base.add(off).cast::<u32>())
                .store(value.to_le(), order);
        }
        self.mark_written(off, 4);
        Ok(())
    }

    /// Atomically loads a little-endian `u64` from `offset`.
    ///
    /// Fails with [`PlatformError::InvalidArgument`] if `offset` is not 8-byte
    /// aligned, lies outside the mapped region, or `order` is invalid for a load.
    pub fn load_u64(&self, offset: u64, order: Ordering) -> Result<u64, PlatformError> {
        check_load_ordering(order)?;
        let off = self.checked_aligned_offset(offset, 8)?;
        // SAFETY: `self.mapping.base` is page-aligned (from `mmap`) and kept
        // mapped for the lifetime of `self.mapping`. `off` is a multiple of 8
        // and `off + 8 <= self.mapping.len`, so `base.add(off).cast::<u64>()`
        // is in bounds and 8-byte aligned, matching `AtomicU64`. `order` was
        // validated for loads. See `GuestRam` for concurrent access.
        let raw =
            unsafe { AtomicU64::from_ptr(self.mapping.base.add(off).cast::<u64>()).load(order) };
        Ok(u64::from_le(raw))
    }

    /// Atomically stores a little-endian `u64` at `offset`.
    ///
    /// Fails with [`PlatformError::InvalidArgument`] if `offset` is not 8-byte
    /// aligned, lies outside the mapped region, or `order` is invalid for a store.
    pub fn store_u64(&self, offset: u64, value: u64, order: Ordering) -> Result<(), PlatformError> {
        check_store_ordering(order)?;
        let off = self.checked_aligned_offset(offset, 8)?;
        // SAFETY: `self.mapping.base` is a writable page-aligned
        // mapping kept mapped for the lifetime of `self.mapping`. `off` is a
        // multiple of 8 and `off + 8 <= self.mapping.len`, so
        // `base.add(off).cast::<u64>()` is in bounds and 8-byte aligned,
        // matching `AtomicU64`. `order` was validated for stores. See
        // `GuestRam` for concurrent access.
        unsafe {
            AtomicU64::from_ptr(self.mapping.base.add(off).cast::<u64>())
                .store(value.to_le(), order);
        }
        self.mark_written(off, 8);
        Ok(())
    }

    #[inline]
    pub(super) fn userspace_addr(&self) -> u64 {
        self.mapping.userspace_addr()
    }

    #[inline]
    pub(super) fn clone_mapping(&self) -> Arc<RamMapping> {
        Arc::clone(&self.mapping)
    }

    #[cfg(all(test, target_arch = "x86_64"))]
    pub(super) fn downgrade_mapping(&self) -> std::sync::Weak<RamMapping> {
        Arc::downgrade(&self.mapping)
    }
}

#[cfg(test)]
mod tests {
    use rvisor_kernel_core::Host;

    use crate::host::LinuxHost;

    use super::*;

    fn alloc_ram(pages: usize) -> (LinuxHost, rvisor_kernel_core::HostRegion, GuestRam) {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host
            .alloc_backing(pages * crate::sys::host_page_size())
            .expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
        (host, region, ram)
    }

    fn drain(ram: &GuestRam) -> Vec<u64> {
        let mut out = Vec::new();
        ram.mapping.take_written(|p| out.push(p));
        out
    }

    #[test]
    fn mark_written_first_and_last_page() {
        let ps = crate::sys::host_page_size();
        let (host, region, ram) = alloc_ram(10);

        ram.mark_written(0, 1);
        ram.mark_written(10 * ps - 1, 1);
        assert_eq!(drain(&ram), vec![0, 9]);
        assert!(drain(&ram).is_empty());

        let mut buf = vec![0u8; 2 * ps];
        ram.read(0, &mut buf).expect("read");
        assert!(drain(&ram).is_empty());

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn wide_atomic_round_trip_and_little_endian_layout() {
        let (host, region, ram) = alloc_ram(1);
        let len = ram.len();

        ram.store_u16(0, 0x1234, Ordering::Release)
            .expect("store_u16");
        assert_eq!(ram.load_u16(0, Ordering::Acquire), Ok(0x1234));
        let mut b2 = [0u8; 2];
        ram.read(0, &mut b2).expect("read u16 bytes");
        assert_eq!(b2, [0x34, 0x12]);

        ram.store_u32(8, 0x1234_5678, Ordering::Release)
            .expect("store_u32");
        assert_eq!(ram.load_u32(8, Ordering::Acquire), Ok(0x1234_5678));
        let mut b4 = [0u8; 4];
        ram.read(8, &mut b4).expect("read u32 bytes");
        assert_eq!(b4, [0x78, 0x56, 0x34, 0x12]);

        ram.store_u64(16, 0x0123_4567_89ab_cdef, Ordering::SeqCst)
            .expect("store_u64");
        assert_eq!(
            ram.load_u64(16, Ordering::SeqCst),
            Ok(0x0123_4567_89ab_cdef)
        );
        let mut b8 = [0u8; 8];
        ram.read(16, &mut b8).expect("read u64 bytes");
        assert_eq!(b8, [0xef, 0xcd, 0xab, 0x89, 0x67, 0x45, 0x23, 0x01]);

        ram.store_u16(len - 2, 0xabcd, Ordering::Relaxed)
            .expect("store_u16 at end");
        assert_eq!(ram.load_u16(len - 2, Ordering::Relaxed), Ok(0xabcd));

        ram.store_u32(len - 4, 0xdead_beef, Ordering::Relaxed)
            .expect("store_u32 at end");
        assert_eq!(ram.load_u32(len - 4, Ordering::Relaxed), Ok(0xdead_beef));

        ram.store_u64(len - 8, 0xcafe_babe_1122_3344, Ordering::Relaxed)
            .expect("store_u64 at end");
        assert_eq!(
            ram.load_u64(len - 8, Ordering::Relaxed),
            Ok(0xcafe_babe_1122_3344)
        );

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn mark_written_range_over_64_pages() {
        let ps = crate::sys::host_page_size();
        let (host, region, ram) = alloc_ram(135);

        ram.mark_written(3 * ps + 17, 130 * ps);
        let expected: Vec<u64> = (3..=133).collect();
        assert_eq!(drain(&ram), expected);
        assert!(drain(&ram).is_empty());

        ram.mark_written(0, 64 * ps);
        assert_eq!(drain(&ram), (0..64).collect::<Vec<u64>>());

        ram.mark_written(0, 65 * ps);
        assert_eq!(drain(&ram), (0..65).collect::<Vec<u64>>());

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn mark_written_zero_length() {
        let ps = crate::sys::host_page_size();
        let (host, region, ram) = alloc_ram(4);

        ram.mark_written(0, 0);
        ram.mark_written(ps, 0);
        ram.mark_written(4 * ps, 0);
        ram.write(0, &[]).expect("empty write");
        assert!(drain(&ram).is_empty());

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn mark_written_non_multiple_of_64_pages() {
        let ps = crate::sys::host_page_size();
        for pages in [1usize, 5, 63, 65, 130] {
            let (host, region, ram) = alloc_ram(pages);
            ram.mark_written(0, pages * ps);
            assert_eq!(drain(&ram), (0..pages as u64).collect::<Vec<u64>>());
            assert!(drain(&ram).is_empty());

            if pages >= 65 {
                ram.mark_written(63 * ps + ps - 1, 2);
                assert_eq!(drain(&ram), vec![63, 64]);
            }

            drop(ram);
            host.release_region(region.id).expect("release_region");
        }
    }

    #[test]
    fn wide_atomic_stores_mark_their_page_written() {
        let ps = crate::sys::host_page_size() as u64;
        let (host, region, ram) = alloc_ram(4);

        ram.store_u16(ps - 2, 1, Ordering::Relaxed).expect("u16");
        ram.store_u32(2 * ps, 1, Ordering::Release).expect("u32");
        ram.store_u64(4 * ps - 8, 1, Ordering::SeqCst).expect("u64");
        assert_eq!(drain(&ram), vec![0, 2, 3]);

        ram.load_u64(ps, Ordering::Relaxed).expect("load");
        assert_eq!(
            ram.store_u32(ps + 1, 1, Ordering::Relaxed),
            Err(PlatformError::InvalidArgument)
        );
        assert!(drain(&ram).is_empty());

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn wide_atomic_valid_and_invalid_orderings() {
        let (host, region, ram) = alloc_ram(1);

        for order in [Ordering::Relaxed, Ordering::Release, Ordering::SeqCst] {
            assert_eq!(ram.store_u16(0, 0x11, order), Ok(()));
            assert_eq!(ram.store_u32(4, 0x22, order), Ok(()));
            assert_eq!(ram.store_u64(8, 0x33, order), Ok(()));
        }
        for order in [Ordering::Relaxed, Ordering::Acquire, Ordering::SeqCst] {
            assert_eq!(ram.load_u16(0, order), Ok(0x11));
            assert_eq!(ram.load_u32(4, order), Ok(0x22));
            assert_eq!(ram.load_u64(8, order), Ok(0x33));
        }

        for bad_load in [Ordering::Release, Ordering::AcqRel] {
            assert_eq!(
                ram.load_u16(0, bad_load),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                ram.load_u32(4, bad_load),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                ram.load_u64(8, bad_load),
                Err(PlatformError::InvalidArgument)
            );
        }
        for bad_store in [Ordering::Acquire, Ordering::AcqRel] {
            assert_eq!(
                ram.store_u16(0, 1, bad_store),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                ram.store_u32(4, 1, bad_store),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                ram.store_u64(8, 1, bad_store),
                Err(PlatformError::InvalidArgument)
            );
        }

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn wide_atomic_rejects_unaligned_and_out_of_range_offsets() {
        let (host, region, ram) = alloc_ram(1);
        let len = ram.len();

        assert_eq!(
            ram.load_u16(1, Ordering::Relaxed),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            ram.store_u16(1, 0, Ordering::Relaxed),
            Err(PlatformError::InvalidArgument)
        );
        for off in [1u64, 2, 3] {
            assert_eq!(
                ram.load_u32(off, Ordering::Relaxed),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                ram.store_u32(off, 0, Ordering::Relaxed),
                Err(PlatformError::InvalidArgument)
            );
        }
        for off in 1u64..8 {
            assert_eq!(
                ram.load_u64(off, Ordering::Relaxed),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                ram.store_u64(off, 0, Ordering::Relaxed),
                Err(PlatformError::InvalidArgument)
            );
        }

        for off in [len, len - 1, u64::MAX - 1, u64::MAX] {
            assert_eq!(
                ram.load_u16(off, Ordering::Relaxed),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                ram.store_u16(off, 0, Ordering::Relaxed),
                Err(PlatformError::InvalidArgument)
            );
        }
        for off in [len, len - 2, u64::MAX - 3, u64::MAX] {
            assert_eq!(
                ram.load_u32(off, Ordering::Relaxed),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                ram.store_u32(off, 0, Ordering::Relaxed),
                Err(PlatformError::InvalidArgument)
            );
        }
        for off in [len, len - 4, u64::MAX - 7, u64::MAX] {
            assert_eq!(
                ram.load_u64(off, Ordering::Relaxed),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                ram.store_u64(off, 0, Ordering::Relaxed),
                Err(PlatformError::InvalidArgument)
            );
        }

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn read_write_small_offsets_and_lengths_preserve_sentinels() {
        let (host, region, ram) = alloc_ram(1);
        const WINDOW: usize = 128;
        let sentinel: Vec<u8> = (0..WINDOW)
            .map(|i| (i as u8).wrapping_mul(37).wrapping_add(0xa5))
            .collect();

        for offset in 0u64..=16 {
            let off = offset as usize;
            for len in 0usize..=40 {
                let payload: Vec<u8> = (0..len)
                    .map(|i| {
                        sentinel[off + i]
                            .wrapping_add(1)
                            .wrapping_add((i as u8).wrapping_mul(13) % 250)
                    })
                    .collect();

                ram.write_bytewise(0, &sentinel).expect("init sentinel");
                ram.write(offset, &payload).expect("write");

                let mut got = vec![0u8; len];
                ram.read(offset, &mut got).expect("read");
                assert_eq!(got, payload, "offset={offset} len={len}");

                let mut expected = sentinel.clone();
                expected[off..off + len].copy_from_slice(&payload);

                let mut window_bw = vec![0u8; WINDOW];
                ram.read_bytewise(0, &mut window_bw).expect("read_bytewise");
                assert_eq!(
                    window_bw, expected,
                    "bytewise check offset={offset} len={len}"
                );

                let mut window_word = vec![0u8; WINDOW];
                ram.read(0, &mut window_word).expect("read window");
                assert_eq!(
                    window_word, expected,
                    "word check offset={offset} len={len}"
                );

                // Cross-check word `read` against `write_bytewise`.
                ram.write_bytewise(0, &sentinel).expect("reset sentinel");
                ram.write_bytewise(offset, &payload)
                    .expect("write_bytewise");
                let mut got_from_bw = vec![0u8; len];
                ram.read(offset, &mut got_from_bw).expect("read from bw");
                assert_eq!(got_from_bw, payload, "from bw offset={offset} len={len}");
            }
        }

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn read_write_large_lengths_match_reference() {
        let ps = crate::sys::host_page_size();
        let lengths = [4095usize, 4096, 4097, 65543];
        let offsets = [0u64, 1, 3, 7, 8, 4095, 4096, 4099];
        let max_end = offsets.iter().copied().max().expect("max off") as usize
            + lengths.iter().copied().max().expect("max len");
        let pages = max_end.div_ceil(ps) + 1;
        let (host, region, ram) = alloc_ram(pages);
        let total = ram.len() as usize;

        let mut reference: Vec<u8> = (0..total)
            .map(|i| (i.wrapping_mul(29).wrapping_add(0x3c)) as u8)
            .collect();
        ram.write_bytewise(0, &reference).expect("init reference");

        let mut whole = vec![0u8; total];
        let mut whole_bw = vec![0u8; total];
        let mut seed = 1u8;
        for &offset in &offsets {
            let off = offset as usize;
            for &len in &lengths {
                seed = seed.wrapping_add(17);
                let payload: Vec<u8> = (0..len)
                    .map(|i| (i as u8).wrapping_mul(11).wrapping_add(seed))
                    .collect();

                reference[off..off + len].copy_from_slice(&payload);
                ram.write(offset, &payload).expect("write");

                let mut got = vec![0u8; len];
                ram.read(offset, &mut got).expect("read");
                assert_eq!(got, payload, "offset={offset} len={len}");

                ram.read(0, &mut whole).expect("read whole");
                assert_eq!(whole, reference, "whole word offset={offset} len={len}");

                ram.read_bytewise(0, &mut whole_bw)
                    .expect("read whole bytewise");
                assert_eq!(whole_bw, reference, "whole bw offset={offset} len={len}");
            }
        }

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn read_write_mapping_end_and_one_past_end() {
        let (host, region, ram) = alloc_ram(2);
        let len = ram.len();
        let total = len as usize;

        let sentinel: Vec<u8> = (0..total)
            .map(|i| (i.wrapping_mul(43).wrapping_add(0x55)) as u8)
            .collect();
        ram.write(0, &sentinel).expect("init sentinel");
        let _ = drain(&ram);

        for copy_len in [1usize, 2, 3, 7, 8, 9, 15, 16, 17, 31, 33] {
            let start = len - copy_len as u64;
            let payload: Vec<u8> = (0..copy_len)
                .map(|i| (i as u8).wrapping_mul(19).wrapping_add(copy_len as u8))
                .collect();

            ram.write(start, &payload).expect("write at exact end");
            let mut got = vec![0u8; copy_len];
            ram.read(start, &mut got).expect("read at exact end");
            assert_eq!(got, payload, "exact end copy_len={copy_len}");
            let _ = drain(&ram);

            let reject_payload = vec![0xffu8; copy_len];
            assert_eq!(
                ram.write(start + 1, &reject_payload),
                Err(PlatformError::InvalidArgument),
                "write past end copy_len={copy_len}"
            );
            assert!(drain(&ram).is_empty(), "failed write must not mark pages");

            let mut read_buf = vec![0xeeu8; copy_len];
            assert_eq!(
                ram.read(start + 1, &mut read_buf),
                Err(PlatformError::InvalidArgument),
                "read past end copy_len={copy_len}"
            );
            assert_eq!(read_buf, vec![0xeeu8; copy_len]);

            let mut check = vec![0u8; copy_len];
            ram.read(start, &mut check).expect("verify unchanged");
            assert_eq!(check, payload, "failed write altered mapping");
        }

        // Verify bytes before the largest tail write (33 bytes) remained sentinel.
        let mut prefix = vec![0u8; total - 33];
        ram.read(0, &mut prefix).expect("read prefix");
        assert_eq!(prefix, sentinel[..total - 33]);

        assert_eq!(ram.write(len, &[]), Ok(()));
        assert_eq!(ram.read(len, &mut []), Ok(()));
        assert!(drain(&ram).is_empty());
        assert_eq!(ram.write(len, &[1]), Err(PlatformError::InvalidArgument));
        assert_eq!(ram.read(len, &mut [0]), Err(PlatformError::InvalidArgument));
        assert_eq!(
            ram.write(u64::MAX, &[1]),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            ram.read(u64::MAX, &mut [0]),
            Err(PlatformError::InvalidArgument)
        );

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn write_straddling_page_boundary_marks_same_pages_as_bytewise() {
        let ps = crate::sys::host_page_size() as u64;
        let (host, region, ram) = alloc_ram(4);

        // One byte on page 0 and one byte on page 1.
        ram.write(ps - 1, &[0xaa, 0xbb]).expect("word write");
        let pages_word = drain(&ram);
        ram.write_bytewise(ps - 1, &[0xcc, 0xdd])
            .expect("bytewise write");
        let pages_bw = drain(&ram);
        assert_eq!(pages_word, vec![0, 1]);
        assert_eq!(pages_word, pages_bw);

        // One byte on page 0, all of page 1 (word loop), and one byte on page 2.
        let span = vec![0x5au8; ps as usize + 2];
        ram.write(ps - 1, &span).expect("multi-page word write");
        let pages_word = drain(&ram);
        ram.write_bytewise(ps - 1, &span)
            .expect("multi-page bytewise write");
        let pages_bw = drain(&ram);
        assert_eq!(pages_word, vec![0, 1, 2]);
        assert_eq!(pages_word, pages_bw);

        let mut buf = vec![0u8; ps as usize + 2];
        ram.read(ps - 1, &mut buf).expect("read straddling");
        assert!(drain(&ram).is_empty());

        drop(ram);
        host.release_region(region.id).expect("release_region");
    }

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rvisor-guest-ram-{tag}-{}-{id}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_pattern_file(
        dir: &TempDir,
        name: &str,
        pages: usize,
    ) -> (std::path::PathBuf, Vec<u8>) {
        let ps = crate::sys::host_page_size();
        let mut data = vec![0u8; pages * ps];
        for p in 0..pages {
            let fill = 0x30u8.wrapping_add(p as u8);
            data[p * ps..(p + 1) * ps].fill(fill);
            data[p * ps..p * ps + 8]
                .copy_from_slice(&(0x1122_3344_5566_7700u64 + p as u64).to_le_bytes());
        }
        let path = dir.path().join(name);
        std::fs::write(&path, &data).expect("write pattern file");
        (path, data)
    }

    #[test]
    fn a_write_to_reserved_memory_leaves_the_pages_around_it_missing() {
        const MIB: u64 = 1 << 20;
        let ps = crate::sys::host_page_size() as u64;
        let ram = Arc::new(GuestRam::reserve(4 * MIB).expect("reserve"));

        if std::path::Path::new("/sys/kernel/mm/transparent_hugepage/enabled").exists() {
            let base = ram.mapping.base as usize;
            let smaps = std::fs::read("/proc/self/smaps").expect("read smaps");
            let smaps = String::from_utf8_lossy(&smaps);
            let mut inside = false;
            let mut flags = None;
            for line in smaps.lines() {
                if let Some(rest) = line.strip_prefix("VmFlags:") {
                    if inside {
                        flags = Some(rest);
                        break;
                    }
                } else if let Some((start, end)) = line
                    .split_whitespace()
                    .next()
                    .and_then(|range| range.split_once('-'))
                    && let (Ok(start), Ok(end)) = (
                        usize::from_str_radix(start, 16),
                        usize::from_str_radix(end, 16),
                    )
                {
                    inside = (start..end).contains(&base);
                }
            }
            let flags = flags.expect("the reservation in smaps");
            assert!(
                flags.split_whitespace().any(|flag| flag == "nh"),
                "VmFlags:{flags}"
            );
        }

        ram.write(3 * MIB + ps + 100, b"placed").expect("write");
        assert_eq!(ram.private_runs(), Ok(vec![(3 * MIB + ps, ps)]));

        let calls = Arc::new(AtomicU64::new(0));
        let seen = Arc::clone(&calls);
        let supplier = Arc::clone(&ram);
        let Some(watch) = try_watch_missing(&ram, &[(2 * MIB, MIB)], move |offset, len| {
            seen.fetch_add(1, Ordering::AcqRel);
            supplier.fill(offset, &vec![7u8; len as usize])
        }) else {
            return;
        };
        let mut byte = [0u8; 1];
        ram.read(3 * MIB - ps, &mut byte).expect("read");
        assert_eq!((byte[0], calls.load(Ordering::Acquire)), (7, 1));
        watch.stop().expect("watch stop");
    }

    #[test]
    fn private_runs_are_the_pages_written_since_a_piece_was_mapped() {
        use std::os::fd::AsFd;

        let ps = crate::sys::host_page_size() as u64;
        let tmp = TempDir::new("private-runs");
        let (path, original) = write_pattern_file(&tmp, "img.bin", 4);
        let file = std::fs::File::open(&path).expect("open image");

        // File pages 0..4 at region pages 2..6; pages 0..2 and 6..8 have no piece.
        let ram = GuestRam::reserve(8 * ps).expect("reserve");
        ram.map_piece(2 * ps, file.as_fd(), 0, 4 * ps)
            .expect("map_piece");
        assert_eq!(ram.private_runs(), Ok(Vec::new()));

        // Reading a file piece shares the file's pages and makes none of them private.
        let mut all = vec![0u8; (4 * ps) as usize];
        ram.read(2 * ps, &mut all).expect("read the piece");
        assert_eq!(all, original);
        assert_eq!(ram.private_runs(), Ok(Vec::new()));

        ram.write(3 * ps + 9, b"w").expect("write page 3");
        assert_eq!(ram.private_runs(), Ok(vec![(3 * ps, ps)]));
        ram.store_u64(4 * ps, 7, Ordering::Release)
            .expect("write page 4");
        assert_eq!(ram.private_runs(), Ok(vec![(3 * ps, 2 * ps)]));
        ram.write(0, b"w").expect("write page 0");
        assert_eq!(ram.private_runs(), Ok(vec![(0, ps), (3 * ps, 2 * ps)]));

        // Outside a piece a page that was only read counts.
        let mut byte = [0xffu8; 1];
        ram.read(7 * ps, &mut byte).expect("read page 7");
        assert_eq!(byte, [0]);
        assert_eq!(
            ram.private_runs(),
            Ok(vec![(0, ps), (3 * ps, 2 * ps), (7 * ps, ps)])
        );

        // The file is untouched, and a second region over it has nothing private.
        assert_eq!(std::fs::read(&path).expect("read image"), original);
        let other = GuestRam::reserve(8 * ps).expect("reserve other");
        other
            .map_piece(2 * ps, file.as_fd(), 0, 4 * ps)
            .expect("map_piece other");
        other.read(2 * ps, &mut all).expect("read other");
        assert_eq!(other.private_runs(), Ok(Vec::new()));
    }

    #[test]
    fn reserve_map_piece_reads_isolates_siblings_and_leaves_uncovered_zero() {
        use std::os::fd::AsFd;

        let ps = crate::sys::host_page_size() as u64;
        let tmp = TempDir::new("map-piece-iso");
        let (path, original) = write_pattern_file(&tmp, "img.bin", 4);
        let file = std::fs::File::open(&path).expect("open image");

        let ram_a = GuestRam::reserve(6 * ps).expect("reserve a");
        let ram_b = GuestRam::reserve(6 * ps).expect("reserve b");

        // Map file pages 1..3 (2 pages) into region pages 2..4.
        ram_a
            .map_piece(2 * ps, file.as_fd(), ps, 2 * ps)
            .expect("map_piece a");
        ram_b
            .map_piece(2 * ps, file.as_fd(), ps, 2 * ps)
            .expect("map_piece b");

        // Uncovered prefix (pages 0..2) and suffix (pages 4..6) read as zero.
        let mut zeros = vec![0xffu8; (2 * ps) as usize];
        ram_a.read(0, &mut zeros).expect("read prefix");
        assert!(zeros.iter().all(|&b| b == 0));
        ram_a.read(4 * ps, &mut zeros).expect("read suffix");
        assert!(zeros.iter().all(|&b| b == 0));

        // Mapped piece reads back through byte and wide atomic accessors.
        let mut mapped = vec![0u8; (2 * ps) as usize];
        ram_a.read(2 * ps, &mut mapped).expect("read mapped a");
        assert_eq!(mapped.as_slice(), &original[ps as usize..(3 * ps) as usize]);
        assert_eq!(
            ram_a.load_u64(2 * ps, Ordering::Acquire),
            Ok(0x1122_3344_5566_7701)
        );
        assert_eq!(ram_a.load_u32(2 * ps, Ordering::Acquire), Ok(0x5566_7701));
        assert_eq!(ram_a.load_u16(2 * ps, Ordering::Acquire), Ok(0x7701));
        assert_eq!(
            ram_a.load_u64(3 * ps, Ordering::Acquire),
            Ok(0x1122_3344_5566_7702)
        );

        // Calling map_piece twice for the same range leaves the same contents.
        ram_a
            .map_piece(2 * ps, file.as_fd(), ps, 2 * ps)
            .expect("second map_piece a");
        let mut mapped_again = vec![0u8; (2 * ps) as usize];
        ram_a
            .read(2 * ps, &mut mapped_again)
            .expect("read mapped a again");
        assert_eq!(mapped_again, mapped);

        // Writes through A do not affect B or the backing file.
        ram_a.write(2 * ps + 16, b"from-ram-a").expect("write a");
        ram_a
            .store_u64(3 * ps, 0xdead_beef_cafe_0001, Ordering::Release)
            .expect("store_u64 a");

        let mut buf_a = [0u8; 10];
        ram_a.read(2 * ps + 16, &mut buf_a).expect("read back a");
        assert_eq!(&buf_a, b"from-ram-a");
        assert_eq!(
            ram_a.load_u64(3 * ps, Ordering::Acquire),
            Ok(0xdead_beef_cafe_0001)
        );

        // B still sees original bytes.
        let mut buf_b = [0u8; 10];
        ram_b.read(2 * ps + 16, &mut buf_b).expect("read b");
        assert_eq!(&buf_b, &[0x31u8; 10]);
        assert_eq!(
            ram_b.load_u64(3 * ps, Ordering::Acquire),
            Ok(0x1122_3344_5566_7702)
        );

        // Writes through B do not affect A or the backing file.
        ram_b.write(2 * ps + 16, b"from-ram-b").expect("write b");
        ram_b
            .store_u32(3 * ps, 0xaaaa_bbbb, Ordering::Release)
            .expect("store_u32 b");
        ram_b.read(2 * ps + 16, &mut buf_b).expect("read back b");
        assert_eq!(&buf_b, b"from-ram-b");
        assert_eq!(ram_b.load_u32(3 * ps, Ordering::Acquire), Ok(0xaaaa_bbbb));

        ram_a.read(2 * ps + 16, &mut buf_a).expect("re-read a");
        assert_eq!(&buf_a, b"from-ram-a");
        assert_eq!(
            ram_a.load_u64(3 * ps, Ordering::Acquire),
            Ok(0xdead_beef_cafe_0001)
        );

        // Backing file on disk is completely unchanged.
        assert_eq!(std::fs::read(&path).expect("read file"), original);
    }

    #[test]
    fn reserve_map_piece_written_bitmap_and_populate_read() {
        use std::os::fd::AsFd;

        let ps = crate::sys::host_page_size() as u64;
        let tmp = TempDir::new("map-piece-written");
        let (path, _) = write_pattern_file(&tmp, "img.bin", 4);
        let file = std::fs::File::open(&path).expect("open image");

        let ram = GuestRam::reserve(6 * ps).expect("reserve");
        ram.map_piece(ps, file.as_fd(), 0, 4 * ps)
            .expect("map_piece");
        assert!(
            drain(&ram).is_empty(),
            "map_piece must not mark pages written"
        );

        ram.populate_read(0, 6 * ps).expect("populate_read whole");
        ram.populate_read(ps, 0).expect("populate_read zero len");
        assert!(
            drain(&ram).is_empty(),
            "populate_read must not mark pages written"
        );

        let mut buf = [0u8; 16];
        ram.read(ps, &mut buf).expect("read mapped");
        assert!(drain(&ram).is_empty(), "read must not mark pages written");

        ram.write(ps + 4, b"hi").expect("write mapped page 1");
        ram.store_u64(4 * ps, 42, Ordering::Release)
            .expect("store_u64 mapped page 4");
        ram.write(5 * ps, b"z").expect("write uncovered page 5");
        assert_eq!(drain(&ram), vec![1, 4, 5]);
        assert!(drain(&ram).is_empty());

        // populate_read refusals.
        assert_eq!(
            ram.populate_read(1, ps),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(ram.populate_read(0, 1), Err(PlatformError::InvalidArgument));
        assert_eq!(
            ram.populate_read(6 * ps, ps),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            ram.populate_read(u64::MAX - ps + 1, ps),
            Err(PlatformError::InvalidArgument)
        );
    }

    #[test]
    fn reserve_and_map_piece_refusals_leave_mapping_untouched() {
        use std::os::fd::AsFd;

        let ps = crate::sys::host_page_size() as u64;
        assert_eq!(
            GuestRam::reserve(0).err(),
            Some(PlatformError::InvalidArgument)
        );
        assert_eq!(
            GuestRam::reserve(ps + 1).err(),
            Some(PlatformError::InvalidArgument)
        );

        let tmp = TempDir::new("map-piece-refusals");
        let (path, _) = write_pattern_file(&tmp, "img.bin", 2);
        let file = std::fs::File::open(&path).expect("open image");

        let ram = GuestRam::reserve(4 * ps).expect("reserve");
        let sentinel = [0x5au8; 16];
        ram.write(0, &sentinel).expect("write sentinel");

        // Unaligned offset, file_offset, len.
        assert_eq!(
            ram.map_piece(1, file.as_fd(), 0, ps),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            ram.map_piece(0, file.as_fd(), 1, ps),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            ram.map_piece(0, file.as_fd(), 0, ps + 1),
            Err(PlatformError::InvalidArgument)
        );
        // Zero length.
        assert_eq!(
            ram.map_piece(0, file.as_fd(), 0, 0),
            Err(PlatformError::InvalidArgument)
        );
        // Outside region (past end and overflow).
        assert_eq!(
            ram.map_piece(3 * ps, file.as_fd(), 0, 2 * ps),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            ram.map_piece(4 * ps, file.as_fd(), 0, ps),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            ram.map_piece(u64::MAX - ps + 1, file.as_fd(), 0, ps),
            Err(PlatformError::InvalidArgument)
        );
        // File shorter than file_offset + len (including overflow).
        assert_eq!(
            ram.map_piece(0, file.as_fd(), ps, 2 * ps),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            ram.map_piece(0, file.as_fd(), 2 * ps, ps),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            ram.map_piece(0, file.as_fd(), u64::MAX - ps + 1, ps),
            Err(PlatformError::InvalidArgument)
        );
        // Non-regular file (directory).
        let dir_fd = std::fs::File::open(tmp.path()).expect("open dir");
        assert_eq!(
            ram.map_piece(0, dir_fd.as_fd(), 0, ps),
            Err(PlatformError::InvalidArgument)
        );
        // A write-only file passes the checks and `mmap` itself refuses it (`EACCES`).
        let wo_path = tmp.path().join("writeonly.bin");
        std::fs::write(&wo_path, vec![0u8; (2 * ps) as usize]).expect("write wo file");
        let wo_file = std::fs::OpenOptions::new()
            .write(true)
            .open(&wo_path)
            .expect("open write-only");
        assert_eq!(
            ram.map_piece(0, wo_file.as_fd(), 0, ps),
            Err(PlatformError::Backend(13))
        );

        // None of the refused calls altered the reservation.
        let mut check = [0u8; 16];
        ram.read(0, &mut check).expect("read sentinel");
        assert_eq!(check, sentinel);

        // Non-reserved (memfd-backed) GuestRam refuses map_piece.
        let (host, region, shared_ram) = alloc_ram(4);
        shared_ram
            .write(0, &sentinel)
            .expect("write shared sentinel");
        assert_eq!(
            shared_ram.map_piece(0, file.as_fd(), 0, ps),
            Err(PlatformError::InvalidArgument)
        );
        shared_ram
            .read(0, &mut check)
            .expect("read shared sentinel");
        assert_eq!(check, sentinel);

        drop(shared_ram);
        host.release_region(region.id).expect("release_region");
    }

    fn try_watch_missing<F>(
        ram: &GuestRam,
        ranges: &[(u64, u64)],
        on_fault: F,
    ) -> Option<MissingWatch>
    where
        F: FnMut(u64, u64) -> Result<(), PlatformError> + Send + 'static,
    {
        match ram.watch_missing(ranges, on_fault) {
            Ok(w) => Some(w),
            Err(PlatformError::Unsupported) => {
                eprintln!("skipping userfaultfd test: kernel-mode userfaultfd unavailable");
                None
            }
            Err(e) => panic!("unexpected watch_missing error: {e:?}"),
        }
    }

    #[test]
    fn map_piece_refuses_hugetlbfs_file() {
        use std::os::fd::{AsFd, FromRawFd, OwnedFd};

        let raw = match crate::sys::memfd_create(
            b"rvisor-huge\0",
            crate::sys::MFD_CLOEXEC | crate::sys::MFD_HUGETLB,
        ) {
            Ok(fd) => fd,
            Err(err) => {
                eprintln!(
                    "skipping hugetlbfs test: memfd_create(MFD_HUGETLB) failed (errno {err})"
                );
                return;
            }
        };
        // SAFETY: `memfd_create` returned a fresh valid owned file descriptor.
        let huge_fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let huge_size = 2 * 1024 * 1024i64;
        if let Err(err) = crate::sys::ftruncate(huge_fd.as_raw_fd(), huge_size) {
            eprintln!("skipping hugetlbfs test: ftruncate(2 MiB) failed (errno {err})");
            return;
        }

        let ps = crate::sys::host_page_size() as u64;
        let ram = GuestRam::reserve(4 * ps).expect("reserve");
        let sentinel = [0x3cu8; 16];
        ram.write(0, &sentinel).expect("write sentinel");

        assert_eq!(
            ram.map_piece(0, huge_fd.as_fd(), 0, ps),
            Err(PlatformError::InvalidArgument)
        );
        let mut check = [0u8; 16];
        ram.read(0, &mut check).expect("read sentinel");
        assert_eq!(check, sentinel);
    }

    #[test]
    fn missing_watch_monitor_read_blocks_until_fill_and_runs_on_watch_thread() {
        use std::sync::mpsc;
        use std::time::Duration;

        let ps = crate::sys::host_page_size();
        let ps_u64 = ps as u64;
        let ram = Arc::new(GuestRam::reserve(4 * ps_u64).expect("reserve"));
        let expected = vec![0x5du8; 2 * ps];

        let (fault_tx, fault_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let ram_cb = Arc::clone(&ram);
        let expected_cb = expected.clone();
        let Some(watch) = try_watch_missing(&ram, &[(ps_u64, 2 * ps_u64)], move |off, len| {
            let cb_tid = crate::sys::gettid();
            let _ = fault_tx.send((off, len, cb_tid));
            release_rx
                .recv_timeout(Duration::from_secs(5))
                .map_err(|_| PlatformError::Backend(5))?;
            ram_cb.fill(ps_u64, &expected_cb)
        }) else {
            return;
        };

        let (reader_tid_tx, reader_tid_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let ram_reader = Arc::clone(&ram);
        let reader = std::thread::spawn(move || {
            let _ = reader_tid_tx.send(crate::sys::gettid());
            let mut buf = vec![0u8; 2 * ps];
            ram_reader.read(ps_u64, &mut buf).expect("read missing");
            let _ = done_tx.send(buf);
        });

        let reader_tid = reader_tid_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reader tid");
        let (fault_off, fault_len, cb_tid) = fault_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("fault event");
        assert_eq!(fault_off, ps_u64);
        assert_eq!(fault_len, ps_u64);
        assert_ne!(
            cb_tid, reader_tid,
            "callback must run on watch thread, not faulting thread"
        );
        assert!(
            done_rx.recv_timeout(Duration::from_millis(30)).is_err(),
            "monitor read must stay blocked until fill"
        );

        release_tx.send(()).expect("release callback");
        let got = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reader completed");
        assert_eq!(got, expected);
        reader.join().expect("join reader");
        assert!(drain(&ram).is_empty(), "fill must not mark pages written");
        watch.stop().expect("watch stop");
    }

    #[test]
    fn missing_watch_monitor_read_blocks_until_map_piece_and_preserves_writes() {
        use std::os::fd::AsFd;
        use std::sync::mpsc;
        use std::time::Duration;

        let ps = crate::sys::host_page_size();
        let ps_u64 = ps as u64;
        let tmp = TempDir::new("missing-map-piece");
        let (path, original) = write_pattern_file(&tmp, "img.bin", 2);
        let file = Arc::new(std::fs::File::open(&path).expect("open image"));

        let ram = Arc::new(GuestRam::reserve(4 * ps_u64).expect("reserve"));
        let (fault_tx, fault_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let ram_cb = Arc::clone(&ram);
        let file_cb = Arc::clone(&file);
        let Some(watch) = try_watch_missing(&ram, &[(ps_u64, 2 * ps_u64)], move |off, len| {
            let _ = fault_tx.send((off, len));
            release_rx
                .recv_timeout(Duration::from_secs(5))
                .map_err(|_| PlatformError::Backend(5))?;
            ram_cb.map_piece(ps_u64, file_cb.as_fd(), 0, 2 * ps_u64)
        }) else {
            return;
        };

        let (done_tx, done_rx) = mpsc::channel();
        let ram_reader = Arc::clone(&ram);
        let reader = std::thread::spawn(move || {
            let mut buf = vec![0u8; 2 * ps];
            ram_reader.read(ps_u64, &mut buf).expect("read missing");
            let _ = done_tx.send(buf);
        });

        let (fault_off, fault_len) = fault_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("fault event");
        assert_eq!(fault_off, ps_u64);
        assert_eq!(fault_len, ps_u64);
        assert!(
            done_rx.recv_timeout(Duration::from_millis(30)).is_err(),
            "monitor read must stay blocked until map_piece"
        );

        release_tx.send(()).expect("release callback");
        let got = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reader completed");
        assert_eq!(got, original);
        reader.join().expect("join reader");
        let gate = ram.mapping.gate.get().expect("a watched region has a gate");
        assert!(
            !gate.closed(0, 3),
            "a mapped piece is touched without asking"
        );

        // Write to page 1, then call map_piece and fill again while the watch is active:
        // neither may discard the write.
        ram.write(ps_u64 + 16, b"guest-write").expect("write");
        ram.map_piece(ps_u64, file.as_fd(), 0, 2 * ps_u64)
            .expect("second map_piece under watch");
        ram.fill(ps_u64, &vec![0xeeu8; 2 * ps])
            .expect("fill over mapped range");

        let mut check = [0u8; 11];
        ram.read(ps_u64 + 16, &mut check).expect("read back");
        assert_eq!(&check, b"guest-write");
        watch.stop().expect("watch stop");
        assert_eq!(std::fs::read(&path).expect("read file"), original);
    }

    #[test]
    fn missing_watch_several_monitor_threads_resolve_with_one_supply() {
        use std::os::fd::AsFd;
        use std::sync::atomic::AtomicUsize;
        use std::sync::{Barrier, mpsc};
        use std::time::Duration;

        let ps = crate::sys::host_page_size();
        let ps_u64 = ps as u64;
        let tmp = TempDir::new("missing-multi-thread");
        let (path, file_bytes) = write_pattern_file(&tmp, "unit.bin", 4);
        let file = Arc::new(std::fs::File::open(&path).expect("open image"));

        let ram = Arc::new(GuestRam::reserve(8 * ps_u64).expect("reserve"));
        let fill_bytes: Vec<u8> = (0..4 * ps)
            .map(|i| (i.wrapping_mul(17).wrapping_add(0x21)) as u8)
            .collect();

        let fill_calls = Arc::new(AtomicUsize::new(0));
        let map_calls = Arc::new(AtomicUsize::new(0));
        let ram_cb = Arc::clone(&ram);
        let fill_cb = fill_bytes.clone();
        let file_cb = Arc::clone(&file);
        let fill_calls_cb = Arc::clone(&fill_calls);
        let map_calls_cb = Arc::clone(&map_calls);

        let Some(watch) = try_watch_missing(&ram, &[(0, 8 * ps_u64)], move |off, _len| {
            // Brief pause so sibling threads also enter handle_userfault before supply.
            std::thread::sleep(Duration::from_millis(10));
            if off < 4 * ps_u64 {
                fill_calls_cb.fetch_add(1, Ordering::SeqCst);
                ram_cb.fill(0, &fill_cb)
            } else {
                map_calls_cb.fetch_add(1, Ordering::SeqCst);
                ram_cb.map_piece(4 * ps_u64, file_cb.as_fd(), 0, 4 * ps_u64)
            }
        }) else {
            return;
        };

        for (base_off, expected) in [(0u64, &fill_bytes), (4 * ps_u64, &file_bytes)] {
            let barrier = Arc::new(Barrier::new(4));
            let (tx, rx) = mpsc::channel();
            let mut handles = Vec::new();
            for i in 0..4usize {
                let b = Arc::clone(&barrier);
                let r = Arc::clone(&ram);
                let tx = tx.clone();
                // Two threads hit page 0 of the unit, others hit pages 1 and 2.
                let page_off = base_off + ((i.min(2)) as u64) * ps_u64;
                handles.push(std::thread::spawn(move || {
                    b.wait();
                    let mut out = vec![0u8; ps];
                    r.read(page_off, &mut out).expect("read");
                    let _ = tx.send((i, page_off - base_off, out));
                }));
            }
            drop(tx);
            for _ in 0..4 {
                let (idx, rel, got) = rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("thread finished");
                let rel = rel as usize;
                assert_eq!(got.as_slice(), &expected[rel..rel + ps], "thread {idx}");
            }
            for h in handles {
                h.join().expect("join thread");
            }
        }

        assert_eq!(fill_calls.load(Ordering::SeqCst), 1);
        assert_eq!(map_calls.load(Ordering::SeqCst), 1);
        watch.stop().expect("watch stop");
    }

    #[test]
    fn missing_watch_fill_idempotent_non_missing_skipped_and_refusals() {
        use std::os::fd::{AsFd, FromRawFd, OwnedFd};
        use std::sync::atomic::AtomicUsize;

        let ps = crate::sys::host_page_size();
        let ps_u64 = ps as u64;
        let ram = Arc::new(GuestRam::reserve(4 * ps_u64).expect("reserve"));
        ram.write(0, &[0x11u8; 16]).expect("write page 0");

        // Refusals before watching.
        assert_eq!(
            ram.watch_missing(&[(0, 0)], |_, _| Ok(())).err(),
            Some(PlatformError::InvalidArgument)
        );
        assert_eq!(
            ram.watch_missing(&[(1, ps_u64)], |_, _| Ok(())).err(),
            Some(PlatformError::InvalidArgument)
        );
        assert_eq!(
            ram.watch_missing(&[(0, ps_u64 + 1)], |_, _| Ok(())).err(),
            Some(PlatformError::InvalidArgument)
        );
        assert_eq!(
            ram.watch_missing(&[(3 * ps_u64, 2 * ps_u64)], |_, _| Ok(()))
                .err(),
            Some(PlatformError::InvalidArgument)
        );
        assert_eq!(
            ram.watch_missing(&[(0, 2 * ps_u64), (ps_u64, ps_u64)], |_, _| Ok(()))
                .err(),
            Some(PlatformError::InvalidArgument)
        );

        let cb_calls = Arc::new(AtomicUsize::new(0));
        let cb_calls_c = Arc::clone(&cb_calls);
        let Some(watch) = try_watch_missing(&ram, &[(ps_u64, ps_u64)], move |_, _| {
            cb_calls_c.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }) else {
            return;
        };

        // Second watch on the same region is refused.
        assert_eq!(
            ram.watch_missing(&[(2 * ps_u64, ps_u64)], |_, _| Ok(()))
                .err(),
            Some(PlatformError::InvalidArgument)
        );

        // Accessing non-missing pages 0, 2, 3 must never invoke the callback.
        let mut buf = [0u8; 16];
        ram.read(0, &mut buf).expect("read page 0");
        assert_eq!(buf, [0x11u8; 16]);
        ram.read(2 * ps_u64, &mut buf).expect("read page 2");
        assert_eq!(buf, [0u8; 16]);
        ram.read(3 * ps_u64, &mut buf).expect("read page 3");
        assert_eq!(buf, [0u8; 16]);
        assert_eq!(cb_calls.load(Ordering::SeqCst), 0);

        // fill across [0, 4*ps): only missing page 1 receives 0x77; pages 0, 2, 3 unchanged.
        ram.fill(0, &vec![0x77u8; 4 * ps]).expect("fill all");
        ram.read(0, &mut buf).expect("re-read page 0");
        assert_eq!(buf, [0x11u8; 16]);
        ram.read(ps_u64, &mut buf).expect("read filled page 1");
        assert_eq!(buf, [0x77u8; 16]);
        ram.read(2 * ps_u64, &mut buf).expect("re-read page 2");
        assert_eq!(buf, [0u8; 16]);
        assert_eq!(cb_calls.load(Ordering::SeqCst), 0);

        // Second fill on already-present page 1 changes nothing.
        ram.fill(ps_u64, &vec![0x99u8; ps]).expect("second fill");
        ram.read(ps_u64, &mut buf).expect("re-read page 1");
        assert_eq!(buf, [0x77u8; 16]);

        // fill refusals.
        assert_eq!(
            ram.fill(1, &vec![0u8; ps]),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            ram.fill(0, &vec![0u8; ps + 1]),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            ram.fill(4 * ps_u64, &vec![0u8; ps]),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(ram.fill(4 * ps_u64, &[]), Ok(()));

        watch.stop().expect("watch stop");

        // Non-reserved GuestRam refuses watch_missing and fill.
        let (host, region, shared) = alloc_ram(2);
        assert_eq!(
            shared.watch_missing(&[(0, ps_u64)], |_, _| Ok(())).err(),
            Some(PlatformError::InvalidArgument)
        );
        assert_eq!(
            shared.fill(0, &vec![0u8; ps]),
            Err(PlatformError::InvalidArgument)
        );
        drop(shared);
        host.release_region(region.id).expect("release_region");

        // A range that holds a file piece is refused and the region stays unwatched, whether
        // the file is in the temporary directory or in memory (which the host would accept).
        let tmp = TempDir::new("watch-file-vma");
        let (path, _) = write_pattern_file(&tmp, "f.bin", 1);
        let file = std::fs::File::open(&path).expect("open");
        ram.map_piece(2 * ps_u64, file.as_fd(), 0, ps_u64)
            .expect("map_piece");
        assert_eq!(
            ram.watch_missing(&[(2 * ps_u64, ps_u64)], |_, _| Ok(()))
                .err(),
            Some(PlatformError::InvalidArgument)
        );

        let raw = crate::sys::memfd_create(b"rvisor-watch-piece\0", crate::sys::MFD_CLOEXEC)
            .expect("memfd_create");
        // SAFETY: `memfd_create` returned a fresh valid owned file descriptor.
        let mem_file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(raw) });
        mem_file.set_len(ps_u64).expect("size the memfd");
        ram.map_piece(3 * ps_u64, mem_file.as_fd(), 0, ps_u64)
            .expect("map_piece of a memfd");
        for range in [(3 * ps_u64, ps_u64), (0, 4 * ps_u64)] {
            assert_eq!(
                ram.watch_missing(&[range], |_, _| Ok(())).err(),
                Some(PlatformError::InvalidArgument),
                "a watch over {range:?}, which holds a memfd piece"
            );
        }
        // The pages next to the pieces can still be watched.
        let Some(watch) = try_watch_missing(&ram, &[(ps_u64, ps_u64)], |_, _| Ok(())) else {
            return;
        };
        watch.stop().expect("stop the watch beside the pieces");
    }

    #[test]
    fn pieces_are_noted_merged_and_found_by_any_overlap() {
        let ps = crate::sys::host_page_size();
        let ram = GuestRam::reserve(64 * ps as u64).expect("reserve");
        let m = &ram.mapping;
        assert!(!m.holds_piece(0, 64 * ps));

        m.note_piece(8 * ps, 10 * ps);
        m.note_piece(20 * ps, 22 * ps);
        assert!(!m.holds_piece(0, 8 * ps));
        assert!(m.holds_piece(0, 8 * ps + 1));
        assert!(m.holds_piece(9 * ps, 9 * ps + 1));
        assert!(m.holds_piece(10 * ps - 1, 30 * ps));
        assert!(!m.holds_piece(10 * ps, 20 * ps));
        assert!(m.holds_piece(10 * ps, 20 * ps + 1));
        assert!(!m.holds_piece(22 * ps, 64 * ps));

        // Adjacent, overlapping and covering ranges merge into one.
        m.note_piece(10 * ps, 12 * ps);
        m.note_piece(6 * ps, 9 * ps);
        m.note_piece(0, 30 * ps);
        assert_eq!(
            m.pieces
                .lock()
                .expect("pieces")
                .iter()
                .map(|(&s, &e)| (s, e))
                .collect::<Vec<_>>(),
            vec![(0, 30 * ps)]
        );
        assert!(m.holds_piece(29 * ps, 64 * ps));
        assert!(!m.holds_piece(30 * ps, 64 * ps));
    }

    #[test]
    fn missing_watch_drop_and_region_drop_no_thread_or_fd_leak() {
        use std::time::{Duration, Instant};

        const ENV_KEY: &str = "RVISOR_MISSING_WATCH_LEAK_CHILD";
        if std::env::var_os(ENV_KEY).is_none() {
            struct ChildGuard(Option<std::process::Child>);
            impl Drop for ChildGuard {
                fn drop(&mut self) {
                    if let Some(mut c) = self.0.take() {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                }
            }

            let exe = std::env::current_exe().expect("current_exe");
            let child = std::process::Command::new(exe)
                .env(ENV_KEY, "1")
                .args([
                    "--exact",
                    "kvm::guest_ram::tests::missing_watch_drop_and_region_drop_no_thread_or_fd_leak",
                    "--nocapture",
                ])
                .spawn()
                .expect("spawn leak check child");
            let mut guard = ChildGuard(Some(child));

            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                match guard
                    .0
                    .as_mut()
                    .expect("child")
                    .try_wait()
                    .expect("try_wait")
                {
                    Some(status) => {
                        guard.0 = None;
                        assert!(status.success(), "leak check child failed: {status}");
                        return;
                    }
                    None if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    None => panic!("leak check child timed out"),
                }
            }
        }

        fn count_entries(path: &str) -> usize {
            std::fs::read_dir(path)
                .expect("read_dir")
                .filter_map(Result::ok)
                .count()
        }

        fn wait_for_task_count(target: usize, timeout: Duration) -> usize {
            let deadline = Instant::now() + timeout;
            loop {
                let count = count_entries("/proc/self/task");
                if count == target || Instant::now() >= deadline {
                    return count;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }

        let ps = crate::sys::host_page_size() as u64;
        let tasks_before = count_entries("/proc/self/task");
        // One-time warm-up so lazy process-global state is initialized before baseline.
        {
            let ram = GuestRam::reserve(2 * ps).expect("warmup reserve");
            let Some(watch) = try_watch_missing(&ram, &[(0, 2 * ps)], |_, _| Ok(())) else {
                return;
            };
            drop(watch);
            drop(ram);
        }
        // pthread_join wakes on clear_child_tid before the kernel unlinks /proc/self/task/<tid>.
        assert_eq!(
            wait_for_task_count(tasks_before, Duration::from_secs(5)),
            tasks_before,
            "warmup watch thread did not exit"
        );
        let fds_before = count_entries("/proc/self/fd");

        for _ in 0..32 {
            let ram = GuestRam::reserve(4 * ps).expect("reserve");
            let watch = ram
                .watch_missing(&[(0, 2 * ps), (3 * ps, ps)], |_, _| Ok(()))
                .expect("watch_missing");
            drop(watch);
            // What was never missing remains usable after watch drop.
            ram.write(2 * ps, b"usable")
                .expect("write after watch drop");
            let mut buf = [0u8; 6];
            ram.read(2 * ps, &mut buf).expect("read after watch drop");
            assert_eq!(&buf, b"usable");
            drop(ram);
        }

        let fds_after = count_entries("/proc/self/fd");
        let tasks_after = wait_for_task_count(tasks_before, Duration::from_secs(5));
        assert_eq!(fds_after, fds_before, "leaked file descriptors");
        assert_eq!(tasks_after, tasks_before, "leaked threads");
    }

    #[test]
    fn missing_watch_dropped_leaves_unsupplied_pages_inaccessible() {
        let ps = crate::sys::host_page_size() as u64;
        let ram = GuestRam::reserve(2 * ps).expect("reserve");
        let Some(watch) = try_watch_missing(&ram, &[(0, ps)], |_, _| Ok(())) else {
            return;
        };
        drop(watch);
        let mut byte = [0u8; 1];
        ram.read(ps, &mut byte).expect("read a page never missing");
        let refused = Err(PlatformError::Backend(EFAULT));
        assert_eq!(ram.read(0, &mut byte), refused);
        assert_eq!(ram.write(ps - 1, &byte), refused);
        assert!(drain(&ram).is_empty(), "a refused write marks nothing");
    }

    #[test]
    fn gate_closes_and_opens_page_ranges_across_words() {
        let gate = Gate {
            bits: (0..3).map(|_| AtomicU64::new(0)).collect(),
            page_shift: 12,
        };
        gate.close(60, 70);
        assert!(!gate.closed(0, 59));
        assert!(gate.closed(59, 60));
        assert!(gate.closed(63, 63));
        assert!(gate.closed(64, 64));
        assert!(gate.closed(129, 129));
        assert!(gate.closed(0, 191));
        assert!(!gate.closed(130, 191));
        gate.open(62, 4);
        assert!(!gate.closed(62, 65));
        assert!(gate.closed(61, 61));
        assert!(gate.closed(66, 66));
        gate.open(61, 0);
        assert!(gate.closed(61, 61));
        gate.close(5, 0);
        assert!(!gate.closed(5, 5));
        gate.open(60, 70);
        assert!(!gate.closed(0, 191));
        // The inlined check answers for pages in one word and defers for the rest.
        assert!(!gate.may_be_closed(0, 63));
        assert!(!gate.may_be_closed(64, 64));
        assert!(gate.may_be_closed(63, 64));
        assert!(gate.may_be_closed(192, 192));
        gate.close(70, 1);
        assert!(gate.may_be_closed(70, 70));
        assert!(gate.may_be_closed(64, 127));
        assert!(!gate.may_be_closed(64, 69));
        assert!(!gate.may_be_closed(71, 127));
        assert!(!gate.may_be_closed(0, 63));

        gate.close(0, 192);
        assert!(gate.closed(0, 0) && gate.closed(191, 191));
    }

    /// Every accessor returns an error for a page whose resolver failed, whether it was already
    /// waiting when the resolver failed or came later, and the resolver is not asked again.
    #[test]
    fn accessors_return_an_error_for_a_page_the_resolver_refused() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::mpsc;
        use std::time::Duration;

        let ps = crate::sys::host_page_size() as u64;
        let ram = Arc::new(GuestRam::reserve(4 * ps).expect("reserve"));
        assert!(ram.mapping.gate.get().is_none(), "no gate before a watch");
        let calls = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (ram_cb, calls_cb) = (Arc::clone(&ram), Arc::clone(&calls));
        let Some(watch) = try_watch_missing(&ram, &[(0, 3 * ps)], move |off, len| {
            calls_cb.fetch_add(1, Ordering::SeqCst);
            if off == ps {
                let _ = entered_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                return Err(PlatformError::Backend(5));
            }
            ram_cb.fill(off, &vec![0x6bu8; len as usize])
        }) else {
            return;
        };
        let refused = Some(PlatformError::Backend(EFAULT));

        let ram_reader = Arc::clone(&ram);
        let reader = std::thread::spawn(move || {
            let mut buf = [0u8; 8];
            ram_reader.read(ps + 8, &mut buf)
        });
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the resolver is asked for the page the reader waits on");
        release_tx.send(()).expect("let the resolver fail");
        assert_eq!(reader.join().expect("join reader").err(), refused);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let mut buf = [0u8; 16];
        let order = Ordering::Relaxed;
        assert_eq!(ram.read(ps, &mut buf).err(), refused);
        assert_eq!(ram.write(2 * ps - 1, &[1]).err(), refused);
        assert_eq!(ram.read_bytewise(ps, &mut buf).err(), refused);
        assert_eq!(ram.write_bytewise(ps, &buf).err(), refused);
        assert_eq!(ram.load_u16(ps, order).err(), refused);
        assert_eq!(ram.store_u16(ps, 1, order).err(), refused);
        assert_eq!(ram.load_u32(ps, order).err(), refused);
        assert_eq!(ram.store_u32(ps, 1, order).err(), refused);
        assert_eq!(ram.load_u64(2 * ps - 8, order).err(), refused);
        assert_eq!(ram.store_u64(2 * ps - 8, 1, order).err(), refused);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a refused page is not asked for again"
        );

        // A range that ends or begins in the refused page is refused whole.
        assert_eq!(ram.read(ps - 4, &mut buf).err(), refused);
        assert_eq!(ram.write(2 * ps - 4, &buf).err(), refused);
        assert!(drain(&ram).is_empty(), "a refused write marks nothing");

        // The pages around it are served, and one never watched is untouched by any of this.
        ram.read(0, &mut buf).expect("read the page before");
        assert_eq!(buf, [0x6b; 16]);
        ram.read(2 * ps, &mut buf).expect("read the page after");
        assert_eq!(buf, [0x6b; 16]);
        ram.read(3 * ps, &mut buf)
            .expect("read a page never watched");
        assert_eq!(buf, [0; 16]);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(watch.error(), Some(PlatformError::Backend(5)));

        let gate = ram.mapping.gate.get().expect("a watched region has a gate");
        assert!(
            !gate.closed(0, 0),
            "a supplied page is touched without asking"
        );
        assert!(gate.closed(1, 1));
        assert!(!gate.closed(2, 3));

        drop(watch);
        assert_eq!(ram.read(ps, &mut buf).err(), refused);
        ram.read(0, &mut buf)
            .expect("a supplied page outlives the watch");
        assert_eq!(buf, [0x6b; 16]);
    }

    /// A watch over several ranges closes the gate over every one of them.
    #[test]
    fn accessors_return_an_error_in_every_range_of_a_watch() {
        let ps = crate::sys::host_page_size() as u64;
        let ram = GuestRam::reserve(6 * ps).expect("reserve");
        let ranges = [(0, ps), (2 * ps, ps), (4 * ps, 2 * ps)];
        let Some(watch) = try_watch_missing(&ram, &ranges, |_, _| Err(PlatformError::Backend(5)))
        else {
            return;
        };
        let gate = ram.mapping.gate.get().expect("a watched region has a gate");
        assert!(gate.closed(0, 0) && gate.closed(2, 2) && gate.closed(4, 4) && gate.closed(5, 5));
        assert!(!gate.closed(1, 1) && !gate.closed(3, 3));

        let refused = Err(PlatformError::Backend(EFAULT));
        let mut byte = [0u8; 1];
        assert_eq!(ram.read(2 * ps, &mut byte), refused);
        assert_eq!(ram.read(5 * ps, &mut byte), refused);
        assert_eq!(ram.write(4 * ps, &byte), refused);
        ram.read(ps, &mut byte).expect("read between the ranges");
        ram.read(3 * ps, &mut byte)
            .expect("read between the ranges");
        assert_eq!(watch.error(), Some(PlatformError::Backend(5)));
    }

    #[test]
    fn missing_watch_fill_that_fails_part_way_keeps_the_pages_it_placed() {
        use std::os::fd::AsFd;

        let ps = crate::sys::host_page_size();
        let ps_u64 = ps as u64;
        let ram = GuestRam::reserve(4 * ps_u64).expect("reserve");
        let Some(watch) = try_watch_missing(&ram, &[(0, 4 * ps_u64)], |_, _| {
            Err(PlatformError::Backend(5))
        }) else {
            return;
        };

        // A source whose second half the kernel cannot read: two pages are copied, then `EFAULT`.
        let src = alloc_anon_ram(4 * ps).expect("source mapping");
        // SAFETY: `src` is a fresh private four-page mapping that nothing else refers to.
        unsafe {
            core::ptr::write_bytes(src as *mut u8, 0x55, 2 * ps);
            crate::sys::mprotect(src + 2 * ps, 2 * ps, 0).expect("protect the source's tail");
        }
        let inner = ram.mapping.active_watch().expect("active watch");
        // SAFETY: nothing else refers to `src`; its first half is readable and its tail is not.
        let res =
            unsafe { inner.fill_range_raw(ram.mapping.base as usize, 0, src as *const u8, 4 * ps) };
        drop(inner);
        unmap_ram(src, 4 * ps);
        assert!(res.is_err(), "the fill must report the unreadable tail");
        let gate = ram.mapping.gate.get().expect("a watched region has a gate");
        assert!(
            !gate.closed(0, 1),
            "the pages copied are touched without asking"
        );
        assert!(
            gate.closed(2, 2) && gate.closed(3, 3),
            "the pages not copied are still asked for"
        );

        // Pages 0 and 1 are in place, so a write to one survives a second resolution of the range.
        ram.write(0, b"guest").expect("write page 0");
        let tmp = TempDir::new("partial-fill");
        let (path, file_bytes) = write_pattern_file(&tmp, "img.bin", 4);
        let file = std::fs::File::open(&path).expect("open image");
        ram.map_piece(0, file.as_fd(), 0, 4 * ps_u64)
            .expect("map_piece over the range");
        let mut got = [0u8; 5];
        ram.read(0, &mut got).expect("read page 0");
        assert_eq!(&got, b"guest");
        let mut byte = [0u8; 1];
        ram.read(ps_u64 + 100, &mut byte).expect("read page 1");
        assert_eq!(byte[0], 0x55);
        let mut tail = vec![0u8; 2 * ps];
        ram.read(2 * ps_u64, &mut tail).expect("read pages 2 and 3");
        assert_eq!(tail, file_bytes[2 * ps..]);
        watch.stop().expect("no fault reached the resolver");

        // With the watch gone nothing is missing, and `fill` is refused instead of doing nothing.
        assert_eq!(
            ram.fill(0, &vec![0u8; ps]),
            Err(PlatformError::InvalidArgument)
        );
    }

    #[test]
    fn missing_watch_concurrent_overlapping_fill_and_map_piece() {
        use std::os::fd::AsFd;
        let ps = crate::sys::host_page_size() as u64;
        let pages = 16usize;
        let tmp = TempDir::new("missing-concurrent-overlap");
        let img = tmp.path().join("backing.bin");
        std::fs::write(&img, vec![0x33u8; pages * ps as usize]).expect("write backing");
        let file = std::fs::File::open(&img).expect("open backing");
        let ram = Arc::new(GuestRam::reserve((pages as u64) * ps).expect("reserve"));

        let ram_cb = Arc::clone(&ram);
        let file_cb = Arc::new(file);
        let file_for_cb = Arc::clone(&file_cb);
        let Some(watch) = try_watch_missing(&ram, &[(0, (pages as u64) * ps)], move |off, len| {
            if (off / ps).is_multiple_of(2) {
                ram_cb.fill(off, &vec![0x55u8; len as usize])
            } else {
                ram_cb.map_piece(off, file_for_cb.as_fd(), off, len)
            }
        }) else {
            return;
        };

        let mut handles = Vec::new();
        // Racing direct fill, direct map_piece, and monitor reads across overlapping spans.
        let r_fill = Arc::clone(&ram);
        handles.push(std::thread::spawn(move || {
            let buf = vec![0x55u8; (4 * ps) as usize];
            for base in (0..pages).step_by(4) {
                r_fill
                    .fill((base as u64) * ps, &buf)
                    .expect("concurrent fill");
            }
        }));
        let r_map = Arc::clone(&ram);
        let f_map = Arc::clone(&file_cb);
        handles.push(std::thread::spawn(move || {
            for base in (2..pages).step_by(4) {
                let len = ((pages - base).min(4) as u64) * ps;
                r_map
                    .map_piece((base as u64) * ps, f_map.as_fd(), (base as u64) * ps, len)
                    .expect("concurrent map_piece");
            }
        }));
        for tid in 0..4 {
            let r_read = Arc::clone(&ram);
            handles.push(std::thread::spawn(move || {
                let mut byte = [0u8; 1];
                for p in 0..pages {
                    let idx = (p + tid * 3) % pages;
                    r_read
                        .read((idx as u64) * ps, &mut byte)
                        .expect("concurrent read");
                    assert!(
                        byte[0] == 0x55 || byte[0] == 0x33,
                        "page {idx} saw unexpected byte 0x{:02x}",
                        byte[0]
                    );
                }
            }));
        }
        for h in handles {
            h.join().expect("worker panicked");
        }
        watch.stop().expect("watch stop");
    }
}
