//! Spike 1 Benchmark Suite for `rvisor-kernel-table` (Package R1).
//!
//! Compares the columnar table object model against an `Arc<RwLock<..>>`
//! baseline across 1, 8, 16, and 32 threads:
//! 1. Path walk per component (same directory & disjoint directories):
//!    - `Arc<RwLock<..>>` baseline
//!    - Table + per-directory `AtomicCellMap` (Candidate A)
//!    - Table + per-filesystem `ChainedHashTable` keyed by `(parent, name)` (Candidate B)
//! 2. Create and unlink in disjoint directories, plus concurrent updates on
//!    neighbouring rows (dense vs cache-line-padded vs `Arc<RwLock<..>>`).
//! 3. FD lookup + pin (disjoint FDs & shared FD) vs `Arc<RwLock<..>>`.
//! 4. Fork of a process tree (`N` tasks, `M` mappings) vs `Arc<RwLock<..>>`.
//! 5. Dense vs cache-line-padded hot columns (throughput + Linux `MAP_PRIVATE`
//!    private pages dirtied on a read-mostly clone workload).
//! 6. Linux table backing comparison: `MAP_PRIVATE` file mapping +
//!    `/proc/self/pagemap` dirty-page query & copy-for-upgrade + `MADV_DONTNEED`
//!    base-byte verification vs table-layer chunk CoW into `memfd`.
//! 7. Memory footprint: bytes per dentry, bytes per task, and header bytes left
//!    after a 100k create-and-delete burst.

use core::alloc::Layout;
use core::hint::black_box;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Barrier, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::Instant;

use rvisor_kernel_core::kind::{AddressSpace, Dentry, FileDescription, FrozenStr, Inode, Task};
use rvisor_kernel_core::{Host, HostError, HostRegion, LockLevel, RegionId, init_host};
use rvisor_kernel_table::{
    AtomicCellMap, AtomicCellSlab, AtomicColumn, AtomicHandle, CachePadded, ChainedHashTable,
    ChunkDirEntry, FrozenColumn, GuardedColumn, Handle, Header, LockColumn, OwnershipWord, Plain,
    QuiescenceDomain, RowLock, SeqLock, SparseRadixArray, Table, TableConfig, define_atomic_row,
    define_plain, set_thread_lock_order_checking,
};

const THREAD_COUNTS: &[usize] = &[1, 8, 16, 32];
const TRIALS: usize = 3;

// ===========================================================================
// Rule-H1 Benchmark Host
// ===========================================================================

struct BenchHost {
    next_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, (*mut u8, Layout)>>,
    live_bytes: AtomicUsize,
    start: Instant,
}

// SAFETY: Regions allocated via `std::alloc::alloc_zeroed` are exclusively
// owned by `BenchHost` until `release_region`.
unsafe impl Send for BenchHost {}
unsafe impl Sync for BenchHost {}

impl Host for BenchHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        let aligned = len.max(4096).div_ceil(4096) * 4096;
        let layout =
            Layout::from_size_align(aligned, 4096).map_err(|_| HostError::InvalidArgument)?;
        // SAFETY: Valid non-zero page-aligned layout.
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        if ptr.is_null() {
            return Err(HostError::OutOfMemory);
        }
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, (ptr, layout));
        self.live_bytes.fetch_add(aligned, Ordering::Relaxed);
        Ok(HostRegion {
            id,
            base: ptr as usize,
            len: aligned,
        })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(&self, _: u64, _: u64, _: usize) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        let (ptr, layout) = self
            .regions
            .lock()
            .unwrap()
            .remove(&region)
            .ok_or(HostError::NotFound)?;
        self.live_bytes.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: Matching allocation from `alloc_region`.
        unsafe {
            std::alloc::dealloc(ptr, layout);
        }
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

fn bench_host() -> &'static BenchHost {
    static HOST: OnceLock<&'static BenchHost> = OnceLock::new();
    HOST.get_or_init(|| {
        let h: &'static BenchHost = Box::leak(Box::new(BenchHost {
            next_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
            live_bytes: AtomicUsize::new(0),
            start: Instant::now(),
        }));
        let _ = init_host(h);
        h
    })
}

// ===========================================================================
// Common helpers & row types
// ===========================================================================

#[inline]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

#[inline]
fn hash_parent_name(parent: Handle<Dentry>, name_hash: u64) -> u64 {
    let mut x = parent.to_u64() ^ name_hash.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x
}

fn median_f64(vals: &mut [f64]) -> f64 {
    vals.sort_by(|a, b| a.total_cmp(b));
    vals[vals.len() / 2]
}

define_atomic_row! {
    #[derive(Debug)]
    struct DentryCold {
        parent: AtomicHandle<Dentry>,
        name: AtomicHandle<FrozenStr>,
        inode: AtomicHandle<Inode>,
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct InlineName {
        hash: u64,
        len: u32,
        _pad: u32,
        bytes: [u8; 32],
    }
}

impl InlineName {
    fn from_str_bytes(s: &[u8]) -> Self {
        let mut out = Self::zeroed();
        let n = s.len().min(32);
        out.len = n as u32;
        out.bytes[..n].copy_from_slice(&s[..n]);
        out.hash = fnv1a_64(&s[..n]);
        out
    }

    #[inline]
    fn eq_bytes(&self, s: &[u8], hash: u64) -> bool {
        self.hash == hash && (self.len as usize) == s.len() && &self.bytes[..s.len()] == s
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct DentryMeta {
        ino: u64,
        mode: u32,
        flags: u32,
        size: u64,
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct TaskRowMeta {
        pid: u32,
        tgid: u32,
        uid: u32,
        gid: u32,
        mm: Handle<AddressSpace>,
        parent: Handle<Task>,
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct RestartRecord {
        pinned_a: Handle<FileDescription>,
        pinned_b: Handle<FileDescription>,
        bytes_done: u64,
        deadline_ns: u64,
        syscall_nr: u64,
        phase: u32,
        clock_id: u32,
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct MappingRow {
        start: u64,
        end: u64,
        offset: u64,
        prot: u32,
        flags: u32,
    }
}

// Pin word protocol: bits 0..29 = pin count, bit 31 = DEAD flag.
const PIN_DEAD_BIT: u32 = 1 << 31;

#[inline]
fn try_pin_dentry(word: &AtomicU32) -> bool {
    let mut cur = word.load(Ordering::Relaxed);
    loop {
        if (cur & PIN_DEAD_BIT) != 0 {
            return false;
        }
        match word.compare_exchange_weak(cur, cur + 1, Ordering::Acquire, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(actual) => cur = actual,
        }
    }
}

#[inline]
fn unpin_dentry(word: &AtomicU32) {
    word.fetch_sub(1, Ordering::Release);
}

// ===========================================================================
// Benchmark 1: Path Walk per Component (1, 8, 16, 32 threads)
// ===========================================================================

struct ArcDentry {
    #[allow(dead_code)]
    name: String,
    #[allow(dead_code)]
    ino: u64,
    children: RwLock<HashMap<String, Arc<ArcDentry>>>,
}

impl ArcDentry {
    fn new(name: &str, ino: u64) -> Arc<Self> {
        Arc::new(Self {
            name: name.to_owned(),
            ino,
            children: RwLock::new(HashMap::new()),
        })
    }
}

struct TableWalkEnv {
    domain: Arc<QuiescenceDomain>,
    table: Table<Dentry>,
    cold: AtomicColumn<Dentry, DentryCold>,
    seq: AtomicColumn<Dentry, SeqLock>,
    pin_padded: AtomicColumn<Dentry, CachePadded<AtomicU32>>,
    names: FrozenColumn<Dentry, InlineName>,
    next_col: AtomicColumn<Dentry, AtomicHandle<Dentry>>,
    rename_seq: SeqLock,
    mount_seq: SeqLock,
    /// Candidate A: per-directory `AtomicCellMap`, indexed by `dentry.index`.
    dir_maps: Vec<Option<AtomicCellMap<Dentry>>>,
    /// Candidate B: per-filesystem `ChainedHashTable`.
    fs_map: ChainedHashTable<Dentry>,
    root_shared: Handle<Dentry>,
    disjoint_roots: Vec<Handle<Dentry>>,
}

fn build_walk_envs(
    depth: usize,
    max_threads: usize,
) -> (Arc<ArcDentry>, Vec<Arc<ArcDentry>>, Arc<TableWalkEnv>) {
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let table: Table<Dentry> = Table::new(
        Arc::clone(&domain),
        TableConfig {
            chunk_shift: 10,
            initial_generation: 0,
            magazine_shards: 64,
            release_empty_chunks: false,
        },
    );
    let cold = table.add_atomic_column::<DentryCold>().unwrap();
    let seq = table.add_atomic_column::<SeqLock>().unwrap();
    let pin_padded = table.add_atomic_column::<CachePadded<AtomicU32>>().unwrap();
    let names = table.add_frozen_column::<InlineName>().unwrap();
    let next_col = table.add_atomic_column::<AtomicHandle<Dentry>>().unwrap();
    let slab = AtomicCellSlab::new(Arc::clone(&domain));
    let fs_map = ChainedHashTable::<Dentry>::new(16384, 64, LockLevel::MountTable).unwrap();
    let mut dir_maps: Vec<Option<AtomicCellMap<Dentry>>> = Vec::new();

    let mut alloc_dentry = |parent: Handle<Dentry>, name: &str, is_dir: bool| -> Handle<Dentry> {
        let iname = InlineName::from_str_bytes(name.as_bytes());
        let mut draft = table.alloc_draft(&thread).unwrap();
        names.init(&mut draft, iname);
        cold.init(&draft, |c| {
            c.parent.store(parent, Ordering::Relaxed);
            c.inode
                .store(Handle::from_raw_parts(draft.index(), 1), Ordering::Relaxed);
        });
        let h = draft.publish();
        let idx = h.index as usize;
        if idx >= dir_maps.len() {
            dir_maps.resize_with(idx + 1, || None);
        }
        if is_dir {
            dir_maps[idx] = Some(AtomicCellMap::new(Arc::clone(&slab), 64).unwrap());
        }
        if parent.is_valid() {
            let p_idx = parent.index as usize;
            dir_maps[p_idx]
                .as_ref()
                .unwrap()
                .insert(iname.hash, h, |cand| cand == h)
                .unwrap();
            let fs_hash = hash_parent_name(parent, iname.hash);
            fs_map.insert(&table, &next_col, fs_hash, h);
        }
        h
    };

    // Build shared tree: depth directories, last dir has 32 files (file_0..file_31)
    // plus 16 decoy siblings at each intermediate level.
    let arc_shared_root = ArcDentry::new("/", 1);
    let tbl_shared_root = alloc_dentry(Handle::INVALID, "/", true);

    let mut cur_arc = Arc::clone(&arc_shared_root);
    let mut cur_tbl = tbl_shared_root;
    let mut ino_ctr = 2u64;
    for lvl in 0..depth - 1 {
        let dir_name = format!("dir_{lvl}");
        let next_arc = ArcDentry::new(&dir_name, ino_ctr);
        ino_ctr += 1;
        cur_arc
            .children
            .write()
            .unwrap()
            .insert(dir_name.clone(), Arc::clone(&next_arc));
        let next_tbl = alloc_dentry(cur_tbl, &dir_name, true);
        // Add 15 sibling decoys so hash tables have realistic occupancy.
        for s in 0..15 {
            let decoy = format!("sib_{lvl}_{s}");
            cur_arc
                .children
                .write()
                .unwrap()
                .insert(decoy.clone(), ArcDentry::new(&decoy, ino_ctr));
            ino_ctr += 1;
            let _ = alloc_dentry(cur_tbl, &decoy, false);
        }
        cur_arc = next_arc;
        cur_tbl = next_tbl;
    }
    for tid in 0..max_threads {
        let fname = format!("file_{tid}");
        cur_arc
            .children
            .write()
            .unwrap()
            .insert(fname.clone(), ArcDentry::new(&fname, ino_ctr));
        ino_ctr += 1;
        let _ = alloc_dentry(cur_tbl, &fname, false);
    }

    // Build `max_threads` disjoint subtrees (one per thread).
    let mut arc_disjoint_roots = Vec::with_capacity(max_threads);
    let mut tbl_disjoint_roots = Vec::with_capacity(max_threads);
    for tid in 0..max_threads {
        let r_arc = ArcDentry::new(&format!("root_{tid}"), ino_ctr);
        ino_ctr += 1;
        let r_tbl = alloc_dentry(Handle::INVALID, &format!("root_{tid}"), true);
        let mut ca = Arc::clone(&r_arc);
        let mut ct = r_tbl;
        for lvl in 0..depth - 1 {
            let dir_name = format!("dir_{lvl}");
            let na = ArcDentry::new(&dir_name, ino_ctr);
            ino_ctr += 1;
            ca.children
                .write()
                .unwrap()
                .insert(dir_name.clone(), Arc::clone(&na));
            let nt = alloc_dentry(ct, &dir_name, true);
            for s in 0..7 {
                let decoy = format!("sib_{lvl}_{s}");
                ca.children
                    .write()
                    .unwrap()
                    .insert(decoy.clone(), ArcDentry::new(&decoy, ino_ctr));
                ino_ctr += 1;
                let _ = alloc_dentry(ct, &decoy, false);
            }
            ca = na;
            ct = nt;
        }
        let fname = format!("file_{tid}");
        ca.children
            .write()
            .unwrap()
            .insert(fname.clone(), ArcDentry::new(&fname, ino_ctr));
        ino_ctr += 1;
        let _ = alloc_dentry(ct, &fname, false);
        arc_disjoint_roots.push(r_arc);
        tbl_disjoint_roots.push(r_tbl);
    }

    drop(thread);
    let env = Arc::new(TableWalkEnv {
        domain,
        table,
        cold,
        seq,
        pin_padded,
        names,
        next_col,
        rename_seq: SeqLock::new(),
        mount_seq: SeqLock::new(),
        dir_maps,
        fs_map,
        root_shared: tbl_shared_root,
        disjoint_roots: tbl_disjoint_roots,
    });
    (arc_shared_root, arc_disjoint_roots, env)
}

fn bench_path_walk() {
    println!("\n========================================================================");
    println!("BENCH 1: Path Walk per Component (depth = 6 components/walk)");
    println!("========================================================================");

    let depth = 6usize;
    let max_threads = *THREAD_COUNTS.last().unwrap();
    let (arc_shared, arc_disjoint, env) = build_walk_envs(depth, max_threads);

    let comp_names: Vec<Vec<(String, u64)>> = (0..max_threads)
        .map(|tid| {
            let mut v = Vec::with_capacity(depth);
            for lvl in 0..depth - 1 {
                let s = format!("dir_{lvl}");
                let h = fnv1a_64(s.as_bytes());
                v.push((s, h));
            }
            let f = format!("file_{tid}");
            let fh = fnv1a_64(f.as_bytes());
            v.push((f, fh));
            v
        })
        .collect();
    let comp_names = Arc::new(comp_names);

    let walks_per_thread = 120_000usize;

    for (mode_label, disjoint, same_leaf) in [
        ("Same dir (distinct leaves)", false, false),
        ("Same dir (same hot leaf)", false, true),
        ("Disjoint directories", true, false),
    ] {
        println!("\n--- {mode_label} ---");
        println!(
            "{:<8} | {:>14} {:>10} | {:>14} {:>10} | {:>14} {:>10} | {:>8} {:>8}",
            "Threads",
            "ArcRw (ns/c)",
            "M comp/s",
            "DirMap (ns/c)",
            "M comp/s",
            "FsHash (ns/c)",
            "M comp/s",
            "Dir/Arc",
            "Fs/Arc"
        );

        for &n_threads in THREAD_COUNTS {
            let total_comps = (n_threads * walks_per_thread * depth) as f64;

            // 1. Arc<RwLock<DentryNode>> baseline
            let mut arc_ns = [0.0f64; TRIALS];
            for trial in &mut arc_ns {
                let bar = Arc::new(Barrier::new(n_threads));
                let mut joins = Vec::with_capacity(n_threads);
                for (tid, disjoint_root) in arc_disjoint.iter().enumerate().take(n_threads) {
                    let root = if disjoint {
                        Arc::clone(disjoint_root)
                    } else {
                        Arc::clone(&arc_shared)
                    };
                    let path_idx = if same_leaf { 0 } else { tid };
                    let comps = Arc::clone(&comp_names);
                    let b = Arc::clone(&bar);
                    joins.push(thread::spawn(move || {
                        let p = &comps[path_idx];
                        b.wait();
                        let t0 = Instant::now();
                        let mut acc = 0u64;
                        for _ in 0..walks_per_thread {
                            let mut cur = Arc::clone(&root);
                            for (name, _) in p {
                                let next = {
                                    let g = cur.children.read().unwrap();
                                    Arc::clone(g.get(name.as_str()).unwrap())
                                };
                                cur = next;
                            }
                            acc = acc.wrapping_add(cur.ino);
                        }
                        black_box(acc);
                        t0.elapsed().as_nanos() as f64
                    }));
                }
                let wall = joins
                    .into_iter()
                    .map(|j| j.join().unwrap())
                    .fold(0.0f64, f64::max);
                *trial = wall / total_comps;
            }
            let arc_med = median_f64(&mut arc_ns);

            // 2. Table + Per-Directory AtomicCellMap (Candidate A)
            let mut dir_ns = [0.0f64; TRIALS];
            for trial in &mut dir_ns {
                let bar = Arc::new(Barrier::new(n_threads));
                let mut joins = Vec::with_capacity(n_threads);
                for tid in 0..n_threads {
                    let e = Arc::clone(&env);
                    let path_idx = if same_leaf { 0 } else { tid };
                    let comps = Arc::clone(&comp_names);
                    let b = Arc::clone(&bar);
                    joins.push(thread::spawn(move || {
                        let mut rt = e.domain.register();
                        let root_h = if disjoint {
                            e.disjoint_roots[tid]
                        } else {
                            e.root_shared
                        };
                        let p = &comps[path_idx];
                        b.wait();
                        let t0 = Instant::now();
                        let mut acc = 0u64;
                        for iter in 0..walks_per_thread {
                            {
                                let pin = rt.pin();
                                let ren_s = e.rename_seq.read_begin();
                                let mnt_s = e.mount_seq.read_begin();
                                let mut cur = root_h;
                                let mut cur_slot = e.table.resolve(&pin, cur).unwrap();
                                let mut cur_seq = e.seq.get_slot(cur_slot).read_begin();
                                for (name, hash) in p {
                                    let dir_map = e.dir_maps[cur.index as usize].as_ref().unwrap();
                                    let child = dir_map
                                        .lookup(&pin, *hash, |cand| {
                                            e.table.resolve(&pin, cand).is_some_and(|cs| {
                                                e.names
                                                    .get_slot(cs)
                                                    .eq_bytes(name.as_bytes(), *hash)
                                            })
                                        })
                                        .unwrap();
                                    let child_slot = e.table.resolve(&pin, child).unwrap();
                                    let child_seq = e.seq.get_slot(child_slot).read_begin();
                                    debug_assert!(e.seq.get_slot(cur_slot).read_validate(cur_seq));
                                    cur = child;
                                    cur_slot = child_slot;
                                    cur_seq = child_seq;
                                }
                                debug_assert!(e.rename_seq.read_validate(ren_s));
                                debug_assert!(e.mount_seq.read_validate(mnt_s));
                                let pin_word = &e.pin_padded.get_slot(cur_slot).value;
                                debug_assert!(try_pin_dentry(pin_word));
                                acc = acc.wrapping_add(
                                    e.cold
                                        .get_slot(cur_slot)
                                        .inode
                                        .load(Ordering::Relaxed)
                                        .to_u64(),
                                );
                                unpin_dentry(pin_word);
                            }
                            if (iter & 1023) == 1023 {
                                rt.quiesce();
                            }
                        }
                        black_box(acc);
                        t0.elapsed().as_nanos() as f64
                    }));
                }
                let wall = joins
                    .into_iter()
                    .map(|j| j.join().unwrap())
                    .fold(0.0f64, f64::max);
                *trial = wall / total_comps;
            }
            let dir_med = median_f64(&mut dir_ns);

            // 3. Table + Per-FS ChainedHashTable (Candidate B)
            let mut fs_ns = [0.0f64; TRIALS];
            for trial in &mut fs_ns {
                let bar = Arc::new(Barrier::new(n_threads));
                let mut joins = Vec::with_capacity(n_threads);
                for tid in 0..n_threads {
                    let e = Arc::clone(&env);
                    let path_idx = if same_leaf { 0 } else { tid };
                    let comps = Arc::clone(&comp_names);
                    let b = Arc::clone(&bar);
                    joins.push(thread::spawn(move || {
                        let mut rt = e.domain.register();
                        let root_h = if disjoint {
                            e.disjoint_roots[tid]
                        } else {
                            e.root_shared
                        };
                        let p = &comps[path_idx];
                        b.wait();
                        let t0 = Instant::now();
                        let mut acc = 0u64;
                        for iter in 0..walks_per_thread {
                            {
                                let pin = rt.pin();
                                let ren_s = e.rename_seq.read_begin();
                                let mnt_s = e.mount_seq.read_begin();
                                let mut cur = root_h;
                                let mut cur_slot = e.table.resolve(&pin, cur).unwrap();
                                let mut cur_seq = e.seq.get_slot(cur_slot).read_begin();
                                for (name, hash) in p {
                                    let fsh = hash_parent_name(cur, *hash);
                                    let child = e
                                        .fs_map
                                        .lookup(&pin, &e.table, &e.next_col, fsh, |cs| {
                                            e.cold.get_slot(cs).parent.load(Ordering::Relaxed)
                                                == cur
                                                && e.names
                                                    .get_slot(cs)
                                                    .eq_bytes(name.as_bytes(), *hash)
                                        })
                                        .unwrap();
                                    let child_slot = e.table.resolve(&pin, child).unwrap();
                                    let child_seq = e.seq.get_slot(child_slot).read_begin();
                                    debug_assert!(e.seq.get_slot(cur_slot).read_validate(cur_seq));
                                    cur = child;
                                    cur_slot = child_slot;
                                    cur_seq = child_seq;
                                }
                                debug_assert!(e.rename_seq.read_validate(ren_s));
                                debug_assert!(e.mount_seq.read_validate(mnt_s));
                                let pin_word = &e.pin_padded.get_slot(cur_slot).value;
                                debug_assert!(try_pin_dentry(pin_word));
                                acc = acc.wrapping_add(
                                    e.cold
                                        .get_slot(cur_slot)
                                        .inode
                                        .load(Ordering::Relaxed)
                                        .to_u64(),
                                );
                                unpin_dentry(pin_word);
                            }
                            if (iter & 1023) == 1023 {
                                rt.quiesce();
                            }
                        }
                        black_box(acc);
                        t0.elapsed().as_nanos() as f64
                    }));
                }
                let wall = joins
                    .into_iter()
                    .map(|j| j.join().unwrap())
                    .fold(0.0f64, f64::max);
                *trial = wall / total_comps;
            }
            let fs_med = median_f64(&mut fs_ns);

            println!(
                "{:<8} | {:>14.2} {:>10.2} | {:>14.2} {:>10.2} | {:>14.2} {:>10.2} | {:>7.2}x {:>7.2}x",
                n_threads,
                arc_med,
                1000.0 / arc_med,
                dir_med,
                1000.0 / dir_med,
                fs_med,
                1000.0 / fs_med,
                arc_med / dir_med,
                arc_med / fs_med,
            );
        }
    }
}

// ===========================================================================
// Benchmark 2: Create/Unlink in Disjoint Directories & Neighbouring Rows
// ===========================================================================

fn bench_create_unlink_and_neighbours() {
    println!("\n========================================================================");
    println!("BENCH 2A: Create + Unlink in Disjoint Directories");
    println!("========================================================================");
    println!(
        "{:<8} | {:>14} {:>10} | {:>14} {:>10} | {:>14} {:>10}",
        "Threads",
        "ArcRw (ns/op)",
        "M ops/s",
        "DirMap (ns/op)",
        "M ops/s",
        "FsHash (ns/op)",
        "M ops/s"
    );

    let pairs_per_thread = 25_000usize;
    let file_names: Arc<Vec<(String, u64)>> = Arc::new(
        (0..64)
            .map(|i| {
                let s = format!("tmpfile_{i:02}");
                let h = fnv1a_64(s.as_bytes());
                (s, h)
            })
            .collect(),
    );

    for &n_threads in THREAD_COUNTS {
        let total_ops = (n_threads * pairs_per_thread) as f64;

        // 1. Arc<RwLock<DentryNode>> baseline
        let mut arc_ns = [0.0f64; TRIALS];
        for trial in &mut arc_ns {
            let dirs: Vec<Arc<ArcDentry>> = (0..n_threads)
                .map(|t| ArcDentry::new(&format!("d_{t}"), t as u64))
                .collect();
            let bar = Arc::new(Barrier::new(n_threads));
            let mut joins = Vec::with_capacity(n_threads);
            for (tid, dir) in dirs.into_iter().enumerate() {
                let names = Arc::clone(&file_names);
                let b = Arc::clone(&bar);
                joins.push(thread::spawn(move || {
                    // Warmup (symmetric across all candidates)
                    for i in 0..512 {
                        let (ref nm, _) = names[i & 63];
                        let child = ArcDentry::new(nm, i as u64);
                        dir.children.write().unwrap().insert(nm.clone(), child);
                        black_box(dir.children.write().unwrap().remove(nm.as_str()));
                    }
                    b.wait();
                    let t0 = Instant::now();
                    for i in 0..pairs_per_thread {
                        let (ref nm, _) = names[i & 63];
                        let child = ArcDentry::new(nm, ((tid as u64) << 32) | i as u64);
                        {
                            let mut g = dir.children.write().unwrap();
                            g.insert(nm.clone(), child);
                        }
                        {
                            let mut g = dir.children.write().unwrap();
                            black_box(g.remove(nm.as_str()));
                        }
                    }
                    t0.elapsed().as_nanos() as f64
                }));
            }
            let wall = joins
                .into_iter()
                .map(|j| j.join().unwrap())
                .fold(0.0f64, f64::max);
            *trial = wall / total_ops;
        }
        let arc_med = median_f64(&mut arc_ns);

        // 2. Table + Per-Dir AtomicCellMap
        let mut dir_ns = [0.0f64; TRIALS];
        for trial in &mut dir_ns {
            let domain = QuiescenceDomain::new();
            let setup_t = domain.register();
            let table = Arc::new(Table::<Dentry>::new(
                Arc::clone(&domain),
                TableConfig {
                    chunk_shift: 10,
                    initial_generation: 0,
                    magazine_shards: 64,
                    release_empty_chunks: false,
                },
            ));
            let lock_col = Arc::new(table.add_padded_lock_column(LockLevel::DentryRow).unwrap());
            let cold_col = Arc::new(table.add_atomic_column::<DentryCold>().unwrap());
            let name_col = Arc::new(table.add_frozen_column::<InlineName>().unwrap());
            let slab = AtomicCellSlab::new(Arc::clone(&domain));
            let mut dir_handles = Vec::with_capacity(n_threads);
            let mut dir_maps = Vec::with_capacity(n_threads);
            for _ in 0..n_threads {
                dir_handles.push(table.alloc(&setup_t).unwrap());
                dir_maps.push(Arc::new(
                    AtomicCellMap::<Dentry>::new(Arc::clone(&slab), 128).unwrap(),
                ));
            }
            drop(setup_t);

            let bar = Arc::new(Barrier::new(n_threads));
            let mut joins = Vec::with_capacity(n_threads);
            for tid in 0..n_threads {
                let dom = Arc::clone(&domain);
                let t = Arc::clone(&table);
                let l = Arc::clone(&lock_col);
                let c = Arc::clone(&cold_col);
                let nc = Arc::clone(&name_col);
                let dm = Arc::clone(&dir_maps[tid]);
                let dir_h = dir_handles[tid];
                let names = Arc::clone(&file_names);
                let b = Arc::clone(&bar);
                joins.push(thread::spawn(move || {
                    let mut rt = dom.register();
                    // Warmup magazines & chunks
                    for i in 0..512 {
                        let (ref nm, kh) = names[i & 63];
                        let iname = InlineName::from_str_bytes(nm.as_bytes());
                        let mut draft = t.alloc_draft(&rt).unwrap();
                        nc.init(&mut draft, iname);
                        c.init(&draft, |row| row.parent.store(dir_h, Ordering::Relaxed));
                        let child_h = draft.publish();
                        {
                            let _wg = l.write(&t, dir_h).unwrap();
                            dm.insert(kh, child_h, |cand| cand == child_h).unwrap();
                        }
                        {
                            let _wg = l.write(&t, dir_h).unwrap();
                            black_box(dm.remove(kh, |cand| cand == child_h));
                        }
                        t.free(&rt, child_h);
                        if (i & 15) == 15 {
                            rt.quiesce();
                        }
                    }
                    rt.quiesce();
                    b.wait();
                    let t0 = Instant::now();
                    for i in 0..pairs_per_thread {
                        let (ref nm, kh) = names[i & 63];
                        let iname = InlineName::from_str_bytes(nm.as_bytes());
                        let mut draft = t.alloc_draft(&rt).unwrap();
                        nc.init(&mut draft, iname);
                        c.init(&draft, |row| {
                            row.parent.store(dir_h, Ordering::Relaxed);
                        });
                        let child_h = draft.publish();
                        {
                            let _wg = l.write(&t, dir_h).unwrap();
                            dm.insert(kh, child_h, |cand| cand == child_h).unwrap();
                        }
                        {
                            let _wg = l.write(&t, dir_h).unwrap();
                            black_box(dm.remove(kh, |cand| cand == child_h));
                        }
                        t.free(&rt, child_h);
                        if (i & 15) == 15 {
                            rt.quiesce();
                        }
                    }
                    rt.quiesce();
                    t0.elapsed().as_nanos() as f64
                }));
            }
            let wall = joins
                .into_iter()
                .map(|j| j.join().unwrap())
                .fold(0.0f64, f64::max);
            *trial = wall / total_ops;
        }
        let dir_med = median_f64(&mut dir_ns);

        // 3. Table + Per-FS ChainedHashTable
        let mut fs_ns = [0.0f64; TRIALS];
        for trial in &mut fs_ns {
            let domain = QuiescenceDomain::new();
            let setup_t = domain.register();
            let table = Arc::new(Table::<Dentry>::new(
                Arc::clone(&domain),
                TableConfig {
                    chunk_shift: 10,
                    initial_generation: 0,
                    magazine_shards: 64,
                    release_empty_chunks: false,
                },
            ));
            let lock_col = Arc::new(table.add_padded_lock_column(LockLevel::DentryRow).unwrap());
            let cold_col = Arc::new(table.add_atomic_column::<DentryCold>().unwrap());
            let name_col = Arc::new(table.add_frozen_column::<InlineName>().unwrap());
            let next_col = Arc::new(table.add_atomic_column::<AtomicHandle<Dentry>>().unwrap());
            let fs_map = Arc::new(
                ChainedHashTable::<Dentry>::new(16384, 64, LockLevel::MountTable).unwrap(),
            );
            let mut dir_handles = Vec::with_capacity(n_threads);
            for _ in 0..n_threads {
                dir_handles.push(table.alloc(&setup_t).unwrap());
            }
            drop(setup_t);

            let bar = Arc::new(Barrier::new(n_threads));
            let mut joins = Vec::with_capacity(n_threads);
            for &dir_h in &dir_handles {
                let dom = Arc::clone(&domain);
                let t = Arc::clone(&table);
                let l = Arc::clone(&lock_col);
                let c = Arc::clone(&cold_col);
                let nc = Arc::clone(&name_col);
                let nx = Arc::clone(&next_col);
                let fm = Arc::clone(&fs_map);
                let names = Arc::clone(&file_names);
                let b = Arc::clone(&bar);
                joins.push(thread::spawn(move || {
                    let mut rt = dom.register();
                    // Warmup magazines & chunks
                    for i in 0..512 {
                        let (ref nm, kh) = names[i & 63];
                        let iname = InlineName::from_str_bytes(nm.as_bytes());
                        let fsh = hash_parent_name(dir_h, kh);
                        let mut draft = t.alloc_draft(&rt).unwrap();
                        nc.init(&mut draft, iname);
                        c.init(&draft, |row| row.parent.store(dir_h, Ordering::Relaxed));
                        let child_h = draft.publish();
                        {
                            let _wg = l.write(&t, dir_h).unwrap();
                            fm.insert(&t, &nx, fsh, child_h);
                        }
                        {
                            let _wg = l.write(&t, dir_h).unwrap();
                            black_box(fm.remove(&t, &nx, fsh, child_h));
                        }
                        t.free(&rt, child_h);
                        if (i & 15) == 15 {
                            rt.quiesce();
                        }
                    }
                    rt.quiesce();
                    b.wait();
                    let t0 = Instant::now();
                    for i in 0..pairs_per_thread {
                        let (ref nm, kh) = names[i & 63];
                        let iname = InlineName::from_str_bytes(nm.as_bytes());
                        let fsh = hash_parent_name(dir_h, kh);
                        let mut draft = t.alloc_draft(&rt).unwrap();
                        nc.init(&mut draft, iname);
                        c.init(&draft, |row| {
                            row.parent.store(dir_h, Ordering::Relaxed);
                        });
                        let child_h = draft.publish();
                        {
                            let _wg = l.write(&t, dir_h).unwrap();
                            fm.insert(&t, &nx, fsh, child_h);
                        }
                        {
                            let _wg = l.write(&t, dir_h).unwrap();
                            black_box(fm.remove(&t, &nx, fsh, child_h));
                        }
                        t.free(&rt, child_h);
                        if (i & 15) == 15 {
                            rt.quiesce();
                        }
                    }
                    rt.quiesce();
                    t0.elapsed().as_nanos() as f64
                }));
            }
            let wall = joins
                .into_iter()
                .map(|j| j.join().unwrap())
                .fold(0.0f64, f64::max);
            *trial = wall / total_ops;
        }
        let fs_med = median_f64(&mut fs_ns);

        println!(
            "{:<8} | {:>14.2} {:>10.2} | {:>14.2} {:>10.2} | {:>14.2} {:>10.2}",
            n_threads,
            arc_med,
            1000.0 / arc_med,
            dir_med,
            1000.0 / dir_med,
            fs_med,
            1000.0 / fs_med,
        );
    }

    println!("\n========================================================================");
    println!("BENCH 2B: Concurrent Neighbouring-Row Updates (rows 0..T-1)");
    println!("========================================================================");
    println!(
        "{:<8} | {:>14} | {:>14} | {:>14} | {:>14}",
        "Threads", "ArcRw (ns/op)", "TblDense (ns)", "TblPad (ns)", "TblPad-NoChk"
    );

    let iters = 200_000usize;
    for &n_threads in THREAD_COUNTS {
        let total_ops = (n_threads * iters) as f64;

        // 1. Arc<RwLock<DentryMeta>> baseline (separately heap-allocated rows)
        let mut arc_ns = [0.0f64; TRIALS];
        for trial in &mut arc_ns {
            let rows: Vec<Arc<RwLock<DentryMeta>>> = (0..n_threads)
                .map(|_| Arc::new(RwLock::new(DentryMeta::zeroed())))
                .collect();
            let bar = Arc::new(Barrier::new(n_threads));
            let mut joins = Vec::with_capacity(n_threads);
            for row in rows {
                let b = Arc::clone(&bar);
                joins.push(thread::spawn(move || {
                    b.wait();
                    let t0 = Instant::now();
                    for _ in 0..iters {
                        let mut g = row.write().unwrap();
                        g.size += 1;
                    }
                    t0.elapsed().as_nanos() as f64
                }));
            }
            let wall = joins
                .into_iter()
                .map(|j| j.join().unwrap())
                .fold(0.0f64, f64::max);
            *trial = wall / total_ops;
        }
        let arc_med = median_f64(&mut arc_ns);

        // 2. Table dense LockColumn (4B) + dense GuardedColumn (24B)
        let dense_med = run_neighbour_table(n_threads, iters, false, true);
        // 3. Table padded LockColumn (64B) + padded GuardedColumn (64B), lock-order check ON
        let pad_med = run_neighbour_table(n_threads, iters, true, true);
        // 4. Table padded LockColumn (64B) + padded GuardedColumn (64B), lock-order check OFF
        let pad_nochk = run_neighbour_table(n_threads, iters, true, false);

        println!(
            "{:<8} | {:>14.2} | {:>14.2} | {:>14.2} | {:>14.2}",
            n_threads, arc_med, dense_med, pad_med, pad_nochk
        );
    }
}

fn run_neighbour_table(n_threads: usize, iters: usize, padded: bool, check_order: bool) -> f64 {
    let total_ops = (n_threads * iters) as f64;
    let mut vals = [0.0f64; TRIALS];
    for trial in &mut vals {
        let domain = QuiescenceDomain::new();
        let setup_t = domain.register();
        let table = Arc::new(Table::<Dentry>::new(
            Arc::clone(&domain),
            TableConfig::default(),
        ));
        let lock_col: Arc<LockColumn<Dentry>> = Arc::new(if padded {
            table.add_padded_lock_column(LockLevel::DentryRow).unwrap()
        } else {
            table.add_lock_column(LockLevel::DentryRow).unwrap()
        });
        let handles: Vec<Handle<Dentry>> = (0..n_threads)
            .map(|_| table.alloc(&setup_t).unwrap())
            .collect();
        drop(setup_t);

        let bar = Arc::new(Barrier::new(n_threads));
        if padded {
            let meta_col: Arc<GuardedColumn<Dentry, CachePadded<DentryMeta>>> = Arc::new(
                table
                    .add_guarded_column::<CachePadded<DentryMeta>>(lock_col.domain())
                    .unwrap(),
            );
            let mut joins = Vec::with_capacity(n_threads);
            for h in handles {
                let t = Arc::clone(&table);
                let l = Arc::clone(&lock_col);
                let m = Arc::clone(&meta_col);
                let b = Arc::clone(&bar);
                joins.push(thread::spawn(move || {
                    let prev = set_thread_lock_order_checking(check_order);
                    b.wait();
                    let t0 = Instant::now();
                    for _ in 0..iters {
                        let mut wg = l.write(&t, h).unwrap();
                        wg.write(&m).value.size += 1;
                    }
                    let elapsed = t0.elapsed().as_nanos() as f64;
                    set_thread_lock_order_checking(prev);
                    elapsed
                }));
            }
            let wall = joins
                .into_iter()
                .map(|j| j.join().unwrap())
                .fold(0.0f64, f64::max);
            *trial = wall / total_ops;
        } else {
            let meta_col: Arc<GuardedColumn<Dentry, DentryMeta>> = Arc::new(
                table
                    .add_guarded_column::<DentryMeta>(lock_col.domain())
                    .unwrap(),
            );
            let mut joins = Vec::with_capacity(n_threads);
            for h in handles {
                let t = Arc::clone(&table);
                let l = Arc::clone(&lock_col);
                let m = Arc::clone(&meta_col);
                let b = Arc::clone(&bar);
                joins.push(thread::spawn(move || {
                    let prev = set_thread_lock_order_checking(check_order);
                    b.wait();
                    let t0 = Instant::now();
                    for _ in 0..iters {
                        let mut wg = l.write(&t, h).unwrap();
                        wg.write(&m).size += 1;
                    }
                    let elapsed = t0.elapsed().as_nanos() as f64;
                    set_thread_lock_order_checking(prev);
                    elapsed
                }));
            }
            let wall = joins
                .into_iter()
                .map(|j| j.join().unwrap())
                .fold(0.0f64, f64::max);
            *trial = wall / total_ops;
        }
    }
    median_f64(&mut vals)
}

// ===========================================================================
// Benchmark 3: FD Lookup + Pin (1, 8, 16, 32 threads)
// ===========================================================================

struct ArcFileDesc {
    flags: AtomicU32,
}

fn bench_fd_lookup_pin() {
    println!("\n========================================================================");
    println!("BENCH 3: FD Lookup + Pin (SparseRadixArray + Atomic Pin vs Arc<RwLock<Vec>>)");
    println!("========================================================================");

    let ops_per_thread = 400_000usize;
    let domain = QuiescenceDomain::new();
    let setup_t = domain.register();
    let fdesc_table = Arc::new(Table::<FileDescription>::new(
        Arc::clone(&domain),
        TableConfig::default(),
    ));
    let pin_dense = Arc::new(fdesc_table.add_atomic_column::<AtomicU32>().unwrap());
    let pin_pad = Arc::new(
        fdesc_table
            .add_atomic_column::<CachePadded<AtomicU32>>()
            .unwrap(),
    );
    let fd_radix = Arc::new(SparseRadixArray::<AtomicHandle<FileDescription>>::new(9));

    let mut arc_vec = Vec::with_capacity(64);
    for fd in 0..64u32 {
        let h = fdesc_table.alloc(&setup_t).unwrap();
        fd_radix
            .get_or_alloc(fd)
            .unwrap()
            .store(h, Ordering::Release);
        {
            let pin = setup_t.pin();
            pin_dense
                .get(&pin, &fdesc_table, h)
                .unwrap()
                .store(1, Ordering::Relaxed);
            pin_pad
                .get(&pin, &fdesc_table, h)
                .unwrap()
                .store(1, Ordering::Relaxed);
        }
        arc_vec.push(Some(Arc::new(ArcFileDesc {
            flags: AtomicU32::new(fd),
        })));
    }
    // Also populate a sparse high FD at 1_000_000 to verify radix overhead.
    let sparse_h = fdesc_table.alloc(&setup_t).unwrap();
    fd_radix
        .get_or_alloc(1_000_000)
        .unwrap()
        .store(sparse_h, Ordering::Release);
    drop(setup_t);

    let arc_fd_table = Arc::new(RwLock::new(arc_vec));

    for (mode, shared_fd) in [
        ("Disjoint FDs (fd = tid)", false),
        ("Shared FD (fd = 0)", true),
    ] {
        println!("\n--- {mode} ---");
        println!(
            "{:<8} | {:>14} {:>10} | {:>14} {:>10} | {:>14} {:>10} | {:>8}",
            "Threads",
            "ArcRw (ns/op)",
            "M ops/s",
            "TblDense (ns)",
            "M ops/s",
            "TblPad (ns)",
            "M ops/s",
            "Pad/Arc"
        );
        for &n_threads in THREAD_COUNTS {
            let total_ops = (n_threads * ops_per_thread) as f64;

            // 1. Arc<RwLock<Vec<Option<Arc<FileDesc>>>>>
            let mut arc_ns = [0.0f64; TRIALS];
            for trial in &mut arc_ns {
                let bar = Arc::new(Barrier::new(n_threads));
                let mut joins = Vec::with_capacity(n_threads);
                for tid in 0..n_threads {
                    let ft = Arc::clone(&arc_fd_table);
                    let b = Arc::clone(&bar);
                    let fd = if shared_fd { 0 } else { tid };
                    joins.push(thread::spawn(move || {
                        b.wait();
                        let t0 = Instant::now();
                        let mut acc = 0u32;
                        for _ in 0..ops_per_thread {
                            let pinned = {
                                let g = ft.read().unwrap();
                                Arc::clone(g[fd].as_ref().unwrap())
                            };
                            acc = acc.wrapping_add(pinned.flags.load(Ordering::Relaxed));
                            drop(pinned);
                        }
                        black_box(acc);
                        t0.elapsed().as_nanos() as f64
                    }));
                }
                let wall = joins
                    .into_iter()
                    .map(|j| j.join().unwrap())
                    .fold(0.0f64, f64::max);
                *trial = wall / total_ops;
            }
            let arc_med = median_f64(&mut arc_ns);

            // 2. Table SparseRadixArray + Dense atomic pin
            let mut dense_ns = [0.0f64; TRIALS];
            for trial in &mut dense_ns {
                let bar = Arc::new(Barrier::new(n_threads));
                let mut joins = Vec::with_capacity(n_threads);
                for tid in 0..n_threads {
                    let dom = Arc::clone(&domain);
                    let ft = Arc::clone(&fdesc_table);
                    let rad = Arc::clone(&fd_radix);
                    let pd = Arc::clone(&pin_dense);
                    let b = Arc::clone(&bar);
                    let fd = if shared_fd { 0 } else { tid as u32 };
                    joins.push(thread::spawn(move || {
                        let mut rt = dom.register();
                        b.wait();
                        let t0 = Instant::now();
                        let mut acc = 0u32;
                        for i in 0..ops_per_thread {
                            {
                                let pin = rt.pin();
                                let h = rad.get(fd).unwrap().load(Ordering::Acquire);
                                let slot = ft.resolve(&pin, h).unwrap();
                                let word = pd.get_slot(slot);
                                acc = acc.wrapping_add(word.fetch_add(1, Ordering::Acquire));
                                word.fetch_sub(1, Ordering::Release);
                            }
                            if (i & 2047) == 2047 {
                                rt.quiesce();
                            }
                        }
                        black_box(acc);
                        t0.elapsed().as_nanos() as f64
                    }));
                }
                let wall = joins
                    .into_iter()
                    .map(|j| j.join().unwrap())
                    .fold(0.0f64, f64::max);
                *trial = wall / total_ops;
            }
            let dense_med = median_f64(&mut dense_ns);

            // 3. Table SparseRadixArray + Padded atomic pin
            let mut pad_ns = [0.0f64; TRIALS];
            for trial in &mut pad_ns {
                let bar = Arc::new(Barrier::new(n_threads));
                let mut joins = Vec::with_capacity(n_threads);
                for tid in 0..n_threads {
                    let dom = Arc::clone(&domain);
                    let ft = Arc::clone(&fdesc_table);
                    let rad = Arc::clone(&fd_radix);
                    let pp = Arc::clone(&pin_pad);
                    let b = Arc::clone(&bar);
                    let fd = if shared_fd { 0 } else { tid as u32 };
                    joins.push(thread::spawn(move || {
                        let mut rt = dom.register();
                        b.wait();
                        let t0 = Instant::now();
                        let mut acc = 0u32;
                        for i in 0..ops_per_thread {
                            {
                                let pin = rt.pin();
                                let h = rad.get(fd).unwrap().load(Ordering::Acquire);
                                let slot = ft.resolve(&pin, h).unwrap();
                                let word = &pp.get_slot(slot).value;
                                acc = acc.wrapping_add(word.fetch_add(1, Ordering::Acquire));
                                word.fetch_sub(1, Ordering::Release);
                            }
                            if (i & 2047) == 2047 {
                                rt.quiesce();
                            }
                        }
                        black_box(acc);
                        t0.elapsed().as_nanos() as f64
                    }));
                }
                let wall = joins
                    .into_iter()
                    .map(|j| j.join().unwrap())
                    .fold(0.0f64, f64::max);
                *trial = wall / total_ops;
            }
            let pad_med = median_f64(&mut pad_ns);

            println!(
                "{:<8} | {:>14.2} {:>10.2} | {:>14.2} {:>10.2} | {:>14.2} {:>10.2} | {:>7.2}x",
                n_threads,
                arc_med,
                1000.0 / arc_med,
                dense_med,
                1000.0 / dense_med,
                pad_med,
                1000.0 / pad_med,
                arc_med / pad_med,
            );
        }
    }
}

// ===========================================================================
// Benchmark 4: Fork of a Process Tree (N tasks, M mappings)
// ===========================================================================

#[derive(Clone)]
#[allow(dead_code)]
struct ArcVma {
    start: u64,
    end: u64,
    offset: u64,
    prot: u32,
    flags: u32,
}

struct ArcAddressSpace {
    vmas: Vec<Arc<RwLock<ArcVma>>>,
}

struct ArcTaskNode {
    pid: u32,
    tgid: u32,
    uid: u32,
    gid: u32,
    mm: Arc<RwLock<ArcAddressSpace>>,
}

struct ArcProcTree {
    tasks: Vec<Arc<RwLock<ArcTaskNode>>>,
}

impl ArcProcTree {
    fn build(n_tasks: usize, m_mappings: usize) -> Self {
        let mut vmas = Vec::with_capacity(m_mappings);
        for i in 0..m_mappings {
            vmas.push(Arc::new(RwLock::new(ArcVma {
                start: 0x1000_0000 + (i as u64) * 0x10000,
                end: 0x1000_0000 + (i as u64) * 0x10000 + 0x4000,
                offset: 0,
                prot: 3,
                flags: 0x22,
            })));
        }
        let mm = Arc::new(RwLock::new(ArcAddressSpace { vmas }));
        let mut tasks = Vec::with_capacity(n_tasks);
        for t in 0..n_tasks {
            tasks.push(Arc::new(RwLock::new(ArcTaskNode {
                pid: 1000 + t as u32,
                tgid: 1000,
                uid: 0,
                gid: 0,
                mm: Arc::clone(&mm),
            })));
        }
        Self { tasks }
    }

    fn fork_clone(&self) -> Self {
        // Clone the shared address space's VMA graph and every task node.
        let src_mm = self.tasks[0].read().unwrap().mm.clone();
        let new_vmas = {
            let mm_g = src_mm.read().unwrap();
            let mut out = Vec::with_capacity(mm_g.vmas.len());
            for v in &mm_g.vmas {
                let vg = v.read().unwrap();
                out.push(Arc::new(RwLock::new(vg.clone())));
            }
            out
        };
        let new_mm = Arc::new(RwLock::new(ArcAddressSpace { vmas: new_vmas }));
        let mut new_tasks = Vec::with_capacity(self.tasks.len());
        for t in &self.tasks {
            let tg = t.read().unwrap();
            new_tasks.push(Arc::new(RwLock::new(ArcTaskNode {
                pid: tg.pid + 10_000,
                tgid: tg.tgid + 10_000,
                uid: tg.uid,
                gid: tg.gid,
                mm: Arc::clone(&new_mm),
            })));
        }
        Self { tasks: new_tasks }
    }
}

/// Columnar representation of a process tree (position-independent `Plain`
/// column slabs + fresh zeroed lock columns on fork — zero per-object allocs!).
struct ColumnarProcTree {
    task_headers: Vec<u32>,
    task_meta: Vec<TaskRowMeta>,
    task_restart: Vec<RestartRecord>,
    task_locks: Vec<RowLock>,
    map_headers: Vec<u32>,
    map_rows: Vec<MappingRow>,
    map_locks: Vec<RowLock>,
}

impl ColumnarProcTree {
    fn build(n_tasks: usize, m_mappings: usize) -> Self {
        let mut task_headers = Vec::with_capacity(n_tasks);
        let mut task_meta = Vec::with_capacity(n_tasks);
        let mut task_restart = Vec::with_capacity(n_tasks);
        let mut task_locks = Vec::with_capacity(n_tasks);
        for t in 0..n_tasks {
            task_headers.push(1);
            task_meta.push(TaskRowMeta {
                pid: 1000 + t as u32,
                tgid: 1000,
                uid: 0,
                gid: 0,
                mm: Handle::from_raw_parts(0, 1),
                parent: Handle::INVALID,
            });
            task_restart.push(RestartRecord::zeroed());
            task_locks.push(RowLock::new());
        }
        let mut map_headers = Vec::with_capacity(m_mappings);
        let mut map_rows = Vec::with_capacity(m_mappings);
        let mut map_locks = Vec::with_capacity(m_mappings);
        for i in 0..m_mappings {
            map_headers.push(1);
            map_rows.push(MappingRow {
                start: 0x1000_0000 + (i as u64) * 0x10000,
                end: 0x1000_0000 + (i as u64) * 0x10000 + 0x4000,
                offset: 0,
                prot: 3,
                flags: 0x22,
            });
            map_locks.push(RowLock::new());
        }
        Self {
            task_headers,
            task_meta,
            task_restart,
            task_locks,
            map_headers,
            map_rows,
            map_locks,
        }
    }

    /// Fork by bulk-copying position-independent `Plain` column slices and
    /// creating zeroed lock columns (no per-object heap allocs or pointer fixup).
    fn fork_clone(&self) -> Self {
        let n_tasks = self.task_headers.len();
        let m_mappings = self.map_headers.len();
        let mut task_locks = Vec::with_capacity(n_tasks);
        task_locks.resize_with(n_tasks, RowLock::new);
        let mut map_locks = Vec::with_capacity(m_mappings);
        map_locks.resize_with(m_mappings, RowLock::new);
        Self {
            task_headers: self.task_headers.clone(),
            task_meta: self.task_meta.clone(),
            task_restart: self.task_restart.clone(),
            task_locks,
            map_headers: self.map_headers.clone(),
            map_rows: self.map_rows.clone(),
            map_locks,
        }
    }
}

fn bench_fork_process_tree() {
    println!("\n========================================================================");
    println!("BENCH 4: Fork of a Process Tree (N tasks, M mappings)");
    println!("========================================================================");

    for (n_tasks, m_mappings, forks_per_thread) in [
        (1usize, 256usize, 4_000usize),
        (64usize, 256usize, 2_000usize),
        (64usize, 1024usize, 1_000usize),
    ] {
        println!("\n--- N={n_tasks} tasks, M={m_mappings} mappings ---");
        println!(
            "{:<8} | {:>14} {:>11} | {:>14} {:>11} | {:>8}",
            "Threads", "ArcRw (us/fk)", "forks/s", "Table (us/fk)", "forks/s", "Speedup"
        );

        let arc_src = Arc::new(ArcProcTree::build(n_tasks, m_mappings));
        let tbl_src = Arc::new(ColumnarProcTree::build(n_tasks, m_mappings));

        for &n_threads in THREAD_COUNTS {
            let total_forks = (n_threads * forks_per_thread) as f64;

            let mut arc_us = [0.0f64; TRIALS];
            for trial in &mut arc_us {
                let bar = Arc::new(Barrier::new(n_threads));
                let mut joins = Vec::with_capacity(n_threads);
                for _ in 0..n_threads {
                    let src = Arc::clone(&arc_src);
                    let b = Arc::clone(&bar);
                    joins.push(thread::spawn(move || {
                        b.wait();
                        let t0 = Instant::now();
                        for _ in 0..forks_per_thread {
                            let child = src.fork_clone();
                            black_box(child.tasks.len());
                        }
                        t0.elapsed().as_nanos() as f64 / 1000.0
                    }));
                }
                let wall_us = joins
                    .into_iter()
                    .map(|j| j.join().unwrap())
                    .fold(0.0f64, f64::max);
                *trial = wall_us / total_forks;
            }
            let arc_med = median_f64(&mut arc_us);

            let mut tbl_us = [0.0f64; TRIALS];
            for trial in &mut tbl_us {
                let bar = Arc::new(Barrier::new(n_threads));
                let mut joins = Vec::with_capacity(n_threads);
                for _ in 0..n_threads {
                    let src = Arc::clone(&tbl_src);
                    let b = Arc::clone(&bar);
                    joins.push(thread::spawn(move || {
                        b.wait();
                        let t0 = Instant::now();
                        for _ in 0..forks_per_thread {
                            let child = src.fork_clone();
                            black_box(child.task_locks.len() + child.map_locks.len());
                        }
                        t0.elapsed().as_nanos() as f64 / 1000.0
                    }));
                }
                let wall_us = joins
                    .into_iter()
                    .map(|j| j.join().unwrap())
                    .fold(0.0f64, f64::max);
                *trial = wall_us / total_forks;
            }
            let tbl_med = median_f64(&mut tbl_us);

            println!(
                "{:<8} | {:>14.3} {:>11.0} | {:>14.3} {:>11.0} | {:>7.2}x",
                n_threads,
                arc_med,
                1_000_000.0 / arc_med,
                tbl_med,
                1_000_000.0 / tbl_med,
                arc_med / tbl_med,
            );
        }
    }
}

// ===========================================================================
// Benchmark 5: Dense vs Cache-Line-Padded Hot Columns (Throughput + Clone Pages)
// ===========================================================================

fn bench_dense_vs_padded_throughput() {
    println!("\n========================================================================");
    println!("BENCH 5A: Dense (4B) vs Cache-Line-Padded (64B) Hot Atomic Pin Throughput");
    println!("========================================================================");
    println!(
        "{:<8} | {:>14} {:>10} | {:>14} {:>10} | {:>8}",
        "Threads", "Dense (ns/op)", "M ops/s", "Padded (ns/op)", "M ops/s", "Speedup"
    );

    let iters = 500_000usize;
    let domain = QuiescenceDomain::new();
    let setup_t = domain.register();
    let table = Arc::new(Table::<Dentry>::new(
        Arc::clone(&domain),
        TableConfig::default(),
    ));
    let dense_col = Arc::new(table.add_atomic_column::<AtomicU32>().unwrap());
    let padded_col = Arc::new(table.add_atomic_column::<CachePadded<AtomicU32>>().unwrap());
    let handles: Vec<Handle<Dentry>> = (0..32).map(|_| table.alloc(&setup_t).unwrap()).collect();
    drop(setup_t);

    for &n_threads in THREAD_COUNTS {
        let total_ops = (n_threads * iters) as f64;

        let mut dense_ns = [0.0f64; TRIALS];
        for trial in &mut dense_ns {
            let bar = Arc::new(Barrier::new(n_threads));
            let mut joins = Vec::with_capacity(n_threads);
            for &h in &handles[..n_threads] {
                let dom = Arc::clone(&domain);
                let t = Arc::clone(&table);
                let col = Arc::clone(&dense_col);
                let b = Arc::clone(&bar);
                joins.push(thread::spawn(move || {
                    let rt = dom.register();
                    let pin = rt.pin();
                    let cell = col.get(&pin, &t, h).unwrap();
                    b.wait();
                    let t0 = Instant::now();
                    for _ in 0..iters {
                        cell.fetch_add(1, Ordering::Acquire);
                        cell.fetch_sub(1, Ordering::Release);
                    }
                    t0.elapsed().as_nanos() as f64
                }));
            }
            let wall = joins
                .into_iter()
                .map(|j| j.join().unwrap())
                .fold(0.0f64, f64::max);
            *trial = wall / total_ops;
        }
        let dense_med = median_f64(&mut dense_ns);

        let mut pad_ns = [0.0f64; TRIALS];
        for trial in &mut pad_ns {
            let bar = Arc::new(Barrier::new(n_threads));
            let mut joins = Vec::with_capacity(n_threads);
            for &h in &handles[..n_threads] {
                let dom = Arc::clone(&domain);
                let t = Arc::clone(&table);
                let col = Arc::clone(&padded_col);
                let b = Arc::clone(&bar);
                joins.push(thread::spawn(move || {
                    let rt = dom.register();
                    let pin = rt.pin();
                    let cell = &col.get(&pin, &t, h).unwrap().value;
                    b.wait();
                    let t0 = Instant::now();
                    for _ in 0..iters {
                        cell.fetch_add(1, Ordering::Acquire);
                        cell.fetch_sub(1, Ordering::Release);
                    }
                    t0.elapsed().as_nanos() as f64
                }));
            }
            let wall = joins
                .into_iter()
                .map(|j| j.join().unwrap())
                .fold(0.0f64, f64::max);
            *trial = wall / total_ops;
        }
        let pad_med = median_f64(&mut pad_ns);

        println!(
            "{:<8} | {:>14.2} {:>10.2} | {:>14.2} {:>10.2} | {:>7.2}x",
            n_threads,
            dense_med,
            1000.0 / dense_med,
            pad_med,
            1000.0 / pad_med,
            dense_med / pad_med,
        );
    }
}

// ===========================================================================
// Benchmark 5B & 6: Linux MAP_PRIVATE + /proc/self/pagemap vs Chunk CoW memfd
// ===========================================================================

#[cfg(target_os = "linux")]
mod linux_backing {
    use super::*;
    use std::ffi::CString;
    use std::fs::{self, File, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::FileExt;
    use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
    use std::path::PathBuf;

    const PAGE_SIZE: usize = 4096;
    const PM_PRESENT: u64 = 1 << 63;
    const PM_SWAPPED: u64 = 1 << 62;
    const PM_FILE_OR_SHMEM: u64 = 1 << 61;

    static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rvisor-spike1-{prefix}-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    struct MmapRegion {
        ptr: *mut u8,
        len: usize,
    }

    impl MmapRegion {
        fn map_private_file(file: &File, len: usize) -> Self {
            // SAFETY: Valid fd, positive page-aligned length, private RW mapping.
            let ptr = unsafe {
                libc::mmap(
                    core::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE,
                    file.as_raw_fd(),
                    0,
                )
            };
            assert_ne!(ptr, libc::MAP_FAILED, "mmap MAP_PRIVATE failed");
            Self {
                ptr: ptr as *mut u8,
                len,
            }
        }

        fn map_private_anon(len: usize) -> Self {
            // SAFETY: Anonymous private RW mapping of positive page-aligned length.
            let ptr = unsafe {
                libc::mmap(
                    core::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            assert_ne!(
                ptr,
                libc::MAP_FAILED,
                "mmap MAP_PRIVATE|MAP_ANONYMOUS failed"
            );
            Self {
                ptr: ptr as *mut u8,
                len,
            }
        }

        fn map_shared_fd(fd: &OwnedFd, len: usize) -> Self {
            // SAFETY: Valid memfd fd, positive length, shared RW mapping.
            let ptr = unsafe {
                libc::mmap(
                    core::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd.as_raw_fd(),
                    0,
                )
            };
            assert_ne!(ptr, libc::MAP_FAILED, "mmap MAP_SHARED failed");
            Self {
                ptr: ptr as *mut u8,
                len,
            }
        }

        fn as_slice(&self) -> &[u8] {
            // SAFETY: `self.ptr` is mapped for `self.len` bytes until `Drop`.
            unsafe { core::slice::from_raw_parts(self.ptr, self.len) }
        }

        fn as_mut_slice(&mut self) -> &mut [u8] {
            // SAFETY: Exclusive `&mut self` over mapped region.
            unsafe { core::slice::from_raw_parts_mut(self.ptr, self.len) }
        }
    }

    impl Drop for MmapRegion {
        fn drop(&mut self) {
            // SAFETY: Matches `mmap` in constructor.
            unsafe {
                libc::munmap(self.ptr as *mut libc::c_void, self.len);
            }
        }
    }

    fn create_memfd(name: &str, len: usize) -> OwnedFd {
        let cname = CString::new(name).unwrap();
        // SAFETY: Valid C string, MFD_CLOEXEC flag.
        let fd = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0, "memfd_create failed");
        // SAFETY: Valid newly created fd.
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: Valid fd and positive length.
        let rc = unsafe { libc::ftruncate(owned.as_raw_fd(), len as libc::off_t) };
        assert_eq!(rc, 0, "ftruncate on memfd failed");
        owned
    }

    /// Query `/proc/self/pagemap` for `[addr, addr + num_pages * 4096)`.
    /// Returns `(dirty_pages, present_file_pages, not_present_pages)`.
    ///
    /// A `MAP_PRIVATE` file page is dirty (differs from base) iff:
    /// `(entry & PM_PRESENT != 0 && entry & PM_FILE_OR_SHMEM == 0) || (entry & PM_SWAPPED != 0)`.
    fn scan_pagemap(
        pagemap: &File,
        addr: usize,
        num_pages: usize,
        out_dirty_indices: &mut Vec<usize>,
    ) -> (usize, usize, usize) {
        out_dirty_indices.clear();
        let start_vpn = addr / PAGE_SIZE;
        let mut buf = vec![0u8; num_pages * 8];
        pagemap
            .read_exact_at(&mut buf, (start_vpn * 8) as u64)
            .unwrap();

        let mut dirty = 0usize;
        let mut clean_file = 0usize;
        let mut absent = 0usize;
        for (i, chunk) in buf.as_chunks::<8>().0.iter().enumerate() {
            let entry = u64::from_ne_bytes(*chunk);
            let present = (entry & PM_PRESENT) != 0;
            let swapped = (entry & PM_SWAPPED) != 0;
            let file_backed = (entry & PM_FILE_OR_SHMEM) != 0;
            if (present && !file_backed) || swapped {
                dirty += 1;
                out_dirty_indices.push(i);
            } else if present && file_backed {
                clean_file += 1;
            } else {
                absent += 1;
            }
        }
        (dirty, clean_file, absent)
    }

    pub fn bench_dense_vs_padded_clone_pages() {
        println!("\n========================================================================");
        println!("BENCH 5B: Read-Mostly Clone Private Pages Dirtied (Linux MAP_PRIVATE + pagemap)");
        println!("========================================================================");
        println!(
            "Template: 16,384 dentries (Header=64 KiB, Cold=384 KiB, DensePin=64 KiB vs PaddedPin=1,024 KiB)"
        );
        println!(
            "{:<12} | {:>12} {:>12} | {:>14} {:>10} | {:>14} {:>10} | {:>8}",
            "Touched rows",
            "Hdr dirty",
            "Cold dirty",
            "Dense dirty(p)",
            "Dense KiB",
            "Pad dirty(p)",
            "Pad KiB",
            "Pad/Dns"
        );

        let tmp = TempDirGuard::new("clone-pages");
        let pagemap = File::open("/proc/self/pagemap").expect("open /proc/self/pagemap");

        let rows = 16_384usize;
        let hdr_len = rows * 4; // 64 KiB (16 pages)
        let cold_len = rows * 24; // 384 KiB (96 pages)
        let dense_len = rows * 4; // 64 KiB (16 pages)
        let pad_len = rows * 64; // 1024 KiB (256 pages)

        let write_file = |name: &str, len: usize, byte: u8| -> File {
            let p = tmp.path.join(name);
            let mut f = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(true)
                .open(&p)
                .unwrap();
            let buf = vec![byte; len];
            f.write_all(&buf).unwrap();
            f.sync_data().unwrap();
            f
        };

        let f_hdr = write_file("hdr.bin", hdr_len, 0x01); // odd gens = live
        let f_cold = write_file("cold.bin", cold_len, 0x22);
        let f_dense = write_file("pin_dense.bin", dense_len, 0x00);
        let f_pad = write_file("pin_pad.bin", pad_len, 0x00);

        let mut dirty_idx = Vec::new();
        for &k in &[64usize, 256, 1024, 4096, 16_384] {
            let m_hdr = MmapRegion::map_private_file(&f_hdr, hdr_len);
            let m_cold = MmapRegion::map_private_file(&f_cold, cold_len);
            let mut m_dense = MmapRegion::map_private_file(&f_dense, dense_len);
            let mut m_pad = MmapRegion::map_private_file(&f_pad, pad_len);

            // Simulate read-mostly clone walking & pinning `k` pseudo-randomly scattered rows:
            // reads Header + Cold (no writes!), bumps+decrements Pin column!
            let mut acc = 0u64;
            for step in 0..k {
                let row = ((step as u64).wrapping_mul(2654435761) as usize) % rows;
                // Read header and cold (read-only).
                acc = acc.wrapping_add(m_hdr.as_slice()[row * 4] as u64);
                acc = acc.wrapping_add(m_cold.as_slice()[row * 24] as u64);
                // Touch hot pin word (write -> triggers MAP_PRIVATE CoW on pin page only!).
                m_dense.as_mut_slice()[row * 4] = m_dense.as_slice()[row * 4].wrapping_add(1);
                m_pad.as_mut_slice()[row * 64] = m_pad.as_slice()[row * 64].wrapping_add(1);
            }
            black_box(acc);

            let (hdr_dirty, _, _) = scan_pagemap(
                &pagemap,
                m_hdr.ptr as usize,
                hdr_len / PAGE_SIZE,
                &mut dirty_idx,
            );
            let (cold_dirty, _, _) = scan_pagemap(
                &pagemap,
                m_cold.ptr as usize,
                cold_len / PAGE_SIZE,
                &mut dirty_idx,
            );
            let (dns_dirty, _, _) = scan_pagemap(
                &pagemap,
                m_dense.ptr as usize,
                dense_len / PAGE_SIZE,
                &mut dirty_idx,
            );
            let (pad_dirty, _, _) = scan_pagemap(
                &pagemap,
                m_pad.ptr as usize,
                pad_len / PAGE_SIZE,
                &mut dirty_idx,
            );

            assert_eq!(
                hdr_dirty, 0,
                "Header pages must stay 100% clean on read-mostly clone!"
            );
            assert_eq!(
                cold_dirty, 0,
                "Cold pages must stay 100% clean on read-mostly clone!"
            );

            println!(
                "{:<12} | {:>12} {:>12} | {:>14} {:>10} | {:>14} {:>10} | {:>7.2}x",
                k,
                hdr_dirty,
                cold_dirty,
                dns_dirty,
                dns_dirty * 4,
                pad_dirty,
                pad_dirty * 4,
                (pad_dirty as f64) / (dns_dirty.max(1) as f64),
            );
        }
    }

    pub fn bench_linux_table_backing() {
        println!("\n========================================================================");
        println!("BENCH 6: Linux Table Backing — MAP_PRIVATE + pagemap vs Chunk CoW memfd");
        println!("========================================================================");

        let tmp = TempDirGuard::new("backing");
        let pagemap = File::open("/proc/self/pagemap").expect("open /proc/self/pagemap");

        // 1. Verify MADV_DONTNEED hazard (A:F8.2) empirically on this Linux kernel!
        {
            let p = tmp.path.join("madv_check.bin");
            let mut f = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(true)
                .open(&p)
                .unwrap();
            f.write_all(&[0xAAu8; PAGE_SIZE * 4]).unwrap();
            f.sync_data().unwrap();

            let mut map = MmapRegion::map_private_file(&f, PAGE_SIZE * 4);
            // Fault page 0 read-only first -> must be clean file-backed (0xAA).
            assert_eq!(map.as_slice()[0], 0xAA);
            let mut idx = Vec::new();
            let (d0, cf0, _) = scan_pagemap(&pagemap, map.ptr as usize, 4, &mut idx);
            assert_eq!(d0, 0);
            assert!(cf0 >= 1);

            // Write 0x55 to page 0 -> CoW dirty!
            map.as_mut_slice()[0] = 0x55;
            let (d1, _, _) = scan_pagemap(&pagemap, map.ptr as usize, 4, &mut idx);
            assert_eq!(d1, 1);

            // Call MADV_DONTNEED on page 0 -> verify Linux restores base 0xAA (NOT 0x00)!
            // SAFETY: Valid page-aligned address and length inside mapping.
            let rc = unsafe {
                libc::madvise(map.ptr as *mut libc::c_void, PAGE_SIZE, libc::MADV_DONTNEED)
            };
            assert_eq!(rc, 0, "madvise(MADV_DONTNEED) failed");
            let after_byte = map.as_slice()[0];
            assert_eq!(
                after_byte, 0xAA,
                "Expected MADV_DONTNEED on MAP_PRIVATE file to restore base 0xAA, got {after_byte:#x}"
            );
            let (d2, cf2, _) = scan_pagemap(&pagemap, map.ptr as usize, 4, &mut idx);
            assert_eq!(d2, 0);
            assert!(cf2 >= 1);
            println!(
                "[VERIFIED] MADV_DONTNEED on MAP_PRIVATE file mapping restored base bytes (0xAA, NOT 0x00) and reset pagemap dirty=0, file_backed=1."
            );
        }

        // 2. Measure /proc/self/pagemap query latency across table sizes (4 MiB, 16 MiB, 64 MiB).
        println!("\n--- /proc/self/pagemap Dirty-Page Query Latency ---");
        println!(
            "{:<12} | {:>10} | {:>14} | {:>14}",
            "Table Size", "Pages", "Query (us)", "ns / page"
        );
        for &mb in &[4usize, 16, 64] {
            let len = mb * 1024 * 1024;
            let pages = len / PAGE_SIZE;
            let p = tmp.path.join(format!("pm_{mb}m.bin"));
            let mut f = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(true)
                .open(&p)
                .unwrap();
            let block = vec![0x33u8; 1024 * 1024];
            for _ in 0..mb {
                f.write_all(&block).unwrap();
            }
            f.sync_data().unwrap();
            let mut m = MmapRegion::map_private_file(&f, len);
            // Dirty 5% of pages.
            for pg in (0..pages).step_by(20) {
                m.as_mut_slice()[pg * PAGE_SIZE] = 0x77;
            }
            let mut dirty_idx = Vec::with_capacity(pages);
            // Warmup
            let (dc, _, _) = scan_pagemap(&pagemap, m.ptr as usize, pages, &mut dirty_idx);
            assert_eq!(dc, pages.div_ceil(20));

            let mut us_samples = [0.0f64; 5];
            for s in &mut us_samples {
                let t0 = Instant::now();
                let (c, _, _) = scan_pagemap(&pagemap, m.ptr as usize, pages, &mut dirty_idx);
                black_box(c);
                *s = t0.elapsed().as_nanos() as f64 / 1000.0;
            }
            let med_us = median_f64(&mut us_samples);
            println!(
                "{:<12} | {:>10} | {:>14.1} | {:>14.2}",
                format!("{mb} MiB"),
                pages,
                med_us,
                (med_us * 1000.0) / (pages as f64)
            );
        }

        // 3. Head-to-head on a 16 MiB base table (262,144 rows * 64B = 4096 pages):
        //    Backing A: MAP_PRIVATE file + pagemap + copy-dirty-pages-to-memfd on upgrade
        //    Backing B1: Table-layer Chunk CoW into memfd (4 KiB chunks)
        //    Backing B2: Table-layer Chunk CoW into memfd (64 KiB chunks)
        let table_bytes = 16 * 1024 * 1024usize;
        let total_pages = table_bytes / PAGE_SIZE; // 4096
        let total_rows = table_bytes / 64; // 262,144 rows of 64B
        let base_path = tmp.path.join("base_16m.bin");
        let mut base_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&base_path)
            .unwrap();
        let mb_buf = vec![0x11u8; 1024 * 1024];
        for _ in 0..16 {
            base_file.write_all(&mb_buf).unwrap();
        }
        base_file.sync_data().unwrap();

        // 3a. First-write cost (clean page fault vs 4 KiB chunk CoW vs 64 KiB chunk CoW)
        //     and steady-state write check overhead.
        let mut mp_first_ns = [0.0f64; TRIALS];
        for s in &mut mp_first_ns {
            let mut m = MmapRegion::map_private_file(&base_file, table_bytes);
            // Pre-fault pages read-only so we isolate the CoW write-fault cost
            // (matching a read-mostly clone before first write).
            let mut sum = 0u64;
            for pg in 0..total_pages {
                sum = sum.wrapping_add(m.as_slice()[pg * PAGE_SIZE] as u64);
            }
            black_box(sum);

            let t0 = Instant::now();
            for pg in 0..1024 {
                m.as_mut_slice()[pg * PAGE_SIZE] = 0x99;
            }
            *s = t0.elapsed().as_nanos() as f64 / 1024.0;
        }
        let mp_first_med = median_f64(&mut mp_first_ns);

        // Steady-state write cost on already-dirty MAP_PRIVATE page
        let mp_steady_ns = {
            let mut m = MmapRegion::map_private_file(&base_file, table_bytes);
            m.as_mut_slice()[0] = 1;
            let t0 = Instant::now();
            for i in 0..1_000_000u32 {
                let off = ((i as usize) & 4095) * 4;
                m.as_mut_slice()[off] = i as u8;
            }
            black_box(m.as_slice()[0]);
            t0.elapsed().as_nanos() as f64 / 1_000_000.0
        };

        // Table-layer Chunk CoW into memfd (4 KiB and 64 KiB chunks)
        let measure_cow_first = |chunk_bytes: usize, count: usize| -> (f64, f64) {
            let base_ro = MmapRegion::map_private_file(&base_file, table_bytes);
            let mut sum = 0u64;
            for pg in 0..total_pages {
                sum = sum.wrapping_add(base_ro.as_slice()[pg * PAGE_SIZE] as u64);
            }
            black_box(sum);

            let mut first_samples = [0.0f64; TRIALS];
            for s in &mut first_samples {
                let mfd = create_memfd("rvisor-cow", chunk_bytes * count);
                let mut dst = MmapRegion::map_shared_fd(&mfd, chunk_bytes * count);
                let mut chunk_ptrs: Vec<AtomicUsize> = (0..count)
                    .map(|c| AtomicUsize::new((base_ro.ptr as usize) + c * chunk_bytes))
                    .collect();
                let cow_broken: Vec<AtomicU32> = (0..count).map(|_| AtomicU32::new(0)).collect();

                let t0 = Instant::now();
                for c in 0..count {
                    if cow_broken[c].load(Ordering::Acquire) == 0 {
                        let src_off = c * chunk_bytes;
                        let dst_off = c * chunk_bytes;
                        dst.as_mut_slice()[dst_off..dst_off + chunk_bytes]
                            .copy_from_slice(&base_ro.as_slice()[src_off..src_off + chunk_bytes]);
                        chunk_ptrs[c].store((dst.ptr as usize) + dst_off, Ordering::Release);
                        cow_broken[c].store(1, Ordering::Release);
                    }
                    let p = chunk_ptrs[c].load(Ordering::Acquire) as *mut u8;
                    // SAFETY: Points into writable `dst` memfd mapping.
                    unsafe {
                        *p = 0x99;
                    }
                }
                *s = t0.elapsed().as_nanos() as f64 / (count as f64);
                black_box(&mut chunk_ptrs);
            }

            // Steady-state write with per-write atomic CoW check + chunk pointer load
            let mfd = create_memfd("rvisor-cow-steady", chunk_bytes);
            let mut dst = MmapRegion::map_shared_fd(&mfd, chunk_bytes);
            dst.as_mut_slice()[0] = 1;
            let cow_broken = AtomicU32::new(1);
            let chunk_ptr = AtomicUsize::new(dst.ptr as usize);
            let t0 = Instant::now();
            for i in 0..1_000_000u32 {
                if cow_broken.load(Ordering::Acquire) == 0 {
                    unreachable!();
                }
                let p = chunk_ptr.load(Ordering::Acquire) as *mut u8;
                let off = ((i as usize) & (chunk_bytes - 1)) & !3;
                // SAFETY: `off < chunk_bytes` within `dst`.
                unsafe {
                    *p.add(off) = i as u8;
                }
            }
            black_box(dst.as_slice()[0]);
            let steady_ns = t0.elapsed().as_nanos() as f64 / 1_000_000.0;

            (median_f64(&mut first_samples), steady_ns)
        };

        let (cow4k_first, cow4k_steady) = measure_cow_first(4096, 1024);
        let (cow64k_first, cow64k_steady) = measure_cow_first(65536, 128);

        println!("\n--- First-Write & Steady-State Write Cost (16 MiB base table) ---");
        println!(
            "{:<30} | {:>16} | {:>18}",
            "Backing Mechanism", "First-Write (ns)", "Steady Write (ns)"
        );
        println!(
            "{:<30} | {:>16.1} | {:>18.2}",
            "MAP_PRIVATE (4 KiB OS CoW)", mp_first_med, mp_steady_ns
        );
        println!(
            "{:<30} | {:>16.1} | {:>18.2}",
            "Table Chunk CoW memfd (4 KiB)", cow4k_first, cow4k_steady
        );
        println!(
            "{:<30} | {:>16.1} | {:>18.2}",
            "Table Chunk CoW memfd (64 KiB)", cow64k_first, cow64k_steady
        );

        // 3b. Private bytes per clone & Upgrade pause across 1%, 5%, 25% scattered row writes
        println!(
            "\n--- Private Bytes per Clone & Upgrade Pause (16 MiB table, 262,144 x 64B rows) ---"
        );
        println!(
            "{:<10} | {:>12} {:>14} | {:>12} {:>14} | {:>12} {:>14}",
            "Dirty %",
            "MAP_PRIV KiB",
            "Upgrade (us)",
            "CoW4K KiB",
            "Upgrade (us)",
            "CoW64K KiB",
            "Upgrade (us)"
        );

        for &pct in &[1usize, 5, 25] {
            // Touch `pct`% of pages/chunks with scattered row writes (e.g. 1% of rows = 2621 rows?
            // Note: 2621 uniformly random 64B rows across 4096 pages hits ~47% of pages;
            // to represent realistic locality, touch `pct`% of rows with 8-row locality clusters
            // AND report exact pages/chunks dirtied!).
            let clusters = (total_pages * pct / 100).max(1);
            let mut touched_rows = Vec::with_capacity(clusters * 4);
            for c in 0..clusters {
                let base_pg = (c.wrapping_mul(2654435761)) % total_pages;
                for r in 0..4 {
                    touched_rows.push(base_pg * 64 + r);
                }
            }
            let _ = total_rows;

            // MAP_PRIVATE + pagemap + copy dirty pages to upgrade memfd
            let mut mp_m = MmapRegion::map_private_file(&base_file, table_bytes);
            for &row in &touched_rows {
                mp_m.as_mut_slice()[row * 64] = 0x5A;
            }
            let mut dirty_idx = Vec::with_capacity(total_pages);
            let (dirty_pages, _, _) =
                scan_pagemap(&pagemap, mp_m.ptr as usize, total_pages, &mut dirty_idx);
            let mp_kib = dirty_pages * 4;

            // Measure upgrade pause: scan pagemap + create memfd + copy dirty pages!
            let mut upg_mp_us = [0.0f64; TRIALS];
            for s in &mut upg_mp_us {
                let t0 = Instant::now();
                let (dc, _, _) =
                    scan_pagemap(&pagemap, mp_m.ptr as usize, total_pages, &mut dirty_idx);
                let xfer_len = (dc * PAGE_SIZE).max(PAGE_SIZE);
                let xfer_fd = create_memfd("rvisor-upgrade-mp", xfer_len);
                let mut xfer_map = MmapRegion::map_shared_fd(&xfer_fd, xfer_len);
                for (dst_i, &pg) in dirty_idx.iter().enumerate() {
                    let src_off = pg * PAGE_SIZE;
                    let dst_off = dst_i * PAGE_SIZE;
                    xfer_map.as_mut_slice()[dst_off..dst_off + PAGE_SIZE]
                        .copy_from_slice(&mp_m.as_slice()[src_off..src_off + PAGE_SIZE]);
                }
                black_box(xfer_map.as_slice()[0]);
                *s = t0.elapsed().as_nanos() as f64 / 1000.0;
            }
            let upg_mp_med = median_f64(&mut upg_mp_us);

            // Chunk CoW 4 KiB private bytes + O(1) memfd descriptor handover pause
            let mut cow4k_chunks: Vec<usize> =
                touched_rows.iter().map(|r| (r * 64) / 4096).collect();
            cow4k_chunks.sort_unstable();
            cow4k_chunks.dedup();
            let cow4k_kib = cow4k_chunks.len() * 4;

            let mut cow64k_chunks: Vec<usize> =
                touched_rows.iter().map(|r| (r * 64) / 65536).collect();
            cow64k_chunks.sort_unstable();
            cow64k_chunks.dedup();
            let cow64k_kib = cow64k_chunks.len() * 64;

            // Upgrade pause for memfd-backed Chunk CoW: serialize chunk directory + dup fd metadata
            // (zero data copy because modified chunks already live in the transferable memfd!).
            let mfd_4k = create_memfd("rvisor-cow4k-live", (cow4k_kib * 1024).max(PAGE_SIZE));
            let measure_fd_handover = |chunk_ids: &[usize], fd: &OwnedFd| -> f64 {
                let mut samples = [0.0f64; TRIALS];
                for s in &mut samples {
                    let t0 = Instant::now();
                    // Serialize dirty chunk map (chunk_id -> memfd_offset) + dup fd for SCM_RIGHTS.
                    let mut manifest = Vec::with_capacity(chunk_ids.len() * 8);
                    for (slot, &cid) in chunk_ids.iter().enumerate() {
                        manifest.extend_from_slice(&(cid as u32).to_le_bytes());
                        manifest.extend_from_slice(&(slot as u32).to_le_bytes());
                    }
                    // SAFETY: Valid fd duplicated and immediately closed.
                    let dup_fd = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
                    assert!(dup_fd >= 0);
                    black_box(&manifest);
                    // SAFETY: Valid fd returned by fcntl.
                    unsafe {
                        libc::close(dup_fd);
                    }
                    *s = t0.elapsed().as_nanos() as f64 / 1000.0;
                }
                median_f64(&mut samples)
            };
            let upg_4k_med = measure_fd_handover(&cow4k_chunks, &mfd_4k);
            let mfd_64k = create_memfd("rvisor-cow64k-live", (cow64k_kib * 1024).max(PAGE_SIZE));
            let upg_64k_med = measure_fd_handover(&cow64k_chunks, &mfd_64k);

            println!(
                "{:<10} | {:>12} {:>14.1} | {:>12} {:>14.1} | {:>12} {:>14.1}",
                format!("{pct}%"),
                mp_kib,
                upg_mp_med,
                cow4k_kib,
                upg_4k_med,
                cow64k_kib,
                upg_64k_med,
            );
        }
    }

    // -----------------------------------------------------------------------
    // Linux 6.7+ PAGEMAP_SCAN & Async UFFD-WP (UFFD_FEATURE_WP_ASYNC)
    // -----------------------------------------------------------------------

    const PAGEMAP_SCAN: u64 = 0xC060_6610; // _IOWR('f', 16, struct pm_scan_arg)
    const PAGE_IS_WRITTEN: u64 = 1 << 1;
    const PAGE_IS_FILE: u64 = 1 << 2;
    const PAGE_IS_PRESENT: u64 = 1 << 3;
    const PAGE_IS_SWAPPED: u64 = 1 << 4;
    const PM_SCAN_WP_MATCHING: u64 = 1 << 0;
    const PM_SCAN_CHECK_WPASYNC: u64 = 1 << 1;

    const UFFD_API: u64 = 0xAA;
    const UFFD_USER_MODE_ONLY: libc::c_long = 1;
    const UFFD_FEATURE_WP_UNPOPULATED: u64 = 1 << 13;
    const UFFD_FEATURE_WP_ASYNC: u64 = 1 << 15;
    const UFFDIO_API: u64 = 0xC018_AA3F;
    const UFFDIO_REGISTER: u64 = 0xC020_AA00;
    const UFFDIO_WRITEPROTECT: u64 = 0xC018_AA06;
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

    #[derive(Copy, Clone)]
    struct PmScanFilter {
        flags: u64,
        cat_inverted: u64,
        cat_mask: u64,
        cat_anyof: u64,
        ret_mask: u64,
    }

    fn pagemap_scan_ioctl(
        pagemap: &File,
        start: usize,
        len: usize,
        filter: PmScanFilter,
        regions: &mut [PageRegion],
    ) -> Result<usize, std::io::Error> {
        // Cap per-ioctl `vec_len` to 512 (Linux's internal `PAGEMAP_WALK_SIZE`
        // batch buffer). Empirically verified on Linux 6.18.58 WSL2: passing
        // `vec_len > 512` when >512 regions match returns all regions in one
        // call while leaving `arg.walk_end` at the 512-entry boundary, causing
        // callers looping on `walk_end < end` to double-count the tail!
        const MAX_SAFE_VEC_LEN: usize = 512;
        let batch_len = regions.len().min(MAX_SAFE_VEC_LEN);
        let mut cursor = start as u64;
        let end = (start + len) as u64;
        let mut total_pages = 0usize;
        while cursor < end {
            let mut arg = PmScanArg {
                size: core::mem::size_of::<PmScanArg>() as u64,
                flags: filter.flags,
                start: cursor,
                end,
                walk_end: 0,
                vec: regions.as_mut_ptr() as u64,
                vec_len: batch_len as u64,
                max_pages: 0,
                category_inverted: filter.cat_inverted,
                category_mask: filter.cat_mask,
                category_anyof_mask: filter.cat_anyof,
                return_mask: filter.ret_mask,
            };
            // SAFETY: Valid pagemap fd and initialized `PmScanArg` + output slice.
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
            for r in &regions[..n] {
                total_pages += ((r.end - r.start) as usize) / PAGE_SIZE;
            }
            if arg.walk_end <= cursor {
                break;
            }
            cursor = arg.walk_end;
        }
        Ok(total_pages)
    }

    fn open_async_wp_uffd() -> Result<(OwnedFd, u64), std::io::Error> {
        let flags = (libc::O_CLOEXEC | libc::O_NONBLOCK) as libc::c_long | UFFD_USER_MODE_ONLY;
        // SAFETY: Valid `SYS_userfaultfd` syscall arguments.
        let fd = unsafe { libc::syscall(libc::SYS_userfaultfd, flags) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: Kernel returned a fresh valid fd.
        let owned = unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) };

        // Probe available features first, then request WP_ASYNC (+ WP_UNPOPULATED if supported).
        let mut probe = UffdioApi {
            api: UFFD_API,
            features: 0,
            ioctls: 0,
        };
        // SAFETY: Valid uffd fd and `UffdioApi` struct.
        let rc = unsafe {
            libc::ioctl(
                owned.as_raw_fd(),
                UFFDIO_API as libc::Ioctl,
                &mut probe as *mut UffdioApi,
            )
        };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let avail = probe.features;
        if (avail & UFFD_FEATURE_WP_ASYNC) == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                format!("kernel lacks UFFD_FEATURE_WP_ASYNC (features={avail:#x})"),
            ));
        }

        // Open a second fd to enable `UFFD_FEATURE_WP_ASYNC` cleanly (UFFDIO_API can only be called once per fd).
        // SAFETY: Valid `SYS_userfaultfd` syscall arguments.
        let fd2 = unsafe { libc::syscall(libc::SYS_userfaultfd, flags) };
        if fd2 < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: Fresh valid fd.
        let owned2 = unsafe { OwnedFd::from_raw_fd(fd2 as libc::c_int) };
        let req_features = UFFD_FEATURE_WP_ASYNC | (avail & UFFD_FEATURE_WP_UNPOPULATED);
        let mut api = UffdioApi {
            api: UFFD_API,
            features: req_features,
            ioctls: 0,
        };
        // SAFETY: Valid uffd fd and `UffdioApi` struct.
        let rc2 = unsafe {
            libc::ioctl(
                owned2.as_raw_fd(),
                UFFDIO_API as libc::Ioctl,
                &mut api as *mut UffdioApi,
            )
        };
        if rc2 < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok((owned2, req_features))
    }

    fn uffd_register_and_arm_wp(
        uffd: &OwnedFd,
        ptr: *mut u8,
        len: usize,
    ) -> Result<(), std::io::Error> {
        let mut reg = UffdioRegister {
            range: UffdioRange {
                start: ptr as u64,
                len: len as u64,
            },
            mode: UFFDIO_REGISTER_MODE_WP,
            ioctls: 0,
        };
        // SAFETY: Valid uffd fd and mapped address range.
        if unsafe {
            libc::ioctl(
                uffd.as_raw_fd(),
                UFFDIO_REGISTER as libc::Ioctl,
                &mut reg as *mut UffdioRegister,
            )
        } < 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let mut wp = UffdioWriteprotect {
            range: UffdioRange {
                start: ptr as u64,
                len: len as u64,
            },
            mode: UFFDIO_WRITEPROTECT_MODE_WP,
        };
        // SAFETY: Valid uffd fd and registered address range.
        if unsafe {
            libc::ioctl(
                uffd.as_raw_fd(),
                UFFDIO_WRITEPROTECT as libc::Ioctl,
                &mut wp as *mut UffdioWriteprotect,
            )
        } < 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn bench_linux_pagemap_scan_and_uffd_wp() {
        println!("\n========================================================================");
        println!("BENCH 6B: Linux 6.7+ PAGEMAP_SCAN & Async UFFD-WP Incremental Dirty Tracking");
        println!("========================================================================");

        let tmp = TempDirGuard::new("pmscan");
        let pagemap = File::open("/proc/self/pagemap").expect("open /proc/self/pagemap");

        let file_dirty_filter = PmScanFilter {
            flags: 0,
            cat_inverted: PAGE_IS_FILE,
            cat_mask: PAGE_IS_FILE,
            cat_anyof: PAGE_IS_PRESENT | PAGE_IS_SWAPPED,
            ret_mask: PAGE_IS_PRESENT | PAGE_IS_SWAPPED,
        };
        let wp_inc_filter = PmScanFilter {
            flags: PM_SCAN_WP_MATCHING | PM_SCAN_CHECK_WPASYNC,
            cat_inverted: 0,
            cat_mask: PAGE_IS_WRITTEN,
            cat_anyof: 0,
            ret_mask: PAGE_IS_WRITTEN,
        };

        // 1. Compare /proc/self/pagemap pread vs PAGEMAP_SCAN ioctl on MAP_PRIVATE file tables (5% dirty).
        let probe_map = MmapRegion::map_private_anon(PAGE_SIZE * 4);
        let mut regions = vec![PageRegion::default(); 4096];
        match pagemap_scan_ioctl(
            &pagemap,
            probe_map.ptr as usize,
            PAGE_SIZE * 4,
            file_dirty_filter,
            &mut regions,
        ) {
            Err(e) => {
                println!("[SKIP] PAGEMAP_SCAN ioctl unsupported on this kernel: {e}");
                return;
            }
            Ok(_) => {
                println!("[SUPPORTED] PAGEMAP_SCAN ioctl available on /proc/self/pagemap.");
            }
        }

        println!(
            "\n--- Initial Dirty-Page Scan: /proc/self/pagemap pread vs PAGEMAP_SCAN (MAP_PRIVATE file, 5% dirty) ---"
        );
        println!(
            "{:<10} | {:>8} | {:>14} | {:>14} | {:>10}",
            "Table Size", "Pages", "pread (us)", "PM_SCAN (us)", "Speedup"
        );
        for &mb in &[4usize, 16, 64] {
            let len = mb * 1024 * 1024;
            let pages = len / PAGE_SIZE;
            let p = tmp.path.join(format!("pms_{mb}m.bin"));
            let mut f = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(true)
                .open(&p)
                .unwrap();
            let block = vec![0x33u8; 1024 * 1024];
            for _ in 0..mb {
                f.write_all(&block).unwrap();
            }
            f.sync_data().unwrap();
            let mut m = MmapRegion::map_private_file(&f, len);
            for pg in (0..pages).step_by(20) {
                m.as_mut_slice()[pg * PAGE_SIZE] = 0x77;
            }
            let expected = pages.div_ceil(20);
            let mut dirty_idx = Vec::with_capacity(pages);
            let mut reg_buf = vec![PageRegion::default(); pages];

            // Verify both return the exact same dirty count.
            let (pread_cnt, _, _) = scan_pagemap(&pagemap, m.ptr as usize, pages, &mut dirty_idx);
            let scan_cnt = pagemap_scan_ioctl(
                &pagemap,
                m.ptr as usize,
                len,
                file_dirty_filter,
                &mut reg_buf,
            )
            .unwrap();
            assert_eq!(pread_cnt, expected);
            assert_eq!(scan_cnt, expected);

            let mut pread_us = [0.0f64; 5];
            let mut scan_us = [0.0f64; 5];
            for i in 0..5 {
                let t0 = Instant::now();
                let (c, _, _) = scan_pagemap(&pagemap, m.ptr as usize, pages, &mut dirty_idx);
                black_box(c);
                pread_us[i] = t0.elapsed().as_nanos() as f64 / 1000.0;

                let t1 = Instant::now();
                let c2 = pagemap_scan_ioctl(
                    &pagemap,
                    m.ptr as usize,
                    len,
                    file_dirty_filter,
                    &mut reg_buf,
                )
                .unwrap();
                black_box(c2);
                scan_us[i] = t1.elapsed().as_nanos() as f64 / 1000.0;
            }
            let p_med = median_f64(&mut pread_us);
            let s_med = median_f64(&mut scan_us);
            println!(
                "{:<10} | {:>8} | {:>14.1} | {:>14.1} | {:>9.2}x",
                format!("{mb} MiB"),
                pages,
                p_med,
                s_med,
                p_med / s_med
            );
        }

        // 2. Async UFFD-WP (zero fault-handler thread!) + PAGEMAP_SCAN incremental multi-pass dirty tracking.
        let (uffd, _features) = match open_async_wp_uffd() {
            Ok((fd, features)) => {
                println!(
                    "\n[SUPPORTED] userfaultfd(UFFD_USER_MODE_ONLY) + UFFD_FEATURE_WP_ASYNC enabled (features={features:#x})."
                );
                (fd, features)
            }
            Err(e) => {
                println!("\n[SKIP] Async UFFD-WP unavailable: {e}");
                return;
            }
        };

        // Check whether MAP_PRIVATE file-backed mappings accept UFFDIO_REGISTER_MODE_WP on this kernel!
        {
            let fp = tmp.path.join("uffd_file_probe.bin");
            let mut f = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(true)
                .open(&fp)
                .unwrap();
            f.write_all(&vec![0x44u8; PAGE_SIZE * 16]).unwrap();
            f.sync_data().unwrap();
            let mut fm = MmapRegion::map_private_file(&f, PAGE_SIZE * 16);
            match uffd_register_and_arm_wp(&uffd, fm.ptr, fm.len) {
                Ok(()) => {
                    // Verify multi-pass incremental tracking on MAP_PRIVATE file mapping!
                    fm.as_mut_slice()[0] = 0x55;
                    fm.as_mut_slice()[3 * PAGE_SIZE] = 0x55;
                    let mut rb = vec![PageRegion::default(); 64];
                    let p1 = pagemap_scan_ioctl(
                        &pagemap,
                        fm.ptr as usize,
                        fm.len,
                        wp_inc_filter,
                        &mut rb,
                    )
                    .unwrap();
                    fm.as_mut_slice()[7 * PAGE_SIZE] = 0x66;
                    let p2 = pagemap_scan_ioctl(
                        &pagemap,
                        fm.ptr as usize,
                        fm.len,
                        wp_inc_filter,
                        &mut rb,
                    )
                    .unwrap();
                    let p3 = pagemap_scan_ioctl(
                        &pagemap,
                        fm.ptr as usize,
                        fm.len,
                        wp_inc_filter,
                        &mut rb,
                    )
                    .unwrap();
                    assert_eq!((p1, p2, p3), (2, 1, 0));
                    println!(
                        "[VERIFIED] Async UFFD-WP + PAGEMAP_SCAN incremental tracking works on MAP_PRIVATE file mappings (Pass1={p1}, Pass2={p2}, Pass3={p3})."
                    );
                }
                Err(e) => {
                    println!(
                        "[NOTE] UFFDIO_REGISTER_MODE_WP on MAP_PRIVATE file mapping returned error: {e} (measuring anonymous private tables below)."
                    );
                }
            }
        }

        // Benchmark async UFFD-WP on 16 MiB anonymous MAP_PRIVATE region (matching freshly allocated table chunks & guest memory):
        // (a) Multi-pass verification + atomic scan+re-arm latency across 0%, 1%, 5%, 25% dirty.
        // (b) First-write fault cost on a WP-armed page (resolved in-kernel, no user handler).
        let len_16m = 16 * 1024 * 1024usize;
        let pages_16m = len_16m / PAGE_SIZE; // 4096
        let mut anon = MmapRegion::map_private_anon(len_16m);
        // Pre-populate all pages so we isolate WP-fault cost from demand-zero allocation.
        for pg in 0..pages_16m {
            anon.as_mut_slice()[pg * PAGE_SIZE] = 0x11;
        }
        uffd_register_and_arm_wp(&uffd, anon.ptr, anon.len)
            .expect("uffd register + WP arm on 16 MiB anonymous mapping");

        let mut rb = vec![PageRegion::default(); pages_16m];
        // Clean pass must report 0 pages.
        let p0 = pagemap_scan_ioctl(
            &pagemap,
            anon.ptr as usize,
            anon.len,
            wp_inc_filter,
            &mut rb,
        )
        .unwrap();
        assert_eq!(p0, 0);

        // Pass 1: dirty 5% (every 20th page = 205 pages).
        for pg in (0..pages_16m).step_by(20) {
            anon.as_mut_slice()[pg * PAGE_SIZE] = 0x22;
        }
        let p1 = pagemap_scan_ioctl(
            &pagemap,
            anon.ptr as usize,
            anon.len,
            wp_inc_filter,
            &mut rb,
        )
        .unwrap();
        assert_eq!(p1, pages_16m.div_ceil(20));

        // Pass 2: dirty ONLY 1% disjoint pages (pages 1, 101, 201, ... = 41 pages).
        for pg in (1..pages_16m).step_by(100) {
            anon.as_mut_slice()[pg * PAGE_SIZE] = 0x33;
        }
        let p2 = pagemap_scan_ioctl(
            &pagemap,
            anon.ptr as usize,
            anon.len,
            wp_inc_filter,
            &mut rb,
        )
        .unwrap();
        assert_eq!(p2, (pages_16m - 1).div_ceil(100));

        // Pass 3: 0 writes -> must report 0 pages!
        let p3 = pagemap_scan_ioctl(
            &pagemap,
            anon.ptr as usize,
            anon.len,
            wp_inc_filter,
            &mut rb,
        )
        .unwrap();
        assert_eq!(p3, 0);
        println!(
            "[VERIFIED] Async UFFD-WP multi-pass incremental tracking on 16 MiB anon (Pass0={p0}, Pass1={p1}, Pass2={p2}, Pass3={p3})."
        );

        // Measure in-kernel WP-clear first-write cost (1024 pages, 3 trials).
        let mut wp_fault_ns = [0.0f64; TRIALS];
        for s in &mut wp_fault_ns {
            // Re-arm all pages clean first.
            let _ = pagemap_scan_ioctl(
                &pagemap,
                anon.ptr as usize,
                anon.len,
                wp_inc_filter,
                &mut rb,
            )
            .unwrap();
            let t0 = Instant::now();
            for pg in 0..1024 {
                anon.as_mut_slice()[pg * PAGE_SIZE] = 0x88;
            }
            *s = t0.elapsed().as_nanos() as f64 / 1024.0;
        }
        let wp_fault_med = median_f64(&mut wp_fault_ns);
        println!(
            "Async UFFD-WP in-kernel first-write fault cost (16 MiB anon, 1024 pages): {:.1} ns/page",
            wp_fault_med
        );

        // Measure atomic incremental scan + re-arm latency on 16 MiB across 0%, 1%, 5%, 25% dirty.
        println!(
            "\n--- Atomic Incremental Scan + Re-Arm (16 MiB anon, 4096 pages, PAGEMAP_SCAN + WP_MATCHING) ---"
        );
        println!(
            "{:<10} | {:>12} | {:>18} | {:>14}",
            "Dirty %", "Dirty Pages", "Scan+ReArm (us)", "ns / total pg"
        );
        for &(label, step) in &[("0%", 0usize), ("1%", 100), ("5%", 20), ("25%", 4)] {
            // Reset clean first.
            let _ = pagemap_scan_ioctl(
                &pagemap,
                anon.ptr as usize,
                anon.len,
                wp_inc_filter,
                &mut rb,
            )
            .unwrap();

            let mut us_samples = [0.0f64; 5];
            let mut reported = 0usize;
            for s in &mut us_samples {
                if step > 0 {
                    for pg in (0..pages_16m).step_by(step) {
                        anon.as_mut_slice()[pg * PAGE_SIZE] = 0xAA;
                    }
                }
                let t0 = Instant::now();
                reported = pagemap_scan_ioctl(
                    &pagemap,
                    anon.ptr as usize,
                    anon.len,
                    wp_inc_filter,
                    &mut rb,
                )
                .unwrap();
                *s = t0.elapsed().as_nanos() as f64 / 1000.0;
            }
            let med_us = median_f64(&mut us_samples);
            println!(
                "{:<10} | {:>12} | {:>18.1} | {:>14.2}",
                label,
                reported,
                med_us,
                (med_us * 1000.0) / (pages_16m as f64)
            );
        }
    }
}

// ===========================================================================
// Benchmark 7: Memory Footprint (Bytes/Dentry, Bytes/Task, Burst Residual)
// ===========================================================================

fn bench_footprint() {
    println!("\n========================================================================");
    println!("BENCH 7: Memory Footprint & Post-Burst Header Residual");
    println!("========================================================================");

    // 7A. Bytes per Dentry breakdown
    let dentry_header = core::mem::size_of::<Header>(); // 4
    let dentry_cold = core::mem::size_of::<DentryCold>(); // 24
    let dentry_pin_dense = core::mem::size_of::<AtomicU32>(); // 4
    let dentry_pin_pad = core::mem::size_of::<CachePadded<AtomicU32>>(); // 64
    let dentry_seq = core::mem::size_of::<SeqLock>(); // 4
    let dentry_lock_dense = core::mem::size_of::<RowLock>(); // 4
    let dentry_lock_pad = core::mem::size_of::<CachePadded<RowLock>>(); // 64
    let dentry_meta = core::mem::size_of::<DentryMeta>(); // 24
    let dentry_name = core::mem::size_of::<InlineName>(); // 48
    let dentry_chain_next = core::mem::size_of::<AtomicHandle<Dentry>>(); // 8

    let tbl_dentry_dense_fs = dentry_header
        + dentry_cold
        + dentry_pin_dense
        + dentry_seq
        + dentry_lock_dense
        + dentry_meta
        + dentry_name
        + dentry_chain_next;
    let tbl_dentry_pad_fs = dentry_header
        + dentry_cold
        + dentry_pin_pad
        + dentry_seq
        + dentry_lock_pad
        + dentry_meta
        + dentry_name
        + dentry_chain_next;
    // Per-directory AtomicCellMap adds ~27B/entry at 60% load factor (16B slot / 0.6)
    // plus BucketBlockHeader overhead for directory rows.
    let arc_dentry_inline = core::mem::size_of::<ArcDentry>() + 16; // +16B Arc strong/weak counts
    // Plus heap String (~16B avg name) + HashMap entry in parent (~48B incl. String key + Arc val + control byte @ ~70% load)
    let arc_dentry_est_total = arc_dentry_inline + 16 + 48;

    println!("\n--- Bytes per Dentry ---");
    println!(
        "  Table (dense hot cols + per-FS ChainedHashTable):   {} B/row (Header={}B, Cold={}B, Pin={}B, Seq={}B, Lock={}B, Meta={}B, Name={}B, HashNext={}B)",
        tbl_dentry_dense_fs,
        dentry_header,
        dentry_cold,
        dentry_pin_dense,
        dentry_seq,
        dentry_lock_dense,
        dentry_meta,
        dentry_name,
        dentry_chain_next
    );
    println!(
        "  Table (padded pin+lock + per-FS ChainedHashTable):  {} B/row (Pin={}B, Lock={}B)",
        tbl_dentry_pad_fs, dentry_pin_pad, dentry_lock_pad
    );
    println!(
        "  Table (dense + per-dir AtomicCellMap @ 60% load):   ~{} B/row (+~27B amortized bucket slot)",
        tbl_dentry_dense_fs - dentry_chain_next + 27
    );
    println!(
        "  Arc<RwLock<DentryNode>> baseline:                   {} B struct+Arc + ~64 B String/parent-HashMap = ~{} B/row (+ empty child HashMap alloc on dirs)",
        arc_dentry_inline, arc_dentry_est_total
    );

    // 7B. Bytes per Task breakdown
    let task_header = core::mem::size_of::<Header>(); // 4
    let task_meta = core::mem::size_of::<TaskRowMeta>(); // 32
    let task_own = core::mem::size_of::<OwnershipWord>(); // 4
    let task_restart = core::mem::size_of::<RestartRecord>(); // 48
    let task_lock_dense = core::mem::size_of::<RowLock>(); // 4
    let task_lock_pad = core::mem::size_of::<CachePadded<RowLock>>(); // 64
    let tbl_task_dense = task_header + task_meta + task_own + task_restart + task_lock_dense;
    let tbl_task_pad = task_header + task_meta + task_own + task_restart + task_lock_pad;
    let arc_task_size = core::mem::size_of::<RwLock<ArcTaskNode>>() + 16;

    println!("\n--- Bytes per Task ---");
    println!(
        "  Table (dense lock):   {} B/row (Header={}B, Meta={}B, Ownership={}B, RestartRec={}B, Lock={}B)",
        tbl_task_dense, task_header, task_meta, task_own, task_restart, task_lock_dense
    );
    println!(
        "  Table (padded lock):  {} B/row (Lock={}B)",
        tbl_task_pad, task_lock_pad
    );
    println!(
        "  Arc<RwLock<Task>>:    {} B/row (without restart record or signal/fs sub-locks)",
        arc_task_size
    );

    // 7C. Header bytes left after a 100,000-row create-and-delete burst
    println!("\n--- Header Bytes After 100,000-Row Create-and-Delete Burst ---");
    let burst_n = 100_000usize;
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();

    // Case 1: 100% deleted
    {
        let table: Table<Dentry> = Table::new(Arc::clone(&domain), TableConfig::default());
        let mut handles = Vec::with_capacity(burst_n);
        for _ in 0..burst_n {
            handles.push(table.alloc(&thread).unwrap());
        }
        let peak = table.stats();
        for h in handles {
            assert!(table.free(&thread, h));
        }
        table.flush_for_snapshot(&mut thread);
        let after = table.stats();
        let dir_bytes = after.directory_entries * core::mem::size_of::<ChunkDirEntry>();
        println!(
            "  100% freed (100,000 -> 0 live): peak header={} B ({} chunks) -> after flush header={} B ({} chunks), ChunkDir residual={} B ({} entries * {} B)",
            peak.header_bytes,
            peak.present_chunks,
            after.header_bytes,
            after.present_chunks,
            dir_bytes,
            after.directory_entries,
            core::mem::size_of::<ChunkDirEntry>()
        );
    }

    // Case 2: 99% deleted leaving 1,000 clustered survivors (first 1,000 rows)
    {
        let table: Table<Dentry> = Table::new(Arc::clone(&domain), TableConfig::default());
        let mut handles = Vec::with_capacity(burst_n);
        for _ in 0..burst_n {
            handles.push(table.alloc(&thread).unwrap());
        }
        let peak = table.stats();
        for &h in &handles[1_000..] {
            assert!(table.free(&thread, h));
        }
        table.flush_for_snapshot(&mut thread);
        let after = table.stats();
        let dir_bytes = after.directory_entries * core::mem::size_of::<ChunkDirEntry>();
        println!(
            "  99% freed, 1,000 clustered survivors: peak header={} B ({} chunks) -> after flush header={} B ({} chunks), ChunkDir={} B",
            peak.header_bytes,
            peak.present_chunks,
            after.header_bytes,
            after.present_chunks,
            dir_bytes
        );
    }

    // Case 3: 99% deleted leaving 1,000 evenly scattered survivors (every 100th row)
    {
        let table: Table<Dentry> = Table::new(Arc::clone(&domain), TableConfig::default());
        let mut handles = Vec::with_capacity(burst_n);
        for _ in 0..burst_n {
            handles.push(table.alloc(&thread).unwrap());
        }
        let peak = table.stats();
        for (i, &h) in handles.iter().enumerate() {
            if !i.is_multiple_of(100) {
                assert!(table.free(&thread, h));
            }
        }
        table.flush_for_snapshot(&mut thread);
        let after = table.stats();
        let dir_bytes = after.directory_entries * core::mem::size_of::<ChunkDirEntry>();
        println!(
            "  99% freed, 1,000 scattered survivors (1/100): peak header={} B ({} chunks) -> after flush header={} B ({} chunks), ChunkDir={} B",
            peak.header_bytes,
            peak.present_chunks,
            after.header_bytes,
            after.present_chunks,
            dir_bytes
        );
    }
}

fn main() {
    let _host = bench_host();
    println!("rvisor-kernel-table Spike 1 Benchmarks");
    println!(
        "Host OS/arch: {} / {}, available_parallelism={}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        thread::available_parallelism().map_or(0, |n| n.get())
    );
    println!(
        "Thread counts: {:?} (64 threads omitted on 32-thread host)",
        THREAD_COUNTS
    );

    bench_path_walk();
    bench_create_unlink_and_neighbours();
    bench_fd_lookup_pin();
    bench_fork_process_tree();
    bench_dense_vs_padded_throughput();
    #[cfg(target_os = "linux")]
    {
        linux_backing::bench_dense_vs_padded_clone_pages();
        linux_backing::bench_linux_table_backing();
        linux_backing::bench_linux_pagemap_scan_and_uffd_wp();
    }
    bench_footprint();
}
