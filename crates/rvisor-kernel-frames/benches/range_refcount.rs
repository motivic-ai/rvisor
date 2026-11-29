//! Reproducible `--release` benchmark comparing range-refcount representations
//! for `rvisor-kernel-frames`:
//!
//! 1. `RangeMapVec (prod)`: `rvisor_kernel_frames::RangeRefCounts` (inline single-run
//!    fast path + sorted coalesced `Vec<RefRun>` + stack-buffered `TempRuns` splits)
//! 2. `RangeMapBTree`: inline single-run fast path + coalesced `BTreeMap<u32, (u32, u32)>`
//! 3. `SparseChunked`: 64-page chunked per-frame `u32` arrays (drops all-zero chunks)
//! 4. `SparseHashMap`: `HashMap<u32, u32>` per live page (removes zero entries)
//!
//! Run with:
//!   cargo bench -p rvisor-kernel-frames --bench range_refcount

use std::collections::{BTreeMap, HashMap};
use std::hint::black_box;
use std::mem::size_of;
use std::time::Instant;

use rvisor_kernel_frames::{RangeRefCounts, RefRun};

trait RangeRefCounter {
    fn new(page_count: u32) -> Self;
    fn inc_range(&mut self, start: u32, len: u32);
    fn dec_range(&mut self, start: u32, len: u32) -> u32;
    fn is_range_resident(&self, start: u32, len: u32) -> bool;
    fn is_range_shared(&self, start: u32, len: u32) -> bool;
    fn live_pages(&self) -> u32;
    fn memory_bytes(&self) -> usize;
}

// ============================================================================
// Candidate A1 (Production): rvisor_kernel_frames::RangeRefCounts
// ============================================================================

impl RangeRefCounter for RangeRefCounts {
    #[inline]
    fn new(page_count: u32) -> Self {
        RangeRefCounts::new(page_count)
    }

    #[inline]
    fn inc_range(&mut self, start: u32, len: u32) {
        RangeRefCounts::inc_range(self, start, len).unwrap();
    }

    #[inline]
    fn dec_range(&mut self, start: u32, len: u32) -> u32 {
        RangeRefCounts::dec_range(self, start, len)
            .unwrap()
            .freed_pages
    }

    #[inline]
    fn is_range_resident(&self, start: u32, len: u32) -> bool {
        RangeRefCounts::is_range_resident(self, start, len)
    }

    #[inline]
    fn is_range_shared(&self, start: u32, len: u32) -> bool {
        RangeRefCounts::is_range_shared(self, start, len)
    }

    #[inline]
    fn live_pages(&self) -> u32 {
        RangeRefCounts::live_pages(self)
    }

    #[inline]
    fn memory_bytes(&self) -> usize {
        RangeRefCounts::memory_bytes(self)
    }
}

// ============================================================================
// Candidate A2: RangeMapBTree (inline single-run + coalesced BTreeMap)
// ============================================================================

#[inline]
fn push_coalesced(vec: &mut Vec<RefRun>, run: RefRun) {
    if let Some(last) = vec.last_mut()
        && last.end() == run.start
        && last.refs == run.refs
    {
        last.len += run.len;
        return;
    }
    vec.push(run);
}

enum BTreeStorage {
    Empty,
    Single(RefRun),
    Multi(BTreeMap<u32, (u32, u32)>),
}

struct RangeMapBTree {
    storage: BTreeStorage,
    live: u32,
}

impl RangeMapBTree {
    fn promote_to_multi(&mut self) -> &mut BTreeMap<u32, (u32, u32)> {
        let existing = match &mut self.storage {
            BTreeStorage::Multi(_) => {
                let BTreeStorage::Multi(m) = &mut self.storage else {
                    unreachable!()
                };
                return m;
            }
            BTreeStorage::Empty => None,
            BTreeStorage::Single(r) => Some(*r),
        };
        let mut m = BTreeMap::new();
        if let Some(r) = existing {
            m.insert(r.start, (r.len, r.refs));
        }
        self.storage = BTreeStorage::Multi(m);
        let BTreeStorage::Multi(m) = &mut self.storage else {
            unreachable!()
        };
        m
    }

    fn normalize(&mut self) {
        if let BTreeStorage::Multi(m) = &self.storage {
            if m.is_empty() {
                self.storage = BTreeStorage::Empty;
            } else if m.len() == 1 {
                let (&start, &(len, refs)) = m.iter().next().unwrap();
                self.storage = BTreeStorage::Single(RefRun { start, len, refs });
            }
        }
    }

    fn apply_delta_btree(
        map: &mut BTreeMap<u32, (u32, u32)>,
        start: u32,
        len: u32,
        delta: i32,
    ) -> u32 {
        let end = start + len;
        let mut overlapping: Vec<RefRun> = Vec::new();
        if let Some((&k, &(l, refs))) = map.range(..=start).next_back()
            && k + l > start
        {
            overlapping.push(RefRun {
                start: k,
                len: l,
                refs,
            });
        }
        for (&k, &(l, refs)) in map.range((start + 1)..end) {
            overlapping.push(RefRun {
                start: k,
                len: l,
                refs,
            });
        }

        for r in &overlapping {
            map.remove(&r.start);
        }

        let mut to_insert: Vec<RefRun> = Vec::with_capacity(overlapping.len() + 2);
        let mut freed = 0u32;

        for r in overlapping {
            let r_start = r.start;
            let r_end = r.end();
            if r_start < start {
                push_coalesced(
                    &mut to_insert,
                    RefRun {
                        start: r_start,
                        len: start - r_start,
                        refs: r.refs,
                    },
                );
            }
            let ov_start = r_start.max(start);
            let ov_end = r_end.min(end);
            let ov_len = ov_end - ov_start;
            let new_refs = (r.refs as i64 + delta as i64) as u32;
            if new_refs == 0 {
                freed += ov_len;
            } else {
                push_coalesced(
                    &mut to_insert,
                    RefRun {
                        start: ov_start,
                        len: ov_len,
                        refs: new_refs,
                    },
                );
            }
            if r_end > end {
                push_coalesced(
                    &mut to_insert,
                    RefRun {
                        start: end,
                        len: r_end - end,
                        refs: r.refs,
                    },
                );
            }
        }

        if let Some(first) = to_insert.first_mut()
            && let Some((&lk, &(ll, lrefs))) = map.range(..first.start).next_back()
            && lk + ll == first.start
            && lrefs == first.refs
        {
            map.remove(&lk);
            first.start = lk;
            first.len += ll;
        }

        if let Some(last) = to_insert.last_mut()
            && let Some(&(rl, rrefs)) = map.get(&last.end())
            && rrefs == last.refs
        {
            let rk = last.end();
            map.remove(&rk);
            last.len += rl;
        }

        for r in to_insert {
            map.insert(r.start, (r.len, r.refs));
        }

        freed
    }
}

impl RangeRefCounter for RangeMapBTree {
    fn new(page_count: u32) -> Self {
        if page_count == 0 {
            Self {
                storage: BTreeStorage::Empty,
                live: 0,
            }
        } else {
            Self {
                storage: BTreeStorage::Single(RefRun {
                    start: 0,
                    len: page_count,
                    refs: 1,
                }),
                live: page_count,
            }
        }
    }

    fn inc_range(&mut self, start: u32, len: u32) {
        if len == 0 {
            return;
        }
        if let BTreeStorage::Single(r) = &mut self.storage
            && r.start == start
            && r.len == len
        {
            r.refs += 1;
            return;
        }
        let m = self.promote_to_multi();
        Self::apply_delta_btree(m, start, len, 1);
        self.normalize();
    }

    fn dec_range(&mut self, start: u32, len: u32) -> u32 {
        if len == 0 {
            return 0;
        }
        if let BTreeStorage::Single(r) = &mut self.storage {
            if r.start == start && r.len == len {
                r.refs -= 1;
                if r.refs == 0 {
                    self.storage = BTreeStorage::Empty;
                    self.live = 0;
                    return len;
                }
                return 0;
            }
            if r.refs == 1 && start == r.start {
                r.start += len;
                r.len -= len;
                self.live -= len;
                if r.len == 0 {
                    self.storage = BTreeStorage::Empty;
                }
                return len;
            }
            if r.refs == 1 && start + len == r.end() {
                r.len -= len;
                self.live -= len;
                if r.len == 0 {
                    self.storage = BTreeStorage::Empty;
                }
                return len;
            }
        }
        let m = self.promote_to_multi();
        let freed = Self::apply_delta_btree(m, start, len, -1);
        self.live -= freed;
        self.normalize();
        freed
    }

    fn is_range_resident(&self, start: u32, len: u32) -> bool {
        if len == 0 {
            return true;
        }
        let end = start + len;
        match &self.storage {
            BTreeStorage::Empty => false,
            BTreeStorage::Single(r) => r.start <= start && end <= r.end(),
            BTreeStorage::Multi(m) => {
                let mut cursor = match m.range(..=start).next_back() {
                    Some((&k, &(l, _))) if k + l > start => k + l,
                    _ => return false,
                };
                while cursor < end {
                    if let Some(&(l, _)) = m.get(&cursor) {
                        cursor += l;
                    } else {
                        return false;
                    }
                }
                true
            }
        }
    }

    fn is_range_shared(&self, start: u32, len: u32) -> bool {
        if len == 0 {
            return false;
        }
        let end = start + len;
        match &self.storage {
            BTreeStorage::Empty => false,
            BTreeStorage::Single(r) => r.refs > 1 && r.start < end && start < r.end(),
            BTreeStorage::Multi(m) => {
                if let Some((&k, &(l, refs))) = m.range(..=start).next_back()
                    && k + l > start
                    && refs > 1
                {
                    return true;
                }
                for (_, &(_, refs)) in m.range((start + 1)..end) {
                    if refs > 1 {
                        return true;
                    }
                }
                false
            }
        }
    }

    fn live_pages(&self) -> u32 {
        self.live
    }

    fn memory_bytes(&self) -> usize {
        size_of::<Self>()
            + match &self.storage {
                BTreeStorage::Empty | BTreeStorage::Single(_) => 0,
                BTreeStorage::Multi(m) => {
                    if m.is_empty() {
                        0
                    } else {
                        let est_leaves = m.len().div_ceil(8).max(1);
                        let est_internal = if est_leaves > 1 {
                            est_leaves.div_ceil(8)
                        } else {
                            0
                        };
                        est_leaves * 168 + est_internal * 264
                    }
                }
            }
    }
}

// ============================================================================
// Candidate B1: SparseChunked (64-page chunks of u32, drops all-zero chunks)
// ============================================================================

const CHUNK_PAGES: usize = 64;

struct Chunk {
    counts: [u32; CHUNK_PAGES],
    live: u32,
}

struct SparseChunked {
    chunks: Vec<Option<Box<Chunk>>>,
    live: u32,
}

impl RangeRefCounter for SparseChunked {
    fn new(page_count: u32) -> Self {
        let num_chunks = (page_count as usize).div_ceil(CHUNK_PAGES);
        let mut chunks = Vec::with_capacity(num_chunks);
        let mut rem = page_count as usize;
        for _ in 0..num_chunks {
            let take = rem.min(CHUNK_PAGES);
            let mut counts = [0u32; CHUNK_PAGES];
            for c in &mut counts[..take] {
                *c = 1;
            }
            chunks.push(Some(Box::new(Chunk {
                counts,
                live: take as u32,
            })));
            rem -= take;
        }
        Self {
            chunks,
            live: page_count,
        }
    }

    fn inc_range(&mut self, start: u32, len: u32) {
        let end = (start + len) as usize;
        let mut p = start as usize;
        while p < end {
            let ci = p / CHUNK_PAGES;
            let off = p % CHUNK_PAGES;
            let take = (end - p).min(CHUNK_PAGES - off);
            let chunk = self.chunks[ci].as_deref_mut().unwrap();
            for c in &mut chunk.counts[off..off + take] {
                *c += 1;
            }
            p += take;
        }
    }

    fn dec_range(&mut self, start: u32, len: u32) -> u32 {
        let end = (start + len) as usize;
        let mut p = start as usize;
        let mut freed = 0u32;
        while p < end {
            let ci = p / CHUNK_PAGES;
            let off = p % CHUNK_PAGES;
            let take = (end - p).min(CHUNK_PAGES - off);
            let mut drop_chunk = false;
            if let Some(chunk) = self.chunks[ci].as_deref_mut() {
                for c in &mut chunk.counts[off..off + take] {
                    *c -= 1;
                    if *c == 0 {
                        chunk.live -= 1;
                        freed += 1;
                    }
                }
                if chunk.live == 0 {
                    drop_chunk = true;
                }
            }
            if drop_chunk {
                self.chunks[ci] = None;
            }
            p += take;
        }
        self.live -= freed;
        freed
    }

    fn is_range_resident(&self, start: u32, len: u32) -> bool {
        let end = (start + len) as usize;
        let mut p = start as usize;
        while p < end {
            let ci = p / CHUNK_PAGES;
            let off = p % CHUNK_PAGES;
            let take = (end - p).min(CHUNK_PAGES - off);
            let Some(chunk) = self.chunks.get(ci).and_then(|c| c.as_deref()) else {
                return false;
            };
            if chunk.counts[off..off + take].contains(&0) {
                return false;
            }
            p += take;
        }
        true
    }

    fn is_range_shared(&self, start: u32, len: u32) -> bool {
        let end = (start + len) as usize;
        let mut p = start as usize;
        while p < end {
            let ci = p / CHUNK_PAGES;
            let off = p % CHUNK_PAGES;
            let take = (end - p).min(CHUNK_PAGES - off);
            if let Some(chunk) = self.chunks.get(ci).and_then(|c| c.as_deref())
                && chunk.counts[off..off + take].iter().any(|&c| c > 1)
            {
                return true;
            }
            p += take;
        }
        false
    }

    fn live_pages(&self) -> u32 {
        self.live
    }

    fn memory_bytes(&self) -> usize {
        let live_chunks = self.chunks.iter().filter(|c| c.is_some()).count();
        size_of::<Self>()
            + self.chunks.capacity() * size_of::<Option<Box<Chunk>>>()
            + live_chunks * size_of::<Chunk>()
    }
}

// ============================================================================
// Candidate B2: SparseHashMap (HashMap<u32, u32>, removes zero entries)
// ============================================================================

struct SparseHashMap {
    map: HashMap<u32, u32>,
}

impl RangeRefCounter for SparseHashMap {
    fn new(page_count: u32) -> Self {
        let mut map = HashMap::with_capacity(page_count as usize);
        for p in 0..page_count {
            map.insert(p, 1);
        }
        Self { map }
    }

    fn inc_range(&mut self, start: u32, len: u32) {
        for p in start..(start + len) {
            *self.map.get_mut(&p).unwrap() += 1;
        }
    }

    fn dec_range(&mut self, start: u32, len: u32) -> u32 {
        let mut freed = 0u32;
        for p in start..(start + len) {
            let entry = self.map.get_mut(&p).unwrap();
            *entry -= 1;
            if *entry == 0 {
                self.map.remove(&p);
                freed += 1;
            }
        }
        freed
    }

    fn is_range_resident(&self, start: u32, len: u32) -> bool {
        (start..(start + len)).all(|p| self.map.contains_key(&p))
    }

    fn is_range_shared(&self, start: u32, len: u32) -> bool {
        (start..(start + len)).any(|p| self.map.get(&p).copied().unwrap_or(0) > 1)
    }

    fn live_pages(&self) -> u32 {
        self.map.len() as u32
    }

    fn memory_bytes(&self) -> usize {
        let slots = if self.map.capacity() == 0 {
            0
        } else {
            (self.map.capacity() * 8 / 7).next_power_of_two().max(4)
        };
        size_of::<Self>() + slots * (size_of::<(u32, u32)>() + 1)
    }
}

// ============================================================================
// Benchmark runner
// ============================================================================

fn bench_ns<F: FnMut()>(iters: u64, mut f: F) -> f64 {
    for _ in 0..(iters / 10).max(5) {
        f();
    }
    let start = Instant::now();
    for _ in 0..iters {
        f();
    }
    start.elapsed().as_nanos() as f64 / iters as f64
}

fn run_memory_report<T: RangeRefCounter>(name: &str) {
    let e1 = T::new(1);
    let e16 = T::new(16);
    let mut e4096 = T::new(4096);
    e4096.inc_range(0, 4096);
    let mem_16m_shared = e4096.memory_bytes();

    // 16 MiB shared -> unmap all but 1 page (page 2048 survives)
    e4096.dec_range(0, 2048);
    e4096.dec_range(2049, 2047);
    e4096.dec_range(0, 2048);
    e4096.dec_range(2049, 2047);
    assert_eq!(e4096.live_pages(), 1);
    let mem_16m_1page = e4096.memory_bytes();

    // 16 MiB with 16 scattered CoW single-page holes
    let mut e_cow16 = T::new(4096);
    for i in 0..16 {
        e_cow16.dec_range(i * 256, 1);
    }
    let mem_16m_16holes = e_cow16.memory_bytes();

    // 16 MiB checkerboard (every even page unmapped => 2048 runs)
    let mut e_checker = T::new(4096);
    for p in (0..4096).step_by(2) {
        e_checker.dec_range(p, 1);
    }
    assert_eq!(e_checker.live_pages(), 2048);
    let mem_16m_checker = e_checker.memory_bytes();

    println!(
        "| {:<18} | {:>7} B | {:>7} B | {:>9} B | {:>9} B | {:>9} B | {:>9} B |",
        name,
        e1.memory_bytes(),
        e16.memory_bytes(),
        mem_16m_shared,
        mem_16m_1page,
        mem_16m_16holes,
        mem_16m_checker,
    );
}

fn run_perf_report<T: RangeRefCounter>(name: &str) {
    // 1. 16 MiB whole-extent fork + release (inc_range + dec_range on 4096 pages)
    let mut e_fork = T::new(4096);
    let t_fork_16m = bench_ns(20_000, || {
        e_fork.inc_range(0, 4096);
        let freed = e_fork.dec_range(0, 4096);
        black_box(freed);
    });

    // 2. 16 MiB shared -> unmap all but 1 page (page 2048) -> release last page
    let t_16m_to_1 = bench_ns(2_000, || {
        let mut e = T::new(4096);
        e.inc_range(0, 4096);
        e.dec_range(0, 2048);
        e.dec_range(2049, 2047);
        e.dec_range(0, 2048);
        e.dec_range(2049, 2047);
        black_box(e.is_range_resident(2048, 1));
        e.dec_range(2048, 1);
        let freed = e.dec_range(2048, 1);
        black_box(freed);
    });

    // 3. 256-page split / merge / partial-unmap cycle
    let mut e_split = T::new(256);
    let t_split_merge = bench_ns(50_000, || {
        e_split.inc_range(0, 256);
        e_split.dec_range(64, 128);
        e_split.inc_range(64, 128);
        let freed = e_split.dec_range(0, 256);
        black_box(freed);
    });

    // 4. Realistic 16 MiB CoW burst: fork 16 MiB, break 64 scattered pages, then unmap both
    let t_cow64 = bench_ns(2_000, || {
        let mut e = T::new(4096);
        e.inc_range(0, 4096);
        for i in 0..64u32 {
            let p = (i.wrapping_mul(61) + 7) % 4096;
            e.dec_range(p, 1);
        }
        for i in 0..64u32 {
            let p = (i.wrapping_mul(61) + 7) % 4096;
            e.inc_range(p, 1);
        }
        e.dec_range(0, 4096);
        let freed = e.dec_range(0, 4096);
        black_box(freed);
    });

    // 5. Worst-case fragmentation: 4096 pages, unmap all even pages then odd pages (4096 ops)
    let t_checker_4096 = bench_ns(100, || {
        let mut e = T::new(4096);
        let mut total_freed = 0u32;
        for p in (0..4096).step_by(2) {
            total_freed += e.dec_range(p, 1);
        }
        for p in (1..4096).step_by(2) {
            total_freed += e.dec_range(p, 1);
        }
        black_box(total_freed);
    });

    // 6. Hot-path residency check (1 page & 64 pages) on unfragmented 16 MiB extent
    let e_hot_clean = T::new(4096);
    let t_res_clean = bench_ns(500_000, || {
        black_box(e_hot_clean.is_range_resident(black_box(2048), 1));
    });
    let t_res_64p = bench_ns(200_000, || {
        black_box(e_hot_clean.is_range_resident(black_box(1024), 64));
    });

    // 7. Hot-path residency check (1 page) on checkerboard-fragmented 16 MiB extent (2048 runs)
    let mut e_hot_frag = T::new(4096);
    for p in (0..4096).step_by(2) {
        e_hot_frag.dec_range(p, 1);
    }
    let t_res_frag = bench_ns(500_000, || {
        black_box(e_hot_frag.is_range_resident(black_box(2049), 1));
    });

    // 8. CoW check (`is_range_shared`, 1 page) on unfragmented shared 16 MiB extent
    let mut e_shared = T::new(4096);
    e_shared.inc_range(0, 4096);
    let t_shared_clean = bench_ns(500_000, || {
        black_box(e_shared.is_range_shared(black_box(2048), 1));
    });

    println!(
        "| {:<18} | {:>8.1} | {:>9.1} | {:>8.1} | {:>9.1} | {:>9.1} | {:>6.2} | {:>7.2} | {:>6.2} | {:>6.2} |",
        name,
        t_fork_16m,
        t_16m_to_1,
        t_split_merge,
        t_cow64,
        t_checker_4096 / 1000.0,
        t_res_clean,
        t_res_64p,
        t_res_frag,
        t_shared_clean,
    );
}

fn main() {
    println!("=== Memory Overhead (bytes) ===");
    println!(
        "| {:<18} | {:>9} | {:>9} | {:>11} | {:>11} | {:>11} | {:>11} |",
        "Design", "1p live", "16p live", "16M shared", "16M->1p", "16M 16hole", "16M check"
    );
    println!(
        "|--------------------|----------:|----------:|------------:|------------:|------------:|------------:|"
    );
    run_memory_report::<RangeRefCounts>("RangeMapVec (prod)");
    run_memory_report::<RangeMapBTree>("RangeMapBTree");
    run_memory_report::<SparseChunked>("SparseChunked");
    run_memory_report::<SparseHashMap>("SparseHashMap");

    println!();
    println!("=== Latency (ns/op; Check4096 in us/full-cycle of 4096 unmaps) ===");
    println!(
        "| {:<18} | {:>8} | {:>9} | {:>8} | {:>9} | {:>9} | {:>6} | {:>7} | {:>6} | {:>6} |",
        "Design",
        "Fork16M",
        "16M->1p",
        "Split256",
        "CoW64",
        "Check(us)",
        "Res1p",
        "Res64p",
        "ResFrg",
        "Shr1p"
    );
    println!(
        "|--------------------|---------:|----------:|---------:|----------:|----------:|-------:|--------:|-------:|-------:|"
    );
    run_perf_report::<RangeRefCounts>("RangeMapVec (prod)");
    run_perf_report::<RangeMapBTree>("RangeMapBTree");
    run_perf_report::<SparseChunked>("SparseChunked");
    run_perf_report::<SparseHashMap>("SparseHashMap");
}
