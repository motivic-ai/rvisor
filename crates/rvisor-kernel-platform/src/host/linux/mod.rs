//! Linux [`Host`] implementation backed by `memfd_create`, `mmap`, and `/proc/self/pagemap`.
//!
//! Compiles and runs natively on both `aarch64` and `x86_64` Linux with zero
//! external crate dependencies.

mod dirty;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::fs::File;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicI32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{
    MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED, PROT_NONE, PROT_READ, PROT_WRITE,
};
use rvisor_kernel_abi::time::{CLOCK_BOOTTIME, CLOCK_MONOTONIC, CLOCK_REALTIME};
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId};

use crate::sys;

use super::{BackingEntry, BackingRegistry, ConsoleSink, OwnedFd, RegionKind};
use dirty::SCAN_STATE_UNKNOWN;

const GUEST_PAGE_SIZE: usize = 4096;
const HUGE_PAGE_2M: usize = 2 * 1024 * 1024;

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
        let owned_fd = Arc::new(OwnedFd::from(std::os::fd::OwnedFd::from(file)));
        let raw_fd = owned_fd.as_raw_fd();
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
        sources.insert(source_id, ReadonlySource { fd: owned_fd });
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

        let owned_fd = Arc::new(OwnedFd::from(exported.fd));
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
    /// Maps `raw_fd` with `MAP_SHARED` at a 2 MiB-aligned host virtual address by
    /// reserving `aligned_len + 2 MiB`, placing the mapping with `MAP_FIXED`, and
    /// releasing any unaligned leading/trailing guard space.
    fn map_shared_aligned_2m(raw_fd: i32, aligned_len: usize) -> Result<usize, HostError> {
        let reserve = aligned_len
            .checked_add(HUGE_PAGE_2M)
            .ok_or(HostError::InvalidArgument)?;
        // SAFETY: `addr == 0` reserves fresh `PROT_NONE` address space owned solely by this call.
        let raw = unsafe {
            sys::mmap(
                0,
                reserve,
                PROT_NONE as usize,
                (MAP_PRIVATE | MAP_ANONYMOUS) as usize,
                -1,
                0,
            )
        }
        .map_err(errno_to_host)?;
        let aligned = raw.next_multiple_of(HUGE_PAGE_2M);
        // SAFETY: `[aligned, aligned + aligned_len)` lies strictly inside the fresh
        // `[raw, raw + reserve)` reservation we own; `MAP_FIXED` atomically replaces only
        // that subrange with our `memfd` mapping.
        let mapped = unsafe {
            sys::mmap(
                aligned,
                aligned_len,
                (PROT_READ | PROT_WRITE) as usize,
                (MAP_SHARED | MAP_FIXED) as usize,
                raw_fd,
                0,
            )
        };
        match mapped {
            Ok(base) => {
                if aligned > raw {
                    // SAFETY: Leading guard `[raw, aligned)` belongs exclusively to our reservation.
                    let _ = unsafe { sys::munmap(raw, aligned - raw) };
                }
                let tail = aligned + aligned_len;
                let raw_end = raw + reserve;
                if raw_end > tail {
                    // SAFETY: Trailing guard `[tail, raw_end)` belongs exclusively to our reservation.
                    let _ = unsafe { sys::munmap(tail, raw_end - tail) };
                }
                Ok(base)
            }
            Err(err) => {
                // SAFETY: Release the failed reservation completely.
                let _ = unsafe { sys::munmap(raw, reserve) };
                Err(errno_to_host(err))
            }
        }
    }

    fn alloc_backing_inner(&self, len: usize, hugepage: bool) -> Result<HostRegion, HostError> {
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

        let use_huge = hugepage && aligned_len >= HUGE_PAGE_2M;
        let base = if use_huge {
            Self::map_shared_aligned_2m(raw_fd, aligned_len)?
        } else {
            // SAFETY: `addr == 0` requests a fresh kernel-chosen mapping.
            unsafe {
                sys::mmap(
                    0,
                    aligned_len,
                    (PROT_READ | PROT_WRITE) as usize,
                    MAP_SHARED as usize,
                    raw_fd,
                    0,
                )
            }
            .map_err(errno_to_host)?
        };

        if use_huge {
            // Best-effort advisory hint for large dense slabs (e.g., GPU checkpoint backing).
            // Gracefully ignored if the kernel has THP disabled (`EINVAL`) or `shmem_enabled=never`.
            // SAFETY: `[base, base + aligned_len)` was just mapped above.
            let _ = unsafe { sys::madvise(base, aligned_len, sys::MADV_HUGEPAGE) };
        }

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
        self.alloc_backing_inner(len, false)
    }

    fn alloc_backing_hugepage(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_backing_inner(len, true)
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
        self.discard_pages_impl(region, page_offset, page_count)
    }

    fn dirty_pages(
        &self,
        region: RegionId,
        page_offset: usize,
        page_count: usize,
        bitmap_out: &mut [u64],
    ) -> Result<usize, HostError> {
        self.dirty_pages_impl(region, page_offset, page_count, bitmap_out)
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
