#![forbid(unsafe_code)]

//! Benchmark comparing three VMA lookup structures for `rvisor-kernel-mm`
//! across realistic address-space VMA counts (`N = 16, 64, 256, 1024`):
//!
//! 1. **`TableListScan`:** Intrusive sorted doubly-linked list stored directly
//!    in `rvisor-kernel-table` (`ListHead<Mapping>` + `ContainerGuardedColumn`
//!    + `OwnerColumn`), zero extra per-AddressSpace index memory.
//! 2. **`SortedVec`:** Compact sorted `Vec<VmaEntry>` (`32 B/entry`) mirroring
//!    `Table<Mapping>` rows with binary-search (`partition_point`) lookup and
//!    reverse gap scan for top-down `mmap`.
//! 3. **`BTreeMap`:** `BTreeMap<u64, VmaEntry>` keyed by `start` VA with
//!    `.range(..=addr).next_back()` lookup.
//!
//! Run with:
//! `cargo bench -p rvisor-kernel-mm --bench vma_lookup`

use core::hint::black_box;
use core::mem::size_of;
use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use rvisor_kernel_arch::arm64::ARM64_LAYOUT;
use rvisor_kernel_core::kind::{AddressSpace, Mapping};
use rvisor_kernel_core::{Host, HostError, HostRegion, LockLevel, Prot, RegionId, init_host};
use rvisor_kernel_table::{
    ContainerGuardedColumn, GuardedColumn, Handle, ListHead, ListLinks, LockColumn, OwnerColumn,
    QuiescenceDomain, RegisteredThread, RowReadGuard, RowWriteGuard, Table, TableConfig, TableSet,
    define_plain,
};

// ---------------------------------------------------------------------------
// 100% safe page-aligned MockHost for benchmarking Table<Mapping>
// ---------------------------------------------------------------------------

#[repr(C, align(4096))]
struct AtomicPage([AtomicU8; 4096]);

impl AtomicPage {
    fn new_zeroed() -> Self {
        Self([const { AtomicU8::new(0) }; 4096])
    }
}

struct BenchHost {
    next_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, Arc<Vec<AtomicPage>>>>,
}

impl BenchHost {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
        }
    }
}

impl Host for BenchHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let page_count = len.div_ceil(4096);
        let actual_len = page_count * 4096;
        let mut pages = Vec::with_capacity(page_count);
        for _ in 0..page_count {
            pages.push(AtomicPage::new_zeroed());
        }
        let arc = Arc::new(pages);
        let base = arc.as_ptr().expose_provenance();
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, arc);
        Ok(HostRegion {
            id,
            base,
            len: actual_len,
        })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(&self, _: u64, _: u64, _: usize) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions
            .lock()
            .unwrap()
            .remove(&region)
            .map(|_| ())
            .ok_or(HostError::NotFound)
    }

    fn discard_pages(&self, _: RegionId, _: usize, _: usize) -> Result<(), HostError> {
        Err(HostError::Unsupported)
    }

    fn dirty_pages(
        &self,
        _: RegionId,
        _: usize,
        _: usize,
        out: &mut [u64],
    ) -> Result<usize, HostError> {
        out.fill(0);
        Ok(0)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        buf.fill(0x5A);
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        0
    }

    fn boottime_nanos(&self) -> u64 {
        0
    }

    fn realtime_nanos(&self) -> u64 {
        0
    }

    fn write_console(&self, _: &[u8]) {}
}

fn ensure_host() {
    static HOST: OnceLock<BenchHost> = OnceLock::new();
    let h = HOST.get_or_init(BenchHost::new);
    let _ = init_host(h);
}

// ---------------------------------------------------------------------------
// Table-backed VMA row definition
// ---------------------------------------------------------------------------

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct BenchVmaRow {
        start: u64,
        len: u64,
        prot: u8,
        kind: u8,
        _pad: u16,
        flags: u32,
    }
}

#[derive(Copy, Clone, Debug)]
struct VmaEntry {
    start: u64,
    end: u64,
    _handle: Handle<Mapping>,
    prot: u8,
    _kind: u8,
    _pad: u16,
    _flags: u32,
}

const _: () = {
    assert!(size_of::<VmaEntry>() == 32);
};

// ---------------------------------------------------------------------------
// Candidate 1: TableListScan
// ---------------------------------------------------------------------------

struct TableListFixture {
    as_table: Table<AddressSpace>,
    as_lock: LockColumn<AddressSpace>,
    as_head: GuardedColumn<AddressSpace, ListHead<Mapping>>,
    map_table: Table<Mapping>,
    map_owner: OwnerColumn<Mapping, AddressSpace>,
    map_links: ContainerGuardedColumn<AddressSpace, Mapping, ListLinks<Mapping>>,
    map_row: ContainerGuardedColumn<AddressSpace, Mapping, BenchVmaRow>,
    as_handle: Handle<AddressSpace>,
}

impl TableListFixture {
    fn new(thread: &RegisteredThread, ranges: &[(u64, u64)]) -> Self {
        let q = QuiescenceDomain::new();
        let set = TableSet::new(q);
        let as_table = set.create_table::<AddressSpace>(TableConfig::small());
        let as_lock = as_table
            .add_padded_lock_column(LockLevel::AddressSpaceMapping)
            .unwrap();
        let as_head = as_table
            .add_guarded_column::<ListHead<Mapping>>(as_lock.domain())
            .unwrap();

        let map_table = set.create_table::<Mapping>(TableConfig::default());
        let map_owner = map_table.add_owner_column(&as_lock).unwrap();
        let map_links = map_table
            .add_container_guarded_column::<AddressSpace, ListLinks<Mapping>>(&as_lock)
            .unwrap();
        let map_row = map_table
            .add_container_guarded_column::<AddressSpace, BenchVmaRow>(&as_lock)
            .unwrap();

        let mut as_draft = as_table.alloc_draft(thread).unwrap();
        as_head.init(&mut as_draft, ListHead::empty());
        let as_handle = as_draft.publish();

        let mut guard = as_lock.write(&as_table, as_handle).unwrap();
        let mut head = *guard.read(&as_head);
        for &(start, len) in ranges {
            let mut d = map_table.alloc_draft(thread).unwrap();
            map_links.init(&mut d, ListLinks::unlinked());
            map_row.init(
                &mut d,
                BenchVmaRow {
                    start,
                    len,
                    prot: Prot::READ.0 | Prot::WRITE.0,
                    kind: 1,
                    _pad: 0,
                    flags: 0x22,
                },
            );
            let h = d.publish();
            head.push_back_container(&mut guard, &map_owner, &map_table, &map_links, h);
        }
        *guard.write(&as_head) = head;
        drop(guard);

        Self {
            as_table,
            as_lock,
            as_head,
            map_table,
            map_owner,
            map_links,
            map_row,
            as_handle,
        }
    }

    #[inline]
    fn lookup_locked(&self, guard: &RowReadGuard<'_, AddressSpace>, addr: u64) -> Option<u8> {
        let head = guard.read(&self.as_head);
        let mut cur = head.head;
        while cur.is_valid() {
            let row = self
                .map_row
                .read(guard, &self.map_owner, &self.map_table, cur);
            if addr < row.start {
                return None;
            }
            if addr < row.start + row.len {
                return Some(row.prot);
            }
            let links = self
                .map_links
                .read(guard, &self.map_owner, &self.map_table, cur);
            cur = links.next;
        }
        None
    }

    #[inline]
    fn find_top_down_gap_locked(
        &self,
        guard: &RowReadGuard<'_, AddressSpace>,
        ceiling: u64,
        floor: u64,
        len: u64,
    ) -> Option<u64> {
        let head = guard.read(&self.as_head);
        let mut cur = head.tail;
        let mut candidate_end = ceiling;
        while cur.is_valid() {
            let row = self
                .map_row
                .read(guard, &self.map_owner, &self.map_table, cur);
            if row.start < ceiling {
                let row_end = row.start + row.len;
                if row_end <= candidate_end && candidate_end - row_end >= len {
                    return Some(candidate_end - len);
                }
                candidate_end = candidate_end.min(row.start);
                if candidate_end < floor + len {
                    return None;
                }
            }
            let links = self
                .map_links
                .read(guard, &self.map_owner, &self.map_table, cur);
            cur = links.prev;
        }
        if candidate_end >= floor && candidate_end - floor >= len {
            Some(candidate_end - len)
        } else {
            None
        }
    }

    fn insert_sorted(
        &self,
        guard: &mut RowWriteGuard<'_, AddressSpace>,
        thread: &RegisteredThread,
        start: u64,
        len: u64,
    ) -> Handle<Mapping> {
        let mut d = self.map_table.alloc_draft(thread).unwrap();
        self.map_links.init(&mut d, ListLinks::unlinked());
        self.map_row.init(
            &mut d,
            BenchVmaRow {
                start,
                len,
                prot: Prot::READ.0 | Prot::WRITE.0,
                kind: 1,
                _pad: 0,
                flags: 0x22,
            },
        );
        let h = d.publish();
        self.map_owner
            .attach(guard, &self.map_table, h)
            .expect("attach");

        let mut head = *guard.read(&self.as_head);
        let mut prev = Handle::INVALID;
        let mut cur = head.head;
        while cur.is_valid() {
            let row = *self
                .map_row
                .try_read_from_write(guard, &self.map_owner, &self.map_table, cur)
                .unwrap();
            if row.start > start {
                break;
            }
            prev = cur;
            cur = self
                .map_links
                .try_read_from_write(guard, &self.map_owner, &self.map_table, cur)
                .unwrap()
                .next;
        }

        {
            let l = self
                .map_links
                .write(guard, &self.map_owner, &self.map_table, h);
            l.prev = prev;
            l.next = cur;
        }
        if prev.is_valid() {
            self.map_links
                .write(guard, &self.map_owner, &self.map_table, prev)
                .next = h;
        } else {
            head.head = h;
        }
        if cur.is_valid() {
            self.map_links
                .write(guard, &self.map_owner, &self.map_table, cur)
                .prev = h;
        } else {
            head.tail = h;
        }
        head.len += 1;
        *guard.write(&self.as_head) = head;
        h
    }

    fn remove(
        &self,
        guard: &mut RowWriteGuard<'_, AddressSpace>,
        thread: &RegisteredThread,
        h: Handle<Mapping>,
    ) {
        let mut head = *guard.read(&self.as_head);
        head.remove_container(guard, &self.map_owner, &self.map_table, &self.map_links, h);
        *guard.write(&self.as_head) = head;
        self.map_table.free(thread, h);
    }
}

// ---------------------------------------------------------------------------
// Candidate 2: SortedVec
// ---------------------------------------------------------------------------

struct SortedVecIndex {
    entries: Vec<VmaEntry>,
}

impl SortedVecIndex {
    fn from_ranges(ranges: &[(u64, u64)]) -> Self {
        let entries = ranges
            .iter()
            .enumerate()
            .map(|(i, &(start, len))| VmaEntry {
                start,
                end: start + len,
                _handle: Handle::from_raw_parts(i as u32, 1),
                prot: Prot::READ.0 | Prot::WRITE.0,
                _kind: 1,
                _pad: 0,
                _flags: 0x22,
            })
            .collect();
        Self { entries }
    }

    #[inline]
    fn lookup(&self, addr: u64) -> Option<u8> {
        let idx = self.entries.partition_point(|e| e.end <= addr);
        let entry = self.entries.get(idx)?;
        if addr >= entry.start {
            Some(entry.prot)
        } else {
            None
        }
    }

    #[inline]
    fn find_top_down_gap(&self, ceiling: u64, floor: u64, len: u64) -> Option<u64> {
        let mut idx = self.entries.partition_point(|e| e.start < ceiling);
        let mut candidate_end = ceiling;
        while idx > 0 {
            idx -= 1;
            let e = self.entries[idx];
            if e.end <= candidate_end && candidate_end - e.end >= len {
                return Some(candidate_end - len);
            }
            candidate_end = candidate_end.min(e.start);
            if candidate_end < floor + len {
                return None;
            }
        }
        if candidate_end >= floor && candidate_end - floor >= len {
            Some(candidate_end - len)
        } else {
            None
        }
    }

    #[inline]
    fn insert(&mut self, entry: VmaEntry) {
        let idx = self.entries.partition_point(|e| e.start < entry.start);
        self.entries.insert(idx, entry);
    }

    #[inline]
    fn remove_by_start(&mut self, start: u64) {
        if let Ok(idx) = self.entries.binary_search_by_key(&start, |e| e.start) {
            self.entries.remove(idx);
        }
    }

    fn heap_bytes(&self) -> usize {
        size_of::<Self>() + self.entries.capacity() * size_of::<VmaEntry>()
    }
}

// ---------------------------------------------------------------------------
// Candidate 3: BTreeMap
// ---------------------------------------------------------------------------

struct BTreeIndex {
    entries: BTreeMap<u64, VmaEntry>,
}

impl BTreeIndex {
    fn from_ranges(ranges: &[(u64, u64)]) -> Self {
        let mut entries = BTreeMap::new();
        for (i, &(start, len)) in ranges.iter().enumerate() {
            entries.insert(
                start,
                VmaEntry {
                    start,
                    end: start + len,
                    _handle: Handle::from_raw_parts(i as u32, 1),
                    prot: Prot::READ.0 | Prot::WRITE.0,
                    _kind: 1,
                    _pad: 0,
                    _flags: 0x22,
                },
            );
        }
        Self { entries }
    }

    #[inline]
    fn lookup(&self, addr: u64) -> Option<u8> {
        let (_, entry) = self.entries.range(..=addr).next_back()?;
        if addr < entry.end {
            Some(entry.prot)
        } else {
            None
        }
    }

    #[inline]
    fn find_top_down_gap(&self, ceiling: u64, floor: u64, len: u64) -> Option<u64> {
        let mut candidate_end = ceiling;
        for (_, e) in self.entries.range(..ceiling).rev() {
            if e.end <= candidate_end && candidate_end - e.end >= len {
                return Some(candidate_end - len);
            }
            candidate_end = candidate_end.min(e.start);
            if candidate_end < floor + len {
                return None;
            }
        }
        if candidate_end >= floor && candidate_end - floor >= len {
            Some(candidate_end - len)
        } else {
            None
        }
    }

    #[inline]
    fn insert(&mut self, entry: VmaEntry) {
        self.entries.insert(entry.start, entry);
    }

    #[inline]
    fn remove_by_start(&mut self, start: u64) {
        self.entries.remove(&start);
    }

    fn est_bytes(&self) -> usize {
        // Rust BTreeMap B=6: ~11 keys/node average ~75% fill (~8 entries/node),
        // each leaf node holds 11 keys (8B) + 11 vals (32B) + header (~24B) = ~464B.
        let nodes = self.entries.len().div_ceil(8).max(1);
        size_of::<Self>() + nodes * 464
    }
}

// ---------------------------------------------------------------------------
// Deterministic xorshift64 PRNG and benchmark harness
// ---------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

fn build_vma_ranges(n: usize) -> Vec<(u64, u64)> {
    // Spread VMAs with realistic 64 KiB stride (16 KiB VMA + 48 KiB gap)
    // starting at 0x1000_0000 inside ARM64_LAYOUT.user_mappable.
    let base = 0x0000_0000_1000_0000u64;
    let stride = 0x1_0000u64; // 64 KiB
    let len = 0x4000u64; // 16 KiB
    (0..n).map(|i| (base + (i as u64) * stride, len)).collect()
}

fn bench_ns(iters: usize, mut f: impl FnMut()) -> f64 {
    // Warmup
    for _ in 0..(iters / 10).max(100) {
        f();
    }
    let t0 = Instant::now();
    for _ in 0..iters {
        f();
    }
    let dt = t0.elapsed();
    (dt.as_nanos() as f64) / (iters as f64)
}

fn main() {
    ensure_host();

    let sizes = [16usize, 64, 256, 1024];
    let trials = 3;

    println!(
        "vma_lookup benchmark (3-trial median, ns/op; {} = ARM64_LAYOUT.default_mmap_top)",
        format_args!("{:#x}", ARM64_LAYOUT.default_mmap_top)
    );
    println!(
        "{:<6} | {:<14} | {:>11} | {:>11} | {:>11} | {:>11} | {:>10}",
        "N", "Candidate", "RandLook", "Hot8Look", "TopDownGap", "Ins+Rem", "ExtraBytes"
    );
    println!(
        "{:-<6}-+-{:-<14}-+-{:-<11}-+-{:-<11}-+-{:-<11}-+-{:-<11}-+-{:-<10}",
        "", "", "", "", "", "", ""
    );

    for &n in &sizes {
        let ranges = build_vma_ranges(n);
        let mut rng = Rng(0xDEAD_BEEF_CAFE_0000 ^ (n as u64));

        // 4096 random lookup queries (mix of hits and misses).
        let rand_queries: Vec<u64> = (0..4096)
            .map(|_| {
                let idx = (rng.next() as usize) % n;
                let (s, l) = ranges[idx];
                if (rng.next() & 7) == 0 {
                    s + l + 4096 // gap miss
                } else {
                    s + (rng.next() % l) // hit
                }
            })
            .collect();

        // Hot working-set queries (8 VMAs near the end, mimicking stack/heap/code).
        let hot_queries: Vec<u64> = (0..4096)
            .map(|_| {
                let idx = n - 1 - ((rng.next() as usize) % 8.min(n));
                let (s, l) = ranges[idx];
                s + (rng.next() % l)
            })
            .collect();

        let ceiling = ranges.last().unwrap().0 + ranges.last().unwrap().1 + 0x2000;
        let floor = ARM64_LAYOUT.user_mappable.start;
        // Insert/remove target sits in the middle gap between VMA n/2 and n/2+1.
        let mid_start = ranges[n / 2].0 + ranges[n / 2].1 + 0x1000;
        let mid_len = 0x2000u64;

        let lookup_iters = if n <= 256 { 200_000 } else { 50_000 };
        let mut_iters = if n <= 256 { 50_000 } else { 10_000 };

        // --- TableListScan ---
        let mut tl_rand = Vec::with_capacity(trials);
        let mut tl_hot = Vec::with_capacity(trials);
        let mut tl_gap = Vec::with_capacity(trials);
        let mut tl_ins = Vec::with_capacity(trials);
        let q = QuiescenceDomain::new();
        let thread = q.register();
        let tl = TableListFixture::new(&thread, &ranges);
        for _ in 0..trials {
            let guard = tl.as_lock.read(&tl.as_table, tl.as_handle).unwrap();
            let mut qi = 0usize;
            tl_rand.push(bench_ns(lookup_iters, || {
                let addr = rand_queries[qi & 4095];
                qi += 1;
                black_box(tl.lookup_locked(&guard, black_box(addr)));
            }));
            qi = 0;
            tl_hot.push(bench_ns(lookup_iters, || {
                let addr = hot_queries[qi & 4095];
                qi += 1;
                black_box(tl.lookup_locked(&guard, black_box(addr)));
            }));
            tl_gap.push(bench_ns(lookup_iters.min(20_000), || {
                black_box(tl.find_top_down_gap_locked(&guard, black_box(ceiling), floor, 0x10000));
            }));
            drop(guard);

            let mut wguard = tl.as_lock.write(&tl.as_table, tl.as_handle).unwrap();
            tl_ins.push(bench_ns(mut_iters.min(10_000), || {
                let h = tl.insert_sorted(&mut wguard, &thread, mid_start, mid_len);
                tl.remove(&mut wguard, &thread, h);
            }));
            drop(wguard);
        }
        tl_rand.sort_by(f64::total_cmp);
        tl_hot.sort_by(f64::total_cmp);
        tl_gap.sort_by(f64::total_cmp);
        tl_ins.sort_by(f64::total_cmp);

        println!(
            "{:<6} | {:<14} | {:>11.2} | {:>11.2} | {:>11.2} | {:>11.2} | {:>10} | spread rand=[{:.2}..{:.2}]",
            n,
            "TableListScan",
            tl_rand[1],
            tl_hot[1],
            tl_gap[1],
            tl_ins[1],
            0,
            tl_rand[0],
            tl_rand[2]
        );

        // --- SortedVec ---
        let mut sv = SortedVecIndex::from_ranges(&ranges);
        let sv_bytes = sv.heap_bytes();
        let mut sv_rand = Vec::with_capacity(trials);
        let mut sv_hot = Vec::with_capacity(trials);
        let mut sv_gap = Vec::with_capacity(trials);
        let mut sv_ins = Vec::with_capacity(trials);
        for _ in 0..trials {
            let mut qi = 0usize;
            sv_rand.push(bench_ns(lookup_iters, || {
                let addr = rand_queries[qi & 4095];
                qi += 1;
                black_box(sv.lookup(black_box(addr)));
            }));
            qi = 0;
            sv_hot.push(bench_ns(lookup_iters, || {
                let addr = hot_queries[qi & 4095];
                qi += 1;
                black_box(sv.lookup(black_box(addr)));
            }));
            sv_gap.push(bench_ns(lookup_iters, || {
                black_box(sv.find_top_down_gap(black_box(ceiling), floor, 0x10000));
            }));
            let entry = VmaEntry {
                start: mid_start,
                end: mid_start + mid_len,
                _handle: Handle::from_raw_parts(99999, 1),
                prot: Prot::READ.0 | Prot::WRITE.0,
                _kind: 1,
                _pad: 0,
                _flags: 0x22,
            };
            sv_ins.push(bench_ns(mut_iters, || {
                sv.insert(black_box(entry));
                sv.remove_by_start(black_box(mid_start));
            }));
        }
        sv_rand.sort_by(f64::total_cmp);
        sv_hot.sort_by(f64::total_cmp);
        sv_gap.sort_by(f64::total_cmp);
        sv_ins.sort_by(f64::total_cmp);

        println!(
            "{:<6} | {:<14} | {:>11.2} | {:>11.2} | {:>11.2} | {:>11.2} | {:>10} | spread rand=[{:.2}..{:.2}]",
            n,
            "SortedVec",
            sv_rand[1],
            sv_hot[1],
            sv_gap[1],
            sv_ins[1],
            sv_bytes,
            sv_rand[0],
            sv_rand[2]
        );

        // --- BTreeMap ---
        let mut bt = BTreeIndex::from_ranges(&ranges);
        let bt_bytes = bt.est_bytes();
        let mut bt_rand = Vec::with_capacity(trials);
        let mut bt_hot = Vec::with_capacity(trials);
        let mut bt_gap = Vec::with_capacity(trials);
        let mut bt_ins = Vec::with_capacity(trials);
        for _ in 0..trials {
            let mut qi = 0usize;
            bt_rand.push(bench_ns(lookup_iters, || {
                let addr = rand_queries[qi & 4095];
                qi += 1;
                black_box(bt.lookup(black_box(addr)));
            }));
            qi = 0;
            bt_hot.push(bench_ns(lookup_iters, || {
                let addr = hot_queries[qi & 4095];
                qi += 1;
                black_box(bt.lookup(black_box(addr)));
            }));
            bt_gap.push(bench_ns(lookup_iters, || {
                black_box(bt.find_top_down_gap(black_box(ceiling), floor, 0x10000));
            }));
            let entry = VmaEntry {
                start: mid_start,
                end: mid_start + mid_len,
                _handle: Handle::from_raw_parts(99999, 1),
                prot: Prot::READ.0 | Prot::WRITE.0,
                _kind: 1,
                _pad: 0,
                _flags: 0x22,
            };
            bt_ins.push(bench_ns(mut_iters, || {
                bt.insert(black_box(entry));
                bt.remove_by_start(black_box(mid_start));
            }));
        }
        bt_rand.sort_by(f64::total_cmp);
        bt_hot.sort_by(f64::total_cmp);
        bt_gap.sort_by(f64::total_cmp);
        bt_ins.sort_by(f64::total_cmp);

        println!(
            "{:<6} | {:<14} | {:>11.2} | {:>11.2} | {:>11.2} | {:>11.2} | {:>10} | spread rand=[{:.2}..{:.2}]",
            n,
            "BTreeMap",
            bt_rand[1],
            bt_hot[1],
            bt_gap[1],
            bt_ins[1],
            bt_bytes,
            bt_rand[0],
            bt_rand[2]
        );
    }
}
