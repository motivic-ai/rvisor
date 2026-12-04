//! Portable fallback [`Host`] implementation for macOS and non-Linux hosts.
//!
//! Uses standard heap page-aligned allocations and software dirty comparison so
//! workspace builds and unit tests run cleanly on every host OS.

use core::sync::atomic::{AtomicU8, Ordering};
use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId};

use super::{BackingEntry, BackingRegistry, ConsoleSink, RegionKind, clear_bitmap_range};

const PORTABLE_PAGE_SIZE: usize = 4096;

struct PortableRegion {
    ptr: *mut u8,
    layout: Layout,
    len: usize,
    kind: RegionKind,
    /// Snapshot of initial bytes for `PrivateFile` regions so `dirty_pages`
    /// accurately reports modified pages on non-Linux hosts.
    baseline: Option<Vec<u8>>,
}

// SAFETY: `PortableRegion` owns a unique heap allocation (`ptr`) whose address
// is exposed as `usize` via `HostRegion`; deallocation happens strictly under
// exclusive write lock or `Drop`.
unsafe impl Send for PortableRegion {}
unsafe impl Sync for PortableRegion {}

impl Drop for PortableRegion {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was allocated with `alloc_zeroed(self.layout)`.
        unsafe { dealloc(self.ptr, self.layout) };
    }
}

/// Portable [`Host`] implementation that compiles and runs on macOS and any
/// non-Linux OS (as well as Linux when a lightweight in-memory host is desired).
pub struct PortableHost {
    registry: Arc<BackingRegistry>,
    regions: RwLock<HashMap<RegionId, PortableRegion>>,
    sources: RwLock<HashMap<u64, Arc<Vec<u8>>>>,
    epoch: Instant,
    console_sink: RwLock<Option<ConsoleSink>>,
}

impl Default for PortableHost {
    fn default() -> Self {
        Self::new()
    }
}

impl PortableHost {
    /// Create a new [`PortableHost`] wired to the global [`BackingRegistry`].
    pub fn new() -> Self {
        Self::with_registry(BackingRegistry::global())
    }

    /// Create a new [`PortableHost`] using a specific [`BackingRegistry`].
    pub fn with_registry(registry: Arc<BackingRegistry>) -> Self {
        Self {
            registry,
            regions: RwLock::new(HashMap::new()),
            sources: RwLock::new(HashMap::new()),
            epoch: Instant::now(),
            console_sink: RwLock::new(None),
        }
    }

    /// Configure a custom console output sink (defaults to `stderr`).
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

    /// Register an in-memory read-only byte buffer as a source for [`Host::map_readonly_private`].
    pub fn register_readonly_bytes(&self, bytes: Vec<u8>) -> u64 {
        let id = BackingRegistry::next_id();
        let len = bytes.len();
        let mut sources = self.sources.write().unwrap_or_else(|e| e.into_inner());
        sources.insert(id, Arc::new(bytes));
        self.registry.register(
            RegionId(id),
            BackingEntry {
                fd: -1,
                fd_offset: 0,
                base: 0,
                len,
                kind: RegionKind::PrivateFile,
            },
        );
        id
    }

    /// Register a read-only [`File`] as a source for [`Host::map_readonly_private`].
    pub fn register_readonly_file(&self, mut file: File) -> Result<u64, HostError> {
        let mut buf = Vec::new();
        file.read_to_end(&mut buf).map_err(io_err_to_host)?;
        Ok(self.register_readonly_bytes(buf))
    }

    /// Open `path` read-only and register it as a source for [`Host::map_readonly_private`].
    pub fn register_readonly_path(&self, path: &Path) -> Result<u64, HostError> {
        let file = File::open(path).map_err(io_err_to_host)?;
        self.register_readonly_file(file)
    }

    /// Unregister a previously registered read-only source.
    pub fn unregister_source(&self, source_id: u64) -> Result<(), HostError> {
        let mut sources = self.sources.write().unwrap_or_else(|e| e.into_inner());
        let removed = sources.remove(&source_id);
        if removed.is_none() {
            return Err(HostError::NotFound);
        }
        self.registry.unregister(RegionId(source_id));
        Ok(())
    }

    fn alloc_zeroed_region(&self, len: usize, kind: RegionKind) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let aligned_len = len
            .checked_next_multiple_of(PORTABLE_PAGE_SIZE)
            .ok_or(HostError::InvalidArgument)?;
        let layout = Layout::from_size_align(aligned_len, PORTABLE_PAGE_SIZE)
            .map_err(|_| HostError::InvalidArgument)?;
        // SAFETY: `layout.size() > 0` and alignment is a power of two.
        let ptr = unsafe { alloc_zeroed(layout) };
        if ptr.is_null() {
            return Err(HostError::OutOfMemory);
        }

        let id = RegionId(BackingRegistry::next_id());
        let base = ptr as usize;
        let mut regions = self.regions.write().unwrap_or_else(|e| e.into_inner());
        if kind != RegionKind::PrivateAnon {
            self.registry.register(
                id,
                BackingEntry {
                    fd: -1,
                    fd_offset: 0,
                    base,
                    len: aligned_len,
                    kind,
                },
            );
        }
        regions.insert(
            id,
            PortableRegion {
                ptr,
                layout,
                len: aligned_len,
                kind,
                baseline: None,
            },
        );

        Ok(HostRegion {
            id,
            base,
            len: aligned_len,
        })
    }
}

impl Drop for PortableHost {
    fn drop(&mut self) {
        let mut regions = self.regions.write().unwrap_or_else(|e| e.into_inner());
        for (&id, entry) in regions.iter() {
            if entry.kind != RegionKind::PrivateAnon {
                self.registry.unregister(id);
            }
        }
        regions.clear();

        let mut sources = self.sources.write().unwrap_or_else(|e| e.into_inner());
        for id in sources.keys().copied().collect::<Vec<_>>() {
            self.registry.unregister(RegionId(id));
        }
        sources.clear();
    }
}

impl Host for PortableHost {
    fn page_size(&self) -> usize {
        PORTABLE_PAGE_SIZE
    }

    fn alloc_region_zero_filled(&self) -> bool {
        true
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_zeroed_region(len, RegionKind::PrivateAnon)
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_zeroed_region(len, RegionKind::SharedMemfd)
    }

    fn map_readonly_private(
        &self,
        source_id: u64,
        offset: u64,
        len: usize,
    ) -> Result<HostRegion, HostError> {
        if len == 0 || !offset.is_multiple_of(PORTABLE_PAGE_SIZE as u64) {
            return Err(HostError::InvalidArgument);
        }
        let aligned_len = len
            .checked_next_multiple_of(PORTABLE_PAGE_SIZE)
            .ok_or(HostError::InvalidArgument)?;
        let offset_usize = usize::try_from(offset).map_err(|_| HostError::InvalidArgument)?;
        let _ = offset_usize
            .checked_add(aligned_len)
            .ok_or(HostError::InvalidArgument)?;

        let src = self
            .sources
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&source_id)
            .cloned()
            .ok_or(HostError::NotFound)?;

        let layout = Layout::from_size_align(aligned_len, PORTABLE_PAGE_SIZE)
            .map_err(|_| HostError::InvalidArgument)?;
        // Allocate `baseline` before the raw `alloc_zeroed` buffer so a `Vec` OOM
        // cannot leak the raw allocation.
        let mut baseline = vec![0u8; aligned_len];
        // SAFETY: `layout.size() > 0` and alignment is a power of two.
        let ptr = unsafe { alloc_zeroed(layout) };
        if ptr.is_null() {
            return Err(HostError::OutOfMemory);
        }

        if offset_usize < src.len() {
            let copy_len = (src.len() - offset_usize).min(aligned_len);
            let slice = &src[offset_usize..offset_usize + copy_len];
            baseline[..copy_len].copy_from_slice(slice);
            // SAFETY: `ptr` points to `aligned_len` writable bytes, non-overlapping with `slice`.
            unsafe {
                core::ptr::copy_nonoverlapping(slice.as_ptr(), ptr, copy_len);
            }
        }

        let id = RegionId(BackingRegistry::next_id());
        let base = ptr as usize;
        let mut regions = self.regions.write().unwrap_or_else(|e| e.into_inner());
        self.registry.register(
            id,
            BackingEntry {
                fd: -1,
                fd_offset: offset,
                base,
                len: aligned_len,
                kind: RegionKind::PrivateFile,
            },
        );
        regions.insert(
            id,
            PortableRegion {
                ptr,
                layout,
                len: aligned_len,
                kind: RegionKind::PrivateFile,
                baseline: Some(baseline),
            },
        );

        Ok(HostRegion {
            id,
            base,
            len: aligned_len,
        })
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        let mut regions = self.regions.write().unwrap_or_else(|e| e.into_inner());
        let removed = regions.remove(&region).ok_or(HostError::NotFound)?;
        if removed.kind != RegionKind::PrivateAnon {
            self.registry.unregister(region);
        }
        drop(removed);
        Ok(())
    }

    fn discard_pages(
        &self,
        region: RegionId,
        page_offset: usize,
        page_count: usize,
    ) -> Result<(), HostError> {
        let regions = self.regions.read().unwrap_or_else(|e| e.into_inner());
        let entry = regions.get(&region).ok_or(HostError::NotFound)?;

        let total_pages = entry.len / PORTABLE_PAGE_SIZE;
        let end_page = page_offset
            .checked_add(page_count)
            .ok_or(HostError::InvalidArgument)?;
        if end_page > total_pages {
            return Err(HostError::InvalidArgument);
        }

        if entry.kind == RegionKind::PrivateFile {
            return Err(HostError::Unsupported);
        }
        if page_count == 0 {
            return Ok(());
        }

        let byte_off = page_offset * PORTABLE_PAGE_SIZE;
        let byte_len = page_count * PORTABLE_PAGE_SIZE;
        // SAFETY: `[byte_off, byte_off + byte_len)` lies within `entry.ptr..entry.ptr + entry.len`,
        // `regions` read lock prevents deallocation, and `AtomicU8` avoids aliasing UB.
        let bytes = unsafe {
            core::slice::from_raw_parts(entry.ptr.add(byte_off).cast::<AtomicU8>(), byte_len)
        };
        for b in bytes {
            b.store(0, Ordering::Relaxed);
        }
        Ok(())
    }

    fn dirty_pages(
        &self,
        region: RegionId,
        page_offset: usize,
        page_count: usize,
        bitmap_out: &mut [u64],
    ) -> Result<usize, HostError> {
        let regions = self.regions.read().unwrap_or_else(|e| e.into_inner());
        let entry = regions.get(&region).ok_or(HostError::NotFound)?;

        let total_pages = entry.len / PORTABLE_PAGE_SIZE;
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

        let mut dirty_count = 0usize;
        for i in 0..page_count {
            let byte_off = (page_offset + i) * PORTABLE_PAGE_SIZE;
            // SAFETY: `byte_off + PORTABLE_PAGE_SIZE <= entry.len`, we hold
            // the `regions` read lock preventing deallocation, and reading via
            // `AtomicU8` avoids creating a shared `&[u8]` that could alias writes.
            let page = unsafe {
                core::slice::from_raw_parts(
                    entry.ptr.add(byte_off).cast::<AtomicU8>(),
                    PORTABLE_PAGE_SIZE,
                )
            };
            let is_dirty = match (&entry.kind, &entry.baseline) {
                (RegionKind::PrivateFile, Some(base)) => page
                    .iter()
                    .zip(&base[byte_off..byte_off + PORTABLE_PAGE_SIZE])
                    .any(|(cur, &orig)| cur.load(Ordering::Relaxed) != orig),
                _ => page.iter().any(|b| b.load(Ordering::Relaxed) != 0),
            };
            if is_dirty {
                bitmap_out[i / 64] |= 1u64 << (i % 64);
                dirty_count += 1;
            }
        }
        Ok(dirty_count)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        if buf.is_empty() {
            return Ok(());
        }
        #[cfg(unix)]
        {
            let mut f = File::open("/dev/urandom").map_err(io_err_to_host)?;
            f.read_exact(buf).map_err(io_err_to_host)
        }
        #[cfg(not(unix))]
        {
            Err(HostError::Unsupported)
        }
    }

    fn monotonic_nanos(&self) -> u64 {
        let elapsed = Instant::now().saturating_duration_since(self.epoch);
        u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        let dur = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        u64::try_from(dur.as_nanos()).unwrap_or(u64::MAX)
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
            let _ = std::io::stderr().write_all(bytes);
        }
    }
}

fn io_err_to_host(err: std::io::Error) -> HostError {
    match err.kind() {
        std::io::ErrorKind::NotFound => HostError::NotFound,
        std::io::ErrorKind::InvalidInput => HostError::InvalidArgument,
        std::io::ErrorKind::OutOfMemory => HostError::OutOfMemory,
        _ => HostError::Io(err.raw_os_error().unwrap_or(5)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_readonly_private_edge_cases_and_discard_unsupported() {
        let host = PortableHost::with_registry(Arc::new(BackingRegistry::new()));
        let src_id = host.register_readonly_bytes(vec![0xAB; PORTABLE_PAGE_SIZE]);

        // Zero length and unaligned offset are rejected.
        assert_eq!(
            host.map_readonly_private(src_id, 0, 0),
            Err(HostError::InvalidArgument)
        );
        assert_eq!(
            host.map_readonly_private(src_id, 128, PORTABLE_PAGE_SIZE),
            Err(HostError::InvalidArgument)
        );

        // Offset at or beyond source length succeeds with a zero-filled mapping.
        let past_end = host
            .map_readonly_private(src_id, PORTABLE_PAGE_SIZE as u64, PORTABLE_PAGE_SIZE)
            .expect("offset >= len should succeed with zeroed pages");
        assert_eq!(past_end.len, PORTABLE_PAGE_SIZE);
        let mut bitmap = [0u64; 1];
        assert_eq!(host.dirty_pages(past_end.id, 0, 1, &mut bitmap), Ok(0));

        // `discard_pages` on a `PrivateFile` region returns `Unsupported`.
        assert_eq!(
            host.discard_pages(past_end.id, 0, 1),
            Err(HostError::Unsupported)
        );

        host.release_region(past_end.id).expect("release_region");
        host.unregister_source(src_id).expect("unregister_source");
    }
}
