//! Fault-tolerant warden-side view over a `MAP_SHARED` host device mapping.
//!
//! Used by `rvisor-warden-gpu` to back `rvisor_kernel_mm::DeviceIo` so warden syscalls
//! (`read(2)`, `write(2)`, `ioctl(2)`, etc.) can copy into and out of guest-mapped GPU
//! memory without crashing on `SIGBUS` / `SIGSEGV` when the underlying driver faults a
//! page.

use std::ffi::c_void;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::ptr;

/// A `MAP_SHARED` mapping of a host device descriptor in the warden's own address space,
/// accessed via self `process_vm_readv` / `process_vm_writev` so driver faults turn into
/// `EFAULT` (or short transfers) instead of terminating the warden.
pub struct DeviceMemoryView {
    ptr: *mut c_void,
    map_len: usize,
    len: usize,
    writable: bool,
}

// SAFETY: `ptr` and `map_len` are immutable for the lifetime of `DeviceMemoryView`; `munmap`
// runs only in `Drop` when no references remain; and `read`/`write` access the mapping
// exclusively through the thread-safe `process_vm_readv` / `process_vm_writev` syscalls.
unsafe impl Send for DeviceMemoryView {}
// SAFETY: See `Send` above; concurrent `process_vm_readv` / `process_vm_writev` calls on the
// immutable `MAP_SHARED` address range are thread-safe.
unsafe impl Sync for DeviceMemoryView {}

impl core::fmt::Debug for DeviceMemoryView {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DeviceMemoryView")
            .field("ptr", &self.ptr)
            .field("len", &self.len)
            .field("writable", &self.writable)
            .finish()
    }
}

impl DeviceMemoryView {
    /// Map `[offset, offset + len)` of `fd` into the warden's address space (`MAP_SHARED`).
    ///
    /// When `exact_addr` is `Some(addr)`, passes `MAP_FIXED_NOREPLACE` so the mapping is
    /// placed at `addr` (required by `/dev/nvidia-uvm` where `addr == offset`) without
    /// clobbering any existing warden mapping.
    pub fn map(
        fd: BorrowedFd<'_>,
        offset: u64,
        len: usize,
        writable: bool,
        exact_addr: Option<u64>,
    ) -> Result<Self, i32> {
        if len == 0 || exact_addr == Some(0) {
            return Err(libc::EINVAL);
        }
        let off = libc::off_t::try_from(offset).map_err(|_| libc::EINVAL)?;
        // SAFETY: `sysconf(_SC_PAGESIZE)` has no preconditions.
        let raw_page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let page_size = if raw_page > 0 {
            raw_page as usize
        } else {
            4096
        };
        let map_len = len
            .checked_next_multiple_of(page_size)
            .ok_or(libc::ENOMEM)?;

        let prot = libc::PROT_READ | if writable { libc::PROT_WRITE } else { 0 };
        let flags = libc::MAP_SHARED
            | if exact_addr.is_some() {
                libc::MAP_FIXED_NOREPLACE
            } else {
                0
            };
        let hint = exact_addr.map_or(ptr::null_mut(), |a| a as *mut c_void);

        // SAFETY: `fd` is a valid borrowed descriptor, `map_len` is non-zero and
        // page-aligned, and `MAP_FIXED_NOREPLACE` (when requested) refuses to clobber
        // existing mappings.
        let ptr = unsafe { libc::mmap(hint, map_len, prot, flags, fd.as_raw_fd(), off) };
        if ptr == libc::MAP_FAILED {
            let errno = io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);
            return Err(if errno == 0 { libc::EIO } else { errno });
        }
        if let Some(want) = exact_addr
            && ptr as u64 != want
        {
            // Defensive check in case a kernel ignored `MAP_FIXED_NOREPLACE`.
            // SAFETY: `ptr` and `map_len` were just returned by `mmap`.
            unsafe {
                let _ = libc::munmap(ptr, map_len);
            }
            return Err(libc::EEXIST);
        }

        Ok(Self {
            ptr,
            map_len,
            len,
            writable,
        })
    }

    /// Length in bytes covered by this view.
    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if `len() == 0` (never true for a constructed view).
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Whether this view was mapped with `PROT_WRITE`.
    #[inline]
    pub fn is_writable(&self) -> bool {
        self.writable
    }

    /// Fault-tolerant read of `dst.len()` bytes starting at `offset` relative to the view.
    ///
    /// Returns `Ok(n)` with the number of bytes copied (`0 <= n <= dst.len()`), or
    /// `Err(errno)` (typically `EFAULT`) if the range is out of bounds or faults immediately.
    pub fn read(&self, offset: u64, dst: &mut [u8]) -> Result<usize, i32> {
        let off = usize::try_from(offset).map_err(|_| libc::EFAULT)?;
        let end = off.checked_add(dst.len()).ok_or(libc::EFAULT)?;
        if end > self.len {
            return Err(libc::EFAULT);
        }
        if dst.is_empty() {
            return Ok(0);
        }

        // SAFETY: `off <= end <= self.len <= self.map_len`, so `self.ptr + off` stays
        // within the mapped allocation.
        let remote_addr = unsafe { self.ptr.cast::<u8>().add(off) }.cast::<c_void>();
        let local_iov = libc::iovec {
            iov_base: dst.as_mut_ptr().cast(),
            iov_len: dst.len(),
        };
        let remote_iov = libc::iovec {
            iov_base: remote_addr,
            iov_len: dst.len(),
        };

        // SAFETY: `local_iov` points to valid writable memory `dst` of length `dst.len()`,
        // and `remote_iov` points within our own `MAP_SHARED` mapping; the kernel handles
        // any underlying page faults and returns `EFAULT` (or a short count) safely.
        let n = unsafe { libc::process_vm_readv(libc::getpid(), &local_iov, 1, &remote_iov, 1, 0) };
        if n < 0 {
            let errno = io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EFAULT);
            return Err(if errno == 0 { libc::EFAULT } else { errno });
        }
        Ok(n as usize)
    }

    /// Fault-tolerant write of `src.len()` bytes starting at `offset` relative to the view.
    ///
    /// Refuses with `Err(EFAULT)` if the view is read-only or the range is out of bounds.
    pub fn write(&self, offset: u64, src: &[u8]) -> Result<usize, i32> {
        if !self.writable {
            return Err(libc::EFAULT);
        }
        let off = usize::try_from(offset).map_err(|_| libc::EFAULT)?;
        let end = off.checked_add(src.len()).ok_or(libc::EFAULT)?;
        if end > self.len {
            return Err(libc::EFAULT);
        }
        if src.is_empty() {
            return Ok(0);
        }

        // SAFETY: `off <= end <= self.len <= self.map_len`, so `self.ptr + off` stays
        // within the mapped allocation.
        let remote_addr = unsafe { self.ptr.cast::<u8>().add(off) }.cast::<c_void>();
        let local_iov = libc::iovec {
            iov_base: src.as_ptr().cast_mut().cast(),
            iov_len: src.len(),
        };
        let remote_iov = libc::iovec {
            iov_base: remote_addr,
            iov_len: src.len(),
        };

        // SAFETY: `local_iov` points to valid readable memory `src` of length `src.len()`,
        // and `remote_iov` points within our own writable `MAP_SHARED` mapping; the kernel
        // handles any underlying page faults and returns `EFAULT` (or a short count) safely.
        let n =
            unsafe { libc::process_vm_writev(libc::getpid(), &local_iov, 1, &remote_iov, 1, 0) };
        if n < 0 {
            let errno = io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EFAULT);
            return Err(if errno == 0 { libc::EFAULT } else { errno });
        }
        Ok(n as usize)
    }
}

impl Drop for DeviceMemoryView {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.map_len` were obtained from `libc::mmap` in `map`
        // and are unmapped exactly once here.
        unsafe {
            let _ = libc::munmap(self.ptr, self.map_len);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;
    use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};

    use super::DeviceMemoryView;

    fn make_memfd(size: usize) -> OwnedFd {
        let name = CString::new("rvisor-device-view-test").unwrap();
        // SAFETY: Valid NUL-terminated name, `MFD_CLOEXEC` flag.
        let raw = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        assert!(raw >= 0, "memfd_create failed");
        // SAFETY: `raw` is a freshly created owned fd.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: `fd` is valid and `size` fits in `off_t`.
        let rc = unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) };
        assert_eq!(rc, 0, "ftruncate failed");
        fd
    }

    #[test]
    fn read_write_and_cross_mapping_visibility() {
        let fd = make_memfd(8192);
        let view_a = DeviceMemoryView::map(fd.as_fd(), 0, 8192, true, None).unwrap();
        let view_b = DeviceMemoryView::map(fd.as_fd(), 0, 8192, false, None).unwrap();

        assert_eq!(view_a.len(), 8192);
        assert!(view_a.is_writable());
        assert!(!view_b.is_writable());

        let payload = b"hello device memory across mappings!";
        assert_eq!(view_a.write(4090, payload), Ok(payload.len()));

        let mut readback = vec![0u8; payload.len()];
        assert_eq!(view_b.read(4090, &mut readback), Ok(payload.len()));
        assert_eq!(readback, payload);

        // Read-only view refuses writes with EFAULT.
        assert_eq!(view_b.write(0, payload), Err(libc::EFAULT));
    }

    #[test]
    fn out_of_bounds_and_zero_len_checks() {
        let fd = make_memfd(4096);
        assert_eq!(
            DeviceMemoryView::map(fd.as_fd(), 0, 0, true, None).unwrap_err(),
            libc::EINVAL
        );
        assert_eq!(
            DeviceMemoryView::map(fd.as_fd(), 0, 4096, true, Some(0)).unwrap_err(),
            libc::EINVAL
        );

        let view = DeviceMemoryView::map(fd.as_fd(), 0, 4096, true, None).unwrap();
        let mut buf = [0u8; 16];
        assert_eq!(view.read(4090, &mut buf), Err(libc::EFAULT));
        assert_eq!(view.write(4090, &buf), Err(libc::EFAULT));
        assert_eq!(view.read(u64::MAX, &mut buf), Err(libc::EFAULT));
        assert_eq!(view.write(u64::MAX, &buf), Err(libc::EFAULT));
        // Empty slice within bounds succeeds with 0.
        assert_eq!(view.read(4096, &mut []), Ok(0));
        assert_eq!(view.write(4096, &[]), Ok(0));
    }

    #[test]
    fn truncated_backing_returns_efault_or_short_copy_without_sigbus() {
        // Map 2 pages, then truncate the memfd to 1 page so the second page would SIGBUS
        // on a direct dereference.
        let fd = make_memfd(8192);
        let view = DeviceMemoryView::map(fd.as_fd(), 0, 8192, true, None).unwrap();
        assert_eq!(view.write(4092, &[0x11, 0x22, 0x33, 0x44]), Ok(4));

        // SAFETY: `fd` is a valid memfd; shrinking to 1 page unbacks page 1.
        let rc = unsafe { libc::ftruncate(fd.as_raw_fd(), 4096) };
        assert_eq!(rc, 0);

        // Reading or writing directly in the truncated page must return EFAULT (no SIGBUS).
        let mut buf = [0u8; 16];
        assert_eq!(view.read(4096, &mut buf), Err(libc::EFAULT));
        assert_eq!(view.write(4096, &buf), Err(libc::EFAULT));

        // Spanning the boundary (4 bytes in backed page 0 + 4 bytes in truncated page 1)
        // copies the backed prefix (4 bytes) without crashing.
        let mut span = [0u8; 8];
        let n = view.read(4092, &mut span).unwrap();
        assert_eq!(n, 4);
        assert_eq!(&span[..4], &[0x11, 0x22, 0x33, 0x44]);
    }
}
