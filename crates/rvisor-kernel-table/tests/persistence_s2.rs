//! Comprehensive persistence test suite for Package S2 (`rvisor-kernel-table`).
//!
//! Covers:
//! 1. Full round-trip dump & restore across ALL column kinds (`Atomic`,
//!    `Guarded`, `ContainerGuarded`, `DualGuarded`, `Owner`, `Ownership`,
//!    `Private`, `Frozen`, `Lock` dense & padded), plus `CachePadded` data
//!    columns and non-power-of-two row strides (straddling 4 KiB page
//!    boundaries). Verifies exact handles, stale/retired rejection, `gen_floor`
//!    preservation, lock columns never persisted & always unlocked, and
//!    byte-for-byte determinism.
//! 2. Read-mostly `Host::map_readonly_private` clone restore: untouched base
//!    chunks report 0 dirty pages; mutating 1 row (including zeroing a base row)
//!    dirties only that 4 KiB page; `dump_dirty_delta` emits only the dirty
//!    page; restoring base + delta reproduces exact state.
//! 3. Multi-generation delta chain (`base -> delta1 -> delta2 -> delta3`),
//!    covering both cumulative and incremental passes, chunk creation, chunk
//!    release (`Absent` + `gen_floor`), chunk release-then-reallocation
//!    (`ReplaceZeroed`, Hazard A:F8.2), and parent digest mismatch rejection.
//! 4. Burst create/delete -> `flush_for_snapshot` -> dump -> restore ->
//!    allocate new rows: verifies `gen_floor` prevents ABA across restore, free
//!    slots in partially-filled chunks are cleanly recycled without stale/poison
//!    bytes, retired `RETIRED_GEN` slots stay dead forever, and `Table::stats()`
//!    stays exact.
//! 5. Schema mismatch rejection + schema upgrade hooks (`AdditiveZeroUpgrade`
//!    adding a new zero-defaulted column, custom `TableSchemaUpgrade` widening a
//!    column row during restore, and canary column drop), in BOTH `restore_full`
//!    and `restore_mapped_base` (preserving zero-copy `MAP_PRIVATE` on unchanged
//!    columns!).
//! 6. Real Linux `MAP_PRIVATE` + `PAGEMAP_SCAN` (capped at `vec_len <= 512`!)
//!    end-to-end `Host` test (`#[cfg(target_os = "linux")]` in `tests/` only,
//!    keeping `src/` 100% Rule H1!), including a >512 dirty-region test proving
//!    exact counts with zero double-counting on Linux 6.18.

use core::alloc::Layout;
use core::cell::Cell;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use rvisor_kernel_core::kind::{Dentry, Task, WaitEntry, WaitQueue};
use rvisor_kernel_core::{Host, HostError, HostRegion, LockLevel, RegionId, init_host};
use rvisor_kernel_table::{
    AdditiveZeroUpgrade, AtomicRow, CachePadded, ChunkState, ColumnDescriptor, ColumnKind,
    ColumnSpec, ColumnUpgradePlan, GlobalLock, Handle, ListHead, ListLinks, MAX_LIVE_GEN,
    OwnershipState, OwnershipWord, PersistError, Plain, QuiescenceDomain, RETIRED_GEN,
    SNAPSHOT_MAGIC, SNAPSHOT_PAGE_SIZE, SeqLock, ShardedLock, SnapshotImageKind, SourceRowView,
    Table, TableConfig, TableSchemaDescriptor, TableSchemaUpgrade, TableSet, define_atomic_row,
    define_plain, inspect_snapshot, parse_base_layout, parse_base_layout_header_only,
};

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
struct LinuxHostScope {
    prev: bool,
}

#[cfg(target_os = "linux")]
impl LinuxHostScope {
    fn enter() -> Self {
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

struct MockPersistHost {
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
    fn new(poison_byte: u8) -> Self {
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

    fn register_source(&self, bytes: Vec<u8>) -> u64 {
        let id = self.next_source_id.fetch_add(1, Ordering::Relaxed);
        assert_eq!(id & LINUX_TAG_BIT, 0);
        self.sources.lock().unwrap().insert(id, bytes);
        id
    }

    fn map_private_calls_for_source(&self, source_id: u64) -> usize {
        self.map_private_calls_by_source
            .lock()
            .unwrap()
            .get(&source_id)
            .copied()
            .unwrap_or(0)
    }

    fn dirty_queries_for_region(&self, region_id: RegionId) -> usize {
        self.regions
            .lock()
            .unwrap()
            .get(&region_id)
            .map_or(0, |r| r.dirty_queries)
    }

    fn thread_live_region_balance() -> isize {
        THREAD_MOCK_LIVE_REGIONS.with(Cell::get)
    }

    /// Snapshot current live bytes of all specified regions as their new clean
    /// baseline (simulating UFFD-WP `PM_SCAN_WP_MATCHING` incremental re-arm).
    fn reset_dirty_baselines(&self, region_ids: &[RegionId]) {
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
mod linux_host {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileExt;
    use std::path::PathBuf;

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

struct RouterHost {
    mock: MockPersistHost,
    #[cfg(target_os = "linux")]
    linux: linux_host::LinuxPagemapScanHost,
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

fn router_host() -> &'static RouterHost {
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
    struct RowMeta24 {
        id: u64,
        flags: u32,
        mode: u32,
        parent: Handle<Dentry>,
    }
}

define_plain! {
    /// 48-byte frozen name row (also non-power-of-two stride!).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct FrozenLabel48 {
        hash: u64,
        len: u32,
        _pad: u32,
        bytes: [u8; 32],
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct PrivateRegs {
        pc: u64,
        sp: u64,
        syscall_nr: u32,
        phase: u32,
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct DualPayload {
        group_id: u64,
        seq: u64,
    }
}

define_atomic_row! {
    #[derive(Debug)]
    struct AtomicCounters {
        seq: SeqLock,
        pins: AtomicU32,
        hits: AtomicU64,
    }
}

// Schema upgrade test types: V1 (16 bytes) -> V2 (24 bytes, widened!)
define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct MetaV1 {
        ino: u64,
        mode: u32,
        nlink: u32,
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct MetaV2 {
        ino: u64,
        mode: u32,
        nlink: u32,
        generation_tag: u64,
    }
}

fn make_label(s: &str, hash: u64) -> FrozenLabel48 {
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

// ===========================================================================
// TEST 1: Full Round-Trip Dump & Restore Across ALL Column Kinds
// ===========================================================================

#[test]
fn s2_full_roundtrip_all_column_kinds_retired_gen_floor_and_unlocked_locks() {
    let _host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let set = TableSet::new(Arc::clone(&domain));

    // Container table (`WaitQueue`) so we can exercise `OwnerColumn` +
    // `ContainerGuardedColumn` on the main table!
    let q_cfg = TableConfig {
        chunk_shift: 4, // 16 slots/chunk
        initial_generation: 0,
        magazine_shards: 2,
        release_empty_chunks: true,
    };
    let q_table: Table<WaitQueue> = set.create_table(q_cfg);
    let q_lock = q_table
        .add_named_lock_column("q_lock", LockLevel::WaitQueue)
        .unwrap();
    let q_head = q_table
        .add_named_guarded_column::<ListHead<WaitEntry>>("q_head", q_lock.domain())
        .unwrap();
    let q_handle = q_table.alloc(&thread).unwrap();

    // Global lock for `DualGuardedColumn`.
    let global_lock = GlobalLock::new(LockLevel::ProcessTree);

    // Main table (`WaitEntry`) with EVERY single column kind attached!
    let cfg = TableConfig {
        chunk_shift: 4, // 16 slots/chunk -> easy multi-chunk tests
        initial_generation: 0,
        magazine_shards: 2,
        release_empty_chunks: true,
    };
    let src_table: Table<WaitEntry> = set.create_table(cfg);
    let src_lock_dense = src_table
        .add_named_lock_column("lock_dense", LockLevel::SignalHandlers)
        .unwrap();
    let src_lock_padded = src_table
        .add_named_padded_lock_column("lock_padded", LockLevel::ThreadGroupSignal)
        .unwrap();
    let src_atomic = src_table
        .add_named_atomic_column::<AtomicCounters>("atomic_counters")
        .unwrap();
    let src_padded_pin = src_table
        .add_named_atomic_column::<CachePadded<AtomicU32>>("padded_pin")
        .unwrap();
    let src_guarded = src_table
        .add_named_guarded_column::<RowMeta24>("guarded_meta", src_lock_dense.domain())
        .unwrap();
    let src_owner = src_table.add_named_owner_column("owner", &q_lock).unwrap();
    let src_cguarded = src_table
        .add_named_container_guarded_column::<WaitQueue, ListLinks<WaitEntry>>(
            "container_links",
            &q_lock,
        )
        .unwrap();
    let src_dual = src_table
        .add_named_dual_guarded_column::<DualPayload>(
            "dual_payload",
            global_lock.domain(),
            src_lock_padded.domain(),
        )
        .unwrap();
    let src_ownership = src_table
        .add_named_ownership_column("task_ownership")
        .unwrap();
    let src_private = src_table
        .add_named_private_column::<PrivateRegs>("private_regs")
        .unwrap();
    let src_frozen = src_table
        .add_named_frozen_column::<FrozenLabel48>("frozen_label")
        .unwrap();

    // Verify persistence classification on every column descriptor!
    assert!(!src_lock_dense.descriptor().persisted);
    assert_eq!(src_lock_dense.descriptor().kind, ColumnKind::LockDense);
    assert!(!src_lock_padded.descriptor().persisted);
    assert_eq!(src_lock_padded.descriptor().kind, ColumnKind::LockPadded);
    assert!(src_atomic.descriptor().persisted);
    assert_eq!(src_atomic.descriptor().kind, ColumnKind::Atomic);
    assert!(
        !src_atomic.descriptor().direct_map_compatible,
        "AtomicCounters embeds SeqLock so direct_map_compatible MUST be false"
    );
    assert!(src_padded_pin.descriptor().persisted);
    assert_eq!(src_padded_pin.descriptor().elem_size, 4);
    assert_eq!(src_padded_pin.descriptor().elem_stride, 64);
    assert!(src_padded_pin.descriptor().direct_map_compatible);
    assert_eq!(src_guarded.descriptor().kind, ColumnKind::Guarded);
    assert_eq!(src_owner.descriptor().kind, ColumnKind::Owner);
    assert_eq!(src_cguarded.descriptor().kind, ColumnKind::ContainerGuarded);
    assert_eq!(src_dual.descriptor().kind, ColumnKind::DualGuarded);
    assert_eq!(src_ownership.descriptor().kind, ColumnKind::Ownership);
    assert!(
        !src_ownership.descriptor().direct_map_compatible,
        "OwnershipWord requires <= 3 validation so direct_map_compatible MUST be false"
    );
    assert_eq!(src_private.descriptor().kind, ColumnKind::Private);
    assert_eq!(src_frozen.descriptor().kind, ColumnKind::Frozen);

    let schema = src_table.schema_descriptor();
    assert_eq!(
        schema.kind_id,
        <WaitEntry as rvisor_kernel_core::ObjectKind>::KIND_ID
    );
    assert_eq!(schema.kind_name, "wait_entry");
    assert_eq!(schema.schema_version, 1);
    assert_eq!(schema.chunk_shift, 4);
    assert!(schema.header.persisted);
    assert_eq!(
        schema.columns.len(),
        9,
        "only the 9 persisted columns; 0 locks"
    );
    assert!(
        schema
            .columns
            .iter()
            .all(|c| c.persisted && !c.kind.is_lock())
    );
    assert_eq!(
        src_table.all_column_descriptors().len(),
        1 + 9 + 2,
        "header + 9 persisted + 2 locks"
    );

    // Allocate 3 full chunks (48 rows: chunks 0, 1, 2).
    let mut handles = Vec::new();
    for i in 0..48u64 {
        let mut draft = src_table.alloc_draft(&thread).unwrap();
        src_atomic.init(&draft, |a| {
            a.pins.store((i as u32) + 10, Ordering::Relaxed);
            a.hits.store(i * 1000 + 7, Ordering::Relaxed);
        });
        src_padded_pin.init(&draft, |p| {
            p.value.store((i as u32) * 3 + 1, Ordering::Relaxed);
        });
        src_guarded.init(
            &mut draft,
            RowMeta24 {
                id: 1000 + i,
                flags: (i as u32) ^ 0x55AA,
                mode: 0o644,
                parent: Handle::from_raw_parts(i as u32, 3),
            },
        );
        src_dual.init(
            &mut draft,
            DualPayload {
                group_id: i + 500,
                seq: i * 11,
            },
        );
        src_private.init(
            &mut draft,
            PrivateRegs {
                pc: 0x4000_0000 + i * 16,
                sp: 0x7FFF_0000 - i * 32,
                syscall_nr: (i as u32) % 300,
                phase: 2,
            },
        );
        src_frozen.init(&mut draft, make_label(&format!("row-{i:02}"), i * 97 + 1));
        handles.push(draft.publish());
    }

    // Link rows 0, 1, 2 into container `q_handle` (exercises Owner + ContainerGuarded).
    {
        let mut qg = q_lock.write(&q_table, q_handle).unwrap();
        let mut head = *qg.read(&q_head);
        for &h in &handles[0..3] {
            head.push_back_container(&mut qg, &src_owner, &src_table, &src_cguarded, h);
        }
        *qg.write(&q_head) = head;
    }

    // Bind & park ownership on row 0 (`Parked`), bind & keep `Running` on row 1
    // initially to verify `dump_full` cleanly rejects non-quiesced `Running`
    // private rows, leave row 2 `Unbound`.
    let owner0 = src_ownership.bind_owner(&src_table, handles[0]).unwrap();
    let _parked0 = owner0.park(&src_ownership, &src_table);
    let owner1 = src_ownership.bind_owner(&src_table, handles[1]).unwrap();

    // Update a DualGuarded row under BOTH locks and mutate a Guarded row under
    // its row lock.
    {
        let mut g_glob = global_lock.write();
        let mut g_row = src_lock_padded.write(&src_table, handles[2]).unwrap();
        let dp = src_dual
            .write_with_both(&mut g_glob, &mut g_row, &src_table, handles[2])
            .unwrap();
        dp.seq = 0xCAFE_BABE;
    }
    {
        let mut g = src_lock_dense.write(&src_table, handles[2]).unwrap();
        g.write(&src_guarded).flags = 0xDEAD_BEEF;
    }

    // Free ALL rows of chunk 1 (indices 16..32) so chunk 1 becomes Absent with
    // `gen_floor >= 2`! Also free row 5 in chunk 0 (stale handle in live chunk).
    let stale_chunk0 = handles[5];
    assert!(src_table.free(&thread, stale_chunk0));
    let stale_chunk1: Vec<_> = handles[16..32].to_vec();
    for &h in &stale_chunk1 {
        assert!(src_table.free(&thread, h));
    }

    src_table.flush_for_snapshot(&mut thread);
    assert!(src_table.is_quiesced_for_snapshot());

    // While row 1's `PrivateOwner` is still `Running` (not parked at STW safe
    // point), `dump_full` MUST return `Err(PersistError::NotQuiesced)` instead
    // of aliasing UB!
    assert_eq!(
        src_table.dump_full().unwrap_err(),
        PersistError::NotQuiesced
    );
    // Now park row 1 at the STW safe point so all live private rows are `Parked`
    // or `Unbound`.
    let _parked1 = owner1.park(&src_ownership, &src_table);

    let dir_before = src_table.chunk_directory();
    assert_eq!(dir_before[0].state, ChunkState::Present);
    assert_eq!(dir_before[1].state, ChunkState::Absent);
    assert!(
        dir_before[1].gen_floor >= 2,
        "chunk 1 must keep gen_floor >= 2"
    );
    assert_eq!(dir_before[2].state, ChunkState::Present);

    // Dump full snapshot TWICE -> must be byte-for-byte identical!
    let full_bytes_a = src_table.dump_full().unwrap();
    let full_bytes_b = src_table.dump_full().unwrap();
    assert_eq!(
        full_bytes_a, full_bytes_b,
        "dump_full must be 100% deterministic"
    );

    let info = inspect_snapshot(&full_bytes_a).unwrap();
    assert_eq!(info.image_kind, SnapshotImageKind::Full);
    assert_eq!(info.schema, schema);
    assert_eq!(info.chunk_directory[1].state, ChunkState::Absent);
    assert_eq!(info.chunk_directory[1].gen_floor, dir_before[1].gen_floor);

    // Also test restoring into a table with DIFFERENT lock column layout (swap
    // dense <-> padded!) to prove lock columns are NEVER persisted and ALWAYS
    // reinitialize freshly unlocked!
    let mut dst_table: Table<WaitEntry> = set.create_table(cfg);
    // Deliberately swap dense/padded lock columns AND change lock names!
    let dst_lock_dense = dst_table
        .add_named_padded_lock_column("new_lock_1", LockLevel::SignalHandlers)
        .unwrap();
    let dst_lock_padded = dst_table
        .add_named_lock_column("new_lock_2", LockLevel::ThreadGroupSignal)
        .unwrap();
    let dst_atomic = dst_table
        .add_named_atomic_column::<AtomicCounters>("atomic_counters")
        .unwrap();
    let dst_padded_pin = dst_table
        .add_named_atomic_column::<CachePadded<AtomicU32>>("padded_pin")
        .unwrap();
    let dst_guarded = dst_table
        .add_named_guarded_column::<RowMeta24>("guarded_meta", dst_lock_dense.domain())
        .unwrap();
    let dst_owner = dst_table.add_named_owner_column("owner", &q_lock).unwrap();
    let dst_cguarded = dst_table
        .add_named_container_guarded_column::<WaitQueue, ListLinks<WaitEntry>>(
            "container_links",
            &q_lock,
        )
        .unwrap();
    let dst_dual = dst_table
        .add_named_dual_guarded_column::<DualPayload>(
            "dual_payload",
            global_lock.domain(),
            dst_lock_padded.domain(),
        )
        .unwrap();
    let dst_ownership = dst_table
        .add_named_ownership_column("task_ownership")
        .unwrap();
    let dst_private = dst_table
        .add_named_private_column::<PrivateRegs>("private_regs")
        .unwrap();
    let dst_frozen = dst_table
        .add_named_frozen_column::<FrozenLabel48>("frozen_label")
        .unwrap();

    // Holding an exclusive write guard on `src_lock_dense` (which guards
    // `src_guarded`) MUST cause `dump_full` to cleanly return `PersistError::Busy`
    // instead of UB!
    {
        let _held_write = src_lock_dense.write(&src_table, handles[3]).unwrap();
        assert!(matches!(src_table.dump_full(), Err(PersistError::Busy(_))));
    }

    // Holding a shared READ guard on `src_lock_dense` (and an exclusive write
    // guard on `src_lock_padded`, which leaves `src_dual` readable under
    // `global_lock`) sets non-zero lock bits in memory while still permitting
    // sound snapshot reads — prove those lock bits NEVER leak into snapshot
    // bytes and that restored locks start freshly unlocked!
    let full_while_locked = {
        let _held_padded_write = src_lock_padded.write(&src_table, handles[3]).unwrap();
        let _held_read = src_lock_dense.read(&src_table, handles[3]).unwrap();
        src_table.dump_full().unwrap()
    };
    assert_eq!(
        full_while_locked, full_bytes_a,
        "held lock bits MUST NOT leak into snapshot bytes!"
    );

    let restored_info = dst_table.restore_full(&full_while_locked).unwrap();
    assert_eq!(restored_info.image_digest, info.image_digest);

    // Re-dumping the restored table MUST produce the EXACT same bytes & digest!
    let re_dumped = dst_table.dump_full().unwrap();
    assert_eq!(
        re_dumped, full_bytes_a,
        "restored table dump_full must be byte-for-byte identical to original"
    );

    // Verify stats, ChunkDirectory, stale handles, and EVERY column of EVERY live row!
    assert_eq!(dst_table.stats().live_rows, 31); // 48 - 16 - 1
    let dir_after = dst_table.chunk_directory();
    assert_eq!(dir_after[0].state, ChunkState::Present);
    assert_eq!(dir_after[0].live_count, 15);
    assert_eq!(dir_after[1].state, ChunkState::Absent);
    assert_eq!(dir_after[1].gen_floor, dir_before[1].gen_floor);
    assert_eq!(dir_after[2].state, ChunkState::Present);
    assert_eq!(dir_after[2].live_count, 16);

    // Stale handles MUST be rejected!
    assert!(!dst_table.is_live(stale_chunk0));
    for &h in &stale_chunk1 {
        assert!(!dst_table.is_live(h));
    }

    // Row 3 lock MUST start freshly unlocked (can take exclusive write guard immediately)!
    {
        let wg = dst_lock_dense.write(&dst_table, handles[3]).unwrap();
        assert_eq!(wg.read(&dst_guarded).id, 1003);
    }

    // Verify all 31 live rows across all persisted columns!
    for (i, &h) in handles.iter().enumerate() {
        if i == 5 || (16..32).contains(&i) {
            continue;
        }
        assert!(
            dst_table.is_live(h),
            "row {i} must remain live with exact handle"
        );
        {
            let pin = thread.pin();
            let a = dst_atomic.get(&pin, &dst_table, h).unwrap();
            assert_eq!(a.pins.load(Ordering::Relaxed), (i as u32) + 10);
            assert_eq!(a.hits.load(Ordering::Relaxed), (i as u64) * 1000 + 7);
            let p = dst_padded_pin.get(&pin, &dst_table, h).unwrap();
            assert_eq!(p.value.load(Ordering::Relaxed), (i as u32) * 3 + 1);
            let f = dst_frozen.get(&pin, &dst_table, h).unwrap();
            assert_eq!(*f, make_label(&format!("row-{i:02}"), (i as u64) * 97 + 1));
        }
        {
            let rg = dst_lock_dense.read(&dst_table, h).unwrap();
            let m = rg.read(&dst_guarded);
            assert_eq!(m.id, 1000 + i as u64);
            let expected_flags = if i == 2 {
                0xDEAD_BEEF
            } else {
                (i as u32) ^ 0x55AA
            };
            assert_eq!(m.flags, expected_flags);
            assert_eq!(m.mode, 0o644);
            assert_eq!(m.parent, Handle::from_raw_parts(i as u32, 3));
        }
        {
            let g_glob = global_lock.read();
            let dp = dst_dual.read_with_either(&g_glob, &dst_table, h).unwrap();
            assert_eq!(dp.group_id, i as u64 + 500);
            let expected_seq = if i == 2 { 0xCAFE_BABE } else { (i as u64) * 11 };
            assert_eq!(dp.seq, expected_seq);
        }
    }

    // Verify ContainerGuarded + OwnerColumn on rows 0, 1, 2!
    {
        let qg = q_lock.read(&q_table, q_handle).unwrap();
        assert_eq!(dst_owner.owner_of(&dst_table, handles[0]), Some(q_handle));
        assert_eq!(dst_owner.owner_of(&dst_table, handles[1]), Some(q_handle));
        assert_eq!(dst_owner.owner_of(&dst_table, handles[2]), Some(q_handle));
        assert_eq!(
            dst_owner.owner_of(&dst_table, handles[3]),
            Some(Handle::INVALID)
        );
        let l0 = dst_cguarded.read(&qg, &dst_owner, &dst_table, handles[0]);
        let l1 = dst_cguarded.read(&qg, &dst_owner, &dst_table, handles[1]);
        let l2 = dst_cguarded.read(&qg, &dst_owner, &dst_table, handles[2]);
        assert_eq!(l0.prev, Handle::INVALID);
        assert_eq!(l0.next, handles[1]);
        assert_eq!(l1.prev, handles[0]);
        assert_eq!(l1.next, handles[2]);
        assert_eq!(l2.prev, handles[1]);
        assert_eq!(l2.next, Handle::INVALID);
    }

    // Verify OwnershipColumn + PrivateColumn on rows 0 (`Parked`), 1 (`Parked`), 2 (`Unbound`)!
    assert_eq!(
        dst_ownership.state_of(&dst_table, handles[0]),
        Some(OwnershipState::Parked)
    );
    assert_eq!(
        dst_ownership.state_of(&dst_table, handles[1]),
        Some(OwnershipState::Parked)
    );
    assert_eq!(
        dst_ownership.state_of(&dst_table, handles[2]),
        Some(OwnershipState::Unbound)
    );
    {
        let claim0 = dst_ownership.try_claim(&dst_table, handles[0]).unwrap();
        let regs0 = dst_private.get_claimed(&claim0);
        assert_eq!(regs0.pc, 0x4000_0000);
        assert_eq!(regs0.phase, 2);
    }
    // Resume restored parked owner cleanly and read/write private column!
    let mut resumed0 = dst_ownership
        .resume_restored_parked(&dst_table, handles[0])
        .unwrap();
    assert_eq!(dst_private.get(&resumed0).pc, 0x4000_0000);
    dst_private.get_mut(&mut resumed0).phase = 9;
    resumed0.unbind(&dst_ownership, &dst_table);

    // Also test retired saturation slot (`RETIRED_GEN`) survival across dump/restore!
    let sat_cfg = TableConfig {
        chunk_shift: 3,                       // 8 slots/chunk
        initial_generation: MAX_LIVE_GEN - 1, // starts 1 step before saturation!
        magazine_shards: 1,
        release_empty_chunks: true,
    };
    let sat_src: Table<Task> = Table::new(Arc::clone(&domain), sat_cfg);
    let sat_val_src = sat_src.add_named_frozen_column::<u64>("val").unwrap();
    let mut d0 = sat_src.alloc_draft(&thread).unwrap();
    sat_val_src.init(&mut d0, 111);
    let h_retire = d0.publish();
    assert_eq!(h_retire.generation, MAX_LIVE_GEN);
    let mut d1 = sat_src.alloc_draft(&thread).unwrap();
    sat_val_src.init(&mut d1, 222);
    let h_keep = d1.publish();
    assert!(sat_src.free(&thread, h_retire));
    sat_src.flush_for_snapshot(&mut thread);
    assert_eq!(sat_src.generation_of(h_retire.index), Some(RETIRED_GEN));
    assert_eq!(sat_src.stats().retired_rows, 1);

    let sat_bytes = sat_src.dump_full().unwrap();
    let mut sat_dst: Table<Task> = Table::new(Arc::clone(&domain), sat_cfg);
    let sat_val_dst = sat_dst.add_named_frozen_column::<u64>("val").unwrap();
    sat_dst.restore_full(&sat_bytes).unwrap();

    assert_eq!(sat_dst.generation_of(h_retire.index), Some(RETIRED_GEN));
    assert!(!sat_dst.is_live(h_retire));
    assert!(sat_dst.is_live(h_keep));
    assert_eq!(sat_dst.stats().live_rows, 1);
    assert_eq!(sat_dst.stats().retired_rows, 1);
    {
        let pin = thread.pin();
        assert_eq!(*sat_val_dst.get(&pin, &sat_dst, h_keep).unwrap(), 222);
    }
    // Allocate all remaining 6 free slots in chunk 0 -> slot 0 (`h_retire.index`)
    // MUST NEVER be reallocated!
    let mut fresh = Vec::new();
    for _ in 0..6 {
        let h = sat_dst.alloc(&thread).unwrap();
        assert_ne!(
            h.index, h_retire.index,
            "retired slot must never be reallocated"
        );
        fresh.push(h);
    }
    // 7th allocation must open chunk 1 (index >= 8)!
    let h_chunk1 = sat_dst.alloc(&thread).unwrap();
    assert!(h_chunk1.index >= 8);
}

// ===========================================================================
// TEST 2: Read-Mostly `map_readonly_private` Clone + Single-Page Dirty Delta
// ===========================================================================

#[test]
fn s2_mapped_base_clone_zero_dirty_single_page_delta_and_zeroing_mutation() {
    let host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    // 256 slots/chunk * 24 bytes/row = 6144 bytes -> 2 exact 4 KiB pages per chunk
    // with slot 170 straddling the 4096-byte page boundary!
    let cfg = TableConfig {
        chunk_shift: 8, // 256 slots/chunk
        initial_generation: 0,
        magazine_shards: 2,
        release_empty_chunks: true,
    };

    let base_table: Table<Dentry> = Table::new(Arc::clone(&domain), cfg);
    let base_lock = base_table
        .add_named_lock_column("row_lock", LockLevel::DentryRow)
        .unwrap();
    let base_meta = base_table
        .add_named_guarded_column::<RowMeta24>("meta", base_lock.domain())
        .unwrap();
    let base_pin = base_table
        .add_named_atomic_column::<AtomicU32>("pin")
        .unwrap();
    let base_name = base_table
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();

    // Populate 3 full chunks = 768 rows (chunks 0, 1, 2).
    let mut handles = Vec::with_capacity(768);
    for i in 0..768u64 {
        let mut d = base_table.alloc_draft(&thread).unwrap();
        base_meta.init(
            &mut d,
            RowMeta24 {
                id: i + 10_000,
                flags: 0xAA55_0000 | (i as u32),
                mode: 0o755,
                parent: Handle::from_raw_parts((i % 256) as u32, 1),
            },
        );
        base_pin.init(&d, |p| p.store((i as u32) + 1, Ordering::Relaxed));
        base_name.init(&mut d, make_label(&format!("dentry-{i:04}"), i * 31 + 5));
        handles.push(d.publish());
    }
    base_table.flush_for_snapshot(&mut thread);

    let base_bytes = base_table.dump_full().unwrap();
    let base_layout = parse_base_layout(&base_bytes).unwrap();
    // Also verify header-only parsing matches full layout!
    let header_only_layout =
        parse_base_layout_header_only(&base_bytes[..base_layout.info.metadata_len as usize])
            .unwrap();
    assert_eq!(header_only_layout, base_layout);

    let source_id = host.mock.register_source(base_bytes.clone());

    // Restore clone via `restore_mapped_base`!
    let map_calls_before = host.mock.map_private_calls_for_source(source_id);
    let mut clone1: Table<Dentry> = Table::new(Arc::clone(&domain), cfg);
    let c1_lock = clone1
        .add_named_lock_column("row_lock", LockLevel::DentryRow)
        .unwrap();
    let c1_meta = clone1
        .add_named_guarded_column::<RowMeta24>("meta", c1_lock.domain())
        .unwrap();
    let c1_pin = clone1.add_named_atomic_column::<AtomicU32>("pin").unwrap();
    let c1_name = clone1
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();

    clone1
        .restore_mapped_base(source_id, &base_layout, &[])
        .unwrap();

    // 3 chunks * (1 Header + 3 persisted columns) = 12 `map_readonly_private` calls!
    // Lock column MUST NOT be mapped via `map_readonly_private`!
    assert_eq!(
        host.mock.map_private_calls_for_source(source_id) - map_calls_before,
        12
    );

    // Read every row across all chunks (read-only workload) -> MUST report 0 dirty pages!
    {
        let pin = thread.pin();
        for (i, &h) in handles.iter().enumerate() {
            assert_eq!(
                c1_pin
                    .get(&pin, &clone1, h)
                    .unwrap()
                    .load(Ordering::Relaxed),
                (i as u32) + 1
            );
            assert_eq!(
                c1_name.get(&pin, &clone1, h).unwrap().hash,
                (i as u64) * 31 + 5
            );
            let rg = c1_lock.read(&clone1, h).unwrap();
            assert_eq!(rg.read(&c1_meta).id, (i as u64) + 10_000);
        }
    }

    let c1_hdr0 = clone1.header_chunk_region(0).unwrap().id;
    let dirty_queries_before = host.mock.dirty_queries_for_region(c1_hdr0);
    let dirty_clean = clone1.dirty_pages_for_snapshot().unwrap();
    assert!(
        host.mock.dirty_queries_for_region(c1_hdr0) > dirty_queries_before,
        "dirty_pages_for_snapshot must route through Host::dirty_pages"
    );
    assert_eq!(
        dirty_clean.total_dirty_pages(),
        0,
        "read-only workload on mapped base MUST dirty 0 pages"
    );
    assert!(clone1.header_dirty_pages_for_snapshot().unwrap().is_empty());
    assert!(c1_meta.dirty_pages_for_snapshot().unwrap().is_empty());
    assert!(c1_pin.dirty_pages_for_snapshot().unwrap().is_empty());
    assert!(c1_name.dirty_pages_for_snapshot().unwrap().is_empty());

    // Now mutate EXACTLY 1 row:
    // - Row 260 (chunk 1, slot 4 -> page 0 of `meta`) -> change to a new value.
    // - Row 170 (chunk 0, slot 170 -> straddles 4080..4104 across page 0 & 1 of `meta`!)
    //   -> mutate its `id` (bytes 4080..4088, strictly inside page 0!) to 0, leaving
    //   page 1 UNTOUCHED!
    {
        let mut wg = c1_lock.write(&clone1, handles[260]).unwrap();
        *wg.write(&c1_meta) = RowMeta24::zeroed(); // explicit mutation to ALL ZEROS!
    }
    {
        let mut wg = c1_lock.write(&clone1, handles[170]).unwrap();
        wg.write(&c1_meta).id = 0x1122_3344_5566_7788;
    }

    let dirty_after = clone1.dirty_pages_for_snapshot().unwrap();
    assert!(
        dirty_after.header_dirty_pages.is_empty(),
        "mutating guarded column must dirty 0 Header pages"
    );
    assert!(c1_pin.dirty_pages_for_snapshot().unwrap().is_empty());
    assert!(c1_name.dirty_pages_for_snapshot().unwrap().is_empty());
    let meta_dirty = c1_meta.dirty_pages_for_snapshot().unwrap();
    assert_eq!(
        meta_dirty.len(),
        2,
        "only page 0 of chunk 0 and page 0 of chunk 1 should be dirty"
    );
    assert_eq!(meta_dirty[0].chunk_idx, 0);
    assert_eq!(meta_dirty[0].page_offset, 0);
    assert_eq!(meta_dirty[1].chunk_idx, 1);
    assert_eq!(meta_dirty[1].page_offset, 0);
    assert_eq!(dirty_after.total_dirty_pages(), 2);

    // Dump dirty delta -> MUST be tiny compared to full base image!
    let delta1 = clone1.dump_dirty_delta().unwrap();
    assert!(
        delta1.len() < base_bytes.len() / 2,
        "dirty delta ({} B) should be far smaller than full image ({} B)",
        delta1.len(),
        base_bytes.len()
    );
    let delta1_info = inspect_snapshot(&delta1).unwrap();
    assert_eq!(delta1_info.image_kind, SnapshotImageKind::DirtyDelta);
    assert_eq!(delta1_info.parent_digest, base_layout.info.image_digest);

    // Restore clone2 from `(source_id, base_layout, &[delta1])` via `restore_mapped_base`!
    let mut clone2: Table<Dentry> = Table::new(Arc::clone(&domain), cfg);
    let c2_lock = clone2
        .add_named_lock_column("row_lock", LockLevel::DentryRow)
        .unwrap();
    let c2_meta = clone2
        .add_named_guarded_column::<RowMeta24>("meta", c2_lock.domain())
        .unwrap();
    let c2_pin = clone2.add_named_atomic_column::<AtomicU32>("pin").unwrap();
    let c2_name = clone2
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();

    clone2
        .restore_mapped_base(source_id, &base_layout, &[&delta1])
        .unwrap();

    // Verify chunk 2 (untouched!) AND page 1 of chunk 0 (even though slot 170
    // straddles 4080..4104!) STILL report 0 dirty pages on clone2!
    let c2_meta_dirty = c2_meta.dirty_pages_for_snapshot().unwrap();
    assert_eq!(c2_meta_dirty.len(), 2);
    assert_eq!(
        (c2_meta_dirty[0].chunk_idx, c2_meta_dirty[0].page_offset),
        (0, 0)
    );
    assert_eq!(
        (c2_meta_dirty[1].chunk_idx, c2_meta_dirty[1].page_offset),
        (1, 0)
    );
    assert!(clone2.header_dirty_pages_for_snapshot().unwrap().is_empty());
    assert!(c2_pin.dirty_pages_for_snapshot().unwrap().is_empty());
    assert!(c2_name.dirty_pages_for_snapshot().unwrap().is_empty());

    // Verify every single row of clone2 (including zeroed row 260 and straddling row 170)!
    {
        let pin = thread.pin();
        for (i, &h) in handles.iter().enumerate() {
            assert_eq!(
                c2_pin
                    .get(&pin, &clone2, h)
                    .unwrap()
                    .load(Ordering::Relaxed),
                (i as u32) + 1
            );
            assert_eq!(
                c2_name.get(&pin, &clone2, h).unwrap().hash,
                (i as u64) * 31 + 5
            );
            let rg = c2_lock.read(&clone2, h).unwrap();
            let m = *rg.read(&c2_meta);
            if i == 260 {
                assert_eq!(
                    m,
                    RowMeta24::zeroed(),
                    "zeroed base row must NOT revert to base"
                );
            } else if i == 170 {
                assert_eq!(m.id, 0x1122_3344_5566_7788);
                assert_eq!(m.flags, 0xAA55_0000 | 170);
                assert_eq!(m.mode, 0o755);
                assert_eq!(m.parent, Handle::from_raw_parts(170, 1));
            } else {
                assert_eq!(m.id, (i as u64) + 10_000);
                assert_eq!(m.flags, 0xAA55_0000 | (i as u32));
            }
        }
    }

    // And full dump of clone2 MUST equal full dump of clone1 byte-for-byte!
    assert_eq!(clone1.dump_full().unwrap(), clone2.dump_full().unwrap());
}

// ===========================================================================
// TEST 3: Multi-Generation Delta Chain (`base -> delta1 -> delta2 -> delta3`)
// ===========================================================================

#[test]
fn s2_multi_generation_delta_chain_create_release_reallocate_and_lineage() {
    let host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    let cfg = TableConfig {
        chunk_shift: 4, // 16 slots/chunk
        initial_generation: 0,
        magazine_shards: 2,
        release_empty_chunks: true,
    };

    // Helper to build a table with `lock`, `val: Guarded<u64>`, `cnt: Atomic<AtomicU64>`.
    let make_tbl = || {
        let t: Table<Dentry> = Table::new(Arc::clone(&domain), cfg);
        let l = t
            .add_named_lock_column("lock", LockLevel::DentryRow)
            .unwrap();
        let v = t
            .add_named_guarded_column::<u64>("val", l.domain())
            .unwrap();
        let c = t.add_named_atomic_column::<AtomicU64>("cnt").unwrap();
        (t, l, v, c)
    };

    // --- Generation 0 (Base): 2 full chunks (32 rows: chunks 0 & 1) ---
    let (t0, _l0, v0, c0) = make_tbl();
    let mut base_handles = Vec::new();
    for i in 0..32u64 {
        let mut d = t0.alloc_draft(&thread).unwrap();
        v0.init(&mut d, 0xAAAA_0000 + i);
        c0.init(&d, |a| a.store(100 + i, Ordering::Relaxed));
        base_handles.push(d.publish());
    }
    t0.flush_for_snapshot(&mut thread);
    let base_bytes = t0.dump_full().unwrap();
    let base_layout = parse_base_layout(&base_bytes).unwrap();
    let base_src = host.mock.register_source(base_bytes.clone());

    // --- Generation 1 (delta1): restore from base, mutate row 0, release ALL of
    //     chunk 1 (Absent + gen_floor=2), and allocate new chunk 2? Actually
    //     allocating after freeing chunk 1 reuses chunk 1 (Hazard A:F8.2:
    //     released base chunk reused -> ReplaceZeroed)! Let's ALSO test releasing
    //     chunk 0 later without reallocating! ---
    let (mut t1, l1, v1, _c1) = make_tbl();
    t1.restore_mapped_base(base_src, &base_layout, &[]).unwrap();

    // Mutate row 2 in chunk 0.
    {
        let mut wg = l1.write(&t1, base_handles[2]).unwrap();
        *wg.write(&v1) = 0x1111_2222;
    }
    // Free ALL rows of chunk 1 -> flush -> chunk 1 becomes Absent (gen_floor = 2).
    for &h in &base_handles[16..32] {
        assert!(t1.free(&thread, h));
    }
    t1.flush_for_snapshot(&mut thread);
    assert_eq!(t1.chunk_directory()[1].state, ChunkState::Absent);
    assert_eq!(t1.chunk_directory()[1].gen_floor, 2);

    let delta1 = t1.dump_dirty_delta().unwrap();

    // --- Generation 2 (delta2): restore `base + delta1`, allocate 20 new rows:
    //     reuses chunk 1 (with `gen_floor = 2` -> new handles have gen = 3!)
    //     AND allocates brand new chunk 2 (`ReplaceZeroed`)! ---
    let (mut t2, l2, v2, c2) = make_tbl();
    t2.restore_mapped_base(base_src, &base_layout, &[&delta1])
        .unwrap();
    assert_eq!(t2.chunk_directory()[1].state, ChunkState::Absent);
    assert_eq!(t2.chunk_directory()[1].gen_floor, 2);

    // Simulate incremental dirty tracking reset after restore!
    let mut regions_t2 = Vec::new();
    if let Some(r) = t2.header_chunk_region(0) {
        regions_t2.push(r.id);
    }
    if let Some(r) = v2.chunk_region(0) {
        regions_t2.push(r.id);
    }
    if let Some(r) = c2.chunk_region(0) {
        regions_t2.push(r.id);
    }
    host.mock.reset_dirty_baselines(&regions_t2);

    // Mutate counter on row 3 (chunk 0 -> incremental delta2 has ONLY this page
    // on chunk 0, NOT row 2 from delta1!).
    {
        let pin = thread.pin();
        c2.get(&pin, &t2, base_handles[3])
            .unwrap()
            .store(9999, Ordering::Relaxed);
    }
    // Allocate 18 new rows: 16 fill chunk 1 (gen = 3 > old gen 1!), 2 open chunk 2!
    let mut gen2_handles = Vec::new();
    for i in 0..18u64 {
        let mut d = t2.alloc_draft(&thread).unwrap();
        // Deliberately leave `v2` default-zero on even rows to prove old base
        // bytes (`0xAAAA_00xx`) from base chunk 1 NEVER leak back (Hazard A:F8.2)!
        if i % 2 == 1 {
            v2.init(&mut d, 0x2222_0000 + i);
        }
        c2.init(&d, |a| a.store(2000 + i, Ordering::Relaxed));
        gen2_handles.push(d.publish());
    }
    for &h in &gen2_handles[..16] {
        assert_eq!(
            h.generation, 3,
            "reused chunk 1 must start at gen_floor + 1 = 3"
        );
    }
    t2.flush_for_snapshot(&mut thread);
    let delta2 = t2.dump_dirty_delta().unwrap();

    // --- Generation 3 (delta3): incremental pass on the SAME live table `t2`!
    //     Mark delta baseline, reset mock dirty baselines, mutate 1 row in
    //     chunk 2 (OverlayExisting over ReplaceZeroed!), and dump delta3! ---
    let d2_info = inspect_snapshot(&delta2).unwrap();
    t2.mark_delta_baseline(d2_info.image_digest);
    let mut all_t2_regions = Vec::new();
    for ci in 0..3 {
        if let Some(r) = t2.header_chunk_region(ci) {
            all_t2_regions.push(r.id);
        }
        if let Some(r) = v2.chunk_region(ci) {
            all_t2_regions.push(r.id);
        }
        if let Some(r) = c2.chunk_region(ci) {
            all_t2_regions.push(r.id);
        }
    }
    host.mock.reset_dirty_baselines(&all_t2_regions);
    {
        let mut wg = l2.write(&t2, gen2_handles[17]).unwrap();
        *wg.write(&v2) = 0x3333_4444;
    }
    let delta3 = t2.dump_dirty_delta().unwrap();

    // --- Verify FULL chain restore in BOTH mapped-base AND full-in-memory modes! ---
    for mapped in [true, false] {
        let (mut tr, lr, vr, cr) = make_tbl();
        if mapped {
            tr.restore_mapped_base(base_src, &base_layout, &[&delta1, &delta2, &delta3])
                .unwrap();
        } else {
            tr.restore_full_with_deltas(&base_bytes, &[&delta1, &delta2, &delta3])
                .unwrap();
        }

        // Old chunk 1 handles (gen 1) MUST be rejected!
        for &old_h in &base_handles[16..32] {
            assert!(!tr.is_live(old_h));
        }
        // Chunk 0 live rows preserve base + delta1 + delta2 mutations!
        assert_eq!(
            *lr.read(&tr, base_handles[2]).unwrap().read(&vr),
            0x1111_2222
        );
        assert_eq!(
            *lr.read(&tr, base_handles[5]).unwrap().read(&vr),
            0xAAAA_0005
        );
        {
            let pin = thread.pin();
            assert_eq!(
                cr.get(&pin, &tr, base_handles[3])
                    .unwrap()
                    .load(Ordering::Relaxed),
                9999
            );
        }
        // Chunk 1 & 2 new rows: even rows MUST be 0 (NO base byte leakage!),
        // odd rows preserve delta2, row 17 preserves delta3!
        for (i, &h) in gen2_handles.iter().enumerate() {
            assert!(tr.is_live(h));
            let val = *lr.read(&tr, h).unwrap().read(&vr);
            let expected = if i == 17 {
                0x3333_4444
            } else if i % 2 == 1 {
                0x2222_0000 + i as u64
            } else {
                0
            };
            assert_eq!(
                val, expected,
                "row {i} (mapped={mapped}) leaked stale base bytes or lost delta!"
            );
            let pin = thread.pin();
            assert_eq!(
                cr.get(&pin, &tr, h).unwrap().load(Ordering::Relaxed),
                2000 + i as u64
            );
        }
        assert_eq!(tr.dump_full().unwrap(), t2.dump_full().unwrap());
    }

    // Verify parent digest mismatch is cleanly rejected!
    let (other_t, _, _, _) = make_tbl();
    let other_base = other_t.dump_full().unwrap();
    let other_layout = parse_base_layout(&other_base).unwrap();
    let other_src = host.mock.register_source(other_base);
    let (mut bad_t, _, _, _) = make_tbl();
    let err = bad_t
        .restore_mapped_base(other_src, &other_layout, &[&delta1])
        .unwrap_err();
    assert!(matches!(err, PersistError::ParentDigestMismatch { .. }));
}

// ===========================================================================
// TEST 4: Burst Create/Delete -> Flush -> Dump -> Restore -> Alloc (ABA & Free Reuse)
// ===========================================================================

#[test]
fn s2_burst_create_delete_restore_prevents_aba_and_recycles_partial_chunks() {
    let _host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    let cfg = TableConfig {
        chunk_shift: 5, // 32 slots/chunk
        initial_generation: 0,
        magazine_shards: 4,
        release_empty_chunks: true,
    };
    let t1: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let l1 = t1
        .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
        .unwrap();
    let v1 = t1
        .add_named_guarded_column::<u64>("payload", l1.domain())
        .unwrap();

    // Burst: allocate 5 chunks (160 rows).
    let mut all = Vec::new();
    for i in 0..160u64 {
        let mut d = t1.alloc_draft(&thread).unwrap();
        v1.init(&mut d, 0xBEEF_0000 + i);
        all.push(d.publish());
    }

    // Cycle chunk 0 twice so its gen_floor climbs to >= 4!
    for &h in &all[0..32] {
        assert!(t1.free(&thread, h));
    }
    t1.flush_for_snapshot(&mut thread);
    assert_eq!(t1.chunk_directory()[0].state, ChunkState::Absent);
    assert_eq!(t1.chunk_directory()[0].gen_floor, 2);

    // Reallocate 32 rows (reuses chunk 0 with gen = 3), then free them all again -> gen_floor = 4!
    let mut round2 = Vec::new();
    for i in 0..32u64 {
        let mut d = t1.alloc_draft(&thread).unwrap();
        v1.init(&mut d, 0xCAFE_0000 + i);
        round2.push(d.publish());
    }
    for &h in &round2 {
        assert_eq!(h.generation, 3);
        assert!(t1.free(&thread, h));
    }
    // Also free ALL of chunk 2 (64..96) and HALF of chunk 1 (even indices in 32..64).
    for &h in &all[64..96] {
        assert!(t1.free(&thread, h));
    }
    for idx in (32..64).step_by(2) {
        assert!(t1.free(&thread, all[idx]));
    }
    t1.flush_for_snapshot(&mut thread);

    assert_eq!(t1.chunk_directory()[0].state, ChunkState::Absent);
    assert_eq!(t1.chunk_directory()[0].gen_floor, 4);
    assert_eq!(t1.chunk_directory()[1].state, ChunkState::Present);
    assert_eq!(t1.chunk_directory()[1].live_count, 16);
    assert_eq!(t1.chunk_directory()[2].state, ChunkState::Absent);
    assert_eq!(t1.chunk_directory()[2].gen_floor, 2);

    let snap = t1.dump_full().unwrap();

    // Restore into fresh table `t2`!
    let mut t2: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let l2 = t2
        .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
        .unwrap();
    let v2 = t2
        .add_named_guarded_column::<u64>("payload", l2.domain())
        .unwrap();
    t2.restore_full(&snap).unwrap();
    assert_eq!(t2.stats().live_rows, 16 + 64); // 16 in chunk 1 + 64 in chunks 3 & 4

    // First 16 allocations MUST cleanly recycle the 16 free slots in partially-filled
    // chunk 1 (indices 32, 34, ..., 62) with `generation == 3` AND zero-initialized
    // payload (NO stale `0xBEEF_00xx` or mock `0xA5` poison bytes!).
    let mut recycled = Vec::new();
    for _ in 0..16 {
        let h = t2.alloc(&thread).unwrap();
        assert!(
            (32..64).contains(&h.index) && h.index.is_multiple_of(2),
            "expected recycling even slot in chunk 1, got {h:?}"
        );
        assert_eq!(
            h.generation, 3,
            "recycled slot must advance generation to 3"
        );
        let rg = l2.read(&t2, h).unwrap();
        assert_eq!(
            *rg.read(&v2),
            0,
            "recycled slot MUST be cleanly zero-initialized on reuse"
        );
        recycled.push(h);
    }

    // Next allocation MUST reuse Absent chunk 0 with `gen_floor == 4` -> new
    // handle has `generation == 5`, rejecting BOTH round1 (gen 1) and round2 (gen 3)
    // handles (no ABA across snapshot/restore!).
    let h_new_c0 = t2.alloc(&thread).unwrap();
    assert!(h_new_c0.index < 32);
    assert_eq!(h_new_c0.generation, 5);
    assert!(!t2.is_live(all[h_new_c0.index as usize]));
    assert!(!t2.is_live(round2[h_new_c0.index as usize]));
    assert!(t2.is_live(h_new_c0));
    assert_eq!(*l2.read(&t2, h_new_c0).unwrap().read(&v2), 0);

    // Free every single live row in `t2` and flush -> live_rows == 0, present_chunks == 0!
    let mut all_live = Vec::new();
    t2.for_each_live(|h| all_live.push(h));
    assert_eq!(all_live.len(), t2.stats().live_rows);
    for h in all_live {
        assert!(t2.free(&thread, h));
    }
    t2.flush_for_snapshot(&mut thread);
    assert_eq!(t2.stats().live_rows, 0);
    assert_eq!(t2.stats().present_chunks, 0);
}

// ===========================================================================
// TEST 5: Schema Mismatch Rejection + Schema Upgrade Hooks (Add Col & Widen Col)
// ===========================================================================

struct WidenMetaV1ToV2Upgrade;

impl TableSchemaUpgrade for WidenMetaV1ToV2Upgrade {
    fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
        if source.schema_version != 1 || target.schema_version != 2 {
            return Err(PersistError::UnsupportedSchemaUpgrade {
                from_version: source.schema_version,
                to_version: target.schema_version,
                reason: "only v1 -> v2 supported".to_owned(),
            });
        }
        let mut plans = Vec::with_capacity(target.columns.len());
        for col in &target.columns {
            match col.name.as_str() {
                "meta" => plans.push(ColumnUpgradePlan::TransformRow),
                "new_flags" => plans.push(ColumnUpgradePlan::ZeroDefault),
                "computed_tag" => plans.push(ColumnUpgradePlan::TransformRow),
                other => {
                    let src_idx = source.column_index_by_name(other).ok_or_else(|| {
                        PersistError::UnsupportedSchemaUpgrade {
                            from_version: source.schema_version,
                            to_version: target.schema_version,
                            reason: format!("missing source column `{other}`"),
                        }
                    })?;
                    plans.push(ColumnUpgradePlan::DirectFromSource {
                        source_col_idx: src_idx,
                    });
                }
            }
        }
        Ok(plans)
    }

    fn transform_row(
        &self,
        _target_col_idx: usize,
        target_col: &ColumnDescriptor,
        source_row: &SourceRowView<'_>,
        dst: &mut [u8],
    ) -> Result<(), PersistError> {
        let old_meta_bytes = source_row
            .column_bytes_by_name("meta")
            .ok_or(PersistError::CorruptImage("missing v1 meta column"))?;
        let old = MetaV1::read_plain(old_meta_bytes);
        match target_col.name.as_str() {
            "meta" => {
                let upgraded = MetaV2 {
                    ino: old.ino,
                    mode: old.mode,
                    nlink: old.nlink,
                    generation_tag: (source_row.generation() as u64) << 32
                        | (source_row.row_index() as u64),
                };
                upgraded.write_plain(dst);
            }
            "computed_tag" => {
                let tag: u64 = old.ino.wrapping_mul(3) ^ (old.mode as u64);
                tag.write_plain(dst);
            }
            _ => {}
        }
        Ok(())
    }
}

#[test]
fn s2_schema_mismatch_rejection_and_schema_upgrade_hooks() {
    let host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let cfg = TableConfig {
        chunk_shift: 6, // 64 slots/chunk
        initial_generation: 0,
        magazine_shards: 2,
        release_empty_chunks: true,
    };

    // Build a v1 table with columns `["meta" (MetaV1 16B), "name" (FrozenLabel48)]`.
    let v1: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), cfg, 1);
    let v1_lock = v1
        .add_named_lock_column("lock", LockLevel::DentryRow)
        .unwrap();
    let v1_meta = v1
        .add_named_guarded_column::<MetaV1>("meta", v1_lock.domain())
        .unwrap();
    let v1_name = v1.add_named_frozen_column::<FrozenLabel48>("name").unwrap();

    let mut handles = Vec::new();
    for i in 0..80u64 {
        let mut d = v1.alloc_draft(&thread).unwrap();
        v1_meta.init(
            &mut d,
            MetaV1 {
                ino: 500 + i,
                mode: 0o100644,
                nlink: (i as u32) + 1,
            },
        );
        v1_name.init(&mut d, make_label(&format!("file-{i}"), i * 13 + 7));
        handles.push(d.publish());
    }
    v1.flush_for_snapshot(&mut thread);
    let v1_bytes = v1.dump_full().unwrap();
    let v1_layout = parse_base_layout(&v1_bytes).unwrap();
    let v1_src = host.mock.register_source(v1_bytes.clone());

    // --- 1. Rejections ---
    // (a) Checksum corruption rejected!
    let mut corrupted = v1_bytes.clone();
    let last = corrupted.len() - 1;
    corrupted[last] ^= 0x01;
    assert!(matches!(
        inspect_snapshot(&corrupted),
        Err(PersistError::ChecksumMismatch { .. })
    ));

    // (b) Wrong ObjectKind rejected!
    let mut wrong_kind: Table<Task> = Table::with_schema_version(Arc::clone(&domain), cfg, 1);
    assert!(matches!(
        wrong_kind.restore_full(&v1_bytes),
        Err(PersistError::KindMismatch { .. })
    ));

    // (c) Wrong chunk_shift rejected!
    let mut wrong_shift: Table<Dentry> = Table::with_schema_version(
        Arc::clone(&domain),
        TableConfig {
            chunk_shift: 5,
            ..cfg
        },
        1,
    );
    assert!(matches!(
        wrong_shift.restore_full(&v1_bytes),
        Err(PersistError::ChunkShiftMismatch { .. })
    ));

    // (d) Wrong schema_version rejected without upgrade hook!
    let mut wrong_ver: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), cfg, 2);
    let wv_lock = wrong_ver
        .add_named_lock_column("lock", LockLevel::DentryRow)
        .unwrap();
    let _ = wrong_ver
        .add_named_guarded_column::<MetaV1>("meta", wv_lock.domain())
        .unwrap();
    let _ = wrong_ver
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();
    assert!(matches!(
        wrong_ver.restore_full(&v1_bytes),
        Err(PersistError::SchemaVersionMismatch {
            expected: 2,
            found: 1
        })
    ));

    // (e) Extra column / column mismatch rejected without upgrade hook!
    let mut wrong_col: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), cfg, 1);
    let wc_lock = wrong_col
        .add_named_lock_column("lock", LockLevel::DentryRow)
        .unwrap();
    let _ = wrong_col
        .add_named_guarded_column::<MetaV2>("meta", wc_lock.domain())
        .unwrap();
    let _ = wrong_col
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();
    assert!(matches!(
        wrong_col.restore_full(&v1_bytes),
        Err(PersistError::ColumnSchemaMismatch { .. })
    ));

    // (f) Non-empty target table rejected!
    let mut non_empty: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), cfg, 1);
    let _ = non_empty.alloc(&thread).unwrap();
    assert_eq!(
        non_empty.restore_full(&v1_bytes),
        Err(PersistError::TargetTableNotEmpty)
    );

    // --- 2. Built-in `AdditiveZeroUpgrade` (v1 -> v2 adding new zero-default column) ---
    for mapped in [true, false] {
        let mut v2_add: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), cfg, 2);
        let l = v2_add
            .add_named_lock_column("lock", LockLevel::DentryRow)
            .unwrap();
        let meta = v2_add
            .add_named_guarded_column::<MetaV1>("meta", l.domain())
            .unwrap();
        let name = v2_add
            .add_named_frozen_column::<FrozenLabel48>("name")
            .unwrap();
        let extra = v2_add
            .add_named_atomic_column::<AtomicU64>("extra_flags")
            .unwrap();

        let map_before = host.mock.map_private_calls_for_source(v1_src);
        if mapped {
            v2_add
                .restore_mapped_base_with_upgrade(
                    v1_src,
                    &v1_layout,
                    &[],
                    &AdditiveZeroUpgrade::new(),
                )
                .unwrap();
            // 2 chunks * (Header + meta + name) = 6 `map_readonly_private` calls!
            // `extra_flags` is allocated fresh anonymous zeroed!
            assert_eq!(
                host.mock.map_private_calls_for_source(v1_src) - map_before,
                6
            );
            assert!(meta.dirty_pages_for_snapshot().unwrap().is_empty());
            assert!(name.dirty_pages_for_snapshot().unwrap().is_empty());
        } else {
            v2_add
                .restore_full_with_upgrade(&v1_bytes, &[], &AdditiveZeroUpgrade::new())
                .unwrap();
        }

        let pin = thread.pin();
        for (i, &h) in handles.iter().enumerate() {
            assert_eq!(l.read(&v2_add, h).unwrap().read(&meta).ino, 500 + i as u64);
            assert_eq!(
                name.get(&pin, &v2_add, h).unwrap().hash,
                (i as u64) * 13 + 7
            );
            assert_eq!(
                extra.get(&pin, &v2_add, h).unwrap().load(Ordering::Relaxed),
                0,
                "newly added column must be zero-defaulted"
            );
        }
    }

    // --- 3. Custom `WidenMetaV1ToV2Upgrade` (widening `meta` 16B->24B, adding
    //     zero-default `new_flags`, adding computed `computed_tag`, while keeping
    //     unchanged `name` zero-copy `MAP_PRIVATE`!) ---
    for mapped in [true, false] {
        let mut v2: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), cfg, 2);
        let l = v2
            .add_named_lock_column("lock", LockLevel::DentryRow)
            .unwrap();
        let meta2 = v2
            .add_named_guarded_column::<MetaV2>(ColumnSpec::new("meta").with_version(2), l.domain())
            .unwrap();
        let name2 = v2.add_named_frozen_column::<FrozenLabel48>("name").unwrap();
        let new_flags = v2
            .add_named_atomic_column::<AtomicU32>("new_flags")
            .unwrap();
        let computed = v2.add_named_frozen_column::<u64>("computed_tag").unwrap();

        if mapped {
            v2.restore_mapped_base_with_upgrade(v1_src, &v1_layout, &[], &WidenMetaV1ToV2Upgrade)
                .unwrap();
            // Unchanged `name2` column + `Header` stayed ZERO-COPY clean `MAP_PRIVATE`!
            assert!(v2.header_dirty_pages_for_snapshot().unwrap().is_empty());
            assert!(name2.dirty_pages_for_snapshot().unwrap().is_empty());
        } else {
            v2.restore_full_with_upgrade(&v1_bytes, &[], &WidenMetaV1ToV2Upgrade)
                .unwrap();
        }

        let pin = thread.pin();
        for (i, &h) in handles.iter().enumerate() {
            let m = *l.read(&v2, h).unwrap().read(&meta2);
            assert_eq!(m.ino, 500 + i as u64);
            assert_eq!(m.mode, 0o100644);
            assert_eq!(m.nlink, (i as u32) + 1);
            assert_eq!(
                m.generation_tag,
                ((h.generation as u64) << 32) | (h.index as u64)
            );
            assert_eq!(name2.get(&pin, &v2, h).unwrap().hash, (i as u64) * 13 + 7);
            assert_eq!(
                new_flags.get(&pin, &v2, h).unwrap().load(Ordering::Relaxed),
                0
            );
            assert_eq!(
                *computed.get(&pin, &v2, h).unwrap(),
                (500 + i as u64).wrapping_mul(3) ^ 0o100644
            );
        }
    }

    // --- 4. Canary rollback (`allow_drop_unknown_columns = true`): load v2 snapshot
    //     back into a v1 table that doesn't know about the added column! ---
    let mut v2_canary: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), cfg, 2);
    let vc_lock = v2_canary
        .add_named_lock_column("lock", LockLevel::DentryRow)
        .unwrap();
    let _ = v2_canary
        .add_named_guarded_column::<MetaV1>("meta", vc_lock.domain())
        .unwrap();
    let _ = v2_canary
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();
    let _ = v2_canary
        .add_named_atomic_column::<AtomicU64>("canary_only_col")
        .unwrap();
    v2_canary
        .restore_full_with_upgrade(&v1_bytes, &[], &AdditiveZeroUpgrade::new())
        .unwrap();
    let v2_canary_bytes = v2_canary.dump_full().unwrap();

    let mut v1_rollback: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), cfg, 1);
    let rb_lock = v1_rollback
        .add_named_lock_column("lock", LockLevel::DentryRow)
        .unwrap();
    let rb_meta = v1_rollback
        .add_named_guarded_column::<MetaV1>("meta", rb_lock.domain())
        .unwrap();
    let rb_name = v1_rollback
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();
    v1_rollback
        .restore_full_with_upgrade(
            &v2_canary_bytes,
            &[],
            &AdditiveZeroUpgrade::new().with_drop_unknown_columns(true),
        )
        .unwrap();
    assert_eq!(
        rb_lock
            .read(&v1_rollback, handles[7])
            .unwrap()
            .read(&rb_meta)
            .ino,
        507
    );
    assert_eq!(
        rb_name
            .get(&thread.pin(), &v1_rollback, handles[7])
            .unwrap()
            .hash,
        7 * 13 + 7
    );
}

// ===========================================================================
// TEST 6: Real Linux `MAP_PRIVATE` + `PAGEMAP_SCAN` (`vec_len <= 512`) E2E!
// ===========================================================================

#[cfg(target_os = "linux")]
#[test]
fn s2_linux_real_map_private_and_pagemap_scan_end_to_end() {
    let host = router_host();
    let _scope = LinuxHostScope::enter();
    let tmp = linux_host::TempDirGuard::new("linux-e2e");

    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    // 1024 slots/chunk:
    // - Header: 1024 * 4 B = 4 KiB (1 page/chunk)
    // - Guarded u64: 1024 * 8 B = 8 KiB (2 pages/chunk)
    // - Frozen FrozenLabel48: 1024 * 48 B = 48 KiB (12 pages/chunk)
    let cfg = TableConfig {
        chunk_shift: 10,
        initial_generation: 0,
        magazine_shards: 2,
        release_empty_chunks: true,
    };

    let base_tbl: Table<Dentry> = Table::new(Arc::clone(&domain), cfg);
    let b_lock = base_tbl
        .add_named_lock_column("lock", LockLevel::DentryRow)
        .unwrap();
    let b_val = base_tbl
        .add_named_guarded_column::<u64>("val", b_lock.domain())
        .unwrap();
    let b_name = base_tbl
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();

    // Populate 3 chunks (3072 rows).
    let mut handles = Vec::with_capacity(3072);
    for i in 0..3072u64 {
        let mut d = base_tbl.alloc_draft(&thread).unwrap();
        b_val.init(&mut d, 0xF00D_0000 + i);
        b_name.init(&mut d, make_label(&format!("linux-{i:04}"), i * 29 + 3));
        handles.push(d.publish());
    }
    base_tbl.flush_for_snapshot(&mut thread);

    let base_bytes = base_tbl.dump_full().unwrap();
    let base_layout = parse_base_layout(&base_bytes).unwrap();
    let source_id = host
        .linux
        .register_temp_file(&tmp, "table_base.rvtb", &base_bytes);

    // 1. Restore clone1 via REAL Linux `mmap(MAP_PRIVATE)`!
    let host_ps = host.linux.page_size();
    let pages_per_host_page = host_ps / SNAPSHOT_PAGE_SIZE;

    let mut clone1: Table<Dentry> = Table::new(Arc::clone(&domain), cfg);
    let c1_lock = clone1
        .add_named_lock_column("lock", LockLevel::DentryRow)
        .unwrap();
    let c1_val = clone1
        .add_named_guarded_column::<u64>("val", c1_lock.domain())
        .unwrap();
    let c1_name = clone1
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();

    clone1
        .restore_mapped_base(source_id, &base_layout, &[])
        .unwrap();

    // True lazy Header restore (Fix #6): clean `MAP_PRIVATE` Header pages MUST
    // remain genuinely unfaulted (`PM_PRESENT == 0` in `/proc/self/pagemap`)
    // immediately after `restore_mapped_base` before any row is accessed!
    for ci in 0..3 {
        let hdr_reg = clone1.header_chunk_region(ci).unwrap();
        assert!(
            !host.linux.is_first_page_present(hdr_reg.id),
            "clean mapped-base Header chunk {ci} MUST stay unfaulted after restore_mapped_base"
        );
    }

    // Read ALL 3072 rows (faulting in read-only file-backed PTEs!) and verify
    // Linux `PAGEMAP_SCAN` reports EXACTLY 0 dirty pages!
    {
        let pin = thread.pin();
        for (i, &h) in handles.iter().enumerate() {
            assert_eq!(
                *c1_lock.read(&clone1, h).unwrap().read(&c1_val),
                0xF00D_0000 + i as u64
            );
            assert_eq!(
                c1_name.get(&pin, &clone1, h).unwrap().hash,
                (i as u64) * 29 + 3
            );
        }
    }

    let scan_before = host.linux.pagemap_scan_calls();
    let pread_before = host.linux.pread_fallback_calls();
    let dirty0 = clone1.dirty_pages_for_snapshot().unwrap();
    assert_eq!(
        dirty0.total_dirty_pages(),
        0,
        "read-only faulted MAP_PRIVATE base chunks MUST have 0 OS dirty pages"
    );

    // 2. Mutate 1 single row: chunk 1, slot 600 (byte offset 600 * 8 = 4800).
    let target_idx = 1024 + 600;
    let target_host_page_off = ((600 * 8) / host_ps) * host_ps;
    {
        let mut wg = c1_lock.write(&clone1, handles[target_idx]).unwrap();
        *wg.write(&c1_val) = 0x5555_AAAA_1234_5678;
    }

    let dirty1 = clone1.dirty_pages_for_snapshot().unwrap();
    assert!(
        dirty1.header_dirty_pages.is_empty(),
        "Header MUST have 0 OS dirty pages"
    );
    assert!(
        c1_name.dirty_pages_for_snapshot().unwrap().is_empty(),
        "untouched FrozenColumn MUST have 0 OS dirty pages"
    );
    let val_dirty = c1_val.dirty_pages_for_snapshot().unwrap();
    assert_eq!(
        val_dirty.len(),
        pages_per_host_page,
        "OS PAGEMAP_SCAN must report EXACTLY {pages_per_host_page} dirty 4 KiB pages (= 1 host page)"
    );
    for (k, slice) in val_dirty.iter().enumerate() {
        assert_eq!(slice.chunk_idx, 1);
        assert_eq!(
            slice.page_offset,
            target_host_page_off + k * SNAPSHOT_PAGE_SIZE
        );
    }

    let delta1 = clone1.dump_dirty_delta().unwrap();

    // 3. Restore clone2 from real `MAP_PRIVATE` base + delta1, mutate chunk 2
    //    slot 5 (page 0 of `val`), dump delta2, restore clone3 from base + [delta1, delta2]!
    let mut clone2: Table<Dentry> = Table::new(Arc::clone(&domain), cfg);
    let c2_lock = clone2
        .add_named_lock_column("lock", LockLevel::DentryRow)
        .unwrap();
    let c2_val = clone2
        .add_named_guarded_column::<u64>("val", c2_lock.domain())
        .unwrap();
    let c2_name = clone2
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();
    clone2
        .restore_mapped_base(source_id, &base_layout, &[&delta1])
        .unwrap();

    // Chunk 0 & chunk 2 MUST still have 0 OS dirty pages on clone2!
    let c2_dirty = c2_val.dirty_pages_for_snapshot().unwrap();
    assert_eq!(c2_dirty.len(), pages_per_host_page);
    for (k, slice) in c2_dirty.iter().enumerate() {
        assert_eq!(
            (slice.chunk_idx, slice.page_offset),
            (1, target_host_page_off + k * SNAPSHOT_PAGE_SIZE)
        );
    }
    assert!(clone2.header_dirty_pages_for_snapshot().unwrap().is_empty());
    assert!(c2_name.dirty_pages_for_snapshot().unwrap().is_empty());

    let target_idx2 = 2048 + 5;
    {
        let mut wg = c2_lock.write(&clone2, handles[target_idx2]).unwrap();
        *wg.write(&c2_val) = 0x7777_8888_9999_AAAA;
    }
    let delta2 = clone2.dump_dirty_delta().unwrap();

    let mut clone3: Table<Dentry> = Table::new(Arc::clone(&domain), cfg);
    let c3_lock = clone3
        .add_named_lock_column("lock", LockLevel::DentryRow)
        .unwrap();
    let c3_val = clone3
        .add_named_guarded_column::<u64>("val", c3_lock.domain())
        .unwrap();
    let c3_name = clone3
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();
    clone3
        .restore_mapped_base(source_id, &base_layout, &[&delta1, &delta2])
        .unwrap();

    assert_eq!(
        *c3_lock
            .read(&clone3, handles[target_idx])
            .unwrap()
            .read(&c3_val),
        0x5555_AAAA_1234_5678
    );
    assert_eq!(
        *c3_lock
            .read(&clone3, handles[target_idx2])
            .unwrap()
            .read(&c3_val),
        0x7777_8888_9999_AAAA
    );
    assert_eq!(
        *c3_lock.read(&clone3, handles[0]).unwrap().read(&c3_val),
        0xF00D_0000
    );
    assert_eq!(
        c3_name
            .get(&thread.pin(), &clone3, handles[3071])
            .unwrap()
            .hash,
        3071 * 29 + 3
    );
    assert_eq!(clone3.dump_full().unwrap(), clone2.dump_full().unwrap());

    // 4. Stress the Linux 6.18 `PAGEMAP_SCAN` `vec_len <= 512` hazard!
    //    Create a single large chunk with >1200 4 KiB pages (1024 slots * 4096 B
    //    or 16384 slots * 512 B = 8 MiB = 2048 pages), map it `MAP_PRIVATE`,
    //    dirty EVERY OTHER page (= 1024 non-contiguous dirty regions, > 512!),
    //    and verify `dirty_pages_for_snapshot()` reports EXACTLY 1024 pages with
    //    ZERO duplicates and ZERO missed pages!
    let big_cfg = TableConfig {
        chunk_shift: 14, // 16384 slots/chunk
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    };
    let big_base: Table<Task> = Table::new(Arc::clone(&domain), big_cfg);
    let big_col = big_base
        .add_named_atomic_column::<[AtomicU64; 64]>("slab512") // 512 B/slot -> 8 MiB = 2048 pages!
        .unwrap();
    let mut big_handles = Vec::with_capacity(16384);
    for i in 0..16384u64 {
        let d = big_base.alloc_draft(&thread).unwrap();
        big_col.init(&d, |arr| arr[0].store(i + 1, Ordering::Relaxed));
        big_handles.push(d.publish());
    }
    big_base.flush_for_snapshot(&mut thread);
    let big_bytes = big_base.dump_full().unwrap();
    let big_layout = parse_base_layout(&big_bytes).unwrap();
    let big_src = host
        .linux
        .register_temp_file(&tmp, "big_table.rvtb", &big_bytes);

    let mut big_clone: Table<Task> = Table::new(Arc::clone(&domain), big_cfg);
    let big_clone_col = big_clone
        .add_named_atomic_column::<[AtomicU64; 64]>("slab512")
        .unwrap();
    big_clone
        .restore_mapped_base(big_src, &big_layout, &[])
        .unwrap();

    // Compute counts from `host_ps` (supports 4 KiB, 16 KiB, and 64 KiB Linux
    // kernels cleanly without hardcoding 4 KiB assumptions!).
    // On 4 KiB kernels: 2048 host pages -> touching every even host page yields
    // 1024 non-contiguous dirty regions (> 2x the Linux 6.18 `PAGEMAP_WALK_SIZE = 512` limit!).
    let total_bytes = 16384 * 512;
    let total_host_pages = total_bytes / host_ps;
    let slots_per_host_page = host_ps / 512;
    let expected_dirty_4k = (total_host_pages / 2) * pages_per_host_page;
    {
        let pin = thread.pin();
        for hp in (0..total_host_pages).step_by(2) {
            let h = big_handles[hp * slots_per_host_page];
            big_clone_col.get(&pin, &big_clone, h).unwrap()[0]
                .store(0x9000_0000 + hp as u64, Ordering::Relaxed);
        }
    }

    let big_dirty = big_clone_col.dirty_pages_for_snapshot().unwrap();
    assert_eq!(
        big_dirty.len(),
        expected_dirty_4k,
        "PAGEMAP_SCAN with vec_len <= 512 must report exact {expected_dirty_4k} dirty 4 KiB pages"
    );
    let mut expected_offsets = Vec::with_capacity(expected_dirty_4k);
    for hp in (0..total_host_pages).step_by(2) {
        let base_off = hp * host_ps;
        for sub in 0..pages_per_host_page {
            expected_offsets.push(base_off + sub * SNAPSHOT_PAGE_SIZE);
        }
    }
    for (slice, expected_off) in big_dirty.iter().zip(&expected_offsets) {
        assert_eq!(slice.chunk_idx, 0);
        assert_eq!(slice.page_offset, *expected_off);
    }

    // Confirm real `PAGEMAP_SCAN` ioctl actually executed on Linux >= 6.7,
    // and `/proc/self/pagemap` pread fallback ran on older kernels (e.g. 6.1/6.6).
    let kernel_ge_6_7 = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .and_then(|s| {
            let mut parts = s.trim().split('.');
            let major: u32 = parts.next()?.parse().ok()?;
            let minor_str = parts.next()?;
            let minor: u32 = minor_str
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse()
                .ok()?;
            Some((major, minor) >= (6, 7))
        })
        .unwrap_or(false);
    if kernel_ge_6_7 {
        assert!(
            host.linux.pagemap_scan_calls() > scan_before,
            "expected Linux PAGEMAP_SCAN ioctl to run on kernel >= 6.7"
        );
    } else {
        assert!(
            host.linux.pread_fallback_calls() > pread_before,
            "expected Linux /proc/self/pagemap pread fallback to run on kernel < 6.7"
        );
    }

    // 5. Real Linux MAP_PRIVATE base-bytes hazard test:
    //    Base chunk has slot 0 live and slot 1 free with stale non-zero bytes
    //    in the base file; restoring via MAP_PRIVATE and allocating slot 1 must
    //    explicitly initialize slot 1 to zero (never exposing stale base bytes).
    let hz_cfg = TableConfig {
        chunk_shift: 4,
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    };
    let hz_base: Table<Task> = Table::new(Arc::clone(&domain), hz_cfg);
    let hz_lock = hz_base
        .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
        .unwrap();
    let hz_val = hz_base
        .add_named_guarded_column::<u64>("val", hz_lock.domain())
        .unwrap();
    let mut hd0 = hz_base.alloc_draft(&thread).unwrap();
    hz_val.init(&mut hd0, 0xAAAA_AAAA);
    let hh0 = hd0.publish();
    let mut hd1 = hz_base.alloc_draft(&thread).unwrap();
    hz_val.init(&mut hd1, 0xDEAD_BEEF_CAFE_BABE);
    let hh1 = hd1.publish();
    // Free slot 1 -> chunk 0 stays Present (slot 0 live), stale 0xDEAD_BEEF... remains in file!
    assert!(hz_base.free(&thread, hh1));
    hz_base.flush_for_snapshot(&mut thread);
    let hz_bytes = hz_base.dump_full().unwrap();
    let hz_layout = parse_base_layout(&hz_bytes).unwrap();
    let hz_src = host
        .linux
        .register_temp_file(&tmp, "hz_base.rvtb", &hz_bytes);

    let mut hz_clone: Table<Task> = Table::new(Arc::clone(&domain), hz_cfg);
    let hzc_lock = hz_clone
        .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
        .unwrap();
    let hzc_val = hz_clone
        .add_named_guarded_column::<u64>("val", hzc_lock.domain())
        .unwrap();
    hz_clone
        .restore_mapped_base(hz_src, &hz_layout, &[])
        .unwrap();
    assert!(hz_clone.is_live(hh0));
    assert!(!hz_clone.is_live(hh1));
    // Allocate a new row -> recycles slot 1 -> MUST read 0, never 0xDEAD_BEEF_CAFE_BABE!
    let hh1_new = hz_clone.alloc(&thread).unwrap();
    assert_eq!(hh1_new.index, hh1.index);
    assert_eq!(hh1_new.generation, 3);
    assert_eq!(
        *hzc_lock.read(&hz_clone, hh1_new).unwrap().read(&hzc_val),
        0
    );

    host.linux.unregister_source(source_id);
    host.linux.unregister_source(big_src);
    host.linux.unregister_source(hz_src);
}

// ===========================================================================
// TEST 7: Overflow Radix Chunks (> DIRECT_CHUNKS), Empty Tables, Upgrade+Deltas,
//         Non-Direct-Mappable Layout, and Clean Rollback on Failed Restore
// ===========================================================================

define_atomic_row! {
    /// Intentionally contains 4 bytes of internal alignment padding (`size_of == 16`,
    /// `PLAIN_SIZE == 12`) so `DIRECT_MAP_COMPATIBLE == false`.
    #[derive(Debug)]
    struct PaddedGapAtomic {
        tag: AtomicU32,
        big: AtomicU64,
    }
}

#[test]
fn s2_overflow_chunks_empty_table_upgrade_with_deltas_and_rollback() {
    let host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    // 1. Empty table full dump/restore + delta adding chunk 0 (`ReplaceZeroed`)!
    let small_cfg = TableConfig {
        chunk_shift: 2, // 4 slots/chunk -> 25 chunks exercises 2-level radix overflow!
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    };
    let empty_t: Table<Dentry> = Table::new(Arc::clone(&domain), small_cfg);
    let _ = empty_t.add_named_frozen_column::<u64>("v").unwrap();
    let empty_full = empty_t.dump_full().unwrap();
    let empty_layout = parse_base_layout(&empty_full).unwrap();
    let empty_src = host.mock.register_source(empty_full.clone());

    let mut empty_restored: Table<Dentry> = Table::new(Arc::clone(&domain), small_cfg);
    let er_v = empty_restored.add_named_frozen_column::<u64>("v").unwrap();
    empty_restored
        .restore_mapped_base(empty_src, &empty_layout, &[])
        .unwrap();
    assert_eq!(empty_restored.stats().live_rows, 0);
    assert_eq!(empty_restored.stats().present_chunks, 0);

    // Allocate 100 rows (= 25 chunks -> chunks 16..25 sit in 2-level radix overflow!)
    let mut ov_handles = Vec::new();
    for i in 0..100u64 {
        let mut d = empty_restored.alloc_draft(&thread).unwrap();
        er_v.init(&mut d, i * 17 + 1);
        ov_handles.push(d.publish());
    }
    // Free chunk 18 (slots 72..76 -> Absent in overflow radix!) and chunk 2 (slots 8..12)
    for &h in &ov_handles[72..76] {
        assert!(empty_restored.free(&thread, h));
    }
    for &h in &ov_handles[8..12] {
        assert!(empty_restored.free(&thread, h));
    }
    empty_restored.flush_for_snapshot(&mut thread);

    // Test delta on top of empty base creating all 23 present chunks across direct + overflow!
    let ov_delta = empty_restored.dump_dirty_delta().unwrap();
    let mut ov_from_delta: Table<Dentry> = Table::new(Arc::clone(&domain), small_cfg);
    let ov_v = ov_from_delta.add_named_frozen_column::<u64>("v").unwrap();
    ov_from_delta
        .restore_mapped_base(empty_src, &empty_layout, &[&ov_delta])
        .unwrap();
    assert_eq!(ov_from_delta.stats().present_chunks, 23);
    assert_eq!(
        ov_from_delta.chunk_directory()[18].state,
        ChunkState::Absent
    );
    assert_eq!(ov_from_delta.chunk_directory()[18].gen_floor, 2);
    {
        let pin = thread.pin();
        for (i, &h) in ov_handles.iter().enumerate() {
            if (8..12).contains(&i) || (72..76).contains(&i) {
                assert!(!ov_from_delta.is_live(h));
            } else {
                assert_eq!(
                    *ov_v.get(&pin, &ov_from_delta, h).unwrap(),
                    i as u64 * 17 + 1
                );
            }
        }
    }

    // Full dump + mapped restore of the 25-chunk overflow table!
    let ov_full = ov_from_delta.dump_full().unwrap();
    let ov_layout = parse_base_layout(&ov_full).unwrap();
    let ov_src = host.mock.register_source(ov_full);
    let mut ov_mapped: Table<Dentry> = Table::new(Arc::clone(&domain), small_cfg);
    let ovm_v = ov_mapped.add_named_frozen_column::<u64>("v").unwrap();
    ov_mapped
        .restore_mapped_base(ov_src, &ov_layout, &[])
        .unwrap();
    assert_eq!(
        ov_mapped
            .dirty_pages_for_snapshot()
            .unwrap()
            .total_dirty_pages(),
        0
    );
    assert_eq!(
        *ovm_v
            .get(&thread.pin(), &ov_mapped, ov_handles[99])
            .unwrap(),
        99 * 17 + 1
    );

    // 2. Schema upgrade (`WidenMetaV1ToV2Upgrade`) WITH a v1 delta modifying a
    //    base chunk AND adding a brand-new `ReplaceZeroed` chunk!
    let up_cfg = TableConfig {
        chunk_shift: 4, // 16 slots/chunk
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    };
    let u_v1: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), up_cfg, 1);
    let u_l1 = u_v1
        .add_named_lock_column("lock", LockLevel::DentryRow)
        .unwrap();
    let u_m1 = u_v1
        .add_named_guarded_column::<MetaV1>("meta", u_l1.domain())
        .unwrap();
    let u_n1 = u_v1
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();
    let mut u_handles = Vec::new();
    for i in 0..16u64 {
        let mut d = u_v1.alloc_draft(&thread).unwrap();
        u_m1.init(
            &mut d,
            MetaV1 {
                ino: 10 + i,
                mode: 0o600,
                nlink: 1,
            },
        );
        u_n1.init(&mut d, make_label(&format!("u-{i}"), i + 1));
        u_handles.push(d.publish());
    }
    u_v1.flush_for_snapshot(&mut thread);
    let u_base_bytes = u_v1.dump_full().unwrap();
    let u_base_layout = parse_base_layout(&u_base_bytes).unwrap();
    let u_base_src = host.mock.register_source(u_base_bytes.clone());

    let mut u_v1_clone: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), up_cfg, 1);
    let uc_l = u_v1_clone
        .add_named_lock_column("lock", LockLevel::DentryRow)
        .unwrap();
    let uc_m = u_v1_clone
        .add_named_guarded_column::<MetaV1>("meta", uc_l.domain())
        .unwrap();
    let uc_n = u_v1_clone
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();
    u_v1_clone
        .restore_mapped_base(u_base_src, &u_base_layout, &[])
        .unwrap();
    // Mutate row 3 in chunk 0 AND allocate row 16 in new chunk 1!
    {
        let mut wg = uc_l.write(&u_v1_clone, u_handles[3]).unwrap();
        wg.write(&uc_m).ino = 9999;
    }
    let mut d16 = u_v1_clone.alloc_draft(&thread).unwrap();
    uc_m.init(
        &mut d16,
        MetaV1 {
            ino: 7777,
            mode: 0o777,
            nlink: 4,
        },
    );
    uc_n.init(&mut d16, make_label("chunk1-row", 4242));
    let h16 = d16.publish();
    u_v1_clone.flush_for_snapshot(&mut thread);
    let u_delta1 = u_v1_clone.dump_dirty_delta().unwrap();

    // Upgrade (v1_base + v1_delta1) directly into v2 via `restore_mapped_base_with_upgrade`!
    let mut u_v2: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), up_cfg, 2);
    let u2_l = u_v2
        .add_named_lock_column("lock", LockLevel::DentryRow)
        .unwrap();
    let u2_m = u_v2
        .add_named_guarded_column::<MetaV2>(ColumnSpec::new("meta").with_version(2), u2_l.domain())
        .unwrap();
    let u2_n = u_v2
        .add_named_frozen_column::<FrozenLabel48>("name")
        .unwrap();
    let u2_f = u_v2
        .add_named_atomic_column::<AtomicU32>("new_flags")
        .unwrap();
    let u2_c = u_v2.add_named_frozen_column::<u64>("computed_tag").unwrap();
    u_v2.restore_mapped_base_with_upgrade(
        u_base_src,
        &u_base_layout,
        &[&u_delta1],
        &WidenMetaV1ToV2Upgrade,
    )
    .unwrap();

    assert_eq!(
        u2_l.read(&u_v2, u_handles[3]).unwrap().read(&u2_m).ino,
        9999
    );
    assert_eq!(
        *u2_c.get(&thread.pin(), &u_v2, u_handles[3]).unwrap(),
        9999u64.wrapping_mul(3) ^ 0o600
    );
    assert_eq!(u2_l.read(&u_v2, h16).unwrap().read(&u2_m).ino, 7777);
    assert_eq!(u2_n.get(&thread.pin(), &u_v2, h16).unwrap().hash, 4242);
    assert_eq!(
        u2_f.get(&thread.pin(), &u_v2, h16)
            .unwrap()
            .load(Ordering::Relaxed),
        0
    );

    // 3. Non-direct-mappable `PaddedGapAtomic` (internal padding -> DIRECT_MAP_COMPATIBLE == false):
    //    - `restore_full` works 100%!
    //    - `restore_mapped_base` cleanly returns `ColumnNotDirectMappable` AND rolls back cleanly!
    let gap_src_tbl: Table<Task> = Table::new(Arc::clone(&domain), up_cfg);
    let gap_col = gap_src_tbl
        .add_named_atomic_column::<PaddedGapAtomic>("gap")
        .unwrap();
    assert!(!gap_col.descriptor().direct_map_compatible);
    assert_eq!(gap_col.descriptor().elem_size, 12);
    assert_eq!(gap_col.descriptor().elem_stride, 16);
    let gd = gap_src_tbl.alloc_draft(&thread).unwrap();
    gap_col.init(&gd, |g| {
        g.tag.store(0x1234_5678, Ordering::Relaxed);
        g.big.store(0xFEDC_BA98_7654_3210, Ordering::Relaxed);
    });
    let gh = gd.publish();
    gap_src_tbl.flush_for_snapshot(&mut thread);

    let gap_bytes = gap_src_tbl.dump_full().unwrap();
    let gap_layout = parse_base_layout(&gap_bytes).unwrap();
    let gap_src_id = host.mock.register_source(gap_bytes.clone());

    let mut gap_dst_tbl: Table<Task> = Table::new(Arc::clone(&domain), up_cfg);
    let gap_dst_col = gap_dst_tbl
        .add_named_atomic_column::<PaddedGapAtomic>("gap")
        .unwrap();
    // `restore_mapped_base` must reject non-direct-mappable column AND roll back cleanly!
    let err = gap_dst_tbl
        .restore_mapped_base(gap_src_id, &gap_layout, &[])
        .unwrap_err();
    assert_eq!(
        err,
        PersistError::ColumnNotDirectMappable {
            column_name: "gap".to_owned()
        }
    );
    assert_eq!(gap_dst_tbl.stats().present_chunks, 0);
    assert_eq!(gap_dst_tbl.stats().header_bytes, 0);
    assert_eq!(gap_dst_tbl.stats().column_bytes, 0);

    // After clean rollback, `restore_full` on the SAME table succeeds cleanly!
    gap_dst_tbl.restore_full(&gap_bytes).unwrap();
    let pin = thread.pin();
    let got = gap_dst_col.get(&pin, &gap_dst_tbl, gh).unwrap();
    assert_eq!(got.tag.load(Ordering::Relaxed), 0x1234_5678);
    assert_eq!(got.big.load(Ordering::Relaxed), 0xFEDC_BA98_7654_3210);
}

// ===========================================================================
// Audit Regression Tests (Fixes 1..9)
// ===========================================================================

/// Recompute the FNV-1a integrity digest at bytes `[20..28]` so crafted
/// negative test images pass whole-image checksum verification and directly
/// exercise structural / layout / semantic validators.
fn resign_snapshot_digest(buf: &mut [u8]) {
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

/// Custom `Plain` impl containing a `bool` with non-pow2 stride (3 bytes ->
/// straddles 4 KiB page boundaries). Inherits default `DIRECT_MAP_COMPATIBLE == false`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
struct CustomBoolRow {
    active: bool,
    tag: u16,
}

impl Plain for CustomBoolRow {
    const PLAIN_SIZE: usize = 3;

    fn zeroed() -> Self {
        Self {
            active: false,
            tag: 0,
        }
    }

    fn write_plain(&self, dst: &mut [u8]) {
        dst[0] = u8::from(self.active);
        dst[1..3].copy_from_slice(&self.tag.to_le_bytes());
    }

    fn read_plain(src: &[u8]) -> Self {
        Self {
            active: src[0] != 0,
            tag: u16::from_le_bytes([src[1], src[2]]),
        }
    }
}

/// Adversarial external `Plain` impl containing a `bool` that attempts to
/// override `DIRECT_MAP_COMPATIBLE = true` without holding the crate seal.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
struct ForgedDirectMapBool {
    flag: bool,
    code: u8,
    extra: u8,
}

impl Plain for ForgedDirectMapBool {
    const PLAIN_SIZE: usize = 3;
    const DIRECT_MAP_COMPATIBLE: bool = true;

    fn zeroed() -> Self {
        Self {
            flag: false,
            code: 0,
            extra: 0,
        }
    }

    fn write_plain(&self, dst: &mut [u8]) {
        dst[0] = u8::from(self.flag);
        dst[1] = self.code;
        dst[2] = self.extra;
    }

    fn read_plain(src: &[u8]) -> Self {
        Self {
            flag: src[0] != 0,
            code: src[1],
            extra: src[2],
        }
    }
}

#[test]
fn s2_audit_1_and_8_sealed_direct_map_custom_bool_seqlock_and_ownership_validation() {
    let host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    // 1. Default `Plain::DIRECT_MAP_COMPATIBLE` is `false` for manual impls;
    //    `SeqLock`, `AtomicCounters` (embedding `SeqLock`), and `OwnershipWord`
    //    all have `DIRECT_MAP_COMPATIBLE == false`.
    const {
        assert!(!CustomBoolRow::DIRECT_MAP_COMPATIBLE);
        assert!(!SeqLock::DIRECT_MAP_COMPATIBLE);
        assert!(!AtomicCounters::DIRECT_MAP_COMPATIBLE);
        assert!(!OwnershipWord::DIRECT_MAP_COMPATIBLE);
    }

    // 2. Round-trip BOTH `CustomBoolRow` AND adversarial `ForgedDirectMapBool`
    //    (which tried to set `DIRECT_MAP_COMPATIBLE = true`!).
    //    Use `chunk_shift = 11` (2048 slots * 3 B = 6144 B -> straddles 4 KiB
    //    boundary!) to exercise `overlay_chunk_page_bytes` non-direct-map path!
    let cfg = TableConfig {
        chunk_shift: 11,
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    };
    let src: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let src_lock = src
        .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
        .unwrap();
    let src_bool = src
        .add_named_guarded_column::<CustomBoolRow>("custom_bool", src_lock.domain())
        .unwrap();
    let src_forged = src
        .add_named_guarded_column::<ForgedDirectMapBool>("forged_bool", src_lock.domain())
        .unwrap();

    assert!(
        !src_bool.descriptor().direct_map_compatible,
        "custom Plain impl MUST have direct_map_compatible == false"
    );
    assert!(
        !src_forged.descriptor().direct_map_compatible,
        "sealed __DIRECT_MAP_SEAL MUST prevent safe override to direct_map_compatible == true"
    );

    let mut handles = Vec::new();
    for i in 0..1400u16 {
        let mut d = src.alloc_draft(&thread).unwrap();
        src_bool.init(
            &mut d,
            CustomBoolRow {
                active: (i % 3) == 0,
                tag: i.wrapping_mul(17) ^ 0x5A5A,
            },
        );
        src_forged.init(
            &mut d,
            ForgedDirectMapBool {
                flag: (i % 2) == 0,
                code: (i & 0xFF) as u8,
                extra: ((i >> 8) & 0xFF) as u8,
            },
        );
        handles.push(d.publish());
    }
    src.flush_for_snapshot(&mut thread);

    let base_bytes = src.dump_full().unwrap();
    let base_layout = parse_base_layout(&base_bytes).unwrap();
    let base_src = host.mock.register_source(base_bytes.clone());

    // `restore_mapped_base` MUST reject custom / forged Plain columns!
    let mut mapped_dst: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let md_lock = mapped_dst
        .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
        .unwrap();
    let _ = mapped_dst
        .add_named_guarded_column::<CustomBoolRow>("custom_bool", md_lock.domain())
        .unwrap();
    let _ = mapped_dst
        .add_named_guarded_column::<ForgedDirectMapBool>("forged_bool", md_lock.domain())
        .unwrap();
    let err = mapped_dst
        .restore_mapped_base(base_src, &base_layout, &[])
        .unwrap_err();
    assert_eq!(
        err,
        PersistError::ColumnNotDirectMappable {
            column_name: "custom_bool".to_owned()
        }
    );

    // Mutate straddling slot 1365 (`1365 * 3 = 4095`, straddles 4096 boundary!)
    // and dump a delta; craft non-boolean raw byte `0xFF` in the delta to prove
    // `overlay_chunk_page_bytes` goes through `read_plain` (normalizing `0xFF -> true`)
    // instead of raw `memcpy` into `UnsafeCell<bool>`!
    let mut regions = Vec::new();
    if let Some(r) = src.header_chunk_region(0) {
        regions.push(r.id);
    }
    if let Some(r) = src_bool.chunk_region(0) {
        regions.push(r.id);
    }
    if let Some(r) = src_forged.chunk_region(0) {
        regions.push(r.id);
    }
    host.mock.reset_dirty_baselines(&regions);
    src.mark_delta_baseline(base_layout.info.image_digest);

    {
        let mut wg = src_lock.write(&src, handles[1365]).unwrap();
        *wg.write(&src_bool) = CustomBoolRow {
            active: true,
            tag: 0xBEEF,
        };
        *wg.write(&src_forged) = ForgedDirectMapBool {
            flag: true,
            code: 0xAB,
            extra: 0xCD,
        };
    }
    let mut delta_bytes = src.dump_dirty_delta().unwrap();
    // Replace slot 1365's `flag` byte (`0x01`) inside `forged_bool`'s page 0
    // delta (`offset 4095`, straddling the 4096-byte boundary!) with raw `0xFF`
    // (an invalid `bool` bit pattern!) and re-sign: proves `overlay_chunk_page_bytes`
    // goes through `ForgedDirectMapBool::read_plain` (normalizing `0xFF -> true`)
    // instead of raw `memcpy` into `UnsafeCell<bool>`!
    // Locate the 4 KiB page for `forged_bool` page 0 (last byte == 1 at offset 4095,
    // preceding 3 bytes are slot 1364 = `(flag=true (1), code=(1364 & 0xFF)=0x54, extra=(1364 >> 8)=0x05)`):
    let slot1364_and_1365_flag = [1u8, (1364u16 & 0xFF) as u8, (1364u16 >> 8) as u8, 1u8];
    let pat_pos = delta_bytes
        .windows(4)
        .position(|w| w == slot1364_and_1365_flag)
        .expect("locate straddling slot 1365 flag byte in forged_bool delta page 0");
    delta_bytes[pat_pos + 3] = 0xFF;
    resign_snapshot_digest(&mut delta_bytes);

    // Full restore + delta overlay MUST round-trip every row including straddling slot 1365!
    let mut dst: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let dst_lock = dst
        .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
        .unwrap();
    let dst_bool = dst
        .add_named_guarded_column::<CustomBoolRow>("custom_bool", dst_lock.domain())
        .unwrap();
    let dst_forged = dst
        .add_named_guarded_column::<ForgedDirectMapBool>("forged_bool", dst_lock.domain())
        .unwrap();
    dst.restore_full_with_deltas(&base_bytes, &[&delta_bytes])
        .unwrap();

    let b1365 = *dst_lock.read(&dst, handles[1365]).unwrap().read(&dst_bool);
    assert_eq!(
        b1365,
        CustomBoolRow {
            active: true,
            tag: 0xBEEF
        }
    );
    let f1365 = *dst_lock
        .read(&dst, handles[1365])
        .unwrap()
        .read(&dst_forged);
    assert_eq!(
        f1365,
        ForgedDirectMapBool {
            flag: true,
            code: 0xAB,
            extra: 0xCD
        }
    );
    assert_eq!(
        *dst_lock.read(&dst, handles[10]).unwrap().read(&dst_bool),
        CustomBoolRow {
            active: false,
            tag: 10u16.wrapping_mul(17) ^ 0x5A5A,
        }
    );

    // 3. SeqLock odd-bit sanitization AND OwnershipWord invalid-state (`> 3`) rejection!
    let small_cfg = TableConfig {
        chunk_shift: 4,
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    };
    let s_src: Table<Task> = Table::new(Arc::clone(&domain), small_cfg);
    let s_seq = s_src.add_named_atomic_column::<SeqLock>("seqlock").unwrap();
    let s_own = s_src.add_named_ownership_column("own").unwrap();
    let sh = s_src.alloc(&thread).unwrap();
    let _ = &s_seq;
    let _ = &s_own;
    s_src.flush_for_snapshot(&mut thread);

    let clean_bytes = s_src.dump_full().unwrap();
    let clean_layout = parse_base_layout(&clean_bytes).unwrap();
    let (seq_off, _) = clean_layout.chunks[0].column_offsets[0];
    let (own_off, _) = clean_layout.chunks[0].column_offsets[1];

    // (a) Corrupt SeqLock slot 0 to odd value `7` -> `restore_full` MUST sanitize
    //     to even `6` so `try_read_begin()` succeeds immediately without spinning!
    let mut odd_seq_bytes = clean_bytes.clone();
    odd_seq_bytes[seq_off as usize..seq_off as usize + 4].copy_from_slice(&7u32.to_le_bytes());
    resign_snapshot_digest(&mut odd_seq_bytes);

    let mut s_dst: Table<Task> = Table::new(Arc::clone(&domain), small_cfg);
    let d_seq = s_dst.add_named_atomic_column::<SeqLock>("seqlock").unwrap();
    let _ = s_dst.add_named_ownership_column("own").unwrap();
    s_dst.restore_full(&odd_seq_bytes).unwrap();
    {
        let pin = thread.pin();
        let restored_seq = d_seq.get(&pin, &s_dst, sh).unwrap();
        assert_eq!(
            restored_seq.raw(),
            6,
            "odd SeqLock MUST be sanitized (& !1) on restore"
        );
        assert!(restored_seq.try_read_begin().is_some());
    }

    // (b) Corrupt OwnershipWord slot 0 to `99` (`> 3`) -> `restore_full` MUST
    //     return `Err(PersistError::CorruptImage(_))` cleanly without panicking!
    let mut bad_own_bytes = clean_bytes.clone();
    bad_own_bytes[own_off as usize..own_off as usize + 4].copy_from_slice(&99u32.to_le_bytes());
    resign_snapshot_digest(&mut bad_own_bytes);

    let mut s_dst_bad: Table<Task> = Table::new(Arc::clone(&domain), small_cfg);
    let _ = s_dst_bad
        .add_named_atomic_column::<SeqLock>("seqlock")
        .unwrap();
    let _ = s_dst_bad.add_named_ownership_column("own").unwrap();
    let err = s_dst_bad.restore_full(&bad_own_bytes).unwrap_err();
    assert!(matches!(err, PersistError::CorruptImage(_)));
    assert_eq!(s_dst_bad.stats().header_bytes, 0);
    assert_eq!(s_dst_bad.stats().column_bytes, 0);
}

#[test]
fn s2_audit_2_4_9_panic_rollback_and_overflow_radix_region_cleanup() {
    let host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    // 20 chunks (`chunk_shift = 2` -> 4 slots/chunk) so chunks 16..20 allocate
    // overflow radix L1 and L2 nodes!
    let cfg = TableConfig {
        chunk_shift: 2,
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    };
    let src: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), cfg, 1);
    let src_v = src.add_named_frozen_column::<u64>("v").unwrap();
    for i in 0..80u64 {
        let mut d = src.alloc_draft(&thread).unwrap();
        src_v.init(&mut d, i + 1);
        let _ = d.publish();
    }
    src.flush_for_snapshot(&mut thread);
    let full_bytes = src.dump_full().unwrap();
    let layout = parse_base_layout(&full_bytes).unwrap();
    let src_id = host.mock.register_source(full_bytes.clone());

    struct PanicOnChunk18Upgrade;
    impl TableSchemaUpgrade for PanicOnChunk18Upgrade {
        fn plan(
            &self,
            _source: &TableSchemaDescriptor,
            target: &TableSchemaDescriptor,
        ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
            Ok(vec![ColumnUpgradePlan::TransformRow; target.columns.len()])
        }

        fn transform_row(
            &self,
            _target_col_idx: usize,
            _target_col: &ColumnDescriptor,
            source_row: &SourceRowView<'_>,
            dst: &mut [u8],
        ) -> Result<(), PersistError> {
            if source_row.row_index() >= 72 {
                panic!("intentional panic inside transform_row on overflow chunk 18");
            }
            let raw = source_row.column_bytes(0).unwrap();
            dst.copy_from_slice(raw);
            Ok(())
        }
    }

    // 1. Panic inside `transform_row` during BOTH `restore_mapped_base_with_upgrade`
    //    AND `restore_full_with_upgrade` after overflow radix chunks (>= 16) were attached!
    for mapped in [true, false] {
        let mut dst: Table<Dentry> = Table::with_schema_version(Arc::clone(&domain), cfg, 2);
        let _dst_v = dst.add_named_frozen_column::<u64>("v").unwrap();

        let regions_before = MockPersistHost::thread_live_region_balance();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if mapped {
                let _ = dst.restore_mapped_base_with_upgrade(
                    src_id,
                    &layout,
                    &[],
                    &PanicOnChunk18Upgrade,
                );
            } else {
                let _ = dst.restore_full_with_upgrade(&full_bytes, &[], &PanicOnChunk18Upgrade);
            }
        }));
        assert!(caught.is_err(), "expected panic inside transform_row");

        // RAII rollback guard MUST release ALL data chunks, temporary mapped
        // regions, AND overflow radix L1/L2 regions!
        assert_eq!(dst.stats().present_chunks, 0);
        assert_eq!(
            dst.stats().header_bytes,
            0,
            "overflow radix L1/L2 Header regions MUST be released on rollback"
        );
        assert_eq!(
            dst.stats().column_bytes,
            0,
            "overflow radix L1/L2 column regions MUST be released on rollback"
        );
        assert_eq!(
            MockPersistHost::thread_live_region_balance(),
            regions_before,
            "zero HostRegions may leak after panic during restore (mapped={mapped})"
        );

        // And the same table MUST remain unpoisoned and usable for a clean restore!
        dst.restore_full_with_upgrade(&full_bytes, &[], &AdditiveZeroUpgrade::new())
            .unwrap();
        assert_eq!(dst.stats().present_chunks, 20);
        assert_eq!(dst.stats().live_rows, 80);
    }

    // 2. Panic inside `Plain::read_plain` (inside `ChunkedArray::ensure_chunk_with`
    //    while `ChunkedArray::regions` mutex is locked!): MUST NOT leak the
    //    newly allocated `HostRegion` AND MUST NOT double-panic abort on Drop!
    static PANIC_ON_READ: AtomicUsize = AtomicUsize::new(0);

    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct PanickingPlain(u64);
    impl Plain for PanickingPlain {
        const PLAIN_SIZE: usize = 8;
        fn zeroed() -> Self {
            Self(0)
        }
        fn write_plain(&self, dst: &mut [u8]) {
            self.0.write_plain(dst);
        }
        fn read_plain(src: &[u8]) -> Self {
            let v = u64::read_plain(src);
            if PANIC_ON_READ.load(Ordering::Relaxed) != 0 && v == 77 {
                panic!("intentional panic inside Plain::read_plain");
            }
            Self(v)
        }
    }

    let p_src: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let p_col = p_src
        .add_named_frozen_column::<PanickingPlain>("p")
        .unwrap();
    for i in 0..80u64 {
        let mut d = p_src.alloc_draft(&thread).unwrap();
        p_col.init(&mut d, PanickingPlain(i));
        let _ = d.publish();
    }
    p_src.flush_for_snapshot(&mut thread);
    let p_bytes = p_src.dump_full().unwrap();

    let mut p_dst: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let _p_dst_col = p_dst
        .add_named_frozen_column::<PanickingPlain>("p")
        .unwrap();
    let regions_before = MockPersistHost::thread_live_region_balance();
    PANIC_ON_READ.store(1, Ordering::Relaxed);
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = p_dst.restore_full(&p_bytes);
    }));
    PANIC_ON_READ.store(0, Ordering::Relaxed);
    assert!(caught.is_err());
    assert_eq!(p_dst.stats().present_chunks, 0);
    assert_eq!(p_dst.stats().header_bytes, 0);
    assert_eq!(p_dst.stats().column_bytes, 0);
    assert_eq!(
        MockPersistHost::thread_live_region_balance(),
        regions_before,
        "RegionGuard + rollback MUST release every region on read_plain panic"
    );
    // Clean subsequent restore succeeds even after `ChunkedArray::regions` was
    // poisoned during `init_slot`!
    p_dst.restore_full(&p_bytes).unwrap();
    assert_eq!(p_dst.stats().live_rows, 80);
}

#[test]
fn s2_audit_3_sound_snapshot_locks_and_private_quiescence_checks() {
    let _host = router_host();
    let regions_before = MockPersistHost::thread_live_region_balance();
    {
        let domain = QuiescenceDomain::new();
        let mut thread = domain.register();
        let set = TableSet::new(Arc::clone(&domain));

        let cfg = TableConfig {
            chunk_shift: 4,
            initial_generation: 0,
            magazine_shards: 1,
            release_empty_chunks: true,
        };

        // Container table (`WaitQueue`)
        let q_tbl: Table<WaitQueue> = set.create_table(cfg);
        let q_lock = q_tbl
            .add_named_lock_column("q_lock", LockLevel::WaitQueue)
            .unwrap();
        let q_head = q_tbl
            .add_named_guarded_column::<ListHead<WaitEntry>>("q_head", q_lock.domain())
            .unwrap();
        let qh = q_tbl.alloc(&thread).unwrap();

        // GlobalLock + ShardedLock
        let glob_lock = GlobalLock::new(LockLevel::ProcessTree);
        let shard_lock = ShardedLock::new(LockLevel::FutexBucket, 16);

        // Table with EVERY guarded / private / frozen kind!
        let tbl: Table<WaitEntry> = set.create_table(cfg);
        let row_lock = tbl
            .add_named_lock_column("row_lock", LockLevel::SignalHandlers)
            .unwrap();
        let unguarded_lock = tbl
            .add_named_lock_column("unguarded_lock", LockLevel::DentryRow)
            .unwrap();
        let g_row = tbl
            .add_named_guarded_column::<u64>("g_row", row_lock.domain())
            .unwrap();
        let g_glob = tbl
            .add_named_guarded_column::<u64>("g_glob", glob_lock.domain())
            .unwrap();
        let g_shard = tbl
            .add_named_guarded_column::<u64>("g_shard", shard_lock.domain())
            .unwrap();
        let owner_col = tbl.add_named_owner_column("owner", &q_lock).unwrap();
        let cg_links = tbl
            .add_named_container_guarded_column::<WaitQueue, ListLinks<WaitEntry>>(
                "cg_links", &q_lock,
            )
            .unwrap();
        let dual_col = tbl
            .add_named_dual_guarded_column::<u64>("dual", glob_lock.domain(), row_lock.domain())
            .unwrap();
        let own_col = tbl.add_named_ownership_column("own").unwrap();
        let priv_col = tbl.add_named_private_column::<u64>("priv").unwrap();
        let frozen_col = tbl.add_named_frozen_column::<u64>("frozen").unwrap();

        let mut d = tbl.alloc_draft(&thread).unwrap();
        g_row.init(&mut d, 11);
        g_glob.init(&mut d, 22);
        g_shard.init(&mut d, 33);
        dual_col.init(&mut d, 44);
        priv_col.init(&mut d, 55);
        frozen_col.init(&mut d, 66);
        let h0 = d.publish();

        // Link `h0` into container `qh`.
        {
            let mut qg = q_lock.write(&q_tbl, qh).unwrap();
            let mut head = *qg.read(&q_head);
            head.push_back_container(&mut qg, &owner_col, &tbl, &cg_links, h0);
            *qg.write(&q_head) = head;
        }
        tbl.flush_for_snapshot(&mut thread);

        // Baseline clean dump succeeds!
        let baseline = tbl.dump_full().unwrap();

        // 1. Holding write guard on an UNGUARDED `LockColumn` MUST still succeed!
        {
            let _u = unguarded_lock.write(&tbl, h0).unwrap();
            assert_eq!(tbl.dump_full().unwrap(), baseline);
        }

        // 2. Holding `RowWriteGuard` on `row_lock` -> `g_row` returns `Busy`;
        //    holding `RowReadGuard` -> succeeds!
        {
            let _w = row_lock.write(&tbl, h0).unwrap();
            assert!(matches!(tbl.dump_full(), Err(PersistError::Busy(_))));
            assert!(matches!(tbl.dump_dirty_delta(), Err(PersistError::Busy(_))));
            assert!(matches!(
                tbl.dirty_pages_for_snapshot(),
                Err(PersistError::Busy(_))
            ));
        }
        {
            let _r = row_lock.read(&tbl, h0).unwrap();
            assert_eq!(tbl.dump_full().unwrap(), baseline);
        }

        // 3. Holding `GlobalWriteGuard` on `glob_lock` -> `g_glob` returns `Busy`;
        //    holding `GlobalReadGuard` -> succeeds!
        {
            let _w = glob_lock.write();
            assert!(matches!(tbl.dump_full(), Err(PersistError::Busy(_))));
        }
        {
            let _r = glob_lock.read();
            assert_eq!(tbl.dump_full().unwrap(), baseline);
        }

        // 4. Holding `ShardedWriteGuard` on `shard_lock` covering `h0` -> `Busy`;
        //    holding `ShardedReadGuard` -> succeeds!
        {
            let _w = shard_lock.write(h0.index);
            assert!(matches!(tbl.dump_full(), Err(PersistError::Busy(_))));
        }
        {
            let _r = shard_lock.read(h0.index);
            assert_eq!(tbl.dump_full().unwrap(), baseline);
        }

        // 5. Holding container's `RowWriteGuard` on `q_lock[qh]` -> `cg_links` returns `Busy`;
        //    holding container's `RowReadGuard` -> succeeds!
        {
            let _w = q_lock.write(&q_tbl, qh).unwrap();
            assert!(matches!(tbl.dump_full(), Err(PersistError::Busy(_))));
        }
        {
            let _r = q_lock.read(&q_tbl, qh).unwrap();
            assert_eq!(tbl.dump_full().unwrap(), baseline);
        }

        // 6. DualGuarded-only table: holding ONLY `lock_a` write guard succeeds
        //    (reads via `lock_b`), while holding BOTH `lock_a` AND `lock_b` write
        //    guards returns `Busy`!
        {
            let dt: Table<Task> = set.create_table(cfg);
            let dl_a = GlobalLock::new(LockLevel::ProcessTree);
            let dl_b = dt
                .add_named_lock_column("dl_b", LockLevel::ThreadGroupSignal)
                .unwrap();
            let dcol = dt
                .add_named_dual_guarded_column::<u64>("dcol", dl_a.domain(), dl_b.domain())
                .unwrap();
            let mut dd = dt.alloc_draft(&thread).unwrap();
            dcol.init(&mut dd, 999);
            let dh = dd.publish();
            dt.flush_for_snapshot(&mut thread);

            let d_base = dt.dump_full().unwrap();
            {
                let _wa = dl_a.write();
                assert_eq!(
                    dt.dump_full().unwrap(),
                    d_base,
                    "holding only lock_a on DualGuardedColumn still permits reading under lock_b"
                );
                let _wb = dl_b.write(&dt, dh).unwrap();
                assert!(
                    matches!(dt.dump_full(), Err(PersistError::Busy(_))),
                    "holding BOTH lock_a and lock_b on DualGuardedColumn MUST return Busy"
                );
            }
        }

        // 7. `PrivateColumn` + `OwnershipColumn`:
        //    - `Running` -> `Err(PersistError::NotQuiesced)`
        //    - `Parked` -> succeeds (temporarily claims `Parked -> Claimed -> Parked`)
        //    - `Claimed` -> `Err(PersistError::NotQuiesced)`
        let owner = own_col.bind_owner(&tbl, h0).unwrap();
        assert_eq!(tbl.dump_full().unwrap_err(), PersistError::NotQuiesced);
        assert_eq!(
            tbl.dirty_pages_for_snapshot().unwrap_err(),
            PersistError::NotQuiesced
        );
        let parked = owner.park(&own_col, &tbl);
        assert!(tbl.dump_full().is_ok());
        assert_eq!(own_col.state_of(&tbl, h0), Some(OwnershipState::Parked));
        {
            let _claim = own_col.try_claim(&tbl, h0).unwrap();
            assert_eq!(tbl.dump_full().unwrap_err(), PersistError::NotQuiesced);
        }
        let resumed = parked.resume(&own_col, &tbl);
        resumed.unbind(&own_col, &tbl);

        // 8. Active unpublished `DraftSlot` (holding `&mut T` via `FrozenColumn::init_mut`)
        //    concurrent with `dump_full`: even-generation slot is skipped cleanly -> ZERO UB!
        {
            let mut draft = tbl.alloc_draft(&thread).unwrap();
            let f_mut = frozen_col.init_mut(&mut draft);
            *f_mut = 0x1234_5678;
            assert!(tbl.dump_full().is_ok());
            assert_eq!(*f_mut, 0x1234_5678);
        }
    }

    // Teardown regression check: dropping tables owning OwnerColumn,
    // OwnershipColumn, LockColumn, Guarded/ContainerGuarded/DualGuarded/Private
    // columns MUST have zero Arc cycles and release every HostRegion!
    assert_eq!(
        MockPersistHost::thread_live_region_balance(),
        regions_before,
        "dropping tables with OwnerColumn/OwnershipColumn/all column kinds must leak zero HostRegions"
    );
}

#[test]
fn s2_audit_5_strictly_linear_delta_parent_digest_lineage() {
    let host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    let cfg = TableConfig {
        chunk_shift: 4,
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    };
    let make_tbl = || {
        let t: Table<Task> = Table::new(Arc::clone(&domain), cfg);
        let l = t
            .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
            .unwrap();
        let v = t.add_named_guarded_column::<u64>("v", l.domain()).unwrap();
        (t, l, v)
    };

    let (base_t, _, base_v) = make_tbl();
    let mut d0 = base_t.alloc_draft(&thread).unwrap();
    base_v.init(&mut d0, 100);
    let h0 = d0.publish();
    let mut d1 = base_t.alloc_draft(&thread).unwrap();
    base_v.init(&mut d1, 200);
    let h1 = d1.publish();
    base_t.flush_for_snapshot(&mut thread);

    let base_bytes = base_t.dump_full().unwrap();
    let base_layout = parse_base_layout(&base_bytes).unwrap();
    let base_src = host.mock.register_source(base_bytes.clone());

    // Branch TWO sibling deltas directly from the SAME `base`!
    let (mut clone_a, la, va) = make_tbl();
    clone_a
        .restore_mapped_base(base_src, &base_layout, &[])
        .unwrap();
    *la.write(&clone_a, h0).unwrap().write(&va) = 101;
    let delta_a = clone_a.dump_dirty_delta().unwrap();

    let (mut clone_b, lb, vb) = make_tbl();
    clone_b
        .restore_mapped_base(base_src, &base_layout, &[])
        .unwrap();
    *lb.write(&clone_b, h1).unwrap().write(&vb) = 202;
    let delta_b = clone_b.dump_dirty_delta().unwrap();

    let da_digest = inspect_snapshot(&delta_a).unwrap().image_digest;
    assert_eq!(
        inspect_snapshot(&delta_a).unwrap().parent_digest,
        base_layout.info.image_digest
    );
    assert_eq!(
        inspect_snapshot(&delta_b).unwrap().parent_digest,
        base_layout.info.image_digest
    );

    // Passing sibling deltas `[delta_a, delta_b]` MUST be rejected (Hazard A:F8.2)!
    let (mut dst_full, _, _) = make_tbl();
    assert_eq!(
        dst_full
            .restore_full_with_deltas(&base_bytes, &[&delta_a, &delta_b])
            .unwrap_err(),
        PersistError::ParentDigestMismatch {
            expected: da_digest,
            found: base_layout.info.image_digest,
        }
    );

    let (mut dst_mapped, _, _) = make_tbl();
    assert_eq!(
        dst_mapped
            .restore_mapped_base(base_src, &base_layout, &[&delta_a, &delta_b])
            .unwrap_err(),
        PersistError::ParentDigestMismatch {
            expected: da_digest,
            found: base_layout.info.image_digest,
        }
    );
}

#[test]
fn s2_audit_6_lazy_header_chunk_free_state_reconstruction_and_corruption_rejection() {
    let host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    let cfg = TableConfig {
        chunk_shift: 4, // 16 slots/chunk (1 bitmap word with only low 16 bits valid!)
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    };
    let src: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let src_v = src.add_named_frozen_column::<u64>("v").unwrap();
    let mut handles = Vec::new();
    for i in 0..16u64 {
        let mut d = src.alloc_draft(&thread).unwrap();
        src_v.init(&mut d, 1000 + i);
        handles.push(d.publish());
    }
    // Free scattered slots 1, 4, 7, 13 -> `chunk_free_state` bitmap has bits 1, 4, 7, 13 set!
    for idx in [1usize, 4, 7, 13] {
        assert!(src.free(&thread, handles[idx]));
    }
    src.flush_for_snapshot(&mut thread);
    let base_bytes = src.dump_full().unwrap();
    let base_layout = parse_base_layout(&base_bytes).unwrap();
    let base_src = host.mock.register_source(base_bytes.clone());

    assert_eq!(base_layout.info.chunk_free_state.len(), 1);
    assert_eq!(base_layout.info.chunk_free_state[0].free_count, 4);
    assert_eq!(
        base_layout.info.chunk_free_state[0].free_bitmap,
        vec![(1u64 << 1) | (1u64 << 4) | (1u64 << 7) | (1u64 << 13)]
    );

    // 1. Clean `restore_mapped_base` reconstructs `chunk_free[0]` directly from
    //    `chunk_free_state` -> allocating 4 slots MUST yield exact indices 1, 4, 7, 13
    //    in ascending order with `generation == 3`!
    let mut dst: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let dst_v = dst.add_named_frozen_column::<u64>("v").unwrap();
    dst.restore_mapped_base(base_src, &base_layout, &[])
        .unwrap();
    assert_eq!(dst.stats().live_rows, 12);
    assert!(dst.header_dirty_pages_for_snapshot().unwrap().is_empty());

    let mut allocated = Vec::new();
    for _ in 0..4 {
        let h = dst.alloc(&thread).unwrap();
        allocated.push(h.index);
        assert_eq!(h.generation, 3);
        assert_eq!(*dst_v.get(&thread.pin(), &dst, h).unwrap(), 0);
    }
    assert_eq!(allocated, vec![1, 4, 7, 13]);

    // 2. Corrupt `chunk_free_state` bitmap (locate the exact bitmap word inside
    //    `base_bytes` metadata) and verify BOTH popcount mismatch AND out-of-range
    //    high-bit corruption are cleanly rejected!
    let orig_word = ((1u64 << 1) | (1u64 << 4) | (1u64 << 7) | (1u64 << 13)).to_le_bytes();
    let meta_len = base_layout.info.metadata_len as usize;
    let word_pos = base_bytes[..meta_len]
        .windows(8)
        .position(|w| w == orig_word)
        .expect("locate free_bitmap word in metadata");

    // (a) Popcount mismatch (set extra in-range bit 0 -> popcount 5 != free_count 4):
    let mut bad_popcount = base_bytes.clone();
    let w_bad =
        ((1u64 << 0) | (1u64 << 1) | (1u64 << 4) | (1u64 << 7) | (1u64 << 13)).to_le_bytes();
    bad_popcount[word_pos..word_pos + 8].copy_from_slice(&w_bad);
    resign_snapshot_digest(&mut bad_popcount);
    assert!(matches!(
        parse_base_layout(&bad_popcount),
        Err(PersistError::CorruptImage(_))
    ));

    // (b) Out-of-range bit set (move bit 13 -> bit 20, keeping popcount == 4!):
    let mut bad_oob_bit = base_bytes.clone();
    let w_oob = ((1u64 << 1) | (1u64 << 4) | (1u64 << 7) | (1u64 << 20)).to_le_bytes();
    bad_oob_bit[word_pos..word_pos + 8].copy_from_slice(&w_oob);
    resign_snapshot_digest(&mut bad_oob_bit);
    assert!(matches!(
        parse_base_layout(&bad_oob_bit),
        Err(PersistError::CorruptImage(_))
    ));

    // (c) `free_count` mismatch (`free_count = 3` -> `12 + 0 + 3 != 16`):
    //     Layout right before `free_bitmap[0]` is `free_count: u32` then `word_count: u32`.
    let mut bad_count = base_bytes.clone();
    bad_count[word_pos - 8..word_pos - 4].copy_from_slice(&3u32.to_le_bytes());
    resign_snapshot_digest(&mut bad_count);
    assert!(matches!(
        parse_base_layout(&bad_count),
        Err(PersistError::CorruptImage(_))
    ));
}

#[test]
fn s2_audit_7_and_8_oom_bomb_initial_gen_dup_schema_placement_and_pre_transform_checks() {
    let _host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    let cfg = TableConfig {
        chunk_shift: 4,
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    };
    let src: Table<Task> = Table::with_schema_version(Arc::clone(&domain), cfg, 1);
    let src_a = src.add_named_frozen_column::<u64>("col_a").unwrap();
    let src_b = src.add_named_frozen_column::<u64>("col_b").unwrap();
    let mut d = src.alloc_draft(&thread).unwrap();
    src_a.init(&mut d, 111);
    src_b.init(&mut d, 222);
    let _ = d.publish();
    src.flush_for_snapshot(&mut thread);

    let full_bytes = src.dump_full().unwrap();
    let base_layout = parse_base_layout(&full_bytes).unwrap();
    let delta_bytes = src.dump_dirty_delta().unwrap();

    // 1. OOM bomb in `parse_delta`: craft `hdr_page_count = u32::MAX` AND
    //    `col_delta.page_count = u32::MAX` in tiny delta buffers -> MUST fail
    //    instantaneously with `CorruptImage` without attempting multi-GiB alloc!
    {
        let delta_info = inspect_snapshot(&delta_bytes).unwrap();
        let meta_end = delta_info.metadata_len as usize;

        // (a) `hdr_page_count = u32::MAX`:
        let mut oom_hdr = delta_bytes[..meta_end].to_vec();
        oom_hdr.extend_from_slice(&1u32.to_le_bytes()); // chunk_record_count = 1
        oom_hdr.extend_from_slice(&0u32.to_le_bytes()); // chunk_idx = 0
        oom_hdr.push(0u8); // DeltaChunkMode::OverlayExisting
        oom_hdr.extend_from_slice(&u32::MAX.to_le_bytes()); // hdr_page_count = u32::MAX!
        oom_hdr.extend_from_slice(&0u32.to_le_bytes()); // col_delta_count = 0
        resign_snapshot_digest(&mut oom_hdr);

        let mut dst: Table<Task> = Table::with_schema_version(Arc::clone(&domain), cfg, 1);
        let _ = dst.add_named_frozen_column::<u64>("col_a").unwrap();
        let _ = dst.add_named_frozen_column::<u64>("col_b").unwrap();
        assert!(matches!(
            dst.restore_full_with_deltas(&full_bytes, &[&oom_hdr]),
            Err(PersistError::CorruptImage(_))
        ));

        // (b) `col_delta.page_count = u32::MAX`:
        let mut oom_col = delta_bytes[..meta_end].to_vec();
        oom_col.extend_from_slice(&1u32.to_le_bytes()); // chunk_record_count = 1
        oom_col.extend_from_slice(&0u32.to_le_bytes()); // chunk_idx = 0
        oom_col.push(0u8); // OverlayExisting
        oom_col.extend_from_slice(&0u32.to_le_bytes()); // hdr_page_count = 0
        oom_col.extend_from_slice(&1u32.to_le_bytes()); // col_delta_count = 1
        oom_col.extend_from_slice(&0u32.to_le_bytes()); // col_idx = 0
        oom_col.extend_from_slice(&u32::MAX.to_le_bytes()); // page_count = u32::MAX!
        resign_snapshot_digest(&mut oom_col);

        assert!(matches!(
            dst.restore_full_with_deltas(&full_bytes, &[&oom_col]),
            Err(PersistError::CorruptImage(_))
        ));
    }

    // 2. `initial_generation` mismatch on restore MUST return `InitialGenerationMismatch`!
    {
        let mut dst_gen2: Table<Task> = Table::with_schema_version(
            Arc::clone(&domain),
            TableConfig {
                initial_generation: 2,
                ..cfg
            },
            1,
        );
        let _ = dst_gen2.add_named_frozen_column::<u64>("col_a").unwrap();
        let _ = dst_gen2.add_named_frozen_column::<u64>("col_b").unwrap();
        assert_eq!(
            dst_gen2.restore_full(&full_bytes).unwrap_err(),
            PersistError::InitialGenerationMismatch {
                expected: 2,
                found: 0
            }
        );
    }

    // 3. `decode_schema` MUST reject duplicate column names AND duplicate `column_id`s!
    {
        // Duplicate name: replace `"col_b"` with `"col_a"` in metadata!
        let mut dup_name = full_bytes.clone();
        let pos_b = dup_name
            .windows(5)
            .position(|w| w == b"col_b")
            .expect("find col_b");
        dup_name[pos_b..pos_b + 5].copy_from_slice(b"col_a");
        resign_snapshot_digest(&mut dup_name);
        assert!(matches!(
            inspect_snapshot(&dup_name),
            Err(PersistError::CorruptImage(_))
        ));

        // Duplicate `column_id`: `col_b` descriptor starts 6 bytes before `"col_b"`
        // (`column_id: u32` = 2, then `name_len: u16` = 5, then `b"col_b"`).
        let mut dup_id = full_bytes.clone();
        assert_eq!(
            u32::from_le_bytes(dup_id[pos_b - 6..pos_b - 2].try_into().unwrap()),
            2
        );
        dup_id[pos_b - 6..pos_b - 2].copy_from_slice(&1u32.to_le_bytes());
        resign_snapshot_digest(&mut dup_id);
        assert!(matches!(
            inspect_snapshot(&dup_id),
            Err(PersistError::CorruptImage(_))
        ));
    }

    // 4. `parse_base_layout_inner` MUST reject placements overlapping metadata
    //    (`header_offset < align_up(metadata_len, page_size)` or `col_off < data_start`)
    //    AND undersized `col_len < chunk_len * elem_stride`!
    {
        let meta_len = base_layout.info.metadata_len as usize;
        // Placement table sits right at the end of metadata:
        // `present_count (4) + chunk_idx (4) + header_off (8) + header_len (4)
        //  + col0_off (8) + col0_len (4) + col1_off (8) + col1_len (4)` = 44 bytes.
        let p0_start = meta_len - (4 + 8 + 4 + 2 * (8 + 4));
        let hdr_off_pos = p0_start + 4;
        let col0_off_pos = hdr_off_pos + 12;

        // (a) `header_offset = 0` (< data_start = 4096):
        let mut bad_hdr_off = full_bytes.clone();
        bad_hdr_off[hdr_off_pos..hdr_off_pos + 8].copy_from_slice(&0u64.to_le_bytes());
        resign_snapshot_digest(&mut bad_hdr_off);
        assert!(matches!(
            parse_base_layout(&bad_hdr_off),
            Err(PersistError::CorruptImage(_))
        ));

        // (b) `col_off = 0` (< data_start = 4096):
        let mut bad_col_off = full_bytes.clone();
        bad_col_off[col0_off_pos..col0_off_pos + 8].copy_from_slice(&0u64.to_le_bytes());
        resign_snapshot_digest(&mut bad_col_off);
        assert!(matches!(
            parse_base_layout(&bad_col_off),
            Err(PersistError::CorruptImage(_))
        ));

        // (c) `col_len < chunk_len * elem_stride`: use a 1024-slot * 8 B = 8 KiB column
        //     and shrink stored `col_len` from 8192 -> 4096 (still page-aligned,
        //     but `< chunk_len * elem_stride`!):
        let big_cfg = TableConfig {
            chunk_shift: 10,
            initial_generation: 0,
            magazine_shards: 1,
            release_empty_chunks: true,
        };
        let b_src: Table<Task> = Table::new(Arc::clone(&domain), big_cfg);
        let _ = b_src.add_named_frozen_column::<u64>("big_u64").unwrap();
        let _ = b_src.alloc(&thread).unwrap();
        b_src.flush_for_snapshot(&mut thread);
        let b_bytes = b_src.dump_full().unwrap();
        let b_layout = parse_base_layout(&b_bytes).unwrap();
        assert_eq!(b_layout.chunks[0].column_offsets[0].1, 8192);
        let b_meta_len = b_layout.info.metadata_len as usize;
        let b_col_len_pos = b_meta_len - 4;
        assert_eq!(
            u32::from_le_bytes(
                b_bytes[b_col_len_pos..b_col_len_pos + 4]
                    .try_into()
                    .unwrap()
            ),
            8192
        );
        let mut bad_col_len = b_bytes.clone();
        bad_col_len[b_col_len_pos..b_col_len_pos + 4].copy_from_slice(&4096u32.to_le_bytes());
        resign_snapshot_digest(&mut bad_col_len);
        assert!(matches!(
            parse_base_layout(&bad_col_len),
            Err(PersistError::CorruptImage(_))
        ));
    }

    // 5. Validate `g != u32::MAX` AND `g >= gen_floor` BEFORE calling `hook.transform_row`!
    {
        struct CountingTransformHook {
            calls: Arc<AtomicUsize>,
        }
        impl TableSchemaUpgrade for CountingTransformHook {
            fn plan(
                &self,
                _source: &TableSchemaDescriptor,
                target: &TableSchemaDescriptor,
            ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
                Ok(vec![ColumnUpgradePlan::TransformRow; target.columns.len()])
            }

            fn transform_row(
                &self,
                _target_col_idx: usize,
                _target_col: &ColumnDescriptor,
                source_row: &SourceRowView<'_>,
                dst: &mut [u8],
            ) -> Result<(), PersistError> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                dst.copy_from_slice(source_row.column_bytes(0).unwrap());
                Ok(())
            }
        }

        // Build a table whose chunk 0 has `gen_floor == 2` (by allocating, freeing,
        // flushing, and reallocating chunk 0!).
        let gf_src: Table<Task> = Table::with_schema_version(Arc::clone(&domain), cfg, 1);
        let _ = gf_src.add_named_frozen_column::<u64>("col_a").unwrap();
        let h_old = gf_src.alloc(&thread).unwrap();
        assert!(gf_src.free(&thread, h_old));
        gf_src.flush_for_snapshot(&mut thread);
        assert_eq!(gf_src.chunk_directory()[0].gen_floor, 2);
        let h_new = gf_src.alloc(&thread).unwrap();
        assert_eq!(h_new.generation, 3);
        gf_src.flush_for_snapshot(&mut thread);
        let gf_bytes = gf_src.dump_full().unwrap();
        let gf_layout = parse_base_layout(&gf_bytes).unwrap();
        let hdr_off = gf_layout.chunks[0].header_offset as usize;

        // (a) Corrupt slot 0 generation to `u32::MAX`:
        let mut max_gen_bytes = gf_bytes.clone();
        max_gen_bytes[hdr_off..hdr_off + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        resign_snapshot_digest(&mut max_gen_bytes);

        let calls_a = Arc::new(AtomicUsize::new(0));
        let hook_a = CountingTransformHook {
            calls: Arc::clone(&calls_a),
        };
        let mut dst_a: Table<Task> = Table::with_schema_version(Arc::clone(&domain), cfg, 2);
        let _ = dst_a.add_named_frozen_column::<u64>("col_a").unwrap();
        assert!(matches!(
            dst_a.restore_full_with_upgrade(&max_gen_bytes, &[], &hook_a),
            Err(PersistError::CorruptImage(_))
        ));
        assert_eq!(
            calls_a.load(Ordering::Relaxed),
            0,
            "transform_row MUST NOT run when Header contains u32::MAX"
        );

        // (b) Corrupt slot 1 (free slot with gen 2) to `0 < gen_floor (2)`:
        let mut low_gen_bytes = gf_bytes.clone();
        low_gen_bytes[hdr_off + 4..hdr_off + 8].copy_from_slice(&0u32.to_le_bytes());
        resign_snapshot_digest(&mut low_gen_bytes);

        let calls_b = Arc::new(AtomicUsize::new(0));
        let hook_b = CountingTransformHook {
            calls: Arc::clone(&calls_b),
        };
        let mut dst_b: Table<Task> = Table::with_schema_version(Arc::clone(&domain), cfg, 2);
        let _ = dst_b.add_named_frozen_column::<u64>("col_a").unwrap();
        assert!(matches!(
            dst_b.restore_full_with_upgrade(&low_gen_bytes, &[], &hook_b),
            Err(PersistError::CorruptImage(_))
        ));
        assert_eq!(
            calls_b.load(Ordering::Relaxed),
            0,
            "transform_row MUST NOT run when Header generation < gen_floor"
        );
    }

    // Ensure `SNAPSHOT_MAGIC` constant sanity check.
    assert_eq!(&full_bytes[..8], &SNAPSHOT_MAGIC);
}

#[test]
fn s2_hardening_1_private_staged_restore_no_premature_publish_and_zero_leak() {
    let host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let cfg = TableConfig {
        chunk_shift: 4, // 16 slots/chunk -> 20 chunks crosses DIRECT_CHUNKS (16) into overflow radix!
        initial_generation: 0,
        magazine_shards: 2,
        release_empty_chunks: true,
    };

    // Build a 20-chunk source table (chunks 0..=19, 320 live rows) with Atomic + Guarded + Lock.
    let src: Table<Task> = Table::with_schema_version(Arc::clone(&domain), cfg, 1);
    let src_lock = src
        .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
        .unwrap();
    let src_atom = src.add_named_atomic_column::<AtomicU64>("atom").unwrap();
    let src_val = src
        .add_named_guarded_column::<u64>("val", src_lock.domain())
        .unwrap();

    let mut handles = Vec::new();
    for i in 0..320u64 {
        let mut d = src.alloc_draft(&thread).unwrap();
        src_atom.init(&d, |a| a.store(0x1000 + i, Ordering::Relaxed));
        src_val.init(&mut d, 0x2000 + i);
        handles.push(d.publish());
    }
    src.flush_for_snapshot(&mut thread);
    let full_bytes = src.dump_full().unwrap();

    struct StageInspectHook<'a> {
        dst_atom: &'a rvisor_kernel_table::AtomicColumn<Task, AtomicU64>,
        domain: &'a Arc<QuiescenceDomain>,
        panic_on_overflow: bool,
        observed_calls: AtomicUsize,
    }

    impl TableSchemaUpgrade for StageInspectHook<'_> {
        fn plan(
            &self,
            _source: &TableSchemaDescriptor,
            target: &TableSchemaDescriptor,
        ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
            assert_eq!(target.columns.len(), 2);
            Ok(vec![
                ColumnUpgradePlan::DirectFromSource { source_col_idx: 0 },
                ColumnUpgradePlan::TransformRow,
            ])
        }

        fn transform_row(
            &self,
            _target_col_idx: usize,
            _target_col: &ColumnDescriptor,
            source_row: &SourceRowView<'_>,
            dst: &mut [u8],
        ) -> Result<(), PersistError> {
            let call = self.observed_calls.fetch_add(1, Ordering::Relaxed);
            // Even while transforming rows in chunk 19 (overflow chunk!), ZERO
            // chunks (neither chunk 0 nor overflow chunk 16) may be published
            // into `dst_atom` yet!
            if call == 0 || source_row.row_index() >= 19 * 16 {
                let reader = self.domain.register();
                let pin = reader.pin();
                assert!(
                    self.dst_atom.get_pinned_by_index(&pin, 0).is_none(),
                    "chunk 0 MUST NOT be published before commit phase"
                );
                assert!(
                    self.dst_atom.get_pinned_by_index(&pin, 16 * 16).is_none(),
                    "overflow chunk 16 MUST NOT be published before commit phase"
                );
                assert_eq!(
                    self.dst_atom.allocated_bytes(),
                    0,
                    "column allocated_bytes must remain 0 until infallible commit"
                );
                assert!(self.dst_atom.chunk_region(0).is_none());
            }
            if self.panic_on_overflow && source_row.row_index() == 19 * 16 + 5 {
                panic!("simulated panic in chunk 19 during staged restore");
            }
            let prev = u64::from_le_bytes(source_row.column_bytes(1).unwrap().try_into().unwrap());
            dst.copy_from_slice(&(prev + 1).to_le_bytes());
            Ok(())
        }
    }

    let regions_before = MockPersistHost::thread_live_region_balance();
    {
        let mut dst: Table<Task> = Table::with_schema_version(Arc::clone(&domain), cfg, 2);
        let dst_lock = dst
            .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
            .unwrap();
        let dst_atom = dst.add_named_atomic_column::<AtomicU64>("atom").unwrap();
        let dst_val = dst
            .add_named_guarded_column::<u64>("val", dst_lock.domain())
            .unwrap();

        // 1. Panic mid-way through overflow chunk 19: ZERO chunks were ever
        //    published, ZERO regions leaked, table stays cleanly empty!
        let hook_panic = StageInspectHook {
            dst_atom: &dst_atom,
            domain: &domain,
            panic_on_overflow: true,
            observed_calls: AtomicUsize::new(0),
        };
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = dst.restore_full_with_upgrade(&full_bytes, &[], &hook_panic);
        }));
        assert!(panicked.is_err());
        assert_eq!(dst.stats().live_rows, 0);
        assert_eq!(dst.stats().header_bytes, 0);
        assert_eq!(dst.stats().column_bytes, 0);
        assert_eq!(dst_atom.allocated_bytes(), 0);
        assert_eq!(
            MockPersistHost::thread_live_region_balance(),
            regions_before,
            "panicking staged restore across 20 chunks must leak ZERO HostRegions"
        );

        // 2. Now run the same upgrade cleanly on `dst` via MappedBase:
        //    still zero premature visibility during transform_row, then ALL 20
        //    chunks + overflow radix commit atomically!
        let base_source_id = host.mock.register_source(full_bytes.clone());
        let base_layout = parse_base_layout_header_only(&full_bytes).unwrap();
        let hook_ok = StageInspectHook {
            dst_atom: &dst_atom,
            domain: &domain,
            panic_on_overflow: false,
            observed_calls: AtomicUsize::new(0),
        };
        dst.restore_mapped_base_with_upgrade(base_source_id, &base_layout, &[], &hook_ok)
            .unwrap();
        assert_eq!(hook_ok.observed_calls.load(Ordering::Relaxed), 320);
        assert_eq!(dst.stats().live_rows, 320);

        let pin = thread.pin();
        for (i, &h) in handles.iter().enumerate() {
            assert_eq!(
                dst_atom
                    .get_pinned_by_index(&pin, h.index)
                    .unwrap()
                    .load(Ordering::Acquire),
                0x1000 + i as u64
            );
            let g = dst_lock.read(&dst, h).unwrap();
            assert_eq!(*g.read(&dst_val), 0x2000 + i as u64 + 1);
        }
    }
    assert_eq!(
        MockPersistHost::thread_live_region_balance(),
        regions_before,
        "dropping restored 20-chunk table must release every staged chunk & radix region"
    );
}

#[test]
fn s2_hardening_2_dump_rejects_noslot_and_unregistered_owner_or_ownership() {
    let _host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let set = TableSet::new(Arc::clone(&domain));
    let cfg = TableConfig {
        chunk_shift: 4,
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    };

    // 1. Cross-table `GuardedColumn` whose guarding `LockColumn` has NO chunk 0 (`NoSlot`):
    //    MUST return `Err(PersistError::Busy(_))` instead of reading unlocked!
    {
        let empty_lock_tbl: Table<Task> = set.create_table(cfg);
        let absent_lock = empty_lock_tbl
            .add_named_lock_column("absent_lock", LockLevel::ThreadGroupSignal)
            .unwrap();

        let data_tbl: Table<WaitEntry> = set.create_table(cfg);
        let guarded = data_tbl
            .add_named_guarded_column::<u64>("guarded", absent_lock.domain())
            .unwrap();
        let mut d = data_tbl.alloc_draft(&thread).unwrap();
        guarded.init(&mut d, 42);
        let _h = d.publish();
        data_tbl.flush_for_snapshot(&mut thread);

        assert!(
            matches!(data_tbl.dump_full(), Err(PersistError::Busy(_))),
            "GuardedColumn with absent cross-table lock slot (NoSlot) must return Busy"
        );
        assert!(matches!(
            data_tbl.dirty_pages_for_snapshot(),
            Err(PersistError::Busy(_))
        ));
    }

    // 2. `DualGuardedColumn` with `NoSlot` on one or both cross-table locks:
    {
        let empty_a: Table<Task> = set.create_table(cfg);
        let lock_a = empty_a
            .add_named_lock_column("lock_a", LockLevel::ProcessTree)
            .unwrap();
        let empty_b: Table<WaitQueue> = set.create_table(cfg);
        let lock_b = empty_b
            .add_named_lock_column("lock_b", LockLevel::WaitQueue)
            .unwrap();

        let data_tbl: Table<WaitEntry> = set.create_table(cfg);
        let dual = data_tbl
            .add_named_dual_guarded_column::<u64>("dual", lock_a.domain(), lock_b.domain())
            .unwrap();
        let mut d = data_tbl.alloc_draft(&thread).unwrap();
        dual.init(&mut d, 77);
        let _h = d.publish();
        data_tbl.flush_for_snapshot(&mut thread);

        // Both lock_a and lock_b have NoSlot -> MUST return Busy!
        assert!(
            matches!(data_tbl.dump_full(), Err(PersistError::Busy(_))),
            "DualGuardedColumn with NoSlot on both locks must return Busy"
        );

        // Allocate row 0 on `empty_b` so `lock_b` has a real lock slot:
        // - unlocked `lock_b` -> acquires real shared read guard -> dump succeeds!
        // - write-locked `lock_b` (while `lock_a` is NoSlot) -> returns Busy!
        let hb = empty_b.alloc(&thread).unwrap();
        assert!(data_tbl.dump_full().is_ok());
        {
            let _wb = lock_b.write(&empty_b, hb).unwrap();
            assert!(matches!(data_tbl.dump_full(), Err(PersistError::Busy(_))));
        }
    }

    // 3. `PrivateColumn` with NO `OwnershipColumn` registered on the table:
    //    MUST return `Err(PersistError::NotQuiesced)` (never `ActiveDumpSync::NoLock`)!
    {
        let tbl: Table<Task> = set.create_table(cfg);
        let priv_col = tbl.add_named_private_column::<u64>("priv_only").unwrap();
        let mut d = tbl.alloc_draft(&thread).unwrap();
        priv_col.init(&mut d, 999);
        let _h = d.publish();
        tbl.flush_for_snapshot(&mut thread);

        assert_eq!(
            tbl.dump_full().unwrap_err(),
            PersistError::NotQuiesced,
            "PrivateColumn without registered OwnershipColumn must return NotQuiesced"
        );
        assert_eq!(
            tbl.dirty_pages_for_snapshot().unwrap_err(),
            PersistError::NotQuiesced
        );
    }

    // 4. `ContainerGuardedColumn` with NO `OwnerColumn` registered:
    //    MUST return `Err(PersistError::Busy(_))` (never `ActiveDumpSync::NoLock`)!
    {
        let q_tbl: Table<WaitQueue> = set.create_table(cfg);
        let q_lock = q_tbl
            .add_named_lock_column("q_lock", LockLevel::WaitQueue)
            .unwrap();
        let e_tbl: Table<WaitEntry> = set.create_table(cfg);
        let cg = e_tbl
            .add_named_container_guarded_column::<WaitQueue, u64>("cg_only", &q_lock)
            .unwrap();
        let mut d = e_tbl.alloc_draft(&thread).unwrap();
        cg.init(&mut d, 123);
        let _h = d.publish();
        e_tbl.flush_for_snapshot(&mut thread);

        assert!(
            matches!(e_tbl.dump_full(), Err(PersistError::Busy(_))),
            "ContainerGuardedColumn without registered OwnerColumn must return Busy"
        );
    }

    // 5. `ContainerGuardedColumn` whose recorded container's chunk was released (`NoSlot`):
    //    MUST return `Err(PersistError::Busy(_))` instead of reading unlocked!
    {
        let q_tbl: Table<WaitQueue> = set.create_table(cfg);
        let q_lock = q_tbl
            .add_named_lock_column("q_lock", LockLevel::WaitQueue)
            .unwrap();
        let q_head = q_tbl
            .add_named_guarded_column::<ListHead<WaitEntry>>("q_head", q_lock.domain())
            .unwrap();
        let qh = q_tbl.alloc(&thread).unwrap();

        let e_tbl: Table<WaitEntry> = set.create_table(cfg);
        let owner_col = e_tbl.add_named_owner_column("owner", &q_lock).unwrap();
        let cg_links = e_tbl
            .add_named_container_guarded_column::<WaitQueue, ListLinks<WaitEntry>>(
                "cg_links", &q_lock,
            )
            .unwrap();
        let eh = e_tbl.alloc(&thread).unwrap();
        {
            let mut qg = q_lock.write(&q_tbl, qh).unwrap();
            let mut head = *qg.read(&q_head);
            head.push_back_container(&mut qg, &owner_col, &e_tbl, &cg_links, eh);
            *qg.write(&q_head) = head;
        }
        // Release container `qh` and flush so `q_tbl`'s chunk 0 is detached (NoSlot).
        assert!(q_tbl.free(&thread, qh));
        q_tbl.flush_for_snapshot(&mut thread);
        e_tbl.flush_for_snapshot(&mut thread);

        assert!(
            matches!(e_tbl.dump_full(), Err(PersistError::Busy(_))),
            "ContainerGuardedColumn pointing to released container chunk (NoSlot) must return Busy"
        );
    }

    // 6. Dropped `GlobalLock` guarding a `GuardedColumn` -> returns `Busy` (no unlocked fallback).
    {
        let gl = GlobalLock::new(LockLevel::ProcessTree);
        let tbl: Table<Task> = set.create_table(cfg);
        let gc = tbl
            .add_named_guarded_column::<u64>("g", gl.domain())
            .unwrap();
        let mut d = tbl.alloc_draft(&thread).unwrap();
        gc.init(&mut d, 55);
        let _h = d.publish();
        tbl.flush_for_snapshot(&mut thread);
        drop(gl);

        assert!(matches!(tbl.dump_full(), Err(PersistError::Busy(_))));
    }
}

#[test]
fn s2_hardening_3_reject_spoofed_delta_free_state_on_untouched_mapped_base() {
    let host = router_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let cfg = TableConfig {
        chunk_shift: 4, // 16 slots/chunk
        initial_generation: 0,
        magazine_shards: 1,
        release_empty_chunks: true,
    };

    // Build a base table with 8 live slots (0..8) and 8 free slots (8..16).
    let src: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let src_lock = src
        .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
        .unwrap();
    let src_val = src
        .add_named_guarded_column::<u64>("val", src_lock.domain())
        .unwrap();
    for i in 0..8u64 {
        let mut d = src.alloc_draft(&thread).unwrap();
        src_val.init(&mut d, 1000 + i);
        let _ = d.publish();
    }
    src.flush_for_snapshot(&mut thread);
    let base_bytes = src.dump_full().unwrap();
    let base_layout = parse_base_layout_header_only(&base_bytes).unwrap();
    let base_source_id = host.mock.register_source(base_bytes.clone());

    // Attach base into a live clone and take a CLEAN delta (zero dirty header
    // pages in chunk 0 -> `hdr_touched == false`!).
    let mut clone_tbl: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let clone_lock = clone_tbl
        .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
        .unwrap();
    let _clone_val = clone_tbl
        .add_named_guarded_column::<u64>("val", clone_lock.domain())
        .unwrap();
    clone_tbl
        .restore_mapped_base(base_source_id, &base_layout, &[])
        .unwrap();
    let clean_delta = clone_tbl.dump_dirty_delta().unwrap();

    // Locate the chunk_directory[0] (14 bytes: state=1, flags=0, gen_floor=0, live=8, retired=0)
    // and chunk_free_state[0] (28 bytes: chunk_idx=0, live=8, retired=0, free=8, words=1, bitmap=0xFF00)
    // inside `clean_delta`!
    let mut expected_meta_tail = Vec::new();
    // chunk_directory: len=1, state=1, flags=0, gen_floor=0, live=8, retired=0
    expected_meta_tail.extend_from_slice(&1u32.to_le_bytes());
    expected_meta_tail.push(1u8); // Present
    expected_meta_tail.push(0u8); // dirty=false
    expected_meta_tail.extend_from_slice(&0u32.to_le_bytes()); // gen_floor=0
    expected_meta_tail.extend_from_slice(&8u32.to_le_bytes()); // live_count=8
    expected_meta_tail.extend_from_slice(&0u32.to_le_bytes()); // retired_count=0
    // chunk_free_state: count=1, chunk_idx=0, live=8, retired=0, free=8, words=1, bitmap=0xFF00
    expected_meta_tail.extend_from_slice(&1u32.to_le_bytes());
    expected_meta_tail.extend_from_slice(&0u32.to_le_bytes()); // chunk_idx=0
    expected_meta_tail.extend_from_slice(&8u32.to_le_bytes()); // live_count=8
    expected_meta_tail.extend_from_slice(&0u32.to_le_bytes()); // retired_count=0
    expected_meta_tail.extend_from_slice(&8u32.to_le_bytes()); // free_count=8
    expected_meta_tail.extend_from_slice(&1u32.to_le_bytes()); // word_count=1
    expected_meta_tail.extend_from_slice(&0xFF00u64.to_le_bytes()); // free_bitmap[0]

    let pos = clean_delta
        .windows(expected_meta_tail.len())
        .position(|w| w == expected_meta_tail.as_slice())
        .expect("locate chunk_directory + chunk_free_state in clean delta");

    // 1. Craft a delta with `hdr_touched == false` and a FORGED `chunk_free_state`
    //    that marks live base slot 0 as FREE (live=7, free=9, bitmap=0xFF01)!
    let mut spoofed_free_delta = clean_delta.clone();
    // Patch chunk_directory[0].live_count (pos + 4 + 6) = 7
    spoofed_free_delta[pos + 10..pos + 14].copy_from_slice(&7u32.to_le_bytes());
    // Patch chunk_free_state[0].live_count (pos + 18 + 8) = 7
    spoofed_free_delta[pos + 26..pos + 30].copy_from_slice(&7u32.to_le_bytes());
    // Patch chunk_free_state[0].free_count (pos + 18 + 16) = 9
    spoofed_free_delta[pos + 34..pos + 38].copy_from_slice(&9u32.to_le_bytes());
    // Patch chunk_free_state[0].free_bitmap[0] (pos + 18 + 24) = 0xFF01 (slot 0 spoofed free!)
    spoofed_free_delta[pos + 42..pos + 50].copy_from_slice(&0xFF01u64.to_le_bytes());
    resign_snapshot_digest(&mut spoofed_free_delta);

    let mut dst_a: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let dst_a_lock = dst_a
        .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
        .unwrap();
    let _ = dst_a
        .add_named_guarded_column::<u64>("val", dst_a_lock.domain())
        .unwrap();
    assert!(
        matches!(
            dst_a.restore_mapped_base(
                base_source_id,
                &base_layout,
                &[spoofed_free_delta.as_slice()],
            ),
            Err(PersistError::CorruptImage(_))
        ),
        "untouched MappedBase chunk with spoofed delta chunk_free_state MUST be rejected!"
    );
    assert_eq!(dst_a.stats().header_bytes, 0);
    assert_eq!(dst_a.stats().column_bytes, 0);

    // 2. Craft a delta with `hdr_touched == false` and a FORGED `gen_floor` (0 -> 2):
    let mut spoofed_floor_delta = clean_delta.clone();
    // Patch chunk_directory[0].gen_floor (pos + 4 + 2) = 2
    spoofed_floor_delta[pos + 6..pos + 10].copy_from_slice(&2u32.to_le_bytes());
    resign_snapshot_digest(&mut spoofed_floor_delta);

    let mut dst_b: Table<Task> = Table::new(Arc::clone(&domain), cfg);
    let dst_b_lock = dst_b
        .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
        .unwrap();
    let _ = dst_b
        .add_named_guarded_column::<u64>("val", dst_b_lock.domain())
        .unwrap();
    assert!(
        matches!(
            dst_b.restore_mapped_base(
                base_source_id,
                &base_layout,
                &[spoofed_floor_delta.as_slice()],
            ),
            Err(PersistError::CorruptImage(_))
        ),
        "untouched MappedBase chunk with spoofed delta gen_floor MUST be rejected!"
    );

    // 3. Defense-in-depth against mutated `pub` `TableBaseLayout.info.chunk_free_state`:
    {
        let mut mutated_layout = base_layout.clone();
        mutated_layout.info.chunk_free_state[0].free_bitmap[0] |= 1u64 << 20; // out-of-range bit
        let mut dst_c: Table<Task> = Table::new(Arc::clone(&domain), cfg);
        let dst_c_lock = dst_c
            .add_named_lock_column("lock", LockLevel::ThreadGroupSignal)
            .unwrap();
        let _ = dst_c
            .add_named_guarded_column::<u64>("val", dst_c_lock.domain())
            .unwrap();
        assert!(matches!(
            dst_c.restore_mapped_base(base_source_id, &mutated_layout, &[]),
            Err(PersistError::CorruptImage(_))
        ));
    }

    // 4. `decode_chunk_directory` rejects `retired_count > chunk_len`:
    {
        let base_pos = base_bytes
            .windows(expected_meta_tail.len())
            .position(|w| w == expected_meta_tail.as_slice())
            .expect("locate chunk_directory in base image");
        let mut bad_retired = base_bytes.clone();
        bad_retired[base_pos + 14..base_pos + 18].copy_from_slice(&999u32.to_le_bytes());
        resign_snapshot_digest(&mut bad_retired);
        assert!(matches!(
            parse_base_layout(&bad_retired),
            Err(PersistError::CorruptImage(_))
        ));
    }

    // 5. `parse_base_layout_header_only` rejects `header_offset.checked_add(header_len)` overflow:
    {
        let meta_len = base_layout.info.metadata_len as usize;
        // Placement record for 1 chunk, 1 col:
        // chunk_idx(4) + header_offset(8) + header_len(4) + col_off(8) + col_len(4) = 28 bytes
        let hdr_off_pos = meta_len - 24;
        assert_eq!(
            u64::from_le_bytes(base_bytes[hdr_off_pos..hdr_off_pos + 8].try_into().unwrap()),
            base_layout.chunks[0].header_offset
        );
        let mut overflow_hdr = base_bytes.clone();
        let overflowing_off = !(4096u64 - 1); // 0xFFFF_FFFF_FFFF_F000; + 4096 overflows!
        overflow_hdr[hdr_off_pos..hdr_off_pos + 8].copy_from_slice(&overflowing_off.to_le_bytes());
        assert!(matches!(
            parse_base_layout_header_only(&overflow_hdr[..meta_len]),
            Err(PersistError::CorruptImage(_))
        ));
    }
}
