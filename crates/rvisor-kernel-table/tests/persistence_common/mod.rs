//! Shared test harness, router `Host`, and row schemas for Package S2 persistence tests.

#![allow(dead_code)]

use core::alloc::Layout;
use core::cell::Cell;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use rvisor_kernel_core::kind::Dentry;
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
use rvisor_kernel_table::{Handle, SNAPSHOT_PAGE_SIZE, SeqLock, define_atomic_row, define_plain};

// ===========================================================================
// Router Host: portable MockPersistHost + Linux MAP_PRIVATE/PAGEMAP_SCAN Host
// ===========================================================================

const LINUX_TAG_BIT: u64 = 1u64 << 63;

thread_local! {
    static USE_LINUX_BACKEND: Cell<bool> = const { Cell::new(false) };
    /// Per-thread net live mock regions (race-free under parallel test execution).
    static THREAD_MOCK_LIVE_REGIONS: Cell<isize> = const { Cell::new(0) };
}

#[cfg(target_os = "linux")]
pub struct LinuxHostScope {
    prev: bool,
}

#[cfg(target_os = "linux")]
impl LinuxHostScope {
    pub fn enter() -> Self {
        let prev = USE_LINUX_BACKEND.with(|c| c.replace(true));
        Self { prev }
    }
}

#[cfg(target_os = "linux")]
impl Drop for LinuxHostScope {
    fn drop(&mut self) {
        USE_LINUX_BACKEND.with(|c| c.set(self.prev));
    }
}

// ---------------------------------------------------------------------------
// Portable MockPersistHost (realistic map_readonly_private + dirty_pages)
// ---------------------------------------------------------------------------

struct MockRegion {
    ptr: *mut u8,
    layout: Layout,
    len: usize,
    /// Snapshot baseline for 4 KiB page comparison.
    /// - `Some(base)`: `map_readonly_private` region (or `Anon` after
    ///   `reset_dirty_baselines`); a 4 KiB page is dirty iff its live bytes
    ///   differ from `base`.
    /// - `None`: freshly allocated `Anon` region; every 4 KiB page is reported
    ///   dirty until `reset_dirty_baselines` is called.
    baseline: Option<Vec<u8>>,
    /// Number of `Host::dirty_pages` queries executed against this region.
    dirty_queries: usize,
}

// SAFETY: Regions allocated via `std::alloc::alloc` are owned exclusively by
// `MockPersistHost` until `release_region`.
unsafe impl Send for MockRegion {}

pub struct MockPersistHost {
    page_size: usize,
    poison_byte: u8,
    next_id: AtomicU64,
    next_source_id: AtomicU64,
    alloc_calls: AtomicUsize,
    release_calls: AtomicUsize,
    regions: Mutex<HashMap<RegionId, MockRegion>>,
    sources: Mutex<HashMap<u64, Vec<u8>>>,
    /// Per-`source_id` count of `map_readonly_private` calls (race-free under
    /// parallel test execution).
    map_private_calls_by_source: Mutex<HashMap<u64, usize>>,
    start: Instant,
}

impl MockPersistHost {
    pub fn new(poison_byte: u8) -> Self {
        Self {
            page_size: SNAPSHOT_PAGE_SIZE,
            poison_byte,
            next_id: AtomicU64::new(1),
            next_source_id: AtomicU64::new(1),
            alloc_calls: AtomicUsize::new(0),
            release_calls: AtomicUsize::new(0),
            regions: Mutex::new(HashMap::new()),
            sources: Mutex::new(HashMap::new()),
            map_private_calls_by_source: Mutex::new(HashMap::new()),
            start: Instant::now(),
        }
    }

    pub fn register_source(&self, bytes: Vec<u8>) -> u64 {
        let id = self.next_source_id.fetch_add(1, Ordering::Relaxed);
        assert_eq!(id & LINUX_TAG_BIT, 0);
        self.sources.lock().unwrap().insert(id, bytes);
        id
    }

    pub fn map_private_calls_for_source(&self, source_id: u64) -> usize {
        self.map_private_calls_by_source
            .lock()
            .unwrap()
            .get(&source_id)
            .copied()
            .unwrap_or(0)
    }

    pub fn dirty_queries_for_region(&self, region_id: RegionId) -> usize {
        self.regions
            .lock()
            .unwrap()
            .get(&region_id)
            .map_or(0, |r| r.dirty_queries)
    }

    pub fn thread_live_region_balance() -> isize {
        THREAD_MOCK_LIVE_REGIONS.with(Cell::get)
    }

    /// Snapshot current live bytes of all specified regions as their new clean
    /// baseline (simulating UFFD-WP `PM_SCAN_WP_MATCHING` incremental re-arm).
    pub fn reset_dirty_baselines(&self, region_ids: &[RegionId]) {
        let mut regions = self.regions.lock().unwrap();
        for &rid in region_ids {
            if let Some(reg) = regions.get_mut(&rid) {
                // SAFETY: `reg.ptr` owns `reg.len` readable bytes while live.
                let snap = unsafe { core::slice::from_raw_parts(reg.ptr, reg.len).to_vec() };
                reg.baseline = Some(snap);
            }
        }
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let aligned = len.div_ceil(self.page_size) * self.page_size;
        let layout = Layout::from_size_align(aligned, self.page_size)
            .map_err(|_| HostError::InvalidArgument)?;
        // SAFETY: Valid non-zero page-aligned layout.
        let ptr = unsafe { std::alloc::alloc(layout) };
        if ptr.is_null() {
            return Err(HostError::OutOfMemory);
        }
        // Fill with poison byte to prove table code never assumes zeroed OS pages.
        // SAFETY: `ptr` owns `aligned` writable bytes.
        unsafe {
            core::ptr::write_bytes(ptr, self.poison_byte, aligned);
        }
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(
            id,
            MockRegion {
                ptr,
                layout,
                len: aligned,
                baseline: None,
                dirty_queries: 0,
            },
        );
        self.alloc_calls.fetch_add(1, Ordering::AcqRel);
        THREAD_MOCK_LIVE_REGIONS.with(|c| c.set(c.get() + 1));
        Ok(HostRegion {
            id,
            base: ptr as usize,
            len: aligned,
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
        let src_slice = {
            let sources = self.sources.lock().unwrap();
            let src = sources.get(&source_id).ok_or(HostError::NotFound)?;
            let start = offset as usize;
            let end = start.checked_add(len).ok_or(HostError::InvalidArgument)?;
            if end > src.len() {
                return Err(HostError::InvalidArgument);
            }
            src[start..end].to_vec()
        };

        let aligned = len.div_ceil(self.page_size) * self.page_size;
        let layout = Layout::from_size_align(aligned, self.page_size)
            .map_err(|_| HostError::InvalidArgument)?;
        // SAFETY: Valid non-zero page-aligned layout.
        let ptr = unsafe { std::alloc::alloc(layout) };
        if ptr.is_null() {
            return Err(HostError::OutOfMemory);
        }
        let mut baseline = vec![0u8; aligned];
        baseline[..len].copy_from_slice(&src_slice);
        // SAFETY: `ptr` owns `aligned` writable bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(baseline.as_ptr(), ptr, aligned);
        }

        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(
            id,
            MockRegion {
                ptr,
                layout,
                len: aligned,
                baseline: Some(baseline),
                dirty_queries: 0,
            },
        );
        *self
            .map_private_calls_by_source
            .lock()
            .unwrap()
            .entry(source_id)
            .or_insert(0) += 1;
        THREAD_MOCK_LIVE_REGIONS.with(|c| c.set(c.get() + 1));
        Ok(HostRegion {
            id,
            base: ptr as usize,
            len: aligned,
        })
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        let reg = self
            .regions
            .lock()
            .unwrap()
            .remove(&region)
            .ok_or(HostError::NotFound)?;
        self.release_calls.fetch_add(1, Ordering::AcqRel);
        THREAD_MOCK_LIVE_REGIONS.with(|c| c.set(c.get() - 1));
        // SAFETY: `reg.ptr` was allocated with `reg.layout`.
        unsafe {
            std::alloc::dealloc(reg.ptr, reg.layout);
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
        let mut regions = self.regions.lock().unwrap();
        let reg = regions.get_mut(&region).ok_or(HostError::NotFound)?;
        reg.dirty_queries += 1;
        let total_pages = reg.len / SNAPSHOT_PAGE_SIZE;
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
        for w in &mut bitmap_out[..required_words] {
            *w = 0;
        }
        let mut dirty = 0usize;
        // SAFETY: `reg.ptr` holds `reg.len` readable bytes while locked in `regions`.
        let live = unsafe { core::slice::from_raw_parts(reg.ptr, reg.len) };
        for i in 0..page_count {
            let p = page_offset + i;
            let start = p * SNAPSHOT_PAGE_SIZE;
            let end = start + SNAPSHOT_PAGE_SIZE;
            let is_dirty = match &reg.baseline {
                None => true,
                Some(base) => live[start..end] != base[start..end],
            };
            if is_dirty {
                bitmap_out[i / 64] |= 1u64 << (i % 64);
                dirty += 1;
            }
        }
        Ok(dirty)
    }
}

// ---------------------------------------------------------------------------
// Real Linux MAP_PRIVATE + PAGEMAP_SCAN (vec_len <= 512!) Host (tests/ only)
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
pub mod linux_host {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileExt;
    use std::path::PathBuf;
    use std::sync::Arc;

    const PAGEMAP_SCAN: u64 = 0xC060_6610; // _IOWR('f', 16, struct pm_scan_arg)
    const PAGE_IS_FILE: u64 = 1 << 2;
    const PAGE_IS_PRESENT: u64 = 1 << 3;
    const PAGE_IS_SWAPPED: u64 = 1 << 4;

    /// Mandatory cap on Linux `PAGEMAP_SCAN` `vec_len` (see `BENCHMARKS.md`:
    /// Linux 6.18.58 leaves `arg.walk_end` at the 512-entry `PAGEMAP_WALK_SIZE`
    /// boundary if `vec_len > 512`, causing tail double-counting!).
    const MAX_SAFE_VEC_LEN: usize = 512;

    const PM_FILE_OR_SHMEM: u64 = 1u64 << 61;
    const PM_SWAPPED: u64 = 1u64 << 62;
    const PM_PRESENT: u64 = 1u64 << 63;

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

    pub struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        pub fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(1);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("rvisor-s2-{label}-{}-{seq}", std::process::id()));
            std::fs::create_dir_all(&path).expect("create unique temp dir");
            Self { path }
        }

        pub fn path(&self) -> &PathBuf {
            &self.path
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    struct LinuxRegion {
        base: usize,
        len: usize,
        _file: Option<Arc<File>>,
    }

    pub struct LinuxPagemapScanHost {
        page_size: usize,
        next_id: AtomicU64,
        next_source_id: AtomicU64,
        pagemap_scan_calls: AtomicUsize,
        pread_fallback_calls: AtomicUsize,
        regions: Mutex<HashMap<RegionId, LinuxRegion>>,
        sources: Mutex<HashMap<u64, Arc<File>>>,
        pagemap: OnceLock<File>,
    }

    impl LinuxPagemapScanHost {
        pub fn new() -> Self {
            // SAFETY: Standard POSIX `sysconf(_SC_PAGESIZE)`.
            let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            let page_size = usize::try_from(ps).unwrap_or(SNAPSHOT_PAGE_SIZE);
            Self {
                page_size,
                next_id: AtomicU64::new(1),
                next_source_id: AtomicU64::new(1),
                pagemap_scan_calls: AtomicUsize::new(0),
                pread_fallback_calls: AtomicUsize::new(0),
                regions: Mutex::new(HashMap::new()),
                sources: Mutex::new(HashMap::new()),
                pagemap: OnceLock::new(),
            }
        }

        pub fn page_size(&self) -> usize {
            self.page_size
        }

        pub fn pagemap_scan_calls(&self) -> usize {
            self.pagemap_scan_calls.load(Ordering::Acquire)
        }

        pub fn pread_fallback_calls(&self) -> usize {
            self.pread_fallback_calls.load(Ordering::Acquire)
        }

        /// Check `/proc/self/pagemap` `PM_PRESENT` for the first host page of
        /// `region` without faulting it in.
        pub fn is_first_page_present(&self, region: RegionId) -> bool {
            let base_va = {
                let regions = self.regions.lock().unwrap();
                regions.get(&region).expect("region must exist").base
            };
            let pagemap = self.pagemap_file();
            let mut raw = [0u8; 8];
            let off = ((base_va / self.page_size) as u64) * 8;
            pagemap
                .read_exact_at(&mut raw, off)
                .expect("read pagemap entry");
            let entry = u64::from_le_bytes(raw);
            (entry & PM_PRESENT) != 0
        }

        pub fn register_temp_file(&self, dir: &TempDirGuard, name: &str, bytes: &[u8]) -> u64 {
            let p = dir.path().join(name);
            let mut f = OpenOptions::new()
                .create(true)
                .truncate(true)
                .read(true)
                .write(true)
                .open(&p)
                .expect("create snapshot file");
            f.write_all(bytes).expect("write snapshot bytes");
            f.sync_data().expect("sync snapshot file");
            drop(f);

            let ro = File::open(&p).expect("open snapshot file read-only");
            let id = self.next_source_id.fetch_add(1, Ordering::Relaxed) | LINUX_TAG_BIT;
            self.sources.lock().unwrap().insert(id, Arc::new(ro));
            id
        }

        pub fn unregister_source(&self, source_id: u64) {
            self.sources.lock().unwrap().remove(&source_id);
        }

        fn pagemap_file(&self) -> &File {
            self.pagemap
                .get_or_init(|| File::open("/proc/self/pagemap").expect("open /proc/self/pagemap"))
        }

        pub fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
            if len == 0 {
                return Err(HostError::InvalidArgument);
            }
            let aligned = len.div_ceil(self.page_size) * self.page_size;
            // SAFETY: Anonymous private read-write `mmap`.
            let ptr = unsafe {
                libc::mmap(
                    core::ptr::null_mut(),
                    aligned,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(HostError::OutOfMemory);
            }
            let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed) | LINUX_TAG_BIT);
            self.regions.lock().unwrap().insert(
                id,
                LinuxRegion {
                    base: ptr as usize,
                    len: aligned,
                    _file: None,
                },
            );
            Ok(HostRegion {
                id,
                base: ptr as usize,
                len: aligned,
            })
        }

        pub fn map_readonly_private(
            &self,
            source_id: u64,
            offset: u64,
            len: usize,
        ) -> Result<HostRegion, HostError> {
            if len == 0 || !offset.is_multiple_of(self.page_size as u64) {
                return Err(HostError::InvalidArgument);
            }
            let aligned = len.div_ceil(self.page_size) * self.page_size;
            let file = self
                .sources
                .lock()
                .unwrap()
                .get(&source_id)
                .cloned()
                .ok_or(HostError::NotFound)?;
            // SAFETY: Valid open read-only file descriptor and page-aligned offset.
            let ptr = unsafe {
                libc::mmap(
                    core::ptr::null_mut(),
                    aligned,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE,
                    file.as_raw_fd(),
                    offset as libc::off_t,
                )
            };
            if ptr == libc::MAP_FAILED {
                let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(12);
                return Err(HostError::Io(errno));
            }
            let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed) | LINUX_TAG_BIT);
            self.regions.lock().unwrap().insert(
                id,
                LinuxRegion {
                    base: ptr as usize,
                    len: aligned,
                    _file: Some(file),
                },
            );
            Ok(HostRegion {
                id,
                base: ptr as usize,
                len: aligned,
            })
        }

        pub fn release_region(&self, region: RegionId) -> Result<(), HostError> {
            let reg = self
                .regions
                .lock()
                .unwrap()
                .remove(&region)
                .ok_or(HostError::NotFound)?;
            // SAFETY: `reg.base`/`reg.len` came from `libc::mmap`.
            let rc = unsafe { libc::munmap(reg.base as *mut libc::c_void, reg.len) };
            if rc != 0 {
                let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(22);
                return Err(HostError::Io(errno));
            }
            Ok(())
        }

        pub fn dirty_pages(
            &self,
            region: RegionId,
            page_offset: usize,
            page_count: usize,
            bitmap_out: &mut [u64],
        ) -> Result<usize, HostError> {
            let (base_va, reg_len) = {
                let regions = self.regions.lock().unwrap();
                let reg = regions.get(&region).ok_or(HostError::NotFound)?;
                (reg.base, reg.len)
            };
            let total_pages = reg_len / SNAPSHOT_PAGE_SIZE;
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
            for w in &mut bitmap_out[..required_words] {
                *w = 0;
            }
            if page_count == 0 {
                return Ok(0);
            }

            let start_va = base_va + page_offset * SNAPSHOT_PAGE_SIZE;
            let byte_len = page_count * SNAPSHOT_PAGE_SIZE;
            let pagemap = self.pagemap_file();

            match self.dirty_pages_pagemap_scan(pagemap, start_va, byte_len, page_count, bitmap_out)
            {
                Ok(cnt) => {
                    self.pagemap_scan_calls.fetch_add(1, Ordering::AcqRel);
                    Ok(cnt)
                }
                Err(e)
                    if e.raw_os_error() == Some(libc::ENOTTY)
                        || e.raw_os_error() == Some(libc::EINVAL) =>
                {
                    self.pread_fallback_calls.fetch_add(1, Ordering::AcqRel);
                    self.dirty_pages_pread_fallback(pagemap, start_va, page_count, bitmap_out)
                }
                Err(e) => Err(HostError::Io(e.raw_os_error().unwrap_or(5))),
            }
        }

        fn dirty_pages_pagemap_scan(
            &self,
            pagemap: &File,
            start_va: usize,
            byte_len: usize,
            page_count: usize,
            bitmap_out: &mut [u64],
        ) -> Result<usize, std::io::Error> {
            // Strictly cap `vec_len <= 512` (MAX_SAFE_VEC_LEN) to avoid the
            // Linux 6.18 `PAGEMAP_WALK_SIZE` walk_end bug documented in BENCHMARKS.md!
            let mut vec_buf = [PageRegion::default(); MAX_SAFE_VEC_LEN];
            let mut cursor = start_va as u64;
            let end_va = (start_va + byte_len) as u64;
            let mut dirty_count = 0usize;

            while cursor < end_va {
                let mut arg = PmScanArg {
                    size: core::mem::size_of::<PmScanArg>() as u64,
                    flags: 0,
                    start: cursor,
                    end: end_va,
                    walk_end: 0,
                    vec: vec_buf.as_mut_ptr() as u64,
                    vec_len: MAX_SAFE_VEC_LEN as u64,
                    max_pages: 0,
                    // Match `(!PAGE_IS_FILE) && (PAGE_IS_PRESENT || PAGE_IS_SWAPPED)`.
                    category_inverted: PAGE_IS_FILE,
                    category_mask: PAGE_IS_FILE,
                    category_anyof_mask: PAGE_IS_PRESENT | PAGE_IS_SWAPPED,
                    return_mask: PAGE_IS_PRESENT | PAGE_IS_SWAPPED,
                };
                // SAFETY: Valid `/proc/self/pagemap` fd, initialized `PmScanArg`,
                // and `vec_buf` of length `MAX_SAFE_VEC_LEN == 512`.
                let rc = unsafe {
                    libc::ioctl(
                        pagemap.as_raw_fd(),
                        PAGEMAP_SCAN as libc::Ioctl,
                        &mut arg as *mut PmScanArg,
                    )
                };
                if rc < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let n = rc as usize;
                for reg in &vec_buf[..n] {
                    let r_start = (reg.start as usize).max(start_va);
                    let r_end = (reg.end as usize).min(start_va + byte_len);
                    let mut va = r_start;
                    while va < r_end {
                        let idx = (va - start_va) / SNAPSHOT_PAGE_SIZE;
                        if idx < page_count {
                            let mask = 1u64 << (idx % 64);
                            if (bitmap_out[idx / 64] & mask) == 0 {
                                bitmap_out[idx / 64] |= mask;
                                dirty_count += 1;
                            }
                        }
                        va += SNAPSHOT_PAGE_SIZE;
                    }
                }
                if arg.walk_end <= cursor {
                    break;
                }
                cursor = arg.walk_end;
            }
            Ok(dirty_count)
        }

        fn dirty_pages_pread_fallback(
            &self,
            pagemap: &File,
            start_va: usize,
            page_count: usize,
            bitmap_out: &mut [u64],
        ) -> Result<usize, HostError> {
            let host_ps = self.page_size;
            let mut dirty_count = 0usize;
            let mut raw = [0u8; 8];
            for i in 0..page_count {
                let va = start_va + i * SNAPSHOT_PAGE_SIZE;
                let off = ((va / host_ps) as u64) * 8;
                pagemap
                    .read_exact_at(&mut raw, off)
                    .map_err(|e| HostError::Io(e.raw_os_error().unwrap_or(5)))?;
                let entry = u64::from_le_bytes(raw);
                let present = (entry & PM_PRESENT) != 0;
                let swapped = (entry & PM_SWAPPED) != 0;
                let file_backed = (entry & PM_FILE_OR_SHMEM) != 0;
                if (present && !file_backed) || swapped {
                    bitmap_out[i / 64] |= 1u64 << (i % 64);
                    dirty_count += 1;
                }
            }
            Ok(dirty_count)
        }
    }
}

pub struct RouterHost {
    pub mock: MockPersistHost,
    #[cfg(target_os = "linux")]
    pub linux: linux_host::LinuxPagemapScanHost,
}

impl RouterHost {
    fn new() -> Self {
        Self {
            mock: MockPersistHost::new(0xA5),
            #[cfg(target_os = "linux")]
            linux: linux_host::LinuxPagemapScanHost::new(),
        }
    }
}

impl Host for RouterHost {
    fn page_size(&self) -> usize {
        #[cfg(target_os = "linux")]
        if USE_LINUX_BACKEND.with(Cell::get) {
            return self.linux.page_size();
        }
        self.mock.page_size
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        #[cfg(target_os = "linux")]
        if USE_LINUX_BACKEND.with(Cell::get) {
            return self.linux.alloc_region(len);
        }
        self.mock.alloc_region(len)
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(
        &self,
        source_id: u64,
        offset: u64,
        len: usize,
    ) -> Result<HostRegion, HostError> {
        #[cfg(target_os = "linux")]
        if (source_id & LINUX_TAG_BIT) != 0 {
            return self.linux.map_readonly_private(source_id, offset, len);
        }
        self.mock.map_readonly_private(source_id, offset, len)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        #[cfg(target_os = "linux")]
        if (region.0 & LINUX_TAG_BIT) != 0 {
            return self.linux.release_region(region);
        }
        self.mock.release_region(region)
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
        region: RegionId,
        page_offset: usize,
        page_count: usize,
        bitmap_out: &mut [u64],
    ) -> Result<usize, HostError> {
        #[cfg(target_os = "linux")]
        if (region.0 & LINUX_TAG_BIT) != 0 {
            return self
                .linux
                .dirty_pages(region, page_offset, page_count, bitmap_out);
        }
        self.mock
            .dirty_pages(region, page_offset, page_count, bitmap_out)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        buf.fill(0x5A);
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.mock.start.elapsed().as_nanos() as u64
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

pub fn router_host() -> &'static RouterHost {
    static HOST: OnceLock<&'static RouterHost> = OnceLock::new();
    HOST.get_or_init(|| {
        let h: &'static RouterHost = Box::leak(Box::new(RouterHost::new()));
        let _ = init_host(h);
        h
    })
}

// ===========================================================================
// Test Row Types (zero-padding Plain & AtomicRow, including non-pow2 strides!)
// ===========================================================================

define_plain! {
    /// 24-byte row (non-power-of-two stride -> straddles 4 KiB page boundaries!).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct RowMeta24 {
        pub id: u64,
        pub flags: u32,
        pub mode: u32,
        pub parent: Handle<Dentry>,
    }
}

define_plain! {
    /// 48-byte frozen name row (also non-power-of-two stride!).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct FrozenLabel48 {
        pub hash: u64,
        pub len: u32,
        pub _pad: u32,
        pub bytes: [u8; 32],
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct PrivateRegs {
        pub pc: u64,
        pub sp: u64,
        pub syscall_nr: u32,
        pub phase: u32,
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct DualPayload {
        pub group_id: u64,
        pub seq: u64,
    }
}

define_atomic_row! {
    #[derive(Debug)]
    pub struct AtomicCounters {
        pub seq: SeqLock,
        pub pins: AtomicU32,
        pub hits: AtomicU64,
    }
}

// Schema upgrade test types: V1 (16 bytes) -> V2 (24 bytes, widened!)
define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct MetaV1 {
        pub ino: u64,
        pub mode: u32,
        pub nlink: u32,
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct MetaV2 {
        pub ino: u64,
        pub mode: u32,
        pub nlink: u32,
        pub generation_tag: u64,
    }
}

pub fn make_label(s: &str, hash: u64) -> FrozenLabel48 {
    let mut bytes = [0u8; 32];
    let n = s.len().min(32);
    bytes[..n].copy_from_slice(&s.as_bytes()[..n]);
    FrozenLabel48 {
        hash,
        len: n as u32,
        _pad: 0,
        bytes,
    }
}

/// Recompute the FNV-1a integrity digest at bytes `[20..28]` so crafted
/// negative test images pass whole-image checksum verification and directly
/// exercise structural / layout / semantic validators.
pub fn resign_snapshot_digest(buf: &mut [u8]) {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    const DIGEST_OFF: usize = 20;
    let mut h = OFFSET_BASIS;
    for &b in &buf[..DIGEST_OFF] {
        h ^= b as u64;
        h = h.wrapping_mul(PRIME);
    }
    for _ in 0..8 {
        h = h.wrapping_mul(PRIME);
    }
    for &b in &buf[DIGEST_OFF + 8..] {
        h ^= b as u64;
        h = h.wrapping_mul(PRIME);
    }
    let digest = if h == 0 { 1 } else { h };
    buf[DIGEST_OFF..DIGEST_OFF + 8].copy_from_slice(&digest.to_le_bytes());
}
