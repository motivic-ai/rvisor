//! Linux [`Host`] implementation backed by `memfd_create`, `mmap`, and `/proc/self/pagemap`.
//!
//! Compiles and runs natively on both `aarch64` and `x86_64` Linux with zero
//! external crate dependencies.

use std::collections::HashMap;
use std::fs::File;
use std::os::unix::io::{AsRawFd, IntoRawFd};
use std::path::Path;
use std::sync::atomic::{AtomicI32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_PRIVATE, MAP_SHARED, PROT_READ, PROT_WRITE};
use rvisor_kernel_abi::time::{CLOCK_BOOTTIME, CLOCK_MONOTONIC, CLOCK_REALTIME};
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId};

use crate::sys;

use super::{BackingEntry, BackingRegistry, ConsoleSink, OwnedFd, RegionKind, clear_bitmap_range};

const GUEST_PAGE_SIZE: usize = 4096;

// Linux `/proc/self/pagemap` 64-bit entry flags (`Documentation/admin-guide/mm/pagemap.rst`).
const PM_FILE_OR_SHMEM: u64 = 1u64 << 61;
const PM_SWAPPED: u64 = 1u64 << 62;
const PM_PRESENT: u64 = 1u64 << 63;

/// Number of pagemap entries read per `pread64` batch (1024 entries = 8 KiB = 4 MiB on 4K pages).
const PAGEMAP_BATCH_ENTRIES: usize = 1024;

/// Linux 6.7+ `PAGEMAP_SCAN` ioctl (`_IOWR('f', 16, struct pm_scan_arg)`).
const PAGEMAP_SCAN: usize = 0xc060_6610;
const PAGE_IS_PRESENT: u64 = 1 << 3;
const PAGE_IS_SWAPPED: u64 = 1 << 4;
const PAGEMAP_SCAN_VEC_LEN: usize = 256;

const SCAN_STATE_UNKNOWN: u8 = 0;
const SCAN_STATE_SUPPORTED: u8 = 1;
const SCAN_STATE_UNSUPPORTED: u8 = 2;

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

struct OwnedRegion {
    base: usize,
    len: usize,
    kind: RegionKind,
    fd_offset: u64,
    source_id: Option<u64>,
    /// Keeps the backing file descriptor open for the lifetime of fd-backed regions
    /// (`SharedMemfd` and `PrivateFile`). `None` for fd-free `PrivateAnon` regions.
    fd: Option<Arc<OwnedFd>>,
    /// Serializes `lseek(SEEK_DATA / SEEK_HOLE)` calls on the same `SharedMemfd`
    /// descriptor so concurrent `dirty_pages` callers never race on `f_pos`.
    seek_lock: Mutex<()>,
}

/// Exported fd-backed [`LinuxHost`] region for Blue -> Green live handover.
///
/// Covers `RegionKind::SharedMemfd` and `RegionKind::PrivateFile` regions.
/// `RegionKind::PrivateAnon` regions are not fd-backed and cannot be mapped into a
/// stub process, so they are skipped by [`LinuxHost::export_regions`].
#[derive(Debug)]
pub struct ExportedRegion {
    pub region_id: RegionId,
    pub kind: RegionKind,
    pub fd_offset: u64,
    pub len: u64,
    pub source_id: Option<u64>,
    pub fd: std::os::fd::OwnedFd,
}

struct ReadonlySource {
    fd: Arc<OwnedFd>,
    _len: usize,
}

/// Linux implementation of [`rvisor_kernel_core::Host`].
///
/// - [`Host::alloc_region`] maps private zero-initialized anonymous memory
///   (`MAP_PRIVATE | MAP_ANONYMOUS`) consuming zero host file descriptors; it is
///   not registered in [`BackingRegistry`] and is rejected by `Platform::map`.
/// - [`Host::alloc_backing`] creates a zero-initialized `memfd` (`MFD_CLOEXEC`),
///   sizes it with `ftruncate`, maps it `MAP_SHARED | PROT_READ | PROT_WRITE`,
///   and registers it under `region.id` in [`BackingRegistry`].
/// - [`LinuxHost::register_readonly_file`] / [`LinuxHost::register_readonly_path`]
///   registers read-only file descriptors so [`Host::map_readonly_private`] maps
///   them copy-on-write (`MAP_PRIVATE`) without modifying the underlying file.
/// - [`Host::dirty_pages`] uses a Linux 6.5+ `cachestat(2)` + `PAGEMAP_SCAN`
///   hybrid with `lseek(SEEK_DATA / SEEK_HOLE)` fallback for `SharedMemfd` (so
///   cross-mapping stub writes and swapped-out shmem pages are never missed),
///   Linux 6.7+ `PAGEMAP_SCAN` ioctl for `PrivateAnon` on 4 KiB-page hosts
///   (cached runtime fallback to batched `pread64`), and batched `pread64` for
///   `PrivateFile`. See `BENCHMARKS.md`.
pub struct LinuxHost {
    registry: Arc<BackingRegistry>,
    page_size: usize,
    regions: RwLock<HashMap<RegionId, OwnedRegion>>,
    sources: RwLock<HashMap<u64, ReadonlySource>>,
    pagemap_fd: AtomicI32,
    pagemap_scan_state: AtomicU8,
    cachestat_state: AtomicU8,
    console_sink: RwLock<Option<ConsoleSink>>,
}

impl Default for LinuxHost {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxHost {
    /// Create a new [`LinuxHost`] wired to the global [`BackingRegistry`].
    pub fn new() -> Self {
        Self::with_registry(BackingRegistry::global())
    }

    /// Create a new [`LinuxHost`] using a specific [`BackingRegistry`].
    pub fn with_registry(registry: Arc<BackingRegistry>) -> Self {
        Self {
            registry,
            page_size: sys::host_page_size(),
            regions: RwLock::new(HashMap::new()),
            sources: RwLock::new(HashMap::new()),
            pagemap_fd: AtomicI32::new(-1),
            pagemap_scan_state: AtomicU8::new(SCAN_STATE_UNKNOWN),
            cachestat_state: AtomicU8::new(SCAN_STATE_UNKNOWN),
            console_sink: RwLock::new(None),
        }
    }

    /// Configure a custom console output sink (defaults to `stderr`, fd 2).
    pub fn with_console_sink(self, sink: ConsoleSink) -> Self {
        *self.console_sink.write().unwrap_or_else(|e| e.into_inner()) = Some(sink);
        self
    }

    /// Replace the console output sink dynamically.
    pub fn set_console_sink(&self, sink: Option<ConsoleSink>) {
        *self.console_sink.write().unwrap_or_else(|e| e.into_inner()) = sink;
    }

    /// Force the `< 6.7` / `ENOTTY` batched `pread64` fallback path in
    /// [`Host::dirty_pages`] by pre-marking `PAGEMAP_SCAN` unsupported.
    /// Intended for fallback-path parity testing on Linux 6.7+ hosts.
    #[cfg(test)]
    fn with_pagemap_scan_disabled(self) -> Self {
        self.pagemap_scan_state
            .store(SCAN_STATE_UNSUPPORTED, Ordering::Relaxed);
        self
    }

    /// Force the `< 6.5` / `ENOSYS` `lseek(SEEK_DATA / SEEK_HOLE)` fallback path
    /// for `SharedMemfd` in [`Host::dirty_pages`] by pre-marking `cachestat(2)`
    /// unsupported. Intended for fallback-path parity testing on Linux 6.5+ hosts.
    #[cfg(test)]
    fn with_cachestat_disabled(self) -> Self {
        self.cachestat_state
            .store(SCAN_STATE_UNSUPPORTED, Ordering::Relaxed);
        self
    }

    /// Return whether this [`LinuxHost`] instance has confirmed `PAGEMAP_SCAN`
    /// support (`true`) or not (`false`). Intended for tests.
    #[cfg(test)]
    fn pagemap_scan_supported(&self) -> bool {
        self.pagemap_scan_state.load(Ordering::Relaxed) == SCAN_STATE_SUPPORTED
    }

    /// Return the [`BackingRegistry`] associated with this host.
    pub fn registry(&self) -> Arc<BackingRegistry> {
        Arc::clone(&self.registry)
    }

    /// Register a read-only [`File`] descriptor for use with [`Host::map_readonly_private`]
    /// and read-only/private `Platform::map` backings (`RegionId(source_id)`).
    ///
    /// Rejects descriptors not opened `O_RDONLY`, so no mapping of the source can write
    /// through to the file.
    pub fn register_readonly_file(&self, file: File) -> Result<u64, HostError> {
        let flags = sys::fcntl_getfl(file.as_raw_fd()).map_err(errno_to_host)?;
        if flags & sys::O_ACCMODE != sys::O_RDONLY {
            return Err(HostError::InvalidArgument);
        }
        let meta = file.metadata().map_err(io_err_to_host)?;
        let file_len = usize::try_from(meta.len()).map_err(|_| HostError::InvalidArgument)?;
        let raw_fd = file.into_raw_fd();
        let owned_fd = Arc::new(OwnedFd::new(raw_fd));
        let source_id = BackingRegistry::next_id();

        let mut sources = self.sources.write().unwrap_or_else(|e| e.into_inner());
        self.registry.register_owned(
            RegionId(source_id),
            BackingEntry {
                fd: raw_fd,
                fd_offset: 0,
                base: 0,
                len: file_len,
                kind: RegionKind::PrivateFile,
            },
            Some(Arc::clone(&owned_fd)),
        );
        sources.insert(
            source_id,
            ReadonlySource {
                fd: owned_fd,
                _len: file_len,
            },
        );
        Ok(source_id)
    }

    /// Open `path` read-only and register it via [`Self::register_readonly_file`].
    pub fn register_readonly_path(&self, path: &Path) -> Result<u64, HostError> {
        let file = File::open(path).map_err(io_err_to_host)?;
        self.register_readonly_file(file)
    }

    /// Unregister a previously registered read-only file source.
    ///
    /// Existing private mappings created from this source retain their own
    /// reference to the underlying descriptor until released.
    pub fn unregister_source(&self, source_id: u64) -> Result<(), HostError> {
        let mut sources = self.sources.write().unwrap_or_else(|e| e.into_inner());
        let removed = sources.remove(&source_id);
        if removed.is_none() {
            return Err(HostError::NotFound);
        }
        self.registry.unregister(RegionId(source_id));
        Ok(())
    }

    /// Export all fd-backed regions (`SharedMemfd` and `PrivateFile`) by duplicating
    /// their descriptors with `F_DUPFD_CLOEXEC`, sorted by `region_id`.
    ///
    /// `PrivateAnon` regions have no underlying descriptor and are never mappable into
    /// a stub, so they are omitted.
    pub fn export_regions(&self) -> Result<Vec<ExportedRegion>, HostError> {
        use std::os::fd::FromRawFd;

        let regions = self.regions.read().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for (&region_id, owned) in &*regions {
            if owned.kind == RegionKind::PrivateAnon {
                continue;
            }
            let Some(ref fd_arc) = owned.fd else {
                continue;
            };
            let dup = sys::fcntl_dupfd_cloexec(fd_arc.as_raw_fd()).map_err(errno_to_host)?;
            // SAFETY: `fcntl(F_DUPFD_CLOEXEC)` returned a fresh owned file descriptor.
            let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(dup) };
            out.push(ExportedRegion {
                region_id,
                kind: owned.kind,
                fd_offset: owned.fd_offset,
                len: owned.len as u64,
                source_id: owned.source_id,
                fd,
            });
        }
        out.sort_unstable_by_key(|r| r.region_id.0);
        Ok(out)
    }

    /// Import an [`ExportedRegion`] into this [`LinuxHost`] and its [`BackingRegistry`]
    /// under its exact `region_id`.
    ///
    /// Maps `MAP_SHARED` for `RegionKind::SharedMemfd` and `MAP_PRIVATE` for
    /// `RegionKind::PrivateFile`, fails closed with `HostError::Io(EEXIST)` on
    /// `RegionId` collision, and advances the global ID generator past `region_id` so
    /// subsequent allocations never collide.
    pub fn import_region(&self, exported: ExportedRegion) -> Result<HostRegion, HostError> {
        let len = usize::try_from(exported.len).map_err(|_| HostError::InvalidArgument)?;
        if exported.region_id.0 == 0
            || len == 0
            || !len.is_multiple_of(self.page_size)
            || !exported.fd_offset.is_multiple_of(self.page_size as u64)
        {
            return Err(HostError::InvalidArgument);
        }
        let end_off = exported
            .fd_offset
            .checked_add(exported.len)
            .ok_or(HostError::InvalidArgument)?;
        if i64::try_from(end_off).is_err() {
            return Err(HostError::InvalidArgument);
        }
        let map_flags = match exported.kind {
            RegionKind::SharedMemfd => MAP_SHARED as usize,
            RegionKind::PrivateFile => {
                let flags = sys::fcntl_getfl(exported.fd.as_raw_fd()).map_err(errno_to_host)?;
                if flags & sys::O_ACCMODE != sys::O_RDONLY {
                    return Err(HostError::InvalidArgument);
                }
                MAP_PRIVATE as usize
            }
            RegionKind::PrivateAnon => return Err(HostError::InvalidArgument),
        };

        // Fail fast on collision before creating a host mapping.
        {
            let regions = self.regions.read().unwrap_or_else(|e| e.into_inner());
            if regions.contains_key(&exported.region_id)
                || self.registry.get(exported.region_id).is_some()
            {
                return Err(HostError::Io(Errno::EEXIST.raw()));
            }
        }

        let raw_fd = exported.fd.as_raw_fd();
        // SAFETY: `addr == 0` requests a fresh kernel-chosen mapping of the transferred fd.
        let base = unsafe {
            sys::mmap(
                0,
                len,
                (PROT_READ | PROT_WRITE) as usize,
                map_flags,
                raw_fd,
                exported.fd_offset,
            )
        }
        .map_err(errno_to_host)?;

        if exported.kind == RegionKind::PrivateFile {
            // SAFETY: `[base, base + len)` was just mapped above.
            let _ = unsafe { sys::madvise(base, len, sys::MADV_NOHUGEPAGE) };
        }

        let mut regions = self.regions.write().unwrap_or_else(|e| e.into_inner());
        if regions.contains_key(&exported.region_id) {
            // SAFETY: Unmap the mapping we just created on race collision.
            let _ = unsafe { sys::munmap(base, len) };
            return Err(HostError::Io(Errno::EEXIST.raw()));
        }

        let owned_fd = Arc::new(OwnedFd::new(exported.fd.into_raw_fd()));
        if !self.registry.try_register_owned(
            exported.region_id,
            BackingEntry {
                fd: owned_fd.as_raw_fd(),
                fd_offset: exported.fd_offset,
                base,
                len,
                kind: exported.kind,
            },
            Some(Arc::clone(&owned_fd)),
        ) {
            // SAFETY: Unmap the mapping we just created on registry collision.
            let _ = unsafe { sys::munmap(base, len) };
            return Err(HostError::Io(Errno::EEXIST.raw()));
        }
        regions.insert(
            exported.region_id,
            OwnedRegion {
                base,
                len,
                kind: exported.kind,
                fd_offset: exported.fd_offset,
                source_id: exported.source_id,
                fd: Some(owned_fd),
                seek_lock: Mutex::new(()),
            },
        );
        BackingRegistry::reserve_id_up_to(exported.region_id.0);
        if let Some(sid) = exported.source_id {
            BackingRegistry::reserve_id_up_to(sid);
        }

        Ok(HostRegion {
            id: exported.region_id,
            base,
            len,
        })
    }

    /// Return (opening lazily on first call) the `/proc/self/pagemap` fd.
    fn get_pagemap_fd(&self) -> Result<i32, HostError> {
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
}

impl Drop for LinuxHost {
    fn drop(&mut self) {
        {
            let mut regions = self.regions.write().unwrap_or_else(|e| e.into_inner());
            for (id, owned) in regions.drain() {
                if owned.kind != RegionKind::PrivateAnon {
                    self.registry.unregister(id);
                }
                // SAFETY: `owned.base` / `owned.len` came from `sys::mmap` and
                // no live references remain once the host is being dropped.
                let _ = unsafe { sys::munmap(owned.base, owned.len) };
                drop(owned);
            }
        }
        {
            let mut sources = self.sources.write().unwrap_or_else(|e| e.into_inner());
            for (id, src) in sources.drain() {
                self.registry.unregister(RegionId(id));
                drop(src);
            }
        }
        let pm_fd = self.pagemap_fd.swap(-1, Ordering::AcqRel);
        if pm_fd >= 0 {
            let _ = sys::close(pm_fd);
        }
    }
}

impl Host for LinuxHost {
    fn page_size(&self) -> usize {
        self.page_size
    }

    fn alloc_region_zero_filled(&self) -> bool {
        true
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let aligned_len = len
            .checked_next_multiple_of(self.page_size)
            .ok_or(HostError::InvalidArgument)?;

        // SAFETY: `addr == 0` requests a fresh private anonymous kernel mapping.
        let base = unsafe {
            sys::mmap(
                0,
                aligned_len,
                (PROT_READ | PROT_WRITE) as usize,
                (MAP_PRIVATE | MAP_ANONYMOUS) as usize,
                -1,
                0,
            )
        }
        .map_err(errno_to_host)?;

        // Prevent Linux `transparent_hugepage/enabled = [always]` (e.g., Linux 6.12
        // LinuxKit arm64) from silently faulting 2 MiB THPs on single-page touches,
        // which inflates sparse RSS and `dirty_pages` bitmaps 512x. Ignore `EINVAL`
        // on kernels built without `CONFIG_TRANSPARENT_HUGEPAGE`.
        // SAFETY: `[base, base + aligned_len)` was just mapped above.
        let _ = unsafe { sys::madvise(base, aligned_len, sys::MADV_NOHUGEPAGE) };

        let id = RegionId(BackingRegistry::next_id());
        self.regions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                id,
                OwnedRegion {
                    base,
                    len: aligned_len,
                    kind: RegionKind::PrivateAnon,
                    fd_offset: 0,
                    source_id: None,
                    fd: None,
                    seek_lock: Mutex::new(()),
                },
            );

        Ok(HostRegion {
            id,
            base,
            len: aligned_len,
        })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let aligned_len = len
            .checked_next_multiple_of(self.page_size)
            .ok_or(HostError::InvalidArgument)?;
        let len_i64 = i64::try_from(aligned_len).map_err(|_| HostError::InvalidArgument)?;

        let raw_fd =
            sys::memfd_create(b"rvisor-backing\0", sys::MFD_CLOEXEC).map_err(errno_to_host)?;
        let owned_fd = Arc::new(OwnedFd::new(raw_fd));

        sys::ftruncate(raw_fd, len_i64).map_err(errno_to_host)?;

        // SAFETY: `addr == 0` requests a fresh kernel-chosen mapping.
        let base = unsafe {
            sys::mmap(
                0,
                aligned_len,
                (PROT_READ | PROT_WRITE) as usize,
                MAP_SHARED as usize,
                raw_fd,
                0,
            )
        }
        .map_err(errno_to_host)?;

        let id = RegionId(BackingRegistry::next_id());
        let mut regions = self.regions.write().unwrap_or_else(|e| e.into_inner());
        self.registry.register_owned(
            id,
            BackingEntry {
                fd: raw_fd,
                fd_offset: 0,
                base,
                len: aligned_len,
                kind: RegionKind::SharedMemfd,
            },
            Some(Arc::clone(&owned_fd)),
        );
        regions.insert(
            id,
            OwnedRegion {
                base,
                len: aligned_len,
                kind: RegionKind::SharedMemfd,
                fd_offset: 0,
                source_id: None,
                fd: Some(owned_fd),
                seek_lock: Mutex::new(()),
            },
        );

        Ok(HostRegion {
            id,
            base,
            len: aligned_len,
        })
    }

    fn map_readonly_private(
        &self,
        source_id: u64,
        offset: u64,
        len: usize,
    ) -> Result<HostRegion, HostError> {
        if len == 0 || !offset.is_multiple_of(self.page_size as u64) {
            return Err(HostError::InvalidArgument);
        }
        let aligned_len = len
            .checked_next_multiple_of(self.page_size)
            .ok_or(HostError::InvalidArgument)?;
        let end_off = offset
            .checked_add(aligned_len as u64)
            .ok_or(HostError::InvalidArgument)?;
        if i64::try_from(end_off).is_err() {
            return Err(HostError::InvalidArgument);
        }

        let fd_arc = {
            let sources = self.sources.read().unwrap_or_else(|e| e.into_inner());
            sources
                .get(&source_id)
                .map(|s| Arc::clone(&s.fd))
                .ok_or(HostError::NotFound)?
        };
        let raw_fd = fd_arc.as_raw_fd();

        // SAFETY: `addr == 0` requests a fresh kernel-chosen `MAP_PRIVATE` mapping.
        let base = unsafe {
            sys::mmap(
                0,
                aligned_len,
                (PROT_READ | PROT_WRITE) as usize,
                MAP_PRIVATE as usize,
                raw_fd,
                offset,
            )
        }
        .map_err(errno_to_host)?;

        // Keep CoW dirty-page granularity at host base page size even under THP=always.
        // SAFETY: `[base, base + aligned_len)` was just mapped above.
        let _ = unsafe { sys::madvise(base, aligned_len, sys::MADV_NOHUGEPAGE) };

        let id = RegionId(BackingRegistry::next_id());
        let mut regions = self.regions.write().unwrap_or_else(|e| e.into_inner());
        self.registry.register_owned(
            id,
            BackingEntry {
                fd: raw_fd,
                fd_offset: offset,
                base,
                len: aligned_len,
                kind: RegionKind::PrivateFile,
            },
            Some(Arc::clone(&fd_arc)),
        );
        regions.insert(
            id,
            OwnedRegion {
                base,
                len: aligned_len,
                kind: RegionKind::PrivateFile,
                fd_offset: offset,
                source_id: Some(source_id),
                fd: Some(fd_arc),
                seek_lock: Mutex::new(()),
            },
        );

        Ok(HostRegion {
            id,
            base,
            len: aligned_len,
        })
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        let owned = {
            let mut regions = self.regions.write().unwrap_or_else(|e| e.into_inner());
            let owned = regions.remove(&region).ok_or(HostError::NotFound)?;
            // Deregister before unmapping or dropping the fd so no concurrent
            // `Platform::map` can discover a region being torn down.
            if owned.kind != RegionKind::PrivateAnon {
                self.registry.unregister(region);
            }
            owned
        };

        // SAFETY: `owned.base` / `owned.len` came from `sys::mmap` and the region
        // has been removed from both `self.regions` and `self.registry`.
        let unmap_res = unsafe { sys::munmap(owned.base, owned.len) };
        drop(owned);
        unmap_res.map_err(errno_to_host)
    }

    fn discard_pages(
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
                let off_i64 = i64::try_from(byte_off).map_err(|_| HostError::InvalidArgument)?;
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

    fn dirty_pages(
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

            if self.cachestat_state.load(Ordering::Relaxed) != SCAN_STATE_UNSUPPORTED
                && let Some(cs) = try_cachestat(
                    memfd,
                    byte_start as u64,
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

            return scan_memfd_seek_data(memfd, byte_start, byte_len, bitmap_out, &owned.seek_lock);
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

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        sys::getrandom(buf, 0).map_err(errno_to_host)
    }

    fn monotonic_nanos(&self) -> u64 {
        match sys::clock_gettime(CLOCK_MONOTONIC) {
            Ok(ts) => timespec_to_nanos(ts),
            Err(_) => 0,
        }
    }

    fn boottime_nanos(&self) -> u64 {
        match sys::clock_gettime(CLOCK_BOOTTIME) {
            Ok(ts) => timespec_to_nanos(ts),
            Err(_) => 0,
        }
    }

    fn realtime_nanos(&self) -> u64 {
        match sys::clock_gettime(CLOCK_REALTIME) {
            Ok(ts) => timespec_to_nanos(ts),
            Err(_) => 0,
        }
    }

    fn write_console(&self, bytes: &[u8]) {
        if let Some(sink) = self
            .console_sink
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .cloned()
        {
            sink(bytes);
        } else {
            let _ = sys::write_all(2, bytes);
        }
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
fn try_pagemap_scan(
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
fn is_pagemap_entry_dirty(entry: u64, kind: RegionKind) -> bool {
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

fn read_pagemap_exact(fd: i32, out: &mut [u64], mut offset: u64) -> Result<(), HostError> {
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

#[inline]
fn timespec_to_nanos(ts: rvisor_kernel_abi::time::Timespec) -> u64 {
    let secs = u64::try_from(ts.tv_sec).unwrap_or(0);
    let nanos = u64::try_from(ts.tv_nsec).unwrap_or(0);
    secs.saturating_mul(1_000_000_000).saturating_add(nanos)
}

fn errno_to_host(errno: i32) -> HostError {
    if errno == Errno::ENOMEM.raw() {
        HostError::OutOfMemory
    } else if errno == Errno::EINVAL.raw() {
        HostError::InvalidArgument
    } else if errno == Errno::ENOENT.raw() {
        HostError::NotFound
    } else if errno == Errno::EOPNOTSUPP.raw() || errno == Errno::ENOSYS.raw() {
        HostError::Unsupported
    } else {
        HostError::Io(errno)
    }
}

fn io_err_to_host(err: std::io::Error) -> HostError {
    if let Some(code) = err.raw_os_error() {
        return errno_to_host(code);
    }
    match err.kind() {
        std::io::ErrorKind::NotFound => HostError::NotFound,
        std::io::ErrorKind::InvalidInput => HostError::InvalidArgument,
        std::io::ErrorKind::OutOfMemory => HostError::OutOfMemory,
        _ => HostError::Io(Errno::EIO.raw()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU64;

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let pid = std::process::id();
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("rvisor-linuxhost-{tag}-{pid}-{seq}"));
            std::fs::create_dir_all(&path).expect("create isolated temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn pagemap_scan_enotty_caches_unsupported_state() {
        // Calling `try_pagemap_scan` against a non-pagemap fd (a fresh memfd) triggers a
        // real Linux kernel `ENOTTY` error on `ioctl(fd, PAGEMAP_SCAN, ...)`, exercising
        // the exact `< 6.7` / `ENOTTY` caching transition from UNKNOWN -> UNSUPPORTED
        // and verifying `clear_bitmap_range(bitmap_out, 64)` clears only word 0.
        let raw_fd =
            sys::memfd_create(b"rvisor-enotty-probe\0", sys::MFD_CLOEXEC).expect("memfd_create");
        let fd = OwnedFd::new(raw_fd);
        let state = AtomicU8::new(SCAN_STATE_UNKNOWN);
        let mut bitmap = [u64::MAX; 2];

        let res = try_pagemap_scan(fd.as_raw_fd(), 0x1000, 64, &mut bitmap, &state);
        assert_eq!(res, Ok(None), "ENOTTY ioctl must fall back cleanly to None");
        assert_eq!(
            state.load(Ordering::Relaxed),
            SCAN_STATE_UNSUPPORTED,
            "ENOTTY must cache SCAN_STATE_UNSUPPORTED"
        );
        assert_eq!(
            bitmap,
            [0, u64::MAX],
            "ENOTTY path must clear only the queried 64-bit word and leave trailing words intact"
        );
    }

    #[test]
    fn dirty_pages_pread64_fallback_matches_live_pagemap_scan_byte_for_byte() {
        let host_ps = sys::host_page_size();
        let gp_per_hp = host_ps / GUEST_PAGE_SIZE;
        assert!(gp_per_hp >= 1 && host_ps.is_multiple_of(GUEST_PAGE_SIZE));

        // Exceed `PAGEMAP_BATCH_ENTRIES` (1024) by 67 host pages so the batched `pread64`
        // loop executes multiple batches (batch 0: 1024 entries, batch 1: 67 entries) and
        // crosses both 64-bit word boundaries and the 1024-entry batch boundary.
        let n_host_pages = PAGEMAP_BATCH_ENTRIES + 67;
        let n_guest_pages = n_host_pages * gp_per_hp;
        let len = n_host_pages * host_ps;

        let registry = Arc::new(BackingRegistry::new());
        let live_host = LinuxHost::with_registry(Arc::clone(&registry));
        let fallback_host =
            LinuxHost::with_registry(Arc::clone(&registry)).with_pagemap_scan_disabled();

        let expected_for_host_pages =
            |touched_hp: &[bool], start_gp: usize, count_gp: usize| -> (usize, Vec<u64>) {
                let words = count_gp.div_ceil(64);
                let mut bm = vec![0u64; words];
                // Callers initialize `bm_live`/`bm_fb` to `u64::MAX`; `dirty_pages` clears only
                // `[0..count_gp)` and leaves trailing bits `[count_gp % 64 .. 64)` untouched.
                let rem = count_gp % 64;
                if rem != 0 {
                    bm[words - 1] = !((1u64 << rem) - 1);
                }
                let mut count = 0usize;
                for idx in 0..count_gp {
                    let gp = start_gp + idx;
                    let hp = gp / gp_per_hp;
                    if touched_hp[hp] {
                        bm[idx / 64] |= 1u64 << (idx % 64);
                        count += 1;
                    }
                }
                (count, bm)
            };

        // 1. SharedMemfd (`alloc_backing`) & PrivateAnon (`alloc_region`): clean, sparse,
        //    multi-batch subrange, strided, and dense parity + ground-truth assertions
        //    between live PAGEMAP_SCAN and the forced batched pread64 fallback.
        for is_shared in [true, false] {
            let reg_live = if is_shared {
                live_host.alloc_backing(len).expect("alloc_backing")
            } else {
                live_host.alloc_region(len).expect("alloc_region")
            };
            let reg_fb = if is_shared {
                fallback_host.alloc_backing(len).expect("alloc_backing fb")
            } else {
                fallback_host.alloc_region(len).expect("alloc_region fb")
            };

            let mut touched_hp = vec![false; n_host_pages];
            let touch_host_pages = |touched: &mut [bool], pages: &[usize]| {
                for &hp in pages {
                    touched[hp] = true;
                    // SAFETY: Both regions have `n_host_pages * host_ps` writable bytes.
                    unsafe {
                        core::ptr::write_volatile((reg_live.base + hp * host_ps) as *mut u8, 0xA5);
                        core::ptr::write_volatile((reg_fb.base + hp * host_ps) as *mut u8, 0xA5);
                    }
                }
            };

            let assert_parity_and_truth =
                |label: &str, touched: &[bool], start_gp: usize, count_gp: usize| {
                    let (exp_count, exp_bm) = expected_for_host_pages(touched, start_gp, count_gp);
                    let words = count_gp.div_ceil(64);
                    let mut bm_live = vec![u64::MAX; words];
                    let mut bm_fb = vec![u64::MAX; words];
                    let c_live = live_host
                        .dirty_pages(reg_live.id, start_gp, count_gp, &mut bm_live)
                        .expect("live dirty_pages");
                    let c_fb = fallback_host
                        .dirty_pages(reg_fb.id, start_gp, count_gp, &mut bm_fb)
                        .expect("fallback dirty_pages");
                    assert_eq!(
                        c_live, exp_count,
                        "{label} (shared={is_shared}) live count != ground truth"
                    );
                    assert_eq!(
                        c_fb, exp_count,
                        "{label} (shared={is_shared}) fallback count != ground truth"
                    );
                    assert_eq!(
                        bm_live, exp_bm,
                        "{label} (shared={is_shared}) live bitmap != ground truth"
                    );
                    assert_eq!(
                        bm_fb, exp_bm,
                        "{label} (shared={is_shared}) fallback bitmap != ground truth"
                    );
                };

            // 0% clean across all batches
            assert_parity_and_truth("clean_full", &touched_hp, 0, n_guest_pages);
            // Sparse across word boundaries AND the 1024-entry pread64 batch boundary
            touch_host_pages(
                &mut touched_hp,
                &[0, 1, 63, 64, 65, 127, 128, 1023, 1024, 1025, 1090],
            );
            assert_parity_and_truth("sparse_full", &touched_hp, 0, n_guest_pages);
            // Subrange starting mid-word and spanning across the 1024-entry batch boundary
            let sub_start = 62 * gp_per_hp;
            let sub_count = (n_host_pages - 62) * gp_per_hp;
            assert_parity_and_truth("sparse_subrange", &touched_hp, sub_start, sub_count);
            // Strided every 3rd host page across both batches
            let strided: Vec<usize> = (0..n_host_pages).step_by(3).collect();
            touch_host_pages(&mut touched_hp, &strided);
            assert_parity_and_truth("strided_full", &touched_hp, 0, n_guest_pages);
            // 100% dense across both batches
            let dense: Vec<usize> = (0..n_host_pages).collect();
            touch_host_pages(&mut touched_hp, &dense);
            assert_parity_and_truth("dense_full", &touched_hp, 0, n_guest_pages);

            live_host.release_region(reg_live.id).expect("release live");
            fallback_host.release_region(reg_fb.id).expect("release fb");
        }

        // Confirm fallback_host never flipped to supported!
        assert!(!fallback_host.pagemap_scan_supported());

        // 2. PrivateFile (`map_readonly_private`): verify clean reads report 0 dirty pages
        //    and CoW-dirtied writes (after `mprotect(PROT_READ | PROT_WRITE)`) report exact
        //    ground-truth dirty counts and bitmaps on both live and fallback hosts.
        let tmp = TempDir::new("pfile-parity");
        let file_path = tmp.0.join("backing.bin");
        let file_host_pages = 65usize;
        let file_guest_pages = file_host_pages * gp_per_hp;
        let file_len = file_host_pages * host_ps;
        {
            let mut f = File::create(&file_path).expect("create backing file");
            f.write_all(&vec![0x5Au8; file_len]).expect("write backing");
            f.sync_all().expect("sync backing");
        }
        let src_live = live_host
            .register_readonly_file(File::open(&file_path).expect("open live"))
            .expect("register live");
        let src_fb = fallback_host
            .register_readonly_file(File::open(&file_path).expect("open fb"))
            .expect("register fb");
        let r_live = live_host
            .map_readonly_private(src_live, 0, file_len)
            .expect("map_readonly_private live");
        let r_fb = fallback_host
            .map_readonly_private(src_fb, 0, file_len)
            .expect("map_readonly_private fb");

        let file_words = file_guest_pages.div_ceil(64);
        let mut bm_live = vec![u64::MAX; file_words];
        let mut bm_fb = vec![u64::MAX; file_words];
        // Clean read-only pages (read first to fault file pages into PTEs without CoW dirtying)
        for hp in [0usize, 32, 64] {
            // SAFETY: Readable mapping of `file_len` bytes.
            unsafe {
                assert_eq!(
                    core::ptr::read_volatile((r_live.base + hp * host_ps) as *const u8),
                    0x5A
                );
                assert_eq!(
                    core::ptr::read_volatile((r_fb.base + hp * host_ps) as *const u8),
                    0x5A
                );
            }
        }
        let c_live = live_host
            .dirty_pages(r_live.id, 0, file_guest_pages, &mut bm_live)
            .expect("live pfile clean dirty_pages");
        let c_fb = fallback_host
            .dirty_pages(r_fb.id, 0, file_guest_pages, &mut bm_fb)
            .expect("fb pfile clean dirty_pages");
        let (exp_clean_count, exp_clean_bm) =
            expected_for_host_pages(&vec![false; file_host_pages], 0, file_guest_pages);
        assert_eq!(exp_clean_count, 0);
        assert_eq!(c_live, 0);
        assert_eq!(c_fb, 0);
        assert_eq!(bm_live, exp_clean_bm);
        assert_eq!(bm_fb, exp_clean_bm);

        // CoW-dirty selected private file pages by upgrading VMA protections to RW and writing.
        // SAFETY: Both regions are private mappings owned exclusively by this test.
        unsafe {
            sys::mprotect(r_live.base, file_len, (PROT_READ | PROT_WRITE) as usize)
                .expect("mprotect live pfile RW");
            sys::mprotect(r_fb.base, file_len, (PROT_READ | PROT_WRITE) as usize)
                .expect("mprotect fb pfile RW");
        }
        let mut cow_hp = vec![false; file_host_pages];
        for &hp in &[0usize, 31, 63, 64] {
            cow_hp[hp] = true;
            // SAFETY: Writable `MAP_PRIVATE` regions of `file_len` bytes.
            unsafe {
                core::ptr::write_volatile((r_live.base + hp * host_ps) as *mut u8, 0xC3);
                core::ptr::write_volatile((r_fb.base + hp * host_ps) as *mut u8, 0xC3);
            }
        }
        let (exp_cow_count, exp_cow_bm) = expected_for_host_pages(&cow_hp, 0, file_guest_pages);
        let c_live_cow = live_host
            .dirty_pages(r_live.id, 0, file_guest_pages, &mut bm_live)
            .expect("live pfile CoW dirty_pages");
        let c_fb_cow = fallback_host
            .dirty_pages(r_fb.id, 0, file_guest_pages, &mut bm_fb)
            .expect("fb pfile CoW dirty_pages");
        assert_eq!(c_live_cow, exp_cow_count);
        assert_eq!(c_fb_cow, exp_cow_count);
        assert_eq!(bm_live, exp_cow_bm);
        assert_eq!(bm_fb, exp_cow_bm);

        live_host
            .release_region(r_live.id)
            .expect("release pfile live");
        fallback_host
            .release_region(r_fb.id)
            .expect("release pfile fb");
        live_host
            .unregister_source(src_live)
            .expect("unregister live");
        fallback_host
            .unregister_source(src_fb)
            .expect("unregister fb");
    }

    #[test]
    fn linux_host_vdso_clocks_match_raw_syscall_epoch_and_fallback() {
        let host = LinuxHost::new();

        // CLOCK_MONOTONIC: host vDSO read must be bracketed by raw syscall reads.
        let raw_before = timespec_to_nanos(
            sys::clock_gettime_raw(CLOCK_MONOTONIC).expect("raw CLOCK_MONOTONIC before"),
        );
        let mut prev = host.monotonic_nanos();
        assert!(prev > 0);
        for _ in 0..1_000 {
            let cur = host.monotonic_nanos();
            assert!(
                cur >= prev,
                "monotonic_nanos went backwards: {cur} < {prev}"
            );
            prev = cur;
        }
        let raw_after = timespec_to_nanos(
            sys::clock_gettime_raw(CLOCK_MONOTONIC).expect("raw CLOCK_MONOTONIC after"),
        );
        assert!(
            raw_before <= prev && prev <= raw_after,
            "CLOCK_MONOTONIC vDSO ({prev}) outside raw syscall bracket [{raw_before}, {raw_after}]"
        );

        // CLOCK_BOOTTIME: same kernel clock epoch, non-decreasing.
        let boot_before = timespec_to_nanos(
            sys::clock_gettime_raw(CLOCK_BOOTTIME).expect("raw CLOCK_BOOTTIME before"),
        );
        let boot_host = host.boottime_nanos();
        let boot_after = timespec_to_nanos(
            sys::clock_gettime_raw(CLOCK_BOOTTIME).expect("raw CLOCK_BOOTTIME after"),
        );
        assert!(boot_host > 0);
        assert!(
            boot_before <= boot_host && boot_host <= boot_after,
            "CLOCK_BOOTTIME vDSO ({boot_host}) outside raw syscall bracket [{boot_before}, {boot_after}]"
        );

        // CLOCK_REALTIME: same Unix epoch (within 1 s in case of NTP step).
        let rt_raw =
            timespec_to_nanos(sys::clock_gettime_raw(CLOCK_REALTIME).expect("raw CLOCK_REALTIME"));
        let rt_host = host.realtime_nanos();
        assert!(rt_host > 0);
        assert!(
            rt_host.abs_diff(rt_raw) < 1_000_000_000,
            "CLOCK_REALTIME vDSO ({rt_host}) diverged from raw syscall ({rt_raw})"
        );

        // Invalid clock id exercises the fallback path and returns EINVAL.
        assert_eq!(sys::clock_gettime(-1), Err(Errno::EINVAL.raw()));
    }

    #[test]
    fn shared_memfd_dirty_pages_sees_cross_mapping_writes_and_punch_hole() {
        let host_ps = sys::host_page_size();
        let gp_per_hp = host_ps / GUEST_PAGE_SIZE;
        let n_host_pages = 130usize;
        let n_guest_pages = n_host_pages * gp_per_hp;
        let len = n_host_pages * host_ps;

        for disable_cachestat in [false, true] {
            let registry = Arc::new(BackingRegistry::new());
            let mut host = LinuxHost::with_registry(Arc::clone(&registry));
            if disable_cachestat {
                host = host.with_cachestat_disabled();
            }

            let reg = host.alloc_backing(len).expect("alloc_backing");
            let memfd = registry.get(reg.id).expect("SharedMemfd registered").fd;

            // Map the backing memfd via a second MAP_SHARED mapping (simulating a stub).
            // SAFETY: `memfd` is a live `len`-byte memfd owned by `reg`.
            let peer = unsafe {
                sys::mmap(
                    0,
                    len,
                    (PROT_READ | PROT_WRITE) as usize,
                    MAP_SHARED as usize,
                    memfd,
                    0,
                )
            }
            .expect("peer MAP_SHARED mmap");

            let expected_for =
                |touched_hp: &[bool], start_gp: usize, count_gp: usize| -> (usize, Vec<u64>) {
                    let words = count_gp.div_ceil(64);
                    let mut bm = vec![0u64; words];
                    let rem = count_gp % 64;
                    if rem != 0 {
                        bm[words - 1] = !((1u64 << rem) - 1);
                    }
                    let mut count = 0usize;
                    for idx in 0..count_gp {
                        let gp = start_gp + idx;
                        if touched_hp[gp / gp_per_hp] {
                            bm[idx / 64] |= 1u64 << (idx % 64);
                            count += 1;
                        }
                    }
                    (count, bm)
                };

            let assert_dirty =
                |label: &str, touched_hp: &[bool], start_gp: usize, count_gp: usize| {
                    let (exp_count, exp_bm) = expected_for(touched_hp, start_gp, count_gp);
                    let mut bm = vec![u64::MAX; count_gp.div_ceil(64)];
                    let got = host
                        .dirty_pages(reg.id, start_gp, count_gp, &mut bm)
                        .expect("dirty_pages");
                    assert_eq!(
                        got, exp_count,
                        "{label} (disable_cachestat={disable_cachestat}): count mismatch"
                    );
                    assert_eq!(
                        bm, exp_bm,
                        "{label} (disable_cachestat={disable_cachestat}): bitmap mismatch"
                    );
                };

            let mut touched_hp = vec![false; n_host_pages];
            // Clean before any writes.
            assert_dirty("clean", &touched_hp, 0, n_guest_pages);

            // Write pages ONLY via the peer mapping (never touching `reg.base`).
            for &hp in &[0usize, 1, 63, 64, 65, 100, 129] {
                touched_hp[hp] = true;
                // SAFETY: `peer` is a live `len`-byte writable mapping.
                unsafe {
                    core::ptr::write_volatile((peer + hp * host_ps) as *mut u8, 0x7E);
                }
            }

            // Full range (verifies trailing bits outside `0..n_guest_pages` stay set).
            assert_dirty("cross_map_full", &touched_hp, 0, n_guest_pages);
            // Non-zero page_offset subrange crossing a 64-bit word boundary.
            let sub_start = 62 * gp_per_hp;
            let sub_count = (129 - 62) * gp_per_hp;
            assert_dirty("cross_map_subrange", &touched_hp, sub_start, sub_count);

            // Punch a hole over host pages 63..66 via `discard_pages`.
            host.discard_pages(reg.id, 63 * gp_per_hp, 3 * gp_per_hp)
                .expect("discard_pages subset");
            touched_hp[63..66].fill(false);
            assert_dirty("after_subset_punch", &touched_hp, 0, n_guest_pages);
            assert_dirty("after_subset_punch_sub", &touched_hp, sub_start, sub_count);

            // Punch the entire region and verify 0 dirty pages.
            host.discard_pages(reg.id, 0, n_guest_pages)
                .expect("discard_pages all");
            touched_hp.fill(false);
            assert_dirty("after_full_punch", &touched_hp, 0, n_guest_pages);

            // SAFETY: `peer` was mapped above with length `len`.
            unsafe {
                sys::munmap(peer, len).expect("munmap peer");
            }
            host.release_region(reg.id).expect("release_region");
        }
    }

    #[test]
    fn shared_memfd_dirty_pages_survives_madv_pageout_swap() {
        let host_ps = sys::host_page_size();
        let gp_per_hp = host_ps / GUEST_PAGE_SIZE;
        let n_host_pages = 66usize;
        let n_guest_pages = n_host_pages * gp_per_hp;
        let len = n_host_pages * host_ps;

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let reg = host.alloc_backing(len).expect("alloc_backing");

        let mut touched_hp = vec![false; n_host_pages];
        for &hp in &[0usize, 5, 31, 32, 63, 64, 65] {
            touched_hp[hp] = true;
            // SAFETY: `reg.base` is a live `len`-byte writable mapping.
            unsafe {
                core::ptr::write_volatile((reg.base + hp * host_ps) as *mut u8, 0xB4);
            }
        }

        let expected_for =
            |touched: &[bool], start_gp: usize, count_gp: usize| -> (usize, Vec<u64>) {
                let words = count_gp.div_ceil(64);
                let mut bm = vec![0u64; words];
                let rem = count_gp % 64;
                if rem != 0 {
                    bm[words - 1] = !((1u64 << rem) - 1);
                }
                let mut count = 0usize;
                for idx in 0..count_gp {
                    let gp = start_gp + idx;
                    if touched[gp / gp_per_hp] {
                        bm[idx / 64] |= 1u64 << (idx % 64);
                        count += 1;
                    }
                }
                (count, bm)
            };

        // Reclaim / swap out the SharedMemfd pages via MADV_PAGEOUT.
        // SAFETY: `[reg.base, reg.base + len)` is a live mapping owned by this test.
        let pageout_res = unsafe { sys::madvise(reg.base, len, sys::MADV_PAGEOUT) };

        // Full range must still report 100% of touched pages (resident or swapped).
        let (exp_full_count, exp_full_bm) = expected_for(&touched_hp, 0, n_guest_pages);
        let mut bm = vec![u64::MAX; n_guest_pages.div_ceil(64)];
        let got_full = host
            .dirty_pages(reg.id, 0, n_guest_pages, &mut bm)
            .expect("dirty_pages after MADV_PAGEOUT");
        assert_eq!(got_full, exp_full_count);
        assert_eq!(bm, exp_full_bm);

        // Non-zero page_offset subrange must also match and preserve trailing bits.
        let sub_start = 30 * gp_per_hp;
        let sub_count = 35 * gp_per_hp;
        let (exp_sub_count, exp_sub_bm) = expected_for(&touched_hp, sub_start, sub_count);
        let mut bm_sub = vec![u64::MAX; sub_count.div_ceil(64)];
        let got_sub = host
            .dirty_pages(reg.id, sub_start, sub_count, &mut bm_sub)
            .expect("dirty_pages subrange after MADV_PAGEOUT");
        assert_eq!(got_sub, exp_sub_count);
        assert_eq!(bm_sub, exp_sub_bm);

        // On swap-enabled hosts where MADV_PAGEOUT succeeded, verify that raw
        // `/proc/self/pagemap` alone would indeed miss swapped-out shmem pages.
        if pageout_res.is_ok() && host_ps == GUEST_PAGE_SIZE {
            let pm_fd = host.get_pagemap_fd().expect("pagemap fd");
            let mut entries = vec![0u64; n_host_pages];
            let pm_offset = ((reg.base / host_ps) as u64) * 8;
            read_pagemap_exact(pm_fd, &mut entries, pm_offset).expect("read pagemap");
            let pm_seen = entries
                .iter()
                .filter(|&&e| is_pagemap_entry_dirty(e, RegionKind::SharedMemfd))
                .count();
            // Only assert `pm_seen < exp_full_count` if swap actually evicted pages
            // (on swapless hosts MADV_PAGEOUT succeeds as a no-op and leaves pages resident).
            let memfd = registry.get(reg.id).expect("memfd").fd;
            let mut cs = sys::Cachestat::default();
            let range = sys::CachestatRange {
                off: 0,
                len: len as u64,
            };
            if sys::cachestat(memfd, &range, &mut cs, 0).is_ok() && cs.nr_evicted > 0 {
                assert!(
                    pm_seen < exp_full_count,
                    "expected raw pagemap ({pm_seen}) to miss evicted shmem pages ({})",
                    cs.nr_evicted
                );
            }
        }

        // `discard_pages` (`FALLOC_FL_PUNCH_HOLE`) must clear swapped-out pages too.
        host.discard_pages(reg.id, 31 * gp_per_hp, 2 * gp_per_hp)
            .expect("discard_pages swapped subset");
        touched_hp[31] = false;
        touched_hp[32] = false;
        let (exp_after_count, exp_after_bm) = expected_for(&touched_hp, 0, n_guest_pages);
        let mut bm_after = vec![u64::MAX; n_guest_pages.div_ceil(64)];
        let got_after = host
            .dirty_pages(reg.id, 0, n_guest_pages, &mut bm_after)
            .expect("dirty_pages after subset punch");
        assert_eq!(got_after, exp_after_count);
        assert_eq!(bm_after, exp_after_bm);

        host.discard_pages(reg.id, 0, n_guest_pages)
            .expect("discard_pages all");
        let mut bm_zero = vec![u64::MAX; n_guest_pages.div_ceil(64)];
        let got_zero = host
            .dirty_pages(reg.id, 0, n_guest_pages, &mut bm_zero)
            .expect("dirty_pages after full punch");
        assert_eq!(got_zero, 0);

        host.release_region(reg.id).expect("release_region");
    }

    #[test]
    fn shared_memfd_dirty_pages_concurrent_calls_exact() {
        let host_ps = sys::host_page_size();
        let gp_per_hp = host_ps / GUEST_PAGE_SIZE;
        let n_host_pages = 130usize;
        let n_guest_pages = n_host_pages * gp_per_hp;
        let len = n_host_pages * host_ps;

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let reg = host.alloc_backing(len).expect("alloc_backing");
        let memfd = registry.get(reg.id).expect("memfd").fd;

        // Write via a peer MAP_SHARED mapping so all concurrent callers exercise
        // the `lseek(SEEK_DATA / SEEK_HOLE)` path under `OwnedRegion::seek_lock`.
        // SAFETY: `memfd` is a live `len`-byte memfd owned by `reg`.
        let peer = unsafe {
            sys::mmap(
                0,
                len,
                (PROT_READ | PROT_WRITE) as usize,
                MAP_SHARED as usize,
                memfd,
                0,
            )
        }
        .expect("peer mmap");

        let mut expected_bm = vec![0u64; n_guest_pages.div_ceil(64)];
        let mut expected_count = 0usize;
        for hp in (0..n_host_pages).step_by(3) {
            // SAFETY: `peer` is a live `len`-byte writable mapping.
            unsafe {
                core::ptr::write_volatile((peer + hp * host_ps) as *mut u8, 0x3C);
            }
            for g in 0..gp_per_hp {
                let idx = hp * gp_per_hp + g;
                expected_bm[idx / 64] |= 1u64 << (idx % 64);
                expected_count += 1;
            }
        }

        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    let mut bm = vec![0u64; n_guest_pages.div_ceil(64)];
                    for _ in 0..50 {
                        bm.fill(u64::MAX);
                        let got = host
                            .dirty_pages(reg.id, 0, n_guest_pages, &mut bm)
                            .expect("concurrent dirty_pages");
                        assert_eq!(got, expected_count);
                        // Mask off trailing bits beyond `n_guest_pages` before comparing.
                        let rem = n_guest_pages % 64;
                        if rem != 0 {
                            let last = bm.len() - 1;
                            assert_eq!(bm[last] >> rem, u64::MAX >> rem);
                            bm[last] &= (1u64 << rem) - 1;
                        }
                        assert_eq!(bm, expected_bm);
                    }
                });
            }
        });

        // SAFETY: `peer` was mapped above with length `len`.
        unsafe {
            sys::munmap(peer, len).expect("munmap peer");
        }
        host.release_region(reg.id).expect("release_region");
    }

    #[test]
    fn private_anon_pagemap_scan_accurate_across_thp_collapse_and_pageout() {
        let host_ps = sys::host_page_size();
        let gp_per_hp = host_ps / GUEST_PAGE_SIZE;
        // 6 MiB: first 4 MiB is fully touched so a 2 MiB-aligned THP collapse window
        // always falls 100% inside the touched region regardless of mmap alignment,
        // while the trailing 2 MiB has sparse touched pages.
        let two_mib = 2 * 1024 * 1024usize;
        let len = (3 * two_mib).max(768 * host_ps);
        let n_host_pages = len / host_ps;
        let n_guest_pages = len / GUEST_PAGE_SIZE;
        let hp_4m = (2 * two_mib) / host_ps;

        let registry = Arc::new(BackingRegistry::new());
        let live_host = LinuxHost::with_registry(Arc::clone(&registry));
        let fallback_host =
            LinuxHost::with_registry(Arc::clone(&registry)).with_pagemap_scan_disabled();

        let reg_live = live_host.alloc_region(len).expect("alloc_region live");
        let reg_fb = fallback_host.alloc_region(len).expect("alloc_region fb");

        // Touch the entire first 4 MiB + a few sparse pages in the trailing 2 MiB.
        let mut touched_hp = vec![false; n_host_pages];
        for (hp, slot) in touched_hp.iter_mut().enumerate().take(hp_4m) {
            *slot = true;
            // SAFETY: Both regions are `len`-byte writable anonymous mappings.
            unsafe {
                core::ptr::write_volatile((reg_live.base + hp * host_ps) as *mut u8, 0xD1);
                core::ptr::write_volatile((reg_fb.base + hp * host_ps) as *mut u8, 0xD1);
            }
        }
        for &hp in &[hp_4m + 10, hp_4m + 77, n_host_pages - 1] {
            if hp < n_host_pages {
                touched_hp[hp] = true;
                // SAFETY: `hp * host_ps < len`.
                unsafe {
                    core::ptr::write_volatile((reg_live.base + hp * host_ps) as *mut u8, 0xD2);
                    core::ptr::write_volatile((reg_fb.base + hp * host_ps) as *mut u8, 0xD2);
                }
            }
        }

        let assert_parity = |label: &str, touched: &[bool], start_gp: usize, count_gp: usize| {
            let words = count_gp.div_ceil(64);
            let mut exp_bm = vec![0u64; words];
            let rem = count_gp % 64;
            if rem != 0 {
                exp_bm[words - 1] = !((1u64 << rem) - 1);
            }
            let mut exp_count = 0usize;
            for idx in 0..count_gp {
                let gp = start_gp + idx;
                if touched[gp / gp_per_hp] {
                    exp_bm[idx / 64] |= 1u64 << (idx % 64);
                    exp_count += 1;
                }
            }

            let mut bm_live = vec![u64::MAX; words];
            let mut bm_fb = vec![u64::MAX; words];
            let c_live = live_host
                .dirty_pages(reg_live.id, start_gp, count_gp, &mut bm_live)
                .expect("live dirty_pages");
            let c_fb = fallback_host
                .dirty_pages(reg_fb.id, start_gp, count_gp, &mut bm_fb)
                .expect("fb dirty_pages");

            assert_eq!(c_live, exp_count, "{label}: live count mismatch");
            assert_eq!(c_fb, exp_count, "{label}: fallback count mismatch");
            assert_eq!(bm_live, exp_bm, "{label}: live bitmap mismatch");
            assert_eq!(bm_fb, exp_bm, "{label}: fallback bitmap mismatch");
        };

        // 1. Synchronous 2 MiB THP collapse inside the touched 4 MiB prefix.
        let collapse_aligned_range = |base: usize| -> (usize, usize) {
            let aligned = base.next_multiple_of(two_mib);
            assert!(aligned + two_mib <= base + 2 * two_mib);
            (aligned, two_mib)
        };
        let (a_live, l_live) = collapse_aligned_range(reg_live.base);
        let (a_fb, l_fb) = collapse_aligned_range(reg_fb.base);
        // SAFETY: Both `[a_*, a_* + 2 MiB)` lie strictly inside the touched 4 MiB prefix.
        let r_live = unsafe { sys::madvise(a_live, l_live, sys::MADV_COLLAPSE) };
        let r_fb = unsafe { sys::madvise(a_fb, l_fb, sys::MADV_COLLAPSE) };
        match (r_live, r_fb) {
            (Ok(()), Ok(())) => {
                assert_parity("thp_collapse_full", &touched_hp, 0, n_guest_pages);
                // Unaligned subrange [17..300] (283 pages) and an unaligned subrange
                // strictly inside `reg_live`'s collapsed 2 MiB THP.
                assert_parity("thp_collapse_sub_17_300", &touched_hp, 17, 300 - 17);
                let thp_gp = (a_live - reg_live.base) / GUEST_PAGE_SIZE;
                assert_parity(
                    "thp_collapse_inside_thp",
                    &touched_hp,
                    thp_gp + 17,
                    300 - 17,
                );
            }
            (Err(e), _) | (_, Err(e))
                if e == Errno::EINVAL.raw()
                    || e == Errno::ENOMEM.raw()
                    || e == Errno::EPERM.raw()
                    || e == Errno::EOPNOTSUPP.raw() =>
            {
                // Kernel/host rejected MADV_COLLAPSE; skip only the collapse check.
            }
            (r1, r2) => panic!("unexpected MADV_COLLAPSE result: live={r1:?}, fb={r2:?}"),
        }

        // 2. MADV_PAGEOUT swap parity between live PAGEMAP_SCAN and pread64 fallback.
        // SAFETY: Both regions are live anonymous mappings owned by this test.
        let _ = unsafe { sys::madvise(reg_live.base, len, sys::MADV_PAGEOUT) };
        let _ = unsafe { sys::madvise(reg_fb.base, len, sys::MADV_PAGEOUT) };

        assert_parity("pageout_full", &touched_hp, 0, n_guest_pages);
        assert_parity("pageout_sub_17_300", &touched_hp, 17, 300 - 17);

        live_host.release_region(reg_live.id).expect("release live");
        fallback_host.release_region(reg_fb.id).expect("release fb");
    }
}
