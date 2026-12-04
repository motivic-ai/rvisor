//! Rule H1: process-wide [`Host`] trait and singleton accessors.
//!
//! Kernel crates (`rvisor-kernel-abi` through `rvisor-kernel-sys`) reach host
//! operating system services exclusively through [`Host`]. The implementation
//! (e.g. `LinuxHost` in `rvisor-kernel-platform`, or a portable/mock host in
//! tests) is installed once at process startup via [`init_host`] rather than
//! threaded as a generic type parameter through every kernel signature.
//!
//! Under `#[cfg(any(test, feature = "test-host"))]`, tests may install a
//! per-thread scoped override via [`enter_scoped_host`] or [`with_scoped_host`]
//! so parallel tests inside a single binary can run independent host instances
//! and account for their own regions without interfering with one another.

#[cfg(any(test, feature = "test-host"))]
use core::marker::PhantomData;
#[cfg(any(test, feature = "test-host"))]
use std::cell::Cell;
use std::sync::OnceLock;

use rvisor_kernel_abi::errno::Errno;

/// Opaque identifier for a host-managed memory region (private anonymous,
/// shareable backing, or read-only file-backed).
///
/// One ID type names private anonymous regions ([`Host::alloc_region`]),
/// shareable guest backing regions ([`Host::alloc_backing`]), and read-only
/// file-backed regions ([`Host::map_readonly_private`]). Passing a private
/// anonymous region ID from [`Host::alloc_region`] to [`crate::Platform::map`]
/// MUST fail with [`crate::PlatformError::InvalidArgument`]; shareable backing
/// regions from [`Host::alloc_backing`] and read-only file-backed regions from
/// [`Host::map_readonly_private`] (or registered read-only sources) are accepted.
///
/// Plain integer data (never a table handle) so `rvisor-kernel-core` stays
/// below `rvisor-kernel-table`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(transparent)]
pub struct RegionId(pub u64);

/// Descriptor of a contiguous host virtual memory region returned by [`Host`].
///
/// `base` is stored as `usize` so this descriptor remains plain `Send + Sync`
/// data in `#![forbid(unsafe_code)]` crates; `rvisor-kernel-table` and
/// `rvisor-kernel-frames` convert it to raw pointers inside their own `unsafe`
/// internals.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct HostRegion {
    pub id: RegionId,
    pub base: usize,
    pub len: usize,
}

/// Errors returned by [`Host`] operations.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum HostError {
    OutOfMemory,
    InvalidArgument,
    NotFound,
    Unsupported,
    Io(i32),
}

impl HostError {
    /// Convert this host boundary error into a positive Linux [`Errno`].
    ///
    /// Guarantees a non-zero errno: [`HostError::Io`] values `<= 0` map to
    /// [`Errno::EIO`] so callers can never accidentally synthesize `Errno(0)`.
    #[inline]
    pub const fn to_errno(self) -> Errno {
        match self {
            Self::OutOfMemory => Errno::ENOMEM,
            Self::InvalidArgument => Errno::EINVAL,
            Self::NotFound => Errno::ENOENT,
            Self::Unsupported => Errno::EOPNOTSUPP,
            Self::Io(raw) if raw > 0 => Errno(raw),
            Self::Io(_) => Errno::EIO,
        }
    }
}

impl core::fmt::Display for HostError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::OutOfMemory => write!(f, "host out of memory"),
            Self::InvalidArgument => write!(f, "invalid host argument"),
            Self::NotFound => write!(f, "host resource not found"),
            Self::Unsupported => write!(f, "host operation unsupported"),
            Self::Io(e) => write!(f, "host I/O error (errno {e})"),
        }
    }
}

impl std::error::Error for HostError {}

/// Error returned if [`init_host`] is called more than once in the same process.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct HostInitError;

impl core::fmt::Display for HostInitError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "process-wide rvisor Host has already been initialized")
    }
}

impl std::error::Error for HostInitError {}

/// Host operating-system boundary for all kernel crates (`abi`..`sys`).
pub trait Host: Send + Sync + 'static {
    /// Host operating system page size in bytes.
    fn page_size(&self) -> usize;

    /// Allocate a zero-initialized private read/write anonymous region of at least
    /// `len` bytes for kernel-internal memory (such as `rvisor-kernel-table` chunks).
    ///
    /// Private regions consume no host file descriptor and MUST be rejected if
    /// passed to [`crate::Platform::map`].
    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError>;

    /// `true` if [`Self::alloc_region`] always returns freshly zero-filled pages
    /// (e.g. new anonymous mappings), so callers may skip writing zeroes and leave
    /// untouched pages unfaulted. Defaults to `false`.
    fn alloc_region_zero_filled(&self) -> bool {
        false
    }

    /// Allocate a zero-initialized shareable read/write guest backing region of at
    /// least `len` bytes (e.g., `memfd_create` mapped `MAP_SHARED` on Linux).
    ///
    /// Shareable backing regions are the regions accepted by [`crate::Platform::map`]
    /// via [`crate::ExtentRun`].
    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError>;

    /// Allocate a zero-initialized shareable read/write guest backing region of at
    /// least `len` bytes with 2 MiB virtual-address alignment and an advisory
    /// `MADV_HUGEPAGE` hint when supported by the host OS.
    ///
    /// Intended strictly for large, known-dense regions (such as multi-GiB GPU
    /// checkpoint backing slabs) so sparse 4 KiB workloads keep their default
    /// page granularity. Defaults to [`Self::alloc_backing`].
    fn alloc_backing_hugepage(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_backing(len)
    }

    /// Map `len` bytes at `offset` from read-only source `source_id` privately
    /// (copy-on-write in the warden) while remaining backed by the registered
    /// read-only source fd so [`crate::Platform::map`] may map it without ever
    /// modifying the underlying file (stub-process backends map it `MAP_PRIVATE`;
    /// hypervisor backends without per-mapping private CoW may reject writable
    /// mappings of read-only file sources).
    fn map_readonly_private(
        &self,
        source_id: u64,
        offset: u64,
        len: usize,
    ) -> Result<HostRegion, HostError>;

    /// Release a region previously returned by [`Self::alloc_region`],
    /// [`Self::alloc_backing`], or [`Self::map_readonly_private`].
    fn release_region(&self, region: RegionId) -> Result<(), HostError>;

    /// Advise the host OS to discard backing pages for `page_count` 4 KiB pages
    /// starting at `page_offset` inside `region` (e.g., `MADV_DONTNEED` for
    /// private anonymous table chunks or `FALLOC_FL_PUNCH_HOLE` for memfd backings).
    fn discard_pages(
        &self,
        region: RegionId,
        page_offset: usize,
        page_count: usize,
    ) -> Result<(), HostError>;

    /// Query which 4 KiB pages starting at `page_offset` (for `page_count` pages)
    /// have been dirtied, writing one bit per page into `bitmap_out` (LSB of
    /// `bitmap_out[i / 64]` is page `page_offset + i`).
    ///
    /// Returns the total count of dirty pages recorded.
    fn dirty_pages(
        &self,
        region: RegionId,
        page_offset: usize,
        page_count: usize,
        bitmap_out: &mut [u64],
    ) -> Result<usize, HostError>;

    /// Advisory hint that the 2 MiB-aligned dense subrange `[offset, offset + len)`
    /// inside `region` may benefit from transparent hugepages (`MADV_HUGEPAGE`).
    ///
    /// Strictly opt-in for large known-dense slabs/allocations (`>= 2 MiB`) so sparse
    /// 4 KiB sandboxes keep baseline RSS and 4 KiB dirty-page granularity.
    /// Implementations gracefully ignore unsupported kernels (`EINVAL`) or unaligned
    /// ranges. Defaults to a no-op.
    fn advise_hugepage(&self, _region: RegionId, _offset: usize, _len: usize) {}

    /// Fill `buf` with cryptographically secure random bytes from the host OS
    /// (used for `AT_RANDOM`, `getrandom`, and clone reseeding).
    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError>;

    /// Monotonic clock reading (`CLOCK_MONOTONIC`) in nanoseconds.
    fn monotonic_nanos(&self) -> u64;

    /// Boottime clock reading (`CLOCK_BOOTTIME`, includes suspend time) in nanoseconds.
    fn boottime_nanos(&self) -> u64;

    /// Wall-clock (`CLOCK_REALTIME`) reading in nanoseconds since the Unix epoch.
    fn realtime_nanos(&self) -> u64;

    /// Write guest console output (used by G1 stdout/stderr console sink).
    fn write_console(&self, bytes: &[u8]);
}

static HOST_INSTANCE: OnceLock<&'static dyn Host> = OnceLock::new();

#[cfg(any(test, feature = "test-host"))]
thread_local! {
    static SCOPED_HOST: Cell<Option<&'static dyn Host>> = const { Cell::new(None) };
}

/// RAII guard restoring the previous thread-local scoped [`Host`] on drop.
///
/// Intentionally `!Send` and `!Sync` so it must be dropped on the same thread
/// that called [`enter_scoped_host`]. Nested guards must be dropped in LIFO order.
#[cfg(any(test, feature = "test-host"))]
#[must_use = "ScopedHostGuard restores the previous Host immediately when dropped"]
pub struct ScopedHostGuard {
    prev: Option<&'static dyn Host>,
    _not_send: PhantomData<*const ()>,
}

#[cfg(any(test, feature = "test-host"))]
impl Drop for ScopedHostGuard {
    fn drop(&mut self) {
        let _ = SCOPED_HOST.try_with(|slot| slot.set(self.prev));
    }
}

/// Install a thread-local scoped [`Host`] override consulted before the process-wide
/// singleton on the current thread. Restores the previous override when dropped.
///
/// Nested guards must be dropped in LIFO order on the installing thread.
#[cfg(any(test, feature = "test-host"))]
#[must_use = "ScopedHostGuard restores the previous Host immediately when dropped"]
pub fn enter_scoped_host(instance: &'static dyn Host) -> ScopedHostGuard {
    let prev = SCOPED_HOST.with(|slot| slot.replace(Some(instance)));
    ScopedHostGuard {
        prev,
        _not_send: PhantomData,
    }
}

/// Execute `f` with `instance` installed as the thread-local scoped [`Host`] override.
#[cfg(any(test, feature = "test-host"))]
pub fn with_scoped_host<R>(instance: &'static dyn Host, f: impl FnOnce() -> R) -> R {
    let _guard = enter_scoped_host(instance);
    f()
}

/// Install the process-wide [`Host`] implementation. May succeed at most once.
pub fn init_host(instance: &'static dyn Host) -> Result<(), HostInitError> {
    HOST_INSTANCE.set(instance).map_err(|_| HostInitError)
}

/// Return the active [`Host`] implementation if initialized (consulting any
/// thread-local test override before the process-wide singleton).
pub fn try_host() -> Option<&'static dyn Host> {
    #[cfg(any(test, feature = "test-host"))]
    if let Some(scoped) = SCOPED_HOST.try_with(Cell::get).ok().flatten() {
        return Some(scoped);
    }
    HOST_INSTANCE.get().copied()
}

/// Return the active [`Host`] implementation, panicking with a clear message if
/// neither a scoped override nor [`init_host`] has been installed yet.
pub fn host() -> &'static dyn Host {
    try_host().expect("rvisor_kernel_core::init_host must be called before using kernel crates")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestHost(u64);

    impl Host for TestHost {
        fn page_size(&self) -> usize {
            4096
        }
        fn alloc_region(&self, _len: usize) -> Result<HostRegion, HostError> {
            Err(HostError::Unsupported)
        }
        fn alloc_backing(&self, _len: usize) -> Result<HostRegion, HostError> {
            Err(HostError::Unsupported)
        }
        fn map_readonly_private(
            &self,
            _source_id: u64,
            _offset: u64,
            _len: usize,
        ) -> Result<HostRegion, HostError> {
            Err(HostError::Unsupported)
        }
        fn release_region(&self, _region: RegionId) -> Result<(), HostError> {
            Err(HostError::Unsupported)
        }
        fn discard_pages(
            &self,
            _region: RegionId,
            _page_offset: usize,
            _page_count: usize,
        ) -> Result<(), HostError> {
            Err(HostError::Unsupported)
        }
        fn dirty_pages(
            &self,
            _region: RegionId,
            _page_offset: usize,
            _page_count: usize,
            _bitmap_out: &mut [u64],
        ) -> Result<usize, HostError> {
            Err(HostError::Unsupported)
        }
        fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
            buf.fill(self.0 as u8);
            Ok(())
        }
        fn monotonic_nanos(&self) -> u64 {
            self.0
        }
        fn boottime_nanos(&self) -> u64 {
            self.0
        }
        fn realtime_nanos(&self) -> u64 {
            self.0
        }
        fn write_console(&self, _bytes: &[u8]) {}
    }

    #[test]
    fn scoped_host_overrides_nest_and_isolate_threads() {
        static OUTER: TestHost = TestHost(100);
        static INNER: TestHost = TestHost(200);
        static OTHER: TestHost = TestHost(300);

        assert!(try_host().is_none());
        with_scoped_host(&OUTER, || {
            assert_eq!(host().monotonic_nanos(), 100);
            let other_seen = std::thread::spawn(|| {
                assert!(try_host().is_none());
                with_scoped_host(&OTHER, || host().monotonic_nanos())
            })
            .join()
            .unwrap();
            assert_eq!(other_seen, 300);

            with_scoped_host(&INNER, || {
                assert_eq!(host().monotonic_nanos(), 200);
            });
            assert_eq!(host().monotonic_nanos(), 100);

            // Unwinding past `with_scoped_host` must restore the outer override.
            let panicked = std::panic::catch_unwind(|| {
                with_scoped_host(&INNER, || {
                    assert_eq!(host().monotonic_nanos(), 200);
                    panic!("deliberate unwind test");
                });
            });
            assert!(panicked.is_err());
            assert_eq!(host().monotonic_nanos(), 100);
        });
        assert!(try_host().is_none());
    }

    #[test]
    fn host_error_to_errno_is_always_positive_and_consistent() {
        assert_eq!(HostError::OutOfMemory.to_errno(), Errno::ENOMEM);
        assert_eq!(HostError::InvalidArgument.to_errno(), Errno::EINVAL);
        assert_eq!(HostError::NotFound.to_errno(), Errno::ENOENT);
        assert_eq!(HostError::Unsupported.to_errno(), Errno::EOPNOTSUPP);
        assert_eq!(HostError::Io(Errno::EAGAIN.0).to_errno(), Errno::EAGAIN);
        assert_eq!(HostError::Io(0).to_errno(), Errno::EIO);
        assert_eq!(HostError::Io(-1).to_errno(), Errno::EIO);
        assert_eq!(HostError::Io(i32::MIN).to_errno(), Errno::EIO);
    }
}
