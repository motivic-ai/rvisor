//! Missing-page gate, backing mapping state, and paging/watch operations for [`GuestRam`].

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::BTreeMap;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock, Weak};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::PlatformError;

use super::super::missing::{MissingWatch, WatchInner, start_watch};
use super::super::sys::{
    EFAULT, EINVAL, MADV_POPULATE_READ, MAP_FAILED, MAP_PRIVATE, PROT_READ, PROT_WRITE,
    errno_to_platform_error, last_errno, mmap, unmap_ram,
};
use super::GuestRam;

/// One bit per host page of a region that has had a [`MissingWatch`]. A set bit says the page
/// may be missing or refused, so an accessor asks the host for it before touching it. A bit is
/// set before a watch registers the page and cleared only once the page is in place, so a clear
/// bit is safe to act on without a lock.
#[derive(Clone)]
pub(in crate::kvm) struct Gate {
    pub(super) bits: Arc<[AtomicU64]>,
    pub(super) page_shift: u32,
}

// Calls `f` with each bitmap word holding a page of `first..=last` and the mask of those pages,
// until it returns `true`.
pub(super) fn page_words(first: usize, last: usize, mut f: impl FnMut(usize, u64) -> bool) -> bool {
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
    pub(in crate::kvm) fn close(&self, page: usize, count: usize) {
        if count != 0 {
            page_words(page, page + count - 1, |word, mask| {
                self.bits[word].fetch_or(mask, Ordering::SeqCst);
                false
            });
        }
    }

    pub(in crate::kvm) fn open(&self, page: usize, count: usize) {
        if count != 0 {
            page_words(page, page + count - 1, |word, mask| {
                self.bits[word].fetch_and(!mask, Ordering::SeqCst);
                false
            });
        }
    }

    pub(super) fn closed(&self, first: usize, last: usize) -> bool {
        page_words(first, last, |word, mask| {
            self.bits[word].load(Ordering::SeqCst) & mask != 0
        })
    }

    /// `closed`, small enough to inline into every accessor: also `true` when the pages are
    /// not all in one word, which leaves the answer to `closed`.
    #[inline(always)]
    pub(super) fn may_be_closed(&self, first: usize, last: usize) -> bool {
        first / 64 != last / 64
            || self.bits.get(first / 64).is_none_or(|word| {
                let mask = (u64::MAX >> (63 - (last % 64 - first % 64))) << (first % 64);
                word.load(Ordering::SeqCst) & mask != 0
            })
    }
}

pub(in crate::kvm) struct RamMapping {
    pub(super) base: *mut u8,
    pub(super) len: usize,
    pub(super) reserved: bool,
    pub(super) written: Box<[AtomicU64]>,
    pub(super) gate: OnceLock<Gate>,
    watch: RwLock<Option<Weak<WatchInner>>>,
    // Ranges a file piece was mapped over, merged, start to end. Taken after `watch`.
    pub(super) pieces: Mutex<BTreeMap<usize, usize>>,
}

impl RamMapping {
    pub(super) fn new(base: *mut u8, len: usize, reserved: bool, page_size: usize) -> Self {
        let num_pages = len / page_size;
        let num_words = num_pages.div_ceil(64);
        let written: Box<[AtomicU64]> = (0..num_words).map(|_| AtomicU64::new(0)).collect();
        Self {
            base,
            len,
            reserved,
            written,
            gate: OnceLock::new(),
            watch: RwLock::new(None),
            pieces: Mutex::new(BTreeMap::new()),
        }
    }

    pub(super) fn note_piece(&self, start: usize, end: usize) {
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
    pub(in crate::kvm) fn holds_piece(&self, start: usize, end: usize) -> bool {
        self.pieces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .range(..end)
            .next_back()
            .is_some_and(|(_, &e)| e > start)
    }

    #[inline]
    pub(in crate::kvm) fn len(&self) -> u64 {
        self.len as u64
    }

    #[inline]
    pub(in crate::kvm) fn userspace_addr(&self) -> u64 {
        self.base as usize as u64
    }

    #[inline]
    pub(in crate::kvm) fn is_reserved(&self) -> bool {
        self.reserved
    }

    pub(in crate::kvm) fn gate(&self) -> Gate {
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

    pub(in crate::kvm) fn install_watch(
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

    pub(in crate::kvm) fn clear_watch(&self, inner: &Arc<WatchInner>) {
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

    pub(super) fn active_watch(&self) -> Option<Arc<WatchInner>> {
        self.watch
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(Weak::upgrade)
    }

    /// Executes `f` while holding the `watch` read lock, after confirming that
    /// no [`MissingWatch`] is active and no file piece overlaps `[start, end)`.
    pub(super) fn with_unwatched_unpieced<T>(
        &self,
        start: usize,
        end: usize,
        f: impl FnOnce() -> Result<T, PlatformError>,
    ) -> Result<T, PlatformError> {
        let guard = self
            .watch
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.as_ref().and_then(Weak::upgrade).is_some() || self.holds_piece(start, end) {
            return Err(PlatformError::InvalidArgument);
        }
        f()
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

impl GuestRam {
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

    /// Discards all dirty private pages and any previously mapped file pieces across a reserved
    /// region, atomically replacing `[base, base + len)` with fresh private anonymous zero pages
    /// while preserving the region's host virtual address (and any KVM memslot bound to it).
    ///
    /// Refuses non-reserved (`MAP_SHARED`) regions and regions with an active [`MissingWatch`]
    /// with [`PlatformError::InvalidArgument`] without disturbing the existing mapping.
    ///
    /// Callers must ensure no vCPU or device thread is actively mutating guest memory (e.g. the
    /// Vivid machine is paused). Because KVM registers an `mmu_notifier` on the host process,
    /// replacing the VMA atomically invalidates stale EPT/NPT translations.
    pub fn reset_to_zero(&self) -> Result<(), PlatformError> {
        if !self.mapping.reserved {
            return Err(PlatformError::InvalidArgument);
        }
        let watch_guard = self
            .mapping
            .watch
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if watch_guard.as_ref().and_then(Weak::upgrade).is_some() {
            return Err(PlatformError::InvalidArgument);
        }

        let len = self.mapping.len;
        let staged = super::super::sys::alloc_anon_ram(len)?;
        // SAFETY: `[staged, staged + len)` was just mapped above and is not shared.
        let advised = unsafe { crate::sys::madvise(staged, len, crate::sys::MADV_NOHUGEPAGE) };
        if let Err(errno) = advised
            && errno != EINVAL
        {
            unmap_ram(staged, len);
            return Err(errno_to_platform_error(errno));
        }

        let addr = self.mapping.base as usize;
        // SAFETY: `staged` is a freshly allocated anonymous private mapping of `len` bytes,
        // `addr..addr + len` is the reserved range owned by `self.mapping`, no `MissingWatch` is
        // active (we hold `watch` write lock), and all `GuestRam` accessors form only atomic
        // references into the mapping.
        let moved = unsafe { crate::sys::mremap_fixed(staged, len, addr) };
        if moved != Ok(addr) {
            // `mremap(MREMAP_FIXED)` may have already unmapped `addr..addr + len`, so another
            // thread could map into the hole; abort identically to `map_piece`.
            std::process::abort();
        }

        self.mapping
            .pieces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        for word in &self.mapping.written {
            word.store(0, Ordering::SeqCst);
        }
        if let Some(gate) = self.mapping.gate.get() {
            let num_pages = len >> gate.page_shift;
            gate.open(0, num_pages);
        }
        drop(watch_guard);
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

        let io = |e: std::io::Error| {
            errno_to_platform_error(e.raw_os_error().unwrap_or(Errno::EIO.raw()))
        };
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

    /// What every accessor does before it touches `off..off + len`, which lies inside the
    /// mapping. Only a reserved region can be watched; one that never was costs one load here.
    #[inline]
    pub(super) fn ready(&self, off: usize, len: usize) -> Result<(), PlatformError> {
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
}
