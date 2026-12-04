//! `userfaultfd` missing-range watcher for reserved [`super::guest_ram::GuestRam`].

use core::sync::atomic::{AtomicBool, Ordering};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use rvisor_kernel_core::PlatformError;

use super::eventfd::EventFd;
use super::guest_ram::{Gate, RamMapping};
use super::sys::{
    EACCES, EAGAIN, EEXIST, EIO, ENODEV, ENOENT, ENOSYS, EPERM, MAP_FAILED, MAP_PRIVATE, PROT_NONE,
    PROT_READ, PROT_WRITE, errno_to_platform_error, last_errno, mmap,
};

// Linux UAPI `include/uapi/linux/userfaultfd.h` constants (identical on x86_64 and aarch64).
const USERFAULTFD_IOC_NEW: usize = 0x0000_aa00;
const UFFD_API: u64 = 0xaa;
const UFFDIO_API: usize = 0xc018_aa3f;
const UFFDIO_REGISTER: usize = 0xc020_aa00;
const UFFDIO_UNREGISTER: usize = 0x8010_aa01;
const UFFDIO_WAKE: usize = 0x8010_aa02;
const UFFDIO_COPY: usize = 0xc028_aa03;
const UFFDIO_REGISTER_MODE_MISSING: u64 = 1 << 0;
const UFFD_EVENT_PAGEFAULT: u8 = 0x12;

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct UffdioApi {
    api: u64,
    features: u64,
    ioctls: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct UffdioRange {
    start: u64,
    len: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct UffdioRegister {
    range: UffdioRange,
    mode: u64,
    ioctls: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct UffdioCopy {
    dst: u64,
    src: u64,
    len: u64,
    mode: u64,
    copy: i64,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct UffdMsg {
    event: u8,
    reserved1: u8,
    reserved2: u16,
    reserved3: u32,
    arg0: u64,
    arg1: u64,
    arg2: u64,
}

const _: () = {
    assert!(core::mem::size_of::<UffdioApi>() == 24);
    assert!(core::mem::size_of::<UffdioRange>() == 16);
    assert!(core::mem::size_of::<UffdioRegister>() == 32);
    assert!(core::mem::size_of::<UffdioCopy>() == 40);
    assert!(core::mem::size_of::<UffdMsg>() == 32);
    assert!(core::mem::offset_of!(UffdMsg, arg0) == 8);
    assert!(core::mem::offset_of!(UffdMsg, arg1) == 16);
};

struct WatchState {
    missing: Box<[u64]>,
    registered: Vec<(u64, u64)>,
    num_pages: usize,
    page_size: usize,
    first_error: Option<PlatformError>,
    stopped: bool,
}

impl WatchState {
    fn new(num_pages: usize, page_size: usize, registered: Vec<(u64, u64)>) -> Self {
        let words = num_pages.div_ceil(64);
        let mut state = Self {
            missing: vec![0u64; words].into_boxed_slice(),
            registered,
            num_pages,
            page_size,
            first_error: None,
            stopped: false,
        };
        for &(off, len) in &state.registered.clone() {
            let start_page = (off as usize) / page_size;
            let count = (len as usize) / page_size;
            state.set_missing_range(start_page, count);
        }
        state
    }

    #[inline]
    fn is_missing(&self, page: usize) -> bool {
        if page >= self.num_pages {
            return false;
        }
        (self.missing[page / 64] & (1u64 << (page % 64))) != 0
    }

    fn set_missing_range(&mut self, start_page: usize, count: usize) {
        for page in start_page..start_page + count {
            self.missing[page / 64] |= 1u64 << (page % 64);
        }
    }

    fn clear_missing_range(&mut self, start_page: usize, count: usize) {
        for page in start_page..start_page + count {
            self.missing[page / 64] &= !(1u64 << (page % 64));
        }
    }

    fn missing_runs(&self, start_page: usize, count: usize) -> Vec<(usize, usize)> {
        let end_page = start_page + count;
        let mut runs = Vec::new();
        let mut p = start_page;
        while p < end_page {
            if !self.is_missing(p) {
                p += 1;
                continue;
            }
            let run_start = p;
            while p < end_page && self.is_missing(p) {
                p += 1;
            }
            runs.push((run_start, p - run_start));
        }
        runs
    }
}

pub(super) struct WatchInner {
    uffd: OwnedFd,
    gate: Gate,
    stop_ev: EventFd,
    stop_requested: AtomicBool,
    state: Mutex<WatchState>,
}

/// Owner of a `userfaultfd` missing-range watcher attached to a reserved
/// [`super::guest_ram::GuestRam`].
///
/// While alive, accesses by guest vCPUs or monitor accessors to ranges
/// declared missing block until the fault callback (or another thread)
/// supplies them via [`super::guest_ram::GuestRam::fill`] or
/// [`super::guest_ram::GuestRam::map_piece`].
///
/// Dropping `MissingWatch` (or calling [`Self::stop`]) signals and joins the
/// handler thread, stops watching, and closes the `userfaultfd` descriptor.
/// A page that was never supplied, because its resolver failed or panicked or
/// because the watch went away first, is left inaccessible (`PROT_NONE`) and
/// whoever waits on it is woken: the access fails (`EFAULT` from `KVM_RUN`,
/// `Backend(EFAULT)` from a monitor accessor) and never reads zero or stale bytes.
/// Keep the watch for as long as the region is used. The callback must
/// return: `stop` and drop wait for a call in progress.
pub struct MissingWatch {
    mapping: Arc<RamMapping>,
    inner: Arc<WatchInner>,
    thread: Option<JoinHandle<()>>,
}

const _: () = {
    fn assert_send_sync<T: Send + Sync>() {}
    let _ = assert_send_sync::<MissingWatch>;
};

impl MissingWatch {
    /// Returns the first error reported by the fault callback, if any:
    /// [`PlatformError::InvalidArgument`] stands for a callback that returned
    /// `Ok(())` without supplying the faulting page, and `Backend(EIO)` for a
    /// watcher thread that ended on its own (the callback panicked).
    pub fn error(&self) -> Option<PlatformError> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .first_error
    }

    /// Stops and joins the handler thread, unregisters remaining missing
    /// ranges, and returns `Err(e)` if the resolver failed on any fault.
    pub fn stop(mut self) -> Result<(), PlatformError> {
        match self.stop_inner() {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    fn stop_inner(&mut self) -> Option<PlatformError> {
        let Some(handle) = self.thread.take() else {
            return self.error();
        };
        self.inner.stop_requested.store(true, Ordering::Release);
        let _ = self.inner.stop_ev.signal();
        let _ = handle.join();
        let base = self.mapping.userspace_addr() as usize;
        // The watcher did this as it ended; repeated here it changes nothing.
        self.inner.end(base, None);
        let registered = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .registered
            .clone();
        // Best effort: a range that now holds a mapped piece cannot be unregistered as a whole
        // and stays registered until the descriptor closes. Nothing can wait on it any more.
        for (off, len) in registered {
            uffdio_unregister(
                self.inner.uffd.as_raw_fd(),
                base + off as usize,
                len as usize,
            );
        }
        // Last, so that until here `map_piece` and `fill` see the stopped watch and are refused.
        self.mapping.clear_watch(&self.inner);
        self.error()
    }
}

impl Drop for MissingWatch {
    fn drop(&mut self) {
        let _ = self.stop_inner();
    }
}

/// Opens and closes the kernel-mode userfaultfd used to watch missing guest memory.
pub fn probe_userfaultfd() -> Result<(), PlatformError> {
    open_uffd().map(drop)
}

fn open_uffd() -> Result<OwnedFd, PlatformError> {
    let flags = crate::sys::O_CLOEXEC | crate::sys::O_NONBLOCK;
    let raw = match crate::sys::userfaultfd(flags) {
        Ok(fd) => fd,
        Err(EPERM) => {
            // Fall back to `/dev/userfaultfd` when `vm.unprivileged_userfaultfd = 0`.
            let dev_raw = crate::sys::openat(
                crate::sys::AT_FDCWD,
                b"/dev/userfaultfd\0",
                crate::sys::O_RDWR | crate::sys::O_CLOEXEC,
                0,
            )
            .map_err(|err| match err {
                EPERM | EACCES | ENOENT | ENODEV | ENOSYS => PlatformError::Unsupported,
                other => errno_to_platform_error(other),
            })?;
            // SAFETY: `openat` returned a fresh valid owned file descriptor.
            let dev = unsafe { OwnedFd::from_raw_fd(dev_raw) };
            // SAFETY: `dev` is `/dev/userfaultfd` and `USERFAULTFD_IOC_NEW` takes integer flags.
            unsafe { crate::sys::ioctl(dev.as_raw_fd(), USERFAULTFD_IOC_NEW, flags) }.map_err(
                |err| match err {
                    EPERM | EACCES | ENOENT | ENODEV | ENOSYS => PlatformError::Unsupported,
                    other => errno_to_platform_error(other),
                },
            )? as i32
        }
        Err(EACCES | ENOENT | ENODEV | ENOSYS) => return Err(PlatformError::Unsupported),
        Err(other) => return Err(errno_to_platform_error(other)),
    };
    // SAFETY: `userfaultfd` / `USERFAULTFD_IOC_NEW` returned a fresh owned file descriptor.
    let uffd = unsafe { OwnedFd::from_raw_fd(raw) };

    let mut api = UffdioApi {
        api: UFFD_API,
        features: 0,
        ioctls: 0,
    };
    // SAFETY: `uffd` is a valid userfaultfd and `api` matches `struct uffdio_api`.
    unsafe { crate::sys::ioctl(uffd.as_raw_fd(), UFFDIO_API, (&raw mut api) as usize) }.map_err(
        |err| match err {
            EPERM | ENOSYS => PlatformError::Unsupported,
            other => errno_to_platform_error(other),
        },
    )?;

    Ok(uffd)
}

fn normalize_ranges(
    ranges: &[(u64, u64)],
    region_len: u64,
    page_size: u64,
) -> Result<Vec<(u64, u64)>, PlatformError> {
    let mut sorted = Vec::with_capacity(ranges.len());
    for &(off, len) in ranges {
        if len == 0 || !off.is_multiple_of(page_size) || !len.is_multiple_of(page_size) {
            return Err(PlatformError::InvalidArgument);
        }
        let end = off.checked_add(len).ok_or(PlatformError::InvalidArgument)?;
        if end > region_len {
            return Err(PlatformError::InvalidArgument);
        }
        sorted.push((off, end));
    }
    sorted.sort_unstable_by_key(|&(off, _)| off);

    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(sorted.len());
    for (off, end) in sorted {
        if let Some((prev_off, prev_len)) = merged.last_mut() {
            let prev_end = *prev_off + *prev_len;
            if off < prev_end {
                return Err(PlatformError::InvalidArgument);
            }
            if off == prev_end {
                *prev_len = end - *prev_off;
                continue;
            }
        }
        merged.push((off, end - off));
    }
    Ok(merged)
}

fn uffdio_register(uffd: RawFd, start: usize, len: usize) -> Result<(), PlatformError> {
    let mut reg = UffdioRegister {
        range: UffdioRange {
            start: start as u64,
            len: len as u64,
        },
        mode: UFFDIO_REGISTER_MODE_MISSING,
        ioctls: 0,
    };
    // SAFETY: `uffd` is a valid userfaultfd and `[start, start + len)` lies inside the live
    // reserved `RamMapping`.
    unsafe { crate::sys::ioctl(uffd, UFFDIO_REGISTER, (&raw mut reg) as usize) }
        .map(|_| ())
        .map_err(errno_to_platform_error)
}

fn uffdio_unregister(uffd: RawFd, start: usize, len: usize) {
    let mut range = UffdioRange {
        start: start as u64,
        len: len as u64,
    };
    // SAFETY: `uffd` is a valid userfaultfd and `range` matches `struct uffdio_range`.
    let _ = unsafe { crate::sys::ioctl(uffd, UFFDIO_UNREGISTER, (&raw mut range) as usize) };
}

// A page nobody supplied must fault from here on (`EFAULT` from `KVM_RUN`, an error from a
// monitor accessor) and never read as zero; if it cannot be made so, nothing may run on.
fn make_inaccessible(addr: usize, len: usize) {
    // SAFETY: the caller passes a page-aligned range inside the live reserved `RamMapping`,
    // into which only atomic references are ever formed.
    if unsafe { crate::sys::mprotect(addr, len, PROT_NONE) }.is_err() {
        std::process::abort();
    }
}

fn uffdio_wake(uffd: RawFd, start: usize, len: usize) {
    let mut range = UffdioRange {
        start: start as u64,
        len: len as u64,
    };
    // SAFETY: `uffd` is a valid userfaultfd and `range` matches `struct uffdio_range`.
    let _ = unsafe { crate::sys::ioctl(uffd, UFFDIO_WAKE, (&raw mut range) as usize) };
}

/// Returns how many bytes from the start are in place (copied, or found present) with the outcome.
///
/// # Safety
///
/// As [`WatchInner::fill_range_raw`].
unsafe fn uffdio_copy_range(
    uffd: RawFd,
    dst_base: usize,
    src: *const u8,
    len: usize,
    page_size: usize,
) -> (usize, Result<(), PlatformError>) {
    let mut done = 0usize;
    let mut single_page = false;
    while done < len {
        let remaining = len - done;
        let chunk = if single_page { page_size } else { remaining };
        let mut cp = UffdioCopy {
            dst: (dst_base + done) as u64,
            src: src.wrapping_add(done) as u64,
            len: chunk as u64,
            mode: 0,
            copy: 0,
        };
        // SAFETY: `uffd` is a valid userfaultfd owned by `WatchInner`. The kernel refuses a
        // destination outside every userfaultfd-registered range of this process but does not
        // check whose range it is: the callers, all in this module and `guest_ram`, pass only
        // this watch's own mapping, into which only atomic references are formed. The caller
        // upholds the condition on the source.
        let res = unsafe { crate::sys::ioctl(uffd, UFFDIO_COPY, (&raw mut cp) as usize) };
        match res {
            Ok(_) => {
                done += chunk;
                single_page = false;
            }
            Err(EAGAIN) => {
                if cp.copy > 0 {
                    done += cp.copy as usize;
                    single_page = false;
                }
            }
            Err(EEXIST) => {
                if cp.copy > 0 {
                    done += cp.copy as usize;
                } else {
                    done += page_size;
                }
                single_page = false;
            }
            Err(ENOENT) => {
                if cp.copy > 0 {
                    done += cp.copy as usize;
                    single_page = false;
                } else if chunk > page_size {
                    // Multi-page `UFFDIO_COPY` returns `ENOENT` without copying if the span
                    // crosses a non-uffd VMA; step one page to isolate the present page.
                    single_page = true;
                } else {
                    done += page_size;
                    single_page = false;
                }
            }
            Err(err) => return (done, Err(errno_to_platform_error(err))),
        }
    }
    (done, Ok(()))
}

impl WatchInner {
    // Ends the watch: every page still missing becomes inaccessible and its waiters are woken.
    fn end(&self, base: usize, err: Option<PlatformError>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(err) = err {
            state.first_error.get_or_insert(err);
        }
        if state.stopped {
            return;
        }
        state.stopped = true;
        let page_size = state.page_size;
        for idx in 0..state.registered.len() {
            let (off, len) = state.registered[idx];
            let runs = state.missing_runs(off as usize / page_size, len as usize / page_size);
            for (page, count) in runs {
                let addr = base + page * page_size;
                make_inaccessible(addr, count * page_size);
                uffdio_wake(self.uffd.as_raw_fd(), addr, count * page_size);
            }
        }
        state.missing.fill(0);
    }

    pub(super) fn fill_range(
        &self,
        base: usize,
        offset: usize,
        bytes: &[u8],
    ) -> Result<(), PlatformError> {
        // SAFETY: `bytes` is a live shared slice for the whole call.
        unsafe { self.fill_range_raw(base, offset, bytes.as_ptr(), bytes.len()) }
    }

    /// [`Self::fill_range`] with the source as a pointer, so that a test can pass one the kernel
    /// cannot read to the end.
    ///
    /// # Safety
    ///
    /// For the whole call, no `&mut` reference covers any byte of `[src, src + len)`, and every
    /// byte of it that the kernel can read is one the caller may read. Bytes the kernel cannot
    /// read are allowed: the copy stops there with an error.
    pub(super) unsafe fn fill_range_raw(
        &self,
        base: usize,
        offset: usize,
        src: *const u8,
        len: usize,
    ) -> Result<(), PlatformError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.stopped {
            return Err(PlatformError::InvalidArgument);
        }
        let page_size = state.page_size;
        let start_page = offset / page_size;
        let page_count = len / page_size;
        let runs = state.missing_runs(start_page, page_count);
        for (run_start_page, run_pages) in runs {
            let rel_off = (run_start_page - start_page) * page_size;
            let dst = base + run_start_page * page_size;
            // SAFETY: the run lies inside `[src, src + len)`, for which the caller upholds the
            // condition.
            let (done, res) = unsafe {
                uffdio_copy_range(
                    self.uffd.as_raw_fd(),
                    dst,
                    src.wrapping_add(rel_off),
                    run_pages * page_size,
                    page_size,
                )
            };
            // Pages in place are no longer missing even when a later one failed.
            state.clear_missing_range(run_start_page, done / page_size);
            self.gate.open(run_start_page, done / page_size);
            res?;
        }
        Ok(())
    }

    pub(super) fn map_piece_missing(
        &self,
        base: usize,
        offset: usize,
        fd: RawFd,
        file_offset: u64,
        len: usize,
    ) -> Result<(), PlatformError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.stopped {
            return Err(PlatformError::InvalidArgument);
        }
        let page_size = state.page_size;
        let start_page = offset / page_size;
        let page_count = len / page_size;
        let runs = state.missing_runs(start_page, page_count);
        for (run_start_page, run_pages) in runs {
            let run_off = run_start_page * page_size;
            let run_len = run_pages * page_size;
            let run_file_off = i64::try_from(file_offset + (run_off - offset) as u64)
                .map_err(|_| PlatformError::InvalidArgument)?;
            // SAFETY: staging at a kernel-chosen address disturbs no existing mapping; `fd` is
            // open for this call and the range is page-aligned and within the regular non-hugetlb
            // file validated by `GuestRam::map_piece`.
            let staged = unsafe {
                mmap(
                    core::ptr::null_mut(),
                    run_len,
                    PROT_READ | PROT_WRITE,
                    MAP_PRIVATE,
                    fd,
                    run_file_off,
                )
            };
            if staged == MAP_FAILED {
                return Err(errno_to_platform_error(last_errno()));
            }
            let addr = base + run_off;
            // SAFETY: `staged` is the `run_len`-byte mapping made above and nothing else refers to
            // it. `[addr, addr + run_len)` lies within the live reserved `RamMapping`, and
            // `GuestRam` accessors form only atomic references into it.
            let moved = unsafe { crate::sys::mremap_fixed(staged as usize, run_len, addr) };
            if moved != Ok(addr) {
                // `mremap` may have unmapped the destination before failing, leaving a hole.
                std::process::abort();
            }
            state.clear_missing_range(run_start_page, run_pages);
            self.gate.open(run_start_page, run_pages);
            // `mremap` replaces the uffd VMA without waking threads already sleeping in
            // `handle_userfault`; waking after `mremap` releases them onto the new file VMA.
            uffdio_wake(self.uffd.as_raw_fd(), addr, run_len);
        }
        Ok(())
    }
}

pub(super) fn start_watch<F>(
    mapping: Arc<RamMapping>,
    ranges: &[(u64, u64)],
    on_fault: F,
) -> Result<MissingWatch, PlatformError>
where
    F: FnMut(u64, u64) -> Result<(), PlatformError> + Send + 'static,
{
    if !mapping.is_reserved() {
        return Err(PlatformError::InvalidArgument);
    }
    let page_size = crate::sys::host_page_size();
    let region_len = mapping.len();
    let merged = normalize_ranges(ranges, region_len, page_size as u64)?;

    let uffd = open_uffd()?;
    let stop_ev = EventFd::new()?;
    let num_pages = (region_len as usize) / page_size;

    let inner = Arc::new(WatchInner {
        uffd,
        gate: mapping.gate(),
        stop_ev,
        stop_requested: AtomicBool::new(false),
        state: Mutex::new(WatchState::new(num_pages, page_size, merged.clone())),
    });

    mapping.install_watch(&inner, |base| {
        if merged
            .iter()
            .any(|&(off, len)| mapping.holds_piece(off as usize, (off + len) as usize))
        {
            return Err(PlatformError::InvalidArgument);
        }
        // Closed first, and left closed if the watch does not start: asking is always right.
        for &(off, len) in &merged {
            inner
                .gate
                .close(off as usize / page_size, len as usize / page_size);
        }
        for &(off, len) in &merged {
            uffdio_register(inner.uffd.as_raw_fd(), base + off as usize, len as usize)?;
        }
        Ok(())
    })?;

    let thread_mapping = Arc::clone(&mapping);
    let thread_inner = Arc::clone(&inner);
    let thread = match std::thread::Builder::new()
        .name(String::from("rvisor-uffd"))
        .spawn(move || watch_loop(thread_mapping, thread_inner, on_fault))
    {
        Ok(handle) => handle,
        Err(err) => {
            mapping.clear_watch(&inner);
            let base = mapping.userspace_addr() as usize;
            for &(off, len) in &merged {
                uffdio_unregister(inner.uffd.as_raw_fd(), base + off as usize, len as usize);
            }
            return Err(err
                .raw_os_error()
                .map_or(PlatformError::OutOfMemory, errno_to_platform_error));
        }
    };

    Ok(MissingWatch {
        mapping,
        inner,
        thread: Some(thread),
    })
}

fn watch_loop<F>(mapping: Arc<RamMapping>, inner: Arc<WatchInner>, mut on_fault: F)
where
    F: FnMut(u64, u64) -> Result<(), PlatformError>,
{
    let uffd_fd = inner.uffd.as_raw_fd();
    let stop_fd = inner.stop_ev.as_fd().as_raw_fd();
    let base = mapping.userspace_addr();
    let region_len = mapping.len();
    let page_size = crate::sys::host_page_size();
    let page_mask = !(page_size as u64 - 1);

    // However this thread ends (a stop, an error, a panic in `on_fault`), nobody may be left
    // waiting on a page that will never be supplied.
    struct EndOnExit<'a>(&'a WatchInner, usize);
    impl Drop for EndOnExit<'_> {
        fn drop(&mut self) {
            // A panic in `on_fault` is an error even when a stop was already asked for.
            let on_its_own =
                std::thread::panicking() || !self.0.stop_requested.load(Ordering::Acquire);
            self.0
                .end(self.1, on_its_own.then_some(PlatformError::Backend(EIO)));
        }
    }
    let _end = EndOnExit(&inner, base as usize);

    let mut fds = [
        crate::sys::PollFd {
            fd: uffd_fd,
            events: crate::sys::POLLIN,
            revents: 0,
        },
        crate::sys::PollFd {
            fd: stop_fd,
            events: crate::sys::POLLIN,
            revents: 0,
        },
    ];

    loop {
        if inner.stop_requested.load(Ordering::Acquire) {
            break;
        }
        fds[0].revents = 0;
        fds[1].revents = 0;
        if crate::sys::ppoll(&mut fds).is_err() {
            break;
        }
        if fds[1].revents != 0 || inner.stop_requested.load(Ordering::Acquire) {
            break;
        }
        if fds[0].revents == 0 {
            continue;
        }

        loop {
            if inner.stop_requested.load(Ordering::Acquire) {
                return;
            }
            let mut raw = [0u8; core::mem::size_of::<UffdMsg>()];
            match crate::sys::read(uffd_fd, &mut raw) {
                Ok(n) if n == raw.len() => {
                    // SAFETY: `UffdMsg` is a `#[repr(C)]` plain-old-data struct of 32 bytes
                    // matching Linux's `struct uffd_msg` with no invalid bit patterns.
                    let msg: UffdMsg = unsafe { core::ptr::read_unaligned(raw.as_ptr().cast()) };
                    if msg.event != UFFD_EVENT_PAGEFAULT {
                        continue;
                    }
                    let fault_addr = msg.arg1 & page_mask;
                    let Some(offset) = fault_addr.checked_sub(base) else {
                        continue;
                    };
                    if offset >= region_len {
                        continue;
                    }
                    let page = (offset as usize) / page_size;
                    let is_missing = {
                        let state = inner
                            .state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        state.is_missing(page)
                    };
                    if !is_missing {
                        uffdio_wake(uffd_fd, fault_addr as usize, page_size);
                        continue;
                    }

                    let res = on_fault(offset, page_size as u64);

                    let mut state = inner
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let still_missing = state.is_missing(page);
                    let err = match res {
                        Ok(()) if !still_missing => None,
                        Ok(()) => Some(PlatformError::InvalidArgument),
                        Err(e) => Some(e),
                    };
                    if let Some(err) = err {
                        state.first_error.get_or_insert(err);
                        if still_missing {
                            state.clear_missing_range(page, 1);
                            make_inaccessible(fault_addr as usize, page_size);
                            uffdio_wake(uffd_fd, fault_addr as usize, page_size);
                        }
                    }
                }
                Err(EAGAIN) => break,
                _ => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_ranges_sorts_and_merges_adjacent() {
        let ps = 4096u64;
        assert_eq!(normalize_ranges(&[], 16 * ps, ps), Ok(Vec::new()));
        assert_eq!(
            normalize_ranges(&[(2 * ps, 2 * ps), (0, 2 * ps), (6 * ps, ps)], 16 * ps, ps),
            Ok(vec![(0, 4 * ps), (6 * ps, ps)])
        );
    }

    #[test]
    fn normalize_ranges_rejects_overlap_overflow_and_misalignment() {
        let ps = 4096u64;
        // Overlapping ranges.
        assert_eq!(
            normalize_ranges(&[(0, 2 * ps), (ps, 2 * ps)], 16 * ps, ps),
            Err(PlatformError::InvalidArgument)
        );
        // Zero length.
        assert_eq!(
            normalize_ranges(&[(0, 0)], 16 * ps, ps),
            Err(PlatformError::InvalidArgument)
        );
        // Unaligned offset or length.
        assert_eq!(
            normalize_ranges(&[(128, ps)], 16 * ps, ps),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            normalize_ranges(&[(0, ps + 1)], 16 * ps, ps),
            Err(PlatformError::InvalidArgument)
        );
        // Overflow in `off + len`.
        assert_eq!(
            normalize_ranges(&[(u64::MAX - ps + 1, ps)], u64::MAX, ps),
            Err(PlatformError::InvalidArgument)
        );
        // Past region_len.
        assert_eq!(
            normalize_ranges(&[(15 * ps, 2 * ps)], 16 * ps, ps),
            Err(PlatformError::InvalidArgument)
        );
    }
}
