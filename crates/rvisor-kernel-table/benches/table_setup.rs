//! Per-table setup cost: what creating a small table set (one `Filesystem`'s
//! worth of tables and columns) costs in time, host regions and resident memory.
//!
//! The host mirrors `rvisor-kernel-platform`'s `LinuxHost::alloc_region`
//! (`mmap` + `madvise(MADV_NOHUGEPAGE)`), so region counts and page faults are
//! the ones a warden pays. Part 2 splits the cost of one region into the
//! syscalls and the page touches, in the same run.
//!
//! Run: `cargo bench -p rvisor-kernel-table --bench table_setup`

#[cfg(target_os = "linux")]
mod linux {
    use core::hint::black_box;
    use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;

    use rvisor_kernel_core::kind::{Dentry, FrozenStr, Inode};
    use rvisor_kernel_core::{Host, HostError, HostRegion, LockLevel, RegionId, init_host};
    use rvisor_kernel_table::{
        AtomicHandle, ChainedHashTable, SeqLock, Table, TableConfig, TableSet, define_atomic_row,
        define_plain,
    };

    const PAGE: usize = 4096;
    const SETS: usize = 100;
    const ROUNDS: usize = 5;

    struct MmapHost {
        next_id: AtomicU64,
        regions: Mutex<HashMap<RegionId, (usize, usize)>>,
        allocs: AtomicUsize,
        zero_filled: AtomicBool,
        start: Instant,
    }

    impl Host for MmapHost {
        fn page_size(&self) -> usize {
            PAGE
        }

        fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
            let len = len.max(1).div_ceil(PAGE) * PAGE;
            let base = map(len)?;
            let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
            self.regions.lock().unwrap().insert(id, (base, len));
            self.allocs.fetch_add(1, Ordering::Relaxed);
            Ok(HostRegion { id, base, len })
        }

        fn alloc_region_zero_filled(&self) -> bool {
            self.zero_filled.load(Ordering::Relaxed)
        }

        fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
            self.alloc_region(len)
        }

        fn map_readonly_private(&self, _: u64, _: u64, _: usize) -> Result<HostRegion, HostError> {
            Err(HostError::Unsupported)
        }

        fn release_region(&self, region: RegionId) -> Result<(), HostError> {
            let (base, len) = self
                .regions
                .lock()
                .unwrap()
                .remove(&region)
                .ok_or(HostError::NotFound)?;
            unmap(base, len);
            Ok(())
        }

        fn discard_pages(&self, _: RegionId, _: usize, _: usize) -> Result<(), HostError> {
            Err(HostError::Unsupported)
        }

        fn dirty_pages(
            &self,
            _: RegionId,
            _: usize,
            _: usize,
            _: &mut [u64],
        ) -> Result<usize, HostError> {
            Err(HostError::Unsupported)
        }

        fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
            buf.fill(0x5A);
            Ok(())
        }

        fn monotonic_nanos(&self) -> u64 {
            self.start.elapsed().as_nanos() as u64
        }

        fn boottime_nanos(&self) -> u64 {
            self.monotonic_nanos()
        }

        fn realtime_nanos(&self) -> u64 {
            self.monotonic_nanos()
        }

        fn write_console(&self, _: &[u8]) {}
    }

    fn map(len: usize) -> Result<usize, HostError> {
        // SAFETY: fresh private anonymous mapping; `madvise` on that range only.
        unsafe {
            let p = libc::mmap(
                core::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            );
            if p == libc::MAP_FAILED {
                return Err(HostError::OutOfMemory);
            }
            libc::madvise(p, len, libc::MADV_NOHUGEPAGE);
            Ok(p as usize)
        }
    }

    fn unmap(base: usize, len: usize) {
        // SAFETY: `base..base+len` was mapped by `map`.
        unsafe {
            libc::munmap(base as *mut libc::c_void, len);
        }
    }

    fn host() -> &'static MmapHost {
        static HOST: OnceLock<&'static MmapHost> = OnceLock::new();
        HOST.get_or_init(|| {
            let h: &'static MmapHost = Box::leak(Box::new(MmapHost {
                next_id: AtomicU64::new(1),
                regions: Mutex::new(HashMap::new()),
                allocs: AtomicUsize::new(0),
                zero_filled: AtomicBool::new(false),
                start: Instant::now(),
            }));
            let _ = init_host(h);
            h
        })
    }

    fn rss_anon_kib() -> i64 {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("RssAnon:"))
                    .and_then(|l| l.split_whitespace().nth(1))
                    .and_then(|v| v.parse().ok())
            })
            .unwrap_or(-1)
    }

    define_atomic_row! {
        struct Cold {
            parent: AtomicHandle<Dentry>,
            name: AtomicHandle<FrozenStr>,
            inode: AtomicHandle<Inode>,
        }
    }

    define_plain! {
        #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
        struct Meta {
            ino: u64,
            mode: u32,
            nlink: u32,
            size: u64,
            uid: u32,
            gid: u32,
            atime: u64,
            mtime: u64,
            ctime: u64,
        }
    }

    define_plain! {
        #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
        struct Name {
            hash: u64,
            len: u32,
            _pad: u32,
            bytes: [u8; 32],
        }
    }

    /// The column shape of `rvisor-kernel-fs::Filesystem::new` (dentry, inode and
    /// string tables plus the child hash), with one live row per table.
    struct FsLike {
        _tables: (Table<Dentry>, Table<Inode>, Table<FrozenStr>),
        _hash: ChainedHashTable<Dentry>,
        _set: TableSet,
    }

    fn fs_like(cfg: TableConfig, buckets: usize, shards: usize) -> FsLike {
        let q = rvisor_kernel_table::QuiescenceDomain::new();
        let thread = q.register();
        let set = TableSet::new(std::sync::Arc::clone(&q));

        let dentries = set.create_table::<Dentry>(cfg);
        let _ = dentries.add_atomic_column::<Cold>().unwrap();
        let _ = dentries.add_atomic_column::<AtomicU32>().unwrap();
        let _ = dentries.add_atomic_column::<SeqLock>().unwrap();
        let lock = dentries
            .add_padded_lock_column(LockLevel::DentryRow)
            .unwrap();
        let _ = dentries
            .add_atomic_column::<AtomicHandle<Dentry>>()
            .unwrap();
        let _ = dentries.add_guarded_column::<Meta>(lock.domain()).unwrap();
        let _ = dentries.add_atomic_column::<AtomicU64>().unwrap();
        let _ = dentries.add_atomic_column::<AtomicU64>().unwrap();
        let hash = ChainedHashTable::<Dentry>::new(buckets, shards, LockLevel::MountTable).unwrap();

        let inodes = set.create_table::<Inode>(cfg);
        let _ = inodes.add_atomic_column::<AtomicU32>().unwrap();
        let ilock = inodes.add_lock_column(LockLevel::FileContent).unwrap();
        let _ = inodes.add_guarded_column::<Meta>(ilock.domain()).unwrap();
        for _ in 0..5 {
            let _ = inodes.add_atomic_column::<AtomicU32>().unwrap();
        }
        let _ = inodes.add_atomic_column::<AtomicU64>().unwrap();

        let strings = set.create_table::<FrozenStr>(cfg);
        let _ = strings.add_frozen_column::<Name>().unwrap();
        let _ = strings.add_atomic_column::<AtomicU32>().unwrap();

        black_box(dentries.alloc(&thread).unwrap());
        black_box(inodes.alloc(&thread).unwrap());
        black_box(strings.alloc(&thread).unwrap());
        drop(thread);
        FsLike {
            _tables: (dentries, inodes, strings),
            _hash: hash,
            _set: set,
        }
    }

    fn median(v: &mut [f64]) -> f64 {
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    }

    fn table_sets() {
        println!(
            "## Part 1: fs-like table set ({SETS} sets kept alive per round, {ROUNDS} rounds)"
        );
        println!(
            "| config | chunk init | us/set (median, min..max) | host regions/set | RssAnon KiB/set (median) |"
        );
        println!("|---|---|---|---|---|");
        let configs: [(&str, TableConfig, usize, usize); 2] = [
            (
                "small (256 slots, 16 shards), hash 4096/64",
                TableConfig::small(),
                4096,
                64,
            ),
            (
                "default (1024 slots, 64 shards), hash 4096/64",
                TableConfig::default(),
                4096,
                64,
            ),
        ];
        for ((name, cfg, buckets, shards), zero_filled) in
            configs.iter().flat_map(|c| [(*c, false), (*c, true)])
        {
            host().zero_filled.store(zero_filled, Ordering::Relaxed);
            let init = if zero_filled {
                "lazy (host zero-filled)"
            } else {
                "eager (write every slot)"
            };
            let _warm = fs_like(cfg, buckets, shards);
            let mut us = Vec::new();
            let mut kib = Vec::new();
            let mut regions = 0;
            for _ in 0..ROUNDS {
                let a0 = host().allocs.load(Ordering::Relaxed);
                let r0 = rss_anon_kib();
                let t = Instant::now();
                let keep: Vec<FsLike> = (0..SETS).map(|_| fs_like(cfg, buckets, shards)).collect();
                us.push(t.elapsed().as_secs_f64() * 1e6 / SETS as f64);
                kib.push((rss_anon_kib() - r0) as f64 / SETS as f64);
                regions = (host().allocs.load(Ordering::Relaxed) - a0) / SETS;
                drop(keep);
            }
            let (lo, hi) = (
                us.iter().copied().fold(f64::MAX, f64::min),
                us.iter().copied().fold(0.0, f64::max),
            );
            println!(
                "| {name} | {init} | {:.1} ({lo:.1}..{hi:.1}) | {regions} | {:.1} |",
                median(&mut us),
                median(&mut kib)
            );
        }
    }

    fn region_costs() {
        const N: usize = 2000;
        println!();
        println!("## Part 2: one host region, {N} regions per row");
        println!("| region | ns/region: map only | + touch first page | + touch every page |");
        println!("|---|---|---|---|");
        for pages in [1usize, 4, 16] {
            let len = pages * PAGE;
            let mut row = Vec::new();
            for touch in [0usize, 1, pages] {
                let t = Instant::now();
                let mut maps = Vec::with_capacity(N);
                for _ in 0..N {
                    let base = map(len).unwrap();
                    for p in 0..touch {
                        // SAFETY: inside the region just mapped.
                        unsafe { core::ptr::write_volatile((base + p * PAGE) as *mut u8, 1) };
                    }
                    maps.push(base);
                }
                row.push(t.elapsed().as_nanos() as f64 / N as f64);
                for base in maps {
                    unmap(base, len);
                }
            }
            println!(
                "| {} KiB | {:.0} | {:.0} | {:.0} |",
                len / 1024,
                row[0],
                row[1],
                row[2]
            );
        }
    }

    pub fn main() {
        let _ = host();
        table_sets();
        region_costs();
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    linux::main();
    #[cfg(not(target_os = "linux"))]
    println!("table_setup: Linux-only (mmap host)");
}
