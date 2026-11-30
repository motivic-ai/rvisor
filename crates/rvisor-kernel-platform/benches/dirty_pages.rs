//! Head-to-head Linux dirty-page tracking benchmark:
//!
//! Compares three mechanisms in one run on the same host:
//! 1. `pagemap_pread`: batched `pread(2)` over `/proc/self/pagemap` (2,048 entries / 16 KiB chunks).
//! 2. `pagemap_scan`: Linux 6.7+ `PAGEMAP_SCAN` ioctl on `/proc/self/pagemap`.
//! 3. `uffd_wp_async`: Linux 6.7+ `UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN`
//!    (`PM_SCAN_WP_MATCHING | PM_SCAN_CHECK_WPASYNC`) incremental write-tracking
//!    without a userfaultfd fault-handler thread.
//!
//! Run in an optimized build with:
//! `cargo bench -p rvisor-kernel-platform --bench dirty_pages`

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("dirty_pages benchmark requires Linux (/proc/self/pagemap and userfaultfd)");
}

#[cfg(target_os = "linux")]
fn main() {
    linux_bench::run();
}

#[cfg(target_os = "linux")]
mod linux_bench {
    use core::ffi::{c_char, c_int, c_long, c_ulong, c_void};
    use std::fs::{self, File};
    use std::hint::black_box;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Instant;

    use rvisor_kernel_core::{Host, HostRegion};
    use rvisor_kernel_platform::{LinuxHost, RegionKind};

    const PAGE: usize = 4096;
    const PREAD_CHUNK: usize = 2048;
    const SCAN_VEC_LEN: usize = 256;

    const O_RDONLY: c_int = 0;
    const O_NONBLOCK: c_int = 0x800;
    const O_CLOEXEC: c_int = 0x80000;
    const EINTR: i32 = 4;
    const ENXIO: i32 = 6;
    const ENOTTY: i32 = 25;
    const EINVAL: i32 = 22;
    const ENOSYS: i32 = 38;
    const SEEK_DATA: c_int = 3;
    const SEEK_HOLE: c_int = 4;
    const PROT_READ: c_int = 1;
    const PROT_WRITE: c_int = 2;
    const MAP_SHARED: c_int = 1;
    const MADV_PAGEOUT: c_int = 21;

    // Linux 6.5+ `cachestat(2)` (`include/uapi/asm-generic/unistd.h` / `syscall_64.tbl`).
    const SYS_CACHESTAT: c_long = 451;

    const PAGEMAP_PRESENT: u64 = 1u64 << 63;
    const PAGEMAP_SWAPPED: u64 = 1u64 << 62;
    const PAGEMAP_FILE_MAPPED: u64 = 1u64 << 61;

    // Linux 6.7+ PAGEMAP_SCAN ioctl (`include/uapi/linux/fs.h`).
    const PAGEMAP_SCAN: c_ulong = 0xc060_6610;
    const PAGE_IS_WRITTEN: u64 = 1 << 1;
    const PAGE_IS_FILE: u64 = 1 << 2;
    const PAGE_IS_PRESENT: u64 = 1 << 3;
    const PAGE_IS_SWAPPED: u64 = 1 << 4;
    const PM_SCAN_WP_MATCHING: u64 = 1 << 0;
    const PM_SCAN_CHECK_WPASYNC: u64 = 1 << 1;

    // Linux syscalls (`include/uapi/asm-generic/unistd.h` / `asm/unistd_64.h`).
    #[cfg(target_arch = "x86_64")]
    const SYS_IOCTL: c_long = 16;
    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    const SYS_IOCTL: c_long = 29;

    // Linux userfaultfd (`include/uapi/linux/userfaultfd.h`).
    #[cfg(target_arch = "x86_64")]
    const SYS_USERFAULTFD: c_long = 323;
    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    const SYS_USERFAULTFD: c_long = 282;

    const UFFD_API: u64 = 0xaa;
    const UFFD_USER_MODE_ONLY: c_long = 0x1;
    const UFFD_FEATURE_WP_ASYNC: u64 = 1 << 15;
    const UFFDIO_API: c_ulong = 0xc018_aa3f;
    const UFFDIO_REGISTER: c_ulong = 0xc020_aa00;
    const UFFDIO_UNREGISTER: c_ulong = 0x8010_aa01;
    const UFFDIO_WRITEPROTECT: c_ulong = 0xc018_aa06;
    const UFFDIO_REGISTER_MODE_WP: u64 = 1 << 1;
    const UFFDIO_WRITEPROTECT_MODE_WP: u64 = 1 << 0;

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
    struct UffdioWriteprotect {
        range: UffdioRange,
        mode: u64,
    }

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    struct CachestatRange {
        off: u64,
        len: u64,
    }

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    struct Cachestat {
        nr_cache: u64,
        nr_dirty: u64,
        nr_writeback: u64,
        nr_evicted: u64,
        nr_recently_evicted: u64,
    }

    unsafe extern "C" {
        fn open(pathname: *const c_char, flags: c_int, ...) -> c_int;
        fn pread(fd: c_int, buf: *mut c_void, count: usize, offset: i64) -> isize;
        fn lseek(fd: c_int, offset: i64, whence: c_int) -> i64;
        fn mmap(
            addr: *mut c_void,
            length: usize,
            prot: c_int,
            flags: c_int,
            fd: c_int,
            offset: i64,
        ) -> *mut c_void;
        fn munmap(addr: *mut c_void, length: usize) -> c_int;
        fn madvise(addr: *mut c_void, length: usize, advice: c_int) -> c_int;
        fn syscall(num: c_long, ...) -> c_long;
    }

    #[inline]
    unsafe fn raw_ioctl<T>(fd: RawFd, request: c_ulong, arg: *mut T) -> c_long {
        // SAFETY: forwarded directly to Linux `SYS_IOCTL`; caller ensures `fd` and `arg` validity.
        unsafe { syscall(SYS_IOCTL, fd as c_long, request as c_long, arg) }
    }

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let pid = std::process::id();
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("rvisor-bench-dirty-{pid}-{seq}"));
            fs::create_dir_all(&path).expect("create bench temp dir");
            Self(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[inline]
    fn last_errno() -> i32 {
        std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
    }

    fn open_pagemap() -> OwnedFd {
        // SAFETY: static NUL-terminated path.
        let fd = unsafe { open(c"/proc/self/pagemap".as_ptr(), O_RDONLY | O_CLOEXEC) };
        assert!(fd >= 0, "open(/proc/self/pagemap) failed: {}", last_errno());
        // SAFETY: `fd` is a fresh open descriptor.
        unsafe { OwnedFd::from_raw_fd(fd) }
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

    fn scan_pagemap_pread(
        pm_fd: RawFd,
        base: usize,
        pages: usize,
        kind: RegionKind,
        bitmap: &mut [u64],
    ) -> usize {
        let words = pages.div_ceil(64);
        bitmap[..words].fill(0);

        let mut buf = [0u64; PREAD_CHUNK];
        let base_vpn = base / PAGE;
        let mut dirty_count = 0usize;
        let mut chunk_start = 0usize;

        while chunk_start < pages {
            let n = (pages - chunk_start).min(PREAD_CHUNK);
            let total_bytes = n * 8;
            let base_off = ((base_vpn + chunk_start) * 8) as i64;
            let mut done = 0usize;
            let dst = buf.as_mut_ptr().cast::<u8>();
            while done < total_bytes {
                // SAFETY: `pm_fd` is valid and `dst.add(done)` points within `buf`.
                let rc = unsafe {
                    pread(
                        pm_fd,
                        dst.add(done).cast::<c_void>(),
                        total_bytes - done,
                        base_off + done as i64,
                    )
                };
                if rc < 0 {
                    assert_eq!(last_errno(), EINTR, "pread failed");
                    continue;
                }
                assert!(rc > 0, "unexpected EOF on /proc/self/pagemap");
                done += rc as usize;
            }

            let word_base = chunk_start / 64;
            for (w_idx, group) in buf[..n].chunks(64).enumerate() {
                let mut word = 0u64;
                match kind {
                    RegionKind::PrivateFile | RegionKind::PrivateAnon => {
                        for (bit, &e) in group.iter().enumerate() {
                            let dirty = (e & (PAGEMAP_PRESENT | PAGEMAP_FILE_MAPPED)
                                == PAGEMAP_PRESENT)
                                || (e & PAGEMAP_SWAPPED != 0);
                            word |= u64::from(dirty) << bit;
                        }
                    }
                    RegionKind::SharedMemfd => {
                        for (bit, &e) in group.iter().enumerate() {
                            let dirty = (e & (PAGEMAP_PRESENT | PAGEMAP_SWAPPED)) != 0;
                            word |= u64::from(dirty) << bit;
                        }
                    }
                }
                if word != 0 {
                    bitmap[word_base + w_idx] = word;
                    dirty_count += word.count_ones() as usize;
                }
            }
            chunk_start += n;
        }
        dirty_count
    }

    fn scan_pagemap_ioctl(
        pm_fd: RawFd,
        base: usize,
        pages: usize,
        kind: RegionKind,
        bitmap: &mut [u64],
    ) -> Result<usize, i32> {
        let words = pages.div_ceil(64);
        bitmap[..words].fill(0);

        let (cat_inv, cat_mask) = match kind {
            // PrivateFile requires filtering out file-backed (fault-around) pages.
            RegionKind::PrivateFile => (PAGE_IS_FILE, PAGE_IS_FILE),
            // PrivateAnon (`MAP_ANONYMOUS`) never has file-backed pages, and SharedMemfd
            // sets `PAGE_IS_FILE` on touched shmem pages; skipping `PAGE_IS_FILE` avoids
            // per-PTE `vm_normal_page()` / folio lookups in the kernel.
            RegionKind::PrivateAnon | RegionKind::SharedMemfd => (0, 0),
        };

        let mut vec_buf = [PageRegion::default(); SCAN_VEC_LEN];
        let mut cursor = base as u64;
        let end = cursor + (pages as u64) * (PAGE as u64);
        let mut dirty_count = 0usize;

        while cursor < end {
            let mut arg = PmScanArg {
                size: core::mem::size_of::<PmScanArg>() as u64,
                flags: 0,
                start: cursor,
                end,
                walk_end: 0,
                vec: vec_buf.as_mut_ptr() as u64,
                vec_len: SCAN_VEC_LEN as u64,
                max_pages: 0,
                category_inverted: cat_inv,
                category_mask: cat_mask,
                category_anyof_mask: PAGE_IS_PRESENT | PAGE_IS_SWAPPED,
                return_mask: PAGE_IS_PRESENT | PAGE_IS_SWAPPED,
            };

            // SAFETY: `pm_fd` is valid `/proc/self/pagemap`, `arg` matches Linux `pm_scan_arg`.
            let rc = unsafe { raw_ioctl(pm_fd, PAGEMAP_SCAN, &raw mut arg) };
            if rc < 0 {
                let err = last_errno();
                if err == EINTR {
                    continue;
                }
                return Err(err);
            }

            let count = rc as usize;
            for reg in &vec_buf[..count] {
                let s = ((reg.start as usize) - base) / PAGE;
                let e = ((reg.end as usize) - base) / PAGE;
                dirty_count += set_bitmap_range(bitmap, s, e);
            }
            if arg.walk_end <= cursor || arg.walk_end >= end {
                break;
            }
            cursor = arg.walk_end;
        }
        Ok(dirty_count)
    }

    fn scan_seek_data(memfd: RawFd, pages: usize, bitmap: &mut [u64]) -> usize {
        let words = pages.div_ceil(64);
        bitmap[..words].fill(0);

        let end = (pages * PAGE) as i64;
        let mut cursor = 0i64;
        let mut dirty_count = 0usize;

        while cursor < end {
            // SAFETY: `memfd` is a valid open memfd descriptor.
            let data = unsafe { lseek(memfd, cursor, SEEK_DATA) };
            if data < 0 {
                let err = last_errno();
                if err == ENXIO {
                    break;
                }
                panic!("lseek(SEEK_DATA) failed: errno {err}");
            }
            if data >= end {
                break;
            }
            // SAFETY: `memfd` is a valid open memfd descriptor and `data < end`.
            let hole = unsafe { lseek(memfd, data, SEEK_HOLE) };
            if hole < 0 {
                let err = last_errno();
                panic!("lseek(SEEK_HOLE) failed: errno {err}");
            }
            let run_end = hole.min(end);
            if run_end <= data {
                break;
            }
            let s = (data as usize) / PAGE;
            let e = (run_end as usize) / PAGE;
            dirty_count += set_bitmap_range(bitmap, s, e);
            cursor = run_end;
        }
        dirty_count
    }

    fn scan_cachestat_hybrid(
        memfd: RawFd,
        pm_fd: RawFd,
        base: usize,
        pages: usize,
        bitmap: &mut [u64],
    ) -> Result<usize, i32> {
        let mut range = CachestatRange {
            off: 0,
            len: (pages * PAGE) as u64,
        };
        let mut cs = Cachestat::default();
        // SAFETY: `memfd` is a valid open descriptor; `range` and `cs` match Linux UAPI.
        let rc = unsafe {
            syscall(
                SYS_CACHESTAT,
                memfd as c_long,
                &raw mut range,
                &raw mut cs,
                0 as c_long,
            )
        };
        if rc < 0 {
            return Err(last_errno());
        }

        if cs.nr_cache == 0 && cs.nr_evicted == 0 {
            let words = pages.div_ceil(64);
            bitmap[..words].fill(0);
            return Ok(0);
        }

        if cs.nr_evicted == 0
            && let Ok(pm_count) =
                scan_pagemap_ioctl(pm_fd, base, pages, RegionKind::SharedMemfd, bitmap)
            && pm_count == cs.nr_cache as usize
        {
            return Ok(pm_count);
        }

        Ok(scan_seek_data(memfd, pages, bitmap))
    }

    fn scan_uffd_wp_async(
        pm_fd: RawFd,
        base: usize,
        pages: usize,
        rearm_wp: bool,
        bitmap: &mut [u64],
    ) -> Result<usize, i32> {
        let words = pages.div_ceil(64);
        bitmap[..words].fill(0);

        let flags = if rearm_wp {
            PM_SCAN_WP_MATCHING | PM_SCAN_CHECK_WPASYNC
        } else {
            PM_SCAN_CHECK_WPASYNC
        };

        let mut vec_buf = [PageRegion::default(); SCAN_VEC_LEN];
        let mut cursor = base as u64;
        let end = cursor + (pages as u64) * (PAGE as u64);
        let mut dirty_count = 0usize;

        while cursor < end {
            let mut arg = PmScanArg {
                size: core::mem::size_of::<PmScanArg>() as u64,
                flags,
                start: cursor,
                end,
                walk_end: 0,
                vec: vec_buf.as_mut_ptr() as u64,
                vec_len: SCAN_VEC_LEN as u64,
                max_pages: 0,
                category_inverted: 0,
                category_mask: PAGE_IS_WRITTEN,
                category_anyof_mask: 0,
                return_mask: PAGE_IS_WRITTEN,
            };

            // SAFETY: `pm_fd` is valid `/proc/self/pagemap`, `arg` matches Linux `pm_scan_arg`.
            let rc = unsafe { raw_ioctl(pm_fd, PAGEMAP_SCAN, &raw mut arg) };
            if rc < 0 {
                let err = last_errno();
                if err == EINTR {
                    continue;
                }
                return Err(err);
            }

            let count = rc as usize;
            for reg in &vec_buf[..count] {
                let s = ((reg.start as usize) - base) / PAGE;
                let e = ((reg.end as usize) - base) / PAGE;
                dirty_count += set_bitmap_range(bitmap, s, e);
            }
            if arg.walk_end <= cursor || arg.walk_end >= end {
                break;
            }
            cursor = arg.walk_end;
        }
        Ok(dirty_count)
    }

    fn open_uffd_wp_async() -> Result<OwnedFd, i32> {
        // SAFETY: `SYS_USERFAULTFD` takes flags only.
        let fd = unsafe {
            syscall(
                SYS_USERFAULTFD,
                (O_CLOEXEC | O_NONBLOCK) as c_long | UFFD_USER_MODE_ONLY,
            )
        };
        if fd < 0 {
            return Err(last_errno());
        }
        // SAFETY: `fd` is a fresh userfaultfd descriptor.
        let owned = unsafe { OwnedFd::from_raw_fd(fd as RawFd) };
        let mut api = UffdioApi {
            api: UFFD_API,
            features: UFFD_FEATURE_WP_ASYNC,
            ioctls: 0,
        };
        // SAFETY: `owned` is valid uffd and `api` matches `struct uffdio_api`.
        let rc = unsafe { raw_ioctl(owned.as_raw_fd(), UFFDIO_API, &raw mut api) };
        if rc < 0 {
            return Err(last_errno());
        }
        if api.features & UFFD_FEATURE_WP_ASYNC == 0 {
            return Err(ENOSYS);
        }
        Ok(owned)
    }

    fn uffd_register_and_wp(uffd: RawFd, base: usize, len: usize) -> Result<(), i32> {
        let mut reg = UffdioRegister {
            range: UffdioRange {
                start: base as u64,
                len: len as u64,
            },
            mode: UFFDIO_REGISTER_MODE_WP,
            ioctls: 0,
        };
        // SAFETY: `[base, base + len)` is a live VMA in this process.
        if unsafe { raw_ioctl(uffd, UFFDIO_REGISTER, &raw mut reg) } < 0 {
            return Err(last_errno());
        }
        let mut wp = UffdioWriteprotect {
            range: UffdioRange {
                start: base as u64,
                len: len as u64,
            },
            mode: UFFDIO_WRITEPROTECT_MODE_WP,
        };
        // SAFETY: `[base, base + len)` is registered with UFFDIO_REGISTER_MODE_WP.
        if unsafe { raw_ioctl(uffd, UFFDIO_WRITEPROTECT, &raw mut wp) } < 0 {
            return Err(last_errno());
        }
        Ok(())
    }

    fn uffd_unregister(uffd: RawFd, base: usize, len: usize) {
        let mut range = UffdioRange {
            start: base as u64,
            len: len as u64,
        };
        // SAFETY: `[base, base + len)` was registered above.
        unsafe {
            let _ = raw_ioctl(uffd, UFFDIO_UNREGISTER, &raw mut range);
        }
    }

    #[derive(Copy, Clone)]
    enum Pattern {
        Clean,
        Sparse1Pct,
        Strided25Pct,
        Contig25Pct,
        Dense100Pct,
    }

    impl Pattern {
        fn label(self) -> &'static str {
            match self {
                Self::Clean => "0%_clean",
                Self::Sparse1Pct => "1%_sparse",
                Self::Strided25Pct => "25%_strided",
                Self::Contig25Pct => "25%_contig",
                Self::Dense100Pct => "100%_dense",
            }
        }

        fn apply(self, base: usize, pages: usize, kind: RegionKind) -> usize {
            if kind == RegionKind::PrivateFile {
                // Provoke Linux fault-around across file pages with reads before writing.
                for p in (0..pages).step_by(16) {
                    // SAFETY: `p * PAGE < pages * PAGE`.
                    let _ = black_box(unsafe {
                        core::ptr::read_volatile((base + p * PAGE) as *const u8)
                    });
                }
            }
            let mut expected = 0usize;
            match self {
                Self::Clean => {}
                Self::Sparse1Pct => {
                    for p in (0..pages).step_by(100) {
                        // SAFETY: `p * PAGE < pages * PAGE`.
                        unsafe {
                            core::ptr::write_volatile((base + p * PAGE) as *mut u8, 0x5A);
                        }
                        expected += 1;
                    }
                }
                Self::Strided25Pct => {
                    for p in (0..pages).step_by(4) {
                        // SAFETY: `p * PAGE < pages * PAGE`.
                        unsafe {
                            core::ptr::write_volatile((base + p * PAGE) as *mut u8, 0x5A);
                        }
                        expected += 1;
                    }
                }
                Self::Contig25Pct => {
                    let count = pages / 4;
                    for p in 0..count {
                        // SAFETY: `p * PAGE < pages * PAGE`.
                        unsafe {
                            core::ptr::write_volatile((base + p * PAGE) as *mut u8, 0x5A);
                        }
                        expected += 1;
                    }
                }
                Self::Dense100Pct => {
                    for p in 0..pages {
                        // SAFETY: `p * PAGE < pages * PAGE`.
                        unsafe {
                            core::ptr::write_volatile((base + p * PAGE) as *mut u8, 0x5A);
                        }
                        expected += 1;
                    }
                }
            }
            expected
        }
    }

    fn bench_region_kind(
        host: &LinuxHost,
        pm_fd: RawFd,
        tmp: &TempDir,
        mib: usize,
        kind: RegionKind,
        pattern: Pattern,
        iters: usize,
    ) {
        let bytes = mib * 1024 * 1024;
        let pages = bytes / PAGE;
        let words = pages.div_ceil(64);

        let (region, src_id): (HostRegion, Option<u64>) = match kind {
            RegionKind::PrivateAnon => (host.alloc_region(bytes).expect("alloc_region"), None),
            RegionKind::SharedMemfd => (host.alloc_backing(bytes).expect("alloc_backing"), None),
            RegionKind::PrivateFile => {
                let path = tmp.0.join(format!("ro-{mib}m-{}.bin", pattern.label()));
                let f = File::create(&path).expect("create file");
                f.set_len(bytes as u64).expect("set_len");
                drop(f);
                let sid = host
                    .register_readonly_file(File::open(&path).expect("open"))
                    .expect("register");
                let r = host
                    .map_readonly_private(sid, 0, bytes)
                    .expect("map_readonly_private");
                (r, Some(sid))
            }
        };

        let expected = pattern.apply(region.base, pages, kind);

        let mut bm_pread = vec![0u64; words];
        let mut bm_scan = vec![0u64; words];

        let n_pread = scan_pagemap_pread(pm_fd, region.base, pages, kind, &mut bm_pread);
        assert_eq!(n_pread, expected, "pread dirty count mismatch");

        let scan_supported = match scan_pagemap_ioctl(pm_fd, region.base, pages, kind, &mut bm_scan)
        {
            Ok(n_scan) => {
                assert_eq!(n_scan, expected, "PAGEMAP_SCAN dirty count mismatch");
                assert_eq!(
                    bm_pread,
                    bm_scan,
                    "PAGEMAP_SCAN bitmap differs from pread for {kind:?} {}",
                    pattern.label()
                );
                true
            }
            Err(ENOTTY | EINVAL) => false,
            Err(e) => panic!("unexpected PAGEMAP_SCAN error: errno {e}"),
        };

        // Time batched pread.
        let t0 = Instant::now();
        for _ in 0..iters {
            let n = scan_pagemap_pread(pm_fd, region.base, pages, kind, &mut bm_pread);
            black_box(n);
        }
        let pread_us = t0.elapsed().as_secs_f64() * 1e6 / iters as f64;
        let pread_mpps = (pages as f64) / pread_us;

        // Time PAGEMAP_SCAN ioctl.
        let scan_str = if scan_supported {
            let t1 = Instant::now();
            for _ in 0..iters {
                let n = scan_pagemap_ioctl(pm_fd, region.base, pages, kind, &mut bm_scan).unwrap();
                black_box(n);
            }
            let scan_us = t1.elapsed().as_secs_f64() * 1e6 / iters as f64;
            let scan_mpps = (pages as f64) / scan_us;
            let speedup = pread_us / scan_us;
            format!("{scan_us:8.1} us ({scan_mpps:6.1} Mp/s) | {speedup:5.2}x")
        } else {
            "unsupported (<6.7)".to_string()
        };

        let kind_name = match kind {
            RegionKind::PrivateFile => "PrivateFile",
            RegionKind::PrivateAnon => "PrivateAnon",
            RegionKind::SharedMemfd => "SharedMemfd",
        };
        println!(
            "{mib:2} MiB | {kind_name:11} | {:11} | dirty={expected:5} | pread: {pread_us:8.1} us ({pread_mpps:6.1} Mp/s) | scan: {scan_str}",
            pattern.label()
        );

        host.release_region(region.id).expect("release_region");
        if let Some(sid) = src_id {
            host.unregister_source(sid).expect("unregister_source");
        }
    }

    fn bench_uffd_wp_async(host: &LinuxHost, pm_fd: RawFd) {
        println!("\n=== Linux 6.7+ UFFD_FEATURE_WP_ASYNC + PAGEMAP_SCAN incremental scan ===");
        let uffd = match open_uffd_wp_async() {
            Ok(fd) => fd,
            Err(e) => {
                println!("UFFD_FEATURE_WP_ASYNC unavailable on this kernel (errno {e})");
                return;
            }
        };

        for &kind in &[RegionKind::PrivateAnon, RegionKind::SharedMemfd] {
            for &mib in &[16usize, 64usize] {
                let bytes = mib * 1024 * 1024;
                let pages = bytes / PAGE;
                let words = pages.div_ceil(64);
                let mut bm = vec![0u64; words];

                let region = match kind {
                    RegionKind::PrivateAnon => host.alloc_region(bytes).expect("alloc_region"),
                    RegionKind::SharedMemfd => host.alloc_backing(bytes).expect("alloc_backing"),
                    RegionKind::PrivateFile => unreachable!(),
                };

                // Pre-populate all pages so pages exist in RAM before arming WP-async
                // (models an already-warm guest sandbox entering a live-migration dirty pass).
                for p in 0..pages {
                    // SAFETY: `p * PAGE < bytes`.
                    unsafe {
                        core::ptr::write_volatile((region.base + p * PAGE) as *mut u8, 1);
                    }
                }

                if let Err(e) = uffd_register_and_wp(uffd.as_raw_fd(), region.base, bytes) {
                    println!(
                        "{mib:2} MiB | {kind:?}: UFFDIO_REGISTER_MODE_WP/WP failed (errno {e})"
                    );
                    host.release_region(region.id).expect("release");
                    continue;
                }

                // 1. Clean incremental scan (0 pages dirtied since last WP arm).
                let clean_n = scan_uffd_wp_async(pm_fd, region.base, pages, true, &mut bm).unwrap();
                assert_eq!(clean_n, 0);
                let clean_iters = 200usize;
                let t0 = Instant::now();
                for _ in 0..clean_iters {
                    let n = scan_uffd_wp_async(pm_fd, region.base, pages, true, &mut bm).unwrap();
                    black_box(n);
                }
                let clean_us = t0.elapsed().as_secs_f64() * 1e6 / clean_iters as f64;

                // 2. Dirty 1% of pages (stride 100), measure scan-and-rearm cost (excluding write fault time)
                //    AND measure write-fault latency per page under WP_ASYNC.
                let pass_iters = 50usize;
                let mut write_ns_total = 0.0f64;
                let mut scan_rearm_us_total = 0.0f64;
                let expected_1pct = pages.div_ceil(100);
                for pass in 0..pass_iters {
                    let tw0 = Instant::now();
                    for p in (0..pages).step_by(100) {
                        // SAFETY: `p * PAGE < bytes`.
                        unsafe {
                            core::ptr::write_volatile(
                                (region.base + p * PAGE) as *mut u8,
                                (pass as u8).wrapping_add(2),
                            );
                        }
                    }
                    write_ns_total += tw0.elapsed().as_secs_f64() * 1e9 / expected_1pct as f64;

                    let ts0 = Instant::now();
                    let n = scan_uffd_wp_async(pm_fd, region.base, pages, true, &mut bm).unwrap();
                    scan_rearm_us_total += ts0.elapsed().as_secs_f64() * 1e6;
                    assert_eq!(n, expected_1pct, "uffd_wp_async dirty count mismatch");
                }
                let write_ns = write_ns_total / pass_iters as f64;
                let scan_rearm_us = scan_rearm_us_total / pass_iters as f64;

                let kind_name = match kind {
                    RegionKind::PrivateAnon => "PrivateAnon",
                    RegionKind::SharedMemfd => "SharedMemfd",
                    RegionKind::PrivateFile => "PrivateFile",
                };
                println!(
                    "{mib:2} MiB | {kind_name:11} | clean_scan: {clean_us:7.1} us | 1%_dirty({expected_1pct:3}p) scan+rearm: {scan_rearm_us:7.1} us | wp_fault: {write_ns:7.1} ns/page"
                );

                uffd_unregister(uffd.as_raw_fd(), region.base, bytes);
                host.release_region(region.id).expect("release");
            }
        }
    }

    fn bench_shared_memfd(host: &LinuxHost, pm_fd: RawFd, patterns: &[Pattern]) {
        println!(
            "\n=== SharedMemfd dirty scan: pread vs PAGEMAP_SCAN (warden-VMA only!) vs seek_data vs cachestat_hybrid ==="
        );
        for &mib in &[16usize, 64usize] {
            let iters = if mib == 16 { 200 } else { 100 };
            let bytes = mib * 1024 * 1024;
            let pages = bytes / PAGE;
            let words = pages.div_ceil(64);

            for &pattern in patterns {
                let region = host.alloc_backing(bytes).expect("alloc_backing");
                let memfd = host
                    .registry()
                    .get(region.id)
                    .expect("SharedMemfd in registry")
                    .fd;
                let expected = pattern.apply(region.base, pages, RegionKind::SharedMemfd);

                let mut bm_pread = vec![0u64; words];
                let mut bm_scan = vec![0u64; words];
                let mut bm_seek = vec![0u64; words];
                let mut bm_cs = vec![0u64; words];

                let n_pread = scan_pagemap_pread(
                    pm_fd,
                    region.base,
                    pages,
                    RegionKind::SharedMemfd,
                    &mut bm_pread,
                );
                assert_eq!(n_pread, expected, "SharedMemfd pread count mismatch");

                let scan_supported = match scan_pagemap_ioctl(
                    pm_fd,
                    region.base,
                    pages,
                    RegionKind::SharedMemfd,
                    &mut bm_scan,
                ) {
                    Ok(n) => {
                        assert_eq!(n, expected, "SharedMemfd scan count mismatch");
                        assert_eq!(bm_scan, bm_pread);
                        true
                    }
                    Err(ENOTTY | EINVAL) => false,
                    Err(e) => panic!("unexpected PAGEMAP_SCAN error: errno {e}"),
                };

                let n_seek = scan_seek_data(memfd, pages, &mut bm_seek);
                assert_eq!(n_seek, expected, "SharedMemfd seek_data count mismatch");
                assert_eq!(bm_seek, bm_pread, "SharedMemfd seek_data bitmap mismatch");

                let cs_supported =
                    match scan_cachestat_hybrid(memfd, pm_fd, region.base, pages, &mut bm_cs) {
                        Ok(n) => {
                            assert_eq!(n, expected, "SharedMemfd cachestat_hybrid count mismatch");
                            assert_eq!(
                                bm_cs, bm_pread,
                                "SharedMemfd cachestat_hybrid bitmap mismatch"
                            );
                            true
                        }
                        Err(ENOSYS | EINVAL) => false,
                        Err(e) => panic!("unexpected cachestat error: errno {e}"),
                    };

                // Time pread.
                let t0 = Instant::now();
                for _ in 0..iters {
                    let n = scan_pagemap_pread(
                        pm_fd,
                        region.base,
                        pages,
                        RegionKind::SharedMemfd,
                        &mut bm_pread,
                    );
                    black_box(n);
                }
                let pread_us = t0.elapsed().as_secs_f64() * 1e6 / iters as f64;

                // Time PAGEMAP_SCAN (warden-VMA only).
                let scan_str = if scan_supported {
                    let t1 = Instant::now();
                    for _ in 0..iters {
                        let n = scan_pagemap_ioctl(
                            pm_fd,
                            region.base,
                            pages,
                            RegionKind::SharedMemfd,
                            &mut bm_scan,
                        )
                        .unwrap();
                        black_box(n);
                    }
                    let us = t1.elapsed().as_secs_f64() * 1e6 / iters as f64;
                    format!("{us:8.1} us")
                } else {
                    "  n/a      ".to_string()
                };

                // Time lseek(SEEK_DATA / SEEK_HOLE).
                let t2 = Instant::now();
                for _ in 0..iters {
                    let n = scan_seek_data(memfd, pages, &mut bm_seek);
                    black_box(n);
                }
                let seek_us = t2.elapsed().as_secs_f64() * 1e6 / iters as f64;

                // Time cachestat_hybrid.
                let cs_str = if cs_supported {
                    let t3 = Instant::now();
                    for _ in 0..iters {
                        let n = scan_cachestat_hybrid(memfd, pm_fd, region.base, pages, &mut bm_cs)
                            .unwrap();
                        black_box(n);
                    }
                    let us = t3.elapsed().as_secs_f64() * 1e6 / iters as f64;
                    format!("{us:8.1} us")
                } else {
                    "  n/a      ".to_string()
                };

                println!(
                    "{mib:2} MiB | {:11} | dirty={expected:5} | pread: {pread_us:8.1} us | pm_scan*: {scan_str} | seek_data: {seek_us:8.1} us | cachestat_hybrid: {cs_str}",
                    pattern.label()
                );

                host.release_region(region.id).expect("release_region");
            }
        }
        println!(
            "(* pm_scan/pread only see warden-resident PTEs; they miss cross-mapping & swapped pages)"
        );
    }

    fn bench_shared_memfd_edge_cases(host: &LinuxHost, pm_fd: RawFd) {
        println!(
            "\n=== SharedMemfd correctness + latency: cross-mapping (stub) & MADV_PAGEOUT (swap) ==="
        );
        let mib = 16usize;
        let bytes = mib * 1024 * 1024;
        let pages = bytes / PAGE;
        let words = pages.div_ceil(64);
        let iters = 100usize;

        // 1. Cross-mapping (stub-written) pages never faulted into warden VMA.
        for &pattern in &[
            Pattern::Sparse1Pct,
            Pattern::Contig25Pct,
            Pattern::Strided25Pct,
        ] {
            let region = host.alloc_backing(bytes).expect("alloc_backing");
            let memfd = host
                .registry()
                .get(region.id)
                .expect("SharedMemfd in registry")
                .fd;
            // SAFETY: fresh second MAP_SHARED mapping simulating a stub process.
            let peer = unsafe {
                mmap(
                    core::ptr::null_mut(),
                    bytes,
                    PROT_READ | PROT_WRITE,
                    MAP_SHARED,
                    memfd,
                    0,
                )
            };
            assert_ne!(peer as isize, -1, "peer mmap failed: {}", last_errno());

            let expected = pattern.apply(peer as usize, pages, RegionKind::SharedMemfd);

            let mut bm_pm = vec![0u64; words];
            let mut bm_seek = vec![0u64; words];
            let mut bm_cs = vec![0u64; words];

            let n_pm = scan_pagemap_ioctl(
                pm_fd,
                region.base,
                pages,
                RegionKind::SharedMemfd,
                &mut bm_pm,
            )
            .unwrap_or_else(|_| {
                scan_pagemap_pread(
                    pm_fd,
                    region.base,
                    pages,
                    RegionKind::SharedMemfd,
                    &mut bm_pm,
                )
            });
            let n_seek = scan_seek_data(memfd, pages, &mut bm_seek);
            assert_eq!(n_seek, expected, "cross-mapping seek_data count mismatch");

            let cs_res = scan_cachestat_hybrid(memfd, pm_fd, region.base, pages, &mut bm_cs);
            if let Ok(n_cs) = cs_res {
                assert_eq!(
                    n_cs, expected,
                    "cross-mapping cachestat_hybrid count mismatch"
                );
                assert_eq!(bm_cs, bm_seek, "cross-mapping bitmap mismatch");
            }

            let t0 = Instant::now();
            for _ in 0..iters {
                black_box(scan_seek_data(memfd, pages, &mut bm_seek));
            }
            let seek_us = t0.elapsed().as_secs_f64() * 1e6 / iters as f64;

            let cs_str = if cs_res.is_ok() {
                let t1 = Instant::now();
                for _ in 0..iters {
                    black_box(
                        scan_cachestat_hybrid(memfd, pm_fd, region.base, pages, &mut bm_cs)
                            .unwrap(),
                    );
                }
                let us = t1.elapsed().as_secs_f64() * 1e6 / iters as f64;
                format!("{us:8.1} us")
            } else {
                "  n/a      ".to_string()
            };

            println!(
                "cross-map | {mib:2} MiB | {:11} | expected={expected:5} | pm_scan={n_pm:5} (MISSED!) | seek_data: {seek_us:8.1} us ({n_seek}) | cachestat_hybrid: {cs_str}",
                pattern.label()
            );

            // SAFETY: `peer` was mapped above with length `bytes`.
            unsafe {
                munmap(peer, bytes);
            }
            host.release_region(region.id).expect("release_region");
        }

        // 2. Swapped-out (MADV_PAGEOUT) pages.
        for &pattern in &[Pattern::Contig25Pct, Pattern::Strided25Pct] {
            let region = host.alloc_backing(bytes).expect("alloc_backing");
            let memfd = host
                .registry()
                .get(region.id)
                .expect("SharedMemfd in registry")
                .fd;
            let expected = pattern.apply(region.base, pages, RegionKind::SharedMemfd);

            // SAFETY: `[region.base, region.base + bytes)` is a live SharedMemfd mapping.
            let madv_rc = unsafe { madvise(region.base as *mut c_void, bytes, MADV_PAGEOUT) };
            let madv_err = if madv_rc == 0 { 0 } else { last_errno() };

            let mut bm_pm = vec![0u64; words];
            let mut bm_seek = vec![0u64; words];
            let mut bm_cs = vec![0u64; words];

            let n_pm = scan_pagemap_ioctl(
                pm_fd,
                region.base,
                pages,
                RegionKind::SharedMemfd,
                &mut bm_pm,
            )
            .unwrap_or_else(|_| {
                scan_pagemap_pread(
                    pm_fd,
                    region.base,
                    pages,
                    RegionKind::SharedMemfd,
                    &mut bm_pm,
                )
            });
            let n_seek = scan_seek_data(memfd, pages, &mut bm_seek);
            assert_eq!(n_seek, expected, "MADV_PAGEOUT seek_data count mismatch");

            let cs_res = scan_cachestat_hybrid(memfd, pm_fd, region.base, pages, &mut bm_cs);
            if let Ok(n_cs) = cs_res {
                assert_eq!(
                    n_cs, expected,
                    "MADV_PAGEOUT cachestat_hybrid count mismatch"
                );
                assert_eq!(bm_cs, bm_seek, "MADV_PAGEOUT bitmap mismatch");
            }

            let t0 = Instant::now();
            for _ in 0..iters {
                black_box(scan_seek_data(memfd, pages, &mut bm_seek));
            }
            let seek_us = t0.elapsed().as_secs_f64() * 1e6 / iters as f64;

            let cs_str = if cs_res.is_ok() {
                let t1 = Instant::now();
                for _ in 0..iters {
                    black_box(
                        scan_cachestat_hybrid(memfd, pm_fd, region.base, pages, &mut bm_cs)
                            .unwrap(),
                    );
                }
                let us = t1.elapsed().as_secs_f64() * 1e6 / iters as f64;
                format!("{us:8.1} us")
            } else {
                "  n/a      ".to_string()
            };

            println!(
                "pageout   | {mib:2} MiB | {:11} | madv_err={madv_err} | expected={expected:5} | pm_scan={n_pm:5} | seek_data: {seek_us:8.1} us ({n_seek}) | cachestat_hybrid: {cs_str}",
                pattern.label()
            );

            host.release_region(region.id).expect("release_region");
        }
    }

    pub fn run() {
        let host = LinuxHost::new();
        assert_eq!(
            host.page_size(),
            PAGE,
            "this benchmark assumes 4 KiB host pages"
        );
        let pm_fd = open_pagemap();
        let tmp = TempDir::new();

        println!(
            "=== Non-destructive dirty scan: /proc/self/pagemap pread(2048) vs PAGEMAP_SCAN ioctl ==="
        );
        let patterns = [
            Pattern::Clean,
            Pattern::Sparse1Pct,
            Pattern::Strided25Pct,
            Pattern::Contig25Pct,
            Pattern::Dense100Pct,
        ];
        for &mib in &[16usize, 64usize] {
            let iters = if mib == 16 { 200 } else { 100 };
            for &kind in &[
                RegionKind::PrivateFile,
                RegionKind::PrivateAnon,
                RegionKind::SharedMemfd,
            ] {
                for &pattern in &patterns {
                    bench_region_kind(&host, pm_fd.as_raw_fd(), &tmp, mib, kind, pattern, iters);
                }
            }
        }

        bench_shared_memfd(&host, pm_fd.as_raw_fd(), &patterns);
        bench_shared_memfd_edge_cases(&host, pm_fd.as_raw_fd());
        bench_uffd_wp_async(&host, pm_fd.as_raw_fd());
    }
}
