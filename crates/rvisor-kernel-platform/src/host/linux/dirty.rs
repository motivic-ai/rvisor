//! Dirty-page scanning for [`LinuxHost`] (`cachestat`, `PAGEMAP_SCAN`, `lseek`, `/proc/self/pagemap`).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, Ordering};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::{HostError, RegionId};

use crate::sys;

use super::super::{RegionKind, clear_bitmap_range};
use super::{GUEST_PAGE_SIZE, LinuxHost, errno_to_host};

// Linux `/proc/self/pagemap` 64-bit entry flags (`Documentation/admin-guide/mm/pagemap.rst`).
const PM_FILE_OR_SHMEM: u64 = 1u64 << 61;
const PM_SWAPPED: u64 = 1u64 << 62;
const PM_PRESENT: u64 = 1u64 << 63;

/// Number of pagemap entries read per `pread64` batch (1024 entries = 8 KiB = 4 MiB on 4K pages).
pub(super) const PAGEMAP_BATCH_ENTRIES: usize = 1024;

/// Linux 6.7+ `PAGEMAP_SCAN` ioctl (`_IOWR('f', 16, struct pm_scan_arg)`).
const PAGEMAP_SCAN: usize = 0xc060_6610;
const PAGE_IS_PRESENT: u64 = 1 << 3;
const PAGE_IS_SWAPPED: u64 = 1 << 4;
const PAGEMAP_SCAN_VEC_LEN: usize = 256;

pub(super) const SCAN_STATE_UNKNOWN: u8 = 0;
const SCAN_STATE_SUPPORTED: u8 = 1;
pub(super) const SCAN_STATE_UNSUPPORTED: u8 = 2;

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct PageRegion {
    start: u64,
    end: u64,
    categories: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct PmScanArg {
    size: u64,
    flags: u64,
    start: u64,
    end: u64,
    walk_end: u64,
    vec: u64,
    vec_len: u64,
    max_pages: u64,
    category_inverted: u64,
    category_mask: u64,
    category_anyof_mask: u64,
    return_mask: u64,
}

const _: () = {
    assert!(core::mem::size_of::<PageRegion>() == 24);
    assert!(core::mem::size_of::<PmScanArg>() == 96);
};

impl LinuxHost {
    /// Force the `< 6.7` / `ENOTTY` batched `pread64` fallback path in
    /// [`rvisor_kernel_core::Host::dirty_pages`] by pre-marking `PAGEMAP_SCAN` unsupported.
    /// Intended for fallback-path parity testing on Linux 6.7+ hosts.
    #[cfg(test)]
    pub(super) fn with_pagemap_scan_disabled(self) -> Self {
        self.pagemap_scan_state
            .store(SCAN_STATE_UNSUPPORTED, Ordering::Relaxed);
        self
    }

    /// Force the `< 6.5` / `ENOSYS` `lseek(SEEK_DATA / SEEK_HOLE)` fallback path
    /// for `SharedMemfd` in [`rvisor_kernel_core::Host::dirty_pages`] by pre-marking
    /// `cachestat(2)` unsupported. Intended for fallback-path parity testing on Linux 6.5+ hosts.
    #[cfg(test)]
    pub(super) fn with_cachestat_disabled(self) -> Self {
        self.cachestat_state
            .store(SCAN_STATE_UNSUPPORTED, Ordering::Relaxed);
        self
    }

    /// Return whether this [`LinuxHost`] instance has confirmed `PAGEMAP_SCAN`
    /// support (`true`) or not (`false`). Intended for tests.
    #[cfg(test)]
    pub(super) fn pagemap_scan_supported(&self) -> bool {
        self.pagemap_scan_state.load(Ordering::Relaxed) == SCAN_STATE_SUPPORTED
    }

    /// Return (opening lazily on first call) the `/proc/self/pagemap` fd.
    pub(super) fn get_pagemap_fd(&self) -> Result<i32, HostError> {
        let existing = self.pagemap_fd.load(Ordering::Acquire);
        if existing >= 0 {
            return Ok(existing);
        }
        let fd = sys::openat(
            sys::AT_FDCWD,
            b"/proc/self/pagemap\0",
            sys::O_RDONLY | sys::O_CLOEXEC,
            0,
        )
        .map_err(errno_to_host)?;
        match self
            .pagemap_fd
            .compare_exchange(-1, fd, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => Ok(fd),
            Err(winner) => {
                let _ = sys::close(fd);
                Ok(winner)
            }
        }
    }

    pub(super) fn discard_pages_impl(
        &self,
        region: RegionId,
        page_offset: usize,
        page_count: usize,
    ) -> Result<(), HostError> {
        let regions = self.regions.read().unwrap_or_else(|e| e.into_inner());
        let owned = regions.get(&region).ok_or(HostError::NotFound)?;

        let total_pages = owned.len / GUEST_PAGE_SIZE;
        let end_page = page_offset
            .checked_add(page_count)
            .ok_or(HostError::InvalidArgument)?;
        if end_page > total_pages {
            return Err(HostError::InvalidArgument);
        }

        if owned.kind == RegionKind::PrivateFile {
            return Err(HostError::Unsupported);
        }
        if page_count == 0 {
            return Ok(());
        }

        let byte_off = page_offset
            .checked_mul(GUEST_PAGE_SIZE)
            .ok_or(HostError::InvalidArgument)?;
        let byte_len = page_count
            .checked_mul(GUEST_PAGE_SIZE)
            .ok_or(HostError::InvalidArgument)?;
        if !byte_off.is_multiple_of(self.page_size) || !byte_len.is_multiple_of(self.page_size) {
            return Err(HostError::InvalidArgument);
        }

        match owned.kind {
            RegionKind::PrivateAnon => {
                // SAFETY: `[owned.base + byte_off, owned.base + byte_off + byte_len)`
                // lies within the live private anonymous region locked by `regions`.
                unsafe { sys::madvise(owned.base + byte_off, byte_len, sys::MADV_DONTNEED) }
                    .map_err(errno_to_host)
            }
            RegionKind::SharedMemfd => {
                let fd = owned.fd.as_ref().ok_or(HostError::Unsupported)?.as_raw_fd();
                let fd_off = owned
                    .fd_offset
                    .checked_add(u64::try_from(byte_off).map_err(|_| HostError::InvalidArgument)?)
                    .ok_or(HostError::InvalidArgument)?;
                let off_i64 = i64::try_from(fd_off).map_err(|_| HostError::InvalidArgument)?;
                let len_i64 = i64::try_from(byte_len).map_err(|_| HostError::InvalidArgument)?;
                sys::fallocate(
                    fd,
                    sys::FALLOC_FL_PUNCH_HOLE | sys::FALLOC_FL_KEEP_SIZE,
                    off_i64,
                    len_i64,
                )
                .map_err(errno_to_host)
            }
            RegionKind::PrivateFile => Err(HostError::Unsupported),
        }
    }

    pub(super) fn dirty_pages_impl(
        &self,
        region: RegionId,
        page_offset: usize,
        page_count: usize,
        bitmap_out: &mut [u64],
    ) -> Result<usize, HostError> {
        let regions = self.regions.read().unwrap_or_else(|e| e.into_inner());
        let owned = regions.get(&region).ok_or(HostError::NotFound)?;

        let total_pages = owned.len / GUEST_PAGE_SIZE;
        let end_page = page_offset
            .checked_add(page_count)
            .ok_or(HostError::InvalidArgument)?;
        if end_page > total_pages {
            return Err(HostError::InvalidArgument);
        }
        let required_words = page_count.div_ceil(64);
        if bitmap_out.len() < required_words {
            return Err(HostError::InvalidArgument);
        }

        clear_bitmap_range(bitmap_out, page_count);
        if page_count == 0 {
            return Ok(0);
        }

        let base_va = owned.base;
        let kind = owned.kind;
        let host_ps = self.page_size;

        // SharedMemfd: `/proc/self/pagemap` only sees PTEs faulted into the warden's
        // own VMA and misses both cross-mapping (stub-written) pages and swapped-out
        // shmem pages (`MADV_PAGEOUT` / host reclaim, whose swap entries live in the
        // memfd xarray rather than process PTEs). Use `cachestat(2)` + `PAGEMAP_SCAN`
        // fast path when all dirty pages are warden-resident and none are evicted,
        // falling back to `lseek(SEEK_DATA / SEEK_HOLE)` on the memfd otherwise.
        if kind == RegionKind::SharedMemfd {
            let memfd = owned.fd.as_ref().ok_or(HostError::Unsupported)?.as_raw_fd();
            let byte_start = page_offset
                .checked_mul(GUEST_PAGE_SIZE)
                .ok_or(HostError::InvalidArgument)?;
            let byte_len = page_count
                .checked_mul(GUEST_PAGE_SIZE)
                .ok_or(HostError::InvalidArgument)?;
            let fd_byte_start_u64 = owned
                .fd_offset
                .checked_add(u64::try_from(byte_start).map_err(|_| HostError::InvalidArgument)?)
                .ok_or(HostError::InvalidArgument)?;
            let fd_byte_start =
                usize::try_from(fd_byte_start_u64).map_err(|_| HostError::InvalidArgument)?;

            if self.cachestat_state.load(Ordering::Relaxed) != SCAN_STATE_UNSUPPORTED
                && let Some(cs) = try_cachestat(
                    memfd,
                    fd_byte_start_u64,
                    byte_len as u64,
                    &self.cachestat_state,
                )?
            {
                if cs.nr_cache == 0 && cs.nr_evicted == 0 {
                    return Ok(0);
                }
                if cs.nr_evicted == 0
                    && host_ps == GUEST_PAGE_SIZE
                    && self.pagemap_scan_state.load(Ordering::Relaxed) != SCAN_STATE_UNSUPPORTED
                {
                    let pm_fd = self.get_pagemap_fd()?;
                    if let Some(pm_count) = try_pagemap_scan(
                        pm_fd,
                        base_va + byte_start,
                        page_count,
                        bitmap_out,
                        &self.pagemap_scan_state,
                    )? {
                        if pm_count as u64 == cs.nr_cache {
                            return Ok(pm_count);
                        }
                        clear_bitmap_range(bitmap_out, page_count);
                    }
                }
            }

            return scan_memfd_seek_data(
                memfd,
                fd_byte_start,
                byte_len,
                bitmap_out,
                &owned.seek_lock,
            );
        }

        let pm_fd = self.get_pagemap_fd()?;

        // Linux 6.7+ PAGEMAP_SCAN fast path for PrivateAnon on 4 KiB-page hosts
        // (see BENCHMARKS.md). PrivateFile stays on pread64 so it avoids per-PTE
        // PAGE_IS_FILE folio lookups.
        if host_ps == GUEST_PAGE_SIZE
            && kind == RegionKind::PrivateAnon
            && self.pagemap_scan_state.load(Ordering::Relaxed) != SCAN_STATE_UNSUPPORTED
            && let Some(count) = try_pagemap_scan(
                pm_fd,
                base_va + page_offset * GUEST_PAGE_SIZE,
                page_count,
                bitmap_out,
                &self.pagemap_scan_state,
            )?
        {
            return Ok(count);
        }

        let mut buf = [0u64; PAGEMAP_BATCH_ENTRIES];
        let mut dirty_count = 0usize;

        if host_ps == GUEST_PAGE_SIZE {
            let mut done = 0usize;
            while done < page_count {
                let batch = (page_count - done).min(PAGEMAP_BATCH_ENTRIES);
                let va = base_va + (page_offset + done) * GUEST_PAGE_SIZE;
                let pm_offset = ((va / host_ps) as u64) * 8;
                read_pagemap_exact(pm_fd, &mut buf[..batch], pm_offset)?;

                for (k, &entry) in buf[..batch].iter().enumerate() {
                    if is_pagemap_entry_dirty(entry, kind) {
                        let idx = done + k;
                        bitmap_out[idx / 64] |= 1u64 << (idx % 64);
                        dirty_count += 1;
                    }
                }
                done += batch;
            }
        } else {
            // Host page size larger than 4 KiB (e.g. 16 KiB / 64 KiB Linux arm64):
            // read the host-page pagemap entries spanning the queried guest pages
            // and iterate only the guest-page subrange covered by each batch (O(page_count)).
            let first_va = base_va + page_offset * GUEST_PAGE_SIZE;
            let last_va = base_va + (page_offset + page_count - 1) * GUEST_PAGE_SIZE;
            let first_hp = first_va / host_ps;
            let last_hp = last_va / host_ps;
            let total_hp = (last_hp - first_hp) + 1;

            let mut hp_done = 0usize;
            while hp_done < total_hp {
                let batch = (total_hp - hp_done).min(PAGEMAP_BATCH_ENTRIES);
                let batch_hp_start = first_hp + hp_done;
                let pm_offset = (batch_hp_start as u64) * 8;
                read_pagemap_exact(pm_fd, &mut buf[..batch], pm_offset)?;

                let batch_va_start = batch_hp_start.saturating_mul(host_ps);
                let batch_va_end = (batch_hp_start + batch).saturating_mul(host_ps);
                let i_start = batch_va_start.saturating_sub(first_va) / GUEST_PAGE_SIZE;
                let i_end =
                    (batch_va_end.saturating_sub(first_va) / GUEST_PAGE_SIZE).min(page_count);

                for i in i_start..i_end {
                    let hp = (first_va + i * GUEST_PAGE_SIZE) / host_ps;
                    if is_pagemap_entry_dirty(buf[hp - batch_hp_start], kind) {
                        bitmap_out[i / 64] |= 1u64 << (i % 64);
                        dirty_count += 1;
                    }
                }
                hp_done += batch;
            }
        }

        Ok(dirty_count)
    }
}

#[inline]
fn set_bitmap_range(bitmap: &mut [u64], start_page: usize, end_page: usize) -> usize {
    let mut p = start_page;
    let count = end_page - start_page;
    while p < end_page {
        let word = p / 64;
        let bit = p % 64;
        let span = (end_page - p).min(64 - bit);
        let mask = if span == 64 {
            u64::MAX
        } else {
            ((1u64 << span) - 1) << bit
        };
        bitmap[word] |= mask;
        p += span;
    }
    count
}

/// Attempt a Linux 6.7+ `PAGEMAP_SCAN` ioctl scan for `SharedMemfd` or `PrivateAnon`
/// on 4 KiB-page hosts. Returns `Ok(Some(count))` on success, `Ok(None)` if the
/// running kernel does not support `PAGEMAP_SCAN` (`ENOTTY`/`EINVAL`/`ENOSYS`).
pub(super) fn try_pagemap_scan(
    pm_fd: i32,
    start_addr: usize,
    page_count: usize,
    bitmap_out: &mut [u64],
    scan_state: &AtomicU8,
) -> Result<Option<usize>, HostError> {
    let start_u64 = start_addr as u64;
    let byte_len = (page_count as u64)
        .checked_mul(GUEST_PAGE_SIZE as u64)
        .ok_or(HostError::InvalidArgument)?;
    let end_u64 = start_u64
        .checked_add(byte_len)
        .ok_or(HostError::InvalidArgument)?;

    let mut vec_buf = [PageRegion::default(); PAGEMAP_SCAN_VEC_LEN];
    let mut cursor = start_u64;
    let mut dirty_count = 0usize;

    while cursor < end_u64 {
        let mut arg = PmScanArg {
            size: core::mem::size_of::<PmScanArg>() as u64,
            flags: 0,
            start: cursor,
            end: end_u64,
            walk_end: 0,
            vec: vec_buf.as_mut_ptr() as u64,
            vec_len: PAGEMAP_SCAN_VEC_LEN as u64,
            max_pages: 0,
            category_inverted: 0,
            category_mask: 0,
            category_anyof_mask: PAGE_IS_PRESENT | PAGE_IS_SWAPPED,
            return_mask: PAGE_IS_PRESENT | PAGE_IS_SWAPPED,
        };

        // SAFETY: `pm_fd` is a valid open `/proc/self/pagemap` descriptor, `arg`
        // matches Linux UAPI `struct pm_scan_arg`, and `vec_buf` holds `vec_len` entries.
        let count = match unsafe { sys::ioctl(pm_fd, PAGEMAP_SCAN, (&raw mut arg) as usize) } {
            Ok(n) => n.min(PAGEMAP_SCAN_VEC_LEN),
            Err(e)
                if e == Errno::ENOTTY.raw()
                    || e == Errno::EINVAL.raw()
                    || e == Errno::ENOSYS.raw() =>
            {
                scan_state.store(SCAN_STATE_UNSUPPORTED, Ordering::Relaxed);
                clear_bitmap_range(bitmap_out, page_count);
                return Ok(None);
            }
            Err(e) => return Err(errno_to_host(e)),
        };

        if scan_state.load(Ordering::Relaxed) == SCAN_STATE_UNKNOWN {
            scan_state.store(SCAN_STATE_SUPPORTED, Ordering::Relaxed);
        }

        for reg in &vec_buf[..count] {
            let r_start = reg.start.max(start_u64).min(end_u64);
            let r_end = reg.end.max(r_start).min(end_u64);
            if r_end > r_start {
                let rel_start = ((r_start - start_u64) as usize) / GUEST_PAGE_SIZE;
                let rel_end = ((r_end - start_u64) as usize) / GUEST_PAGE_SIZE;
                dirty_count += set_bitmap_range(bitmap_out, rel_start, rel_end);
            }
        }
        if arg.walk_end <= cursor || arg.walk_end >= end_u64 {
            break;
        }
        cursor = arg.walk_end;
    }

    Ok(Some(dirty_count))
}

/// Attempt a Linux 6.5+ `cachestat(2)` query on `memfd`. Returns `Ok(Some(cs))` on
/// success or `Ok(None)` if the kernel or seccomp profile rejects `cachestat(2)`
/// (`ENOSYS`, `EPERM`, `EINVAL`), caching `SCAN_STATE_UNSUPPORTED` for future calls.
fn try_cachestat(
    memfd: i32,
    off: u64,
    len: u64,
    cachestat_state: &AtomicU8,
) -> Result<Option<sys::Cachestat>, HostError> {
    let range = sys::CachestatRange { off, len };
    let mut cs = sys::Cachestat::default();
    match sys::cachestat(memfd, &range, &mut cs, 0) {
        Ok(()) => {
            if cachestat_state.load(Ordering::Relaxed) == SCAN_STATE_UNKNOWN {
                cachestat_state.store(SCAN_STATE_SUPPORTED, Ordering::Relaxed);
            }
            Ok(Some(cs))
        }
        Err(e)
            if e == Errno::ENOSYS.raw() || e == Errno::EPERM.raw() || e == Errno::EINVAL.raw() =>
        {
            cachestat_state.store(SCAN_STATE_UNSUPPORTED, Ordering::Relaxed);
            Ok(None)
        }
        Err(e) => Err(errno_to_host(e)),
    }
}

/// Scan a `SharedMemfd` byte range `[byte_start, byte_start + byte_len)` using
/// `lseek(SEEK_DATA / SEEK_HOLE)` directly on the `memfd` shmem xarray.
///
/// Sees both resident pages (from any `MAP_SHARED` mapping, including stub
/// processes) and swapped-out shmem pages, and works identically on 4 KiB and
/// `> 4 KiB` host page sizes.
fn scan_memfd_seek_data(
    memfd: i32,
    byte_start: usize,
    byte_len: usize,
    bitmap_out: &mut [u64],
    seek_lock: &Mutex<()>,
) -> Result<usize, HostError> {
    let byte_end = byte_start
        .checked_add(byte_len)
        .ok_or(HostError::InvalidArgument)?;
    let end_i64 = i64::try_from(byte_end).map_err(|_| HostError::InvalidArgument)?;
    let mut cursor = i64::try_from(byte_start).map_err(|_| HostError::InvalidArgument)?;
    let mut dirty_count = 0usize;

    let _guard = seek_lock.lock().unwrap_or_else(|e| e.into_inner());
    while cursor < end_i64 {
        let data_off = match sys::lseek(memfd, cursor, sys::SEEK_DATA) {
            Ok(off) => off,
            Err(e) if e == Errno::ENXIO.raw() => break,
            Err(e) => return Err(errno_to_host(e)),
        };
        if data_off >= end_i64 {
            break;
        }
        let hole_off = match sys::lseek(memfd, data_off, sys::SEEK_HOLE) {
            Ok(off) => off,
            Err(e) if e == Errno::ENXIO.raw() => end_i64,
            Err(e) => return Err(errno_to_host(e)),
        };
        let clamped_start = (data_off as usize).max(byte_start).min(byte_end);
        let clamped_end = (hole_off as usize).max(clamped_start).min(byte_end);
        if clamped_end > clamped_start {
            let rel_start = (clamped_start - byte_start) / GUEST_PAGE_SIZE;
            let rel_end = (clamped_end - byte_start) / GUEST_PAGE_SIZE;
            dirty_count += set_bitmap_range(bitmap_out, rel_start, rel_end);
        }
        if hole_off <= data_off || hole_off >= end_i64 {
            break;
        }
        cursor = hole_off;
    }

    Ok(dirty_count)
}

#[inline]
pub(super) fn is_pagemap_entry_dirty(entry: u64, kind: RegionKind) -> bool {
    let present = (entry & PM_PRESENT) != 0;
    let swapped = (entry & PM_SWAPPED) != 0;
    match kind {
        RegionKind::PrivateFile | RegionKind::PrivateAnon => {
            let file_or_shmem = (entry & PM_FILE_OR_SHMEM) != 0;
            (present && !file_or_shmem) || swapped
        }
        RegionKind::SharedMemfd => present || swapped,
    }
}

pub(super) fn read_pagemap_exact(
    fd: i32,
    out: &mut [u64],
    mut offset: u64,
) -> Result<(), HostError> {
    let total_bytes = core::mem::size_of_val(out);
    // SAFETY: `out` is a valid aligned `&mut [u64]`; viewing it as `&mut [u8]`
    // of length `size_of_val(out)` is sound because `u64` has no invalid bit patterns.
    let mut dst =
        unsafe { core::slice::from_raw_parts_mut(out.as_mut_ptr().cast::<u8>(), total_bytes) };
    while !dst.is_empty() {
        let n = sys::pread64(fd, dst, offset).map_err(errno_to_host)?;
        if n == 0 {
            return Err(HostError::Io(Errno::EIO.raw()));
        }
        offset = offset.saturating_add(n as u64);
        dst = &mut dst[n..];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::FileExt;
    use std::sync::Arc;

    use rvisor_kernel_core::{Host, RegionId};

    use super::super::super::{BackingRegistry, RegionKind};
    use super::super::{ExportedRegion, GUEST_PAGE_SIZE, LinuxHost};
    use crate::sys;

    fn import_offset_memfd(
        host: &LinuxHost,
        fd_offset: usize,
        region_len: usize,
    ) -> (rvisor_kernel_core::HostRegion, File) {
        let total_len = fd_offset + region_len;
        let raw_fd =
            sys::memfd_create(b"dirty-offset-test\0", sys::MFD_CLOEXEC).expect("memfd_create");
        sys::ftruncate(raw_fd, total_len as i64).expect("ftruncate");
        let dup_fd = sys::fcntl_dupfd_cloexec(raw_fd).expect("dupfd");
        // SAFETY: Both `raw_fd` and `dup_fd` are freshly created owned file descriptors.
        let owned_fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw_fd) };
        // SAFETY: `dup_fd` is a freshly duplicated owned file descriptor.
        let file = unsafe { File::from_raw_fd(dup_fd) };

        let region = host
            .import_region(ExportedRegion {
                region_id: RegionId(BackingRegistry::next_id()),
                kind: RegionKind::SharedMemfd,
                fd_offset: fd_offset as u64,
                len: region_len as u64,
                source_id: None,
                fd: owned_fd,
            })
            .expect("import_region");
        (region, file)
    }

    #[test]
    fn shared_memfd_with_fd_offset_dirty_and_discard() {
        let ps = sys::host_page_size();
        let guest_pages_per_host = ps / GUEST_PAGE_SIZE;
        let fd_offset = 2 * ps;
        let region_len = 4 * ps;
        let total_guest_pages = region_len / GUEST_PAGE_SIZE;

        for disable_cachestat in [false, true] {
            let mut host = LinuxHost::with_registry(Arc::new(BackingRegistry::new()));
            if disable_cachestat {
                host = host.with_cachestat_disabled();
            }

            let (region, file) = import_offset_memfd(&host, fd_offset, region_len);

            // Populate pages before `fd_offset` with a sentinel pattern.
            file.write_all_at(&[0xA5], 0).expect("write prefix page 0");
            file.write_all_at(&[0x5A], ps as u64)
                .expect("write prefix page 1");

            // Prefix pages outside `[fd_offset, fd_offset + region_len)` must not appear dirty.
            let mut bitmap = vec![0u64; total_guest_pages.div_ceil(64)];
            let count = host
                .dirty_pages(region.id, 0, total_guest_pages, &mut bitmap)
                .expect("dirty_pages on clean offset slice");
            assert_eq!(count, 0, "disable_cachestat={disable_cachestat}");
            assert!(bitmap.iter().all(|&w| w == 0));

            // Dirty host page 1 (guest page `guest_pages_per_host`) inside the imported slice.
            let target_guest_page = guest_pages_per_host;
            let target_file_off = (fd_offset + target_guest_page * GUEST_PAGE_SIZE) as u64;
            file.write_all_at(&[0xCC], target_file_off)
                .expect("write target page in offset slice");

            let count = host
                .dirty_pages(region.id, 0, total_guest_pages, &mut bitmap)
                .expect("dirty_pages after write");
            assert_eq!(
                count, guest_pages_per_host,
                "disable_cachestat={disable_cachestat}"
            );
            for gp in 0..total_guest_pages {
                let bit = (bitmap[gp / 64] >> (gp % 64)) & 1;
                let expected = u64::from(
                    gp >= target_guest_page && gp < target_guest_page + guest_pages_per_host,
                );
                assert_eq!(
                    bit, expected,
                    "guest page {gp} mismatch (disable_cachestat={disable_cachestat})"
                );
            }

            // Discard the dirty host page inside the imported slice.
            host.discard_pages(region.id, target_guest_page, guest_pages_per_host)
                .expect("discard_pages on offset slice");

            // Pages before `fd_offset` must remain untouched.
            let mut b0 = [0u8; 1];
            let mut b1 = [0u8; 1];
            let mut b_target = [0u8; 1];
            file.read_exact_at(&mut b0, 0).expect("read prefix page 0");
            file.read_exact_at(&mut b1, ps as u64)
                .expect("read prefix page 1");
            file.read_exact_at(&mut b_target, target_file_off)
                .expect("read discarded target page");
            assert_eq!(b0[0], 0xA5, "prefix page 0 clobbered by discard_pages");
            assert_eq!(b1[0], 0x5A, "prefix page 1 clobbered by discard_pages");
            assert_eq!(b_target[0], 0x00, "target page was not punched");

            // After discarding, the imported slice must report zero dirty pages.
            let count = host
                .dirty_pages(region.id, 0, total_guest_pages, &mut bitmap)
                .expect("dirty_pages after discard");
            assert_eq!(count, 0, "disable_cachestat={disable_cachestat}");

            host.release_region(region.id).expect("release_region");
        }
    }
}
