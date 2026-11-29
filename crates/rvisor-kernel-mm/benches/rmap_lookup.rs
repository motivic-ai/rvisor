#![forbid(unsafe_code)]

//! Benchmark comparing three reverse-map (`rmap`) structures for `FileContent`
//! across realistic per-file mapper counts (`N = 1, 4, 16, 64, 256, 1024`):
//!
//! 1. **`UnsortedVec`:** Plain `Vec<RmapEntry>` with O(1) push, linear scan for
//!    overlap queries, and O(N) linear `swap_remove`.
//! 2. **`SortedPrunedVec`:** `Vec<RmapEntry>` sorted by `(file_page_start, as_handle, vma_handle)`
//!    with tracked `max_span_pages` to binary-search both left and right pruning bounds
//!    on range overlap queries (`[q_start, q_end)`).
//! 3. **`BTreePrunedMap`:** `BTreeMap<(u64, Handle<AddressSpace>, Handle<Mapping>), RmapEntry>`
//!    with tracked `max_span_pages` range pruning.
//!
//! Run with:
//! `cargo bench -p rvisor-kernel-mm --bench rmap_lookup`

use core::hint::black_box;
use core::mem::size_of;
use std::collections::BTreeMap;
use std::time::Instant;

use rvisor_kernel_core::kind::{AddressSpace, Mapping};
use rvisor_kernel_table::Handle;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct RmapEntry {
    as_handle: Handle<AddressSpace>,
    vma_handle: Handle<Mapping>,
    guest_start: u64,
    guest_len: u64,
    file_page_start: u64,
    file_page_end: u64,
    is_shared: bool,
}

impl RmapEntry {
    #[inline]
    fn key(&self) -> (u64, Handle<AddressSpace>, Handle<Mapping>) {
        (self.file_page_start, self.as_handle, self.vma_handle)
    }

    #[inline]
    fn span_pages(&self) -> u64 {
        self.file_page_end - self.file_page_start
    }

    #[inline]
    fn overlaps(&self, q_start: u64, q_end: u64) -> bool {
        self.file_page_start < q_end && self.file_page_end > q_start
    }
}

// ---------------------------------------------------------------------------
// Candidate 1: UnsortedVec
// ---------------------------------------------------------------------------

struct UnsortedVecRmap {
    entries: Vec<RmapEntry>,
}

impl UnsortedVecRmap {
    fn from_entries(entries: &[RmapEntry]) -> Self {
        Self {
            entries: entries.to_vec(),
        }
    }

    #[inline]
    fn count_overlapping(&self, q_start: u64, q_end: u64) -> usize {
        let mut count = 0usize;
        for e in &self.entries {
            if e.overlaps(q_start, q_end) {
                count += 1;
            }
        }
        count
    }

    #[inline]
    fn insert(&mut self, entry: RmapEntry) {
        self.entries.push(entry);
    }

    #[inline]
    fn remove(&mut self, as_h: Handle<AddressSpace>, vma_h: Handle<Mapping>) -> bool {
        if let Some(pos) = self
            .entries
            .iter()
            .position(|e| e.as_handle == as_h && e.vma_handle == vma_h)
        {
            self.entries.swap_remove(pos);
            true
        } else {
            false
        }
    }

    fn heap_bytes(&self) -> usize {
        size_of::<Self>() + self.entries.capacity() * size_of::<RmapEntry>()
    }
}

// ---------------------------------------------------------------------------
// Candidate 2: SortedPrunedVec
// ---------------------------------------------------------------------------

struct SortedPrunedVecRmap {
    entries: Vec<RmapEntry>,
    max_span_pages: u64,
}

impl SortedPrunedVecRmap {
    fn from_entries(entries: &[RmapEntry]) -> Self {
        let mut v = entries.to_vec();
        v.sort_by_key(RmapEntry::key);
        let max_span_pages = v.iter().map(RmapEntry::span_pages).max().unwrap_or(0);
        Self {
            entries: v,
            max_span_pages,
        }
    }

    #[inline]
    fn count_overlapping(&self, q_start: u64, q_end: u64) -> usize {
        if self.entries.is_empty() || q_start >= q_end {
            return 0;
        }
        let hi = self.entries.partition_point(|e| e.file_page_start < q_end);
        let lo_bound = q_start.saturating_sub(self.max_span_pages);
        let lo = self.entries[..hi].partition_point(|e| e.file_page_start < lo_bound);
        let mut count = 0usize;
        for e in &self.entries[lo..hi] {
            if e.file_page_end > q_start {
                count += 1;
            }
        }
        count
    }

    #[inline]
    fn insert(&mut self, entry: RmapEntry) {
        let key = entry.key();
        let pos = self.entries.partition_point(|e| e.key() < key);
        self.entries.insert(pos, entry);
        self.max_span_pages = self.max_span_pages.max(entry.span_pages());
    }

    #[inline]
    fn remove(
        &mut self,
        file_page_start: u64,
        as_h: Handle<AddressSpace>,
        vma_h: Handle<Mapping>,
    ) -> bool {
        let key = (file_page_start, as_h, vma_h);
        if let Ok(pos) = self.entries.binary_search_by_key(&key, RmapEntry::key) {
            let removed = self.entries.remove(pos);
            if removed.span_pages() == self.max_span_pages {
                self.max_span_pages = self
                    .entries
                    .iter()
                    .map(RmapEntry::span_pages)
                    .max()
                    .unwrap_or(0);
            }
            true
        } else {
            false
        }
    }

    fn heap_bytes(&self) -> usize {
        size_of::<Self>() + self.entries.capacity() * size_of::<RmapEntry>()
    }
}

// ---------------------------------------------------------------------------
// Candidate 3: BTreePrunedMap
// ---------------------------------------------------------------------------

type RmapKey = (u64, Handle<AddressSpace>, Handle<Mapping>);

struct BTreePrunedRmap {
    entries: BTreeMap<RmapKey, RmapEntry>,
    max_span_pages: u64,
}

impl BTreePrunedRmap {
    fn from_entries(entries: &[RmapEntry]) -> Self {
        let mut map = BTreeMap::new();
        let mut max_span_pages = 0u64;
        for &e in entries {
            max_span_pages = max_span_pages.max(e.span_pages());
            map.insert(e.key(), e);
        }
        Self {
            entries: map,
            max_span_pages,
        }
    }

    #[inline]
    fn count_overlapping(&self, q_start: u64, q_end: u64) -> usize {
        if self.entries.is_empty() || q_start >= q_end {
            return 0;
        }
        let lo_page = q_start.saturating_sub(self.max_span_pages);
        let lo_key = (lo_page, Handle::INVALID, Handle::INVALID);
        let hi_key = (q_end, Handle::INVALID, Handle::INVALID);
        let mut count = 0usize;
        for (_, e) in self.entries.range(lo_key..hi_key) {
            if e.file_page_end > q_start {
                count += 1;
            }
        }
        count
    }

    #[inline]
    fn insert(&mut self, entry: RmapEntry) {
        self.max_span_pages = self.max_span_pages.max(entry.span_pages());
        self.entries.insert(entry.key(), entry);
    }

    #[inline]
    fn remove(
        &mut self,
        file_page_start: u64,
        as_h: Handle<AddressSpace>,
        vma_h: Handle<Mapping>,
    ) -> bool {
        let key = (file_page_start, as_h, vma_h);
        if let Some(removed) = self.entries.remove(&key) {
            if removed.span_pages() == self.max_span_pages {
                self.max_span_pages = self
                    .entries
                    .values()
                    .map(RmapEntry::span_pages)
                    .max()
                    .unwrap_or(0);
            }
            true
        } else {
            false
        }
    }

    fn est_bytes(&self) -> usize {
        // BTreeMap B=6: ~8 entries/node avg, 11 keys (24B) + 11 vals (56B) + header (~24B) = ~904B/node.
        let nodes = self.entries.len().div_ceil(8).max(1);
        size_of::<Self>() + nodes * 904
    }
}

// ---------------------------------------------------------------------------
// Harness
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

fn build_entries(n: usize) -> Vec<RmapEntry> {
    // Mix of window mappings across a 1024-page (4 MiB) file, each mapping 8..32 pages,
    // mimicking multi-process shared library / large data file window mappings.
    let mut rng = Rng(0x5A5A_1234_ABCD_0001 ^ (n as u64));
    (0..n)
        .map(|i| {
            let start_page = rng.next() % 1000;
            let len_pages = 8 + (rng.next() % 25);
            RmapEntry {
                as_handle: Handle::from_raw_parts((i as u32) + 1, 1),
                vma_handle: Handle::from_raw_parts((i as u32) + 100, 1),
                guest_start: 0x1000_0000 + (i as u64) * 0x10_0000,
                guest_len: len_pages * 4096,
                file_page_start: start_page,
                file_page_end: start_page + len_pages,
                is_shared: (i & 1) == 0,
            }
        })
        .collect()
}

fn bench_ns(iters: usize, mut f: impl FnMut()) -> f64 {
    for _ in 0..(iters / 10).max(100) {
        f();
    }
    let t0 = Instant::now();
    for _ in 0..iters {
        f();
    }
    (t0.elapsed().as_nanos() as f64) / (iters as f64)
}

fn main() {
    let sizes = [1usize, 4, 16, 64, 256, 1024];
    let trials = 3;

    println!(
        "rmap_lookup benchmark (3-trial median, ns/op; 1024-page file with 8..32 page windows)"
    );
    println!(
        "{:<6} | {:<16} | {:>11} | {:>11} | {:>11} | {:>10}",
        "N", "Candidate", "Page1Query", "TruncTailQ", "Ins+Rem", "ExtraBytes"
    );
    println!(
        "{:-<6}-+-{:-<16}-+-{:-<11}-+-{:-<11}-+-{:-<11}-+-{:-<10}",
        "", "", "", "", "", ""
    );

    for &n in &sizes {
        let entries = build_entries(n);
        let mut rng = Rng(0xCAFE_BABE_9999 ^ (n as u64));
        let page_queries: Vec<u64> = (0..1024).map(|_| rng.next() % 1024).collect();
        let tail_start = 960u64;
        let probe_entry = RmapEntry {
            as_handle: Handle::from_raw_parts(999_999, 1),
            vma_handle: Handle::from_raw_parts(888_888, 1),
            guest_start: 0x4000_0000,
            guest_len: 16 * 4096,
            file_page_start: 512,
            file_page_end: 528,
            is_shared: true,
        };

        let q_iters = if n <= 64 { 200_000 } else { 40_000 };
        let mut_iters = if n <= 64 { 100_000 } else { 20_000 };

        // --- UnsortedVec ---
        let mut uv = UnsortedVecRmap::from_entries(&entries);
        let uv_bytes = uv.heap_bytes();
        let (mut uv_p1, mut uv_tr, mut uv_ir) = (Vec::new(), Vec::new(), Vec::new());
        for _ in 0..trials {
            let mut qi = 0usize;
            uv_p1.push(bench_ns(q_iters, || {
                let p = page_queries[qi & 1023];
                qi += 1;
                black_box(uv.count_overlapping(black_box(p), black_box(p + 1)));
            }));
            uv_tr.push(bench_ns(q_iters, || {
                black_box(uv.count_overlapping(black_box(tail_start), u64::MAX));
            }));
            uv_ir.push(bench_ns(mut_iters, || {
                uv.insert(black_box(probe_entry));
                black_box(uv.remove(probe_entry.as_handle, probe_entry.vma_handle));
            }));
        }
        uv_p1.sort_by(f64::total_cmp);
        uv_tr.sort_by(f64::total_cmp);
        uv_ir.sort_by(f64::total_cmp);
        println!(
            "{:<6} | {:<16} | {:>11.2} | {:>11.2} | {:>11.2} | {:>10} | spread p1=[{:.2}..{:.2}]",
            n, "UnsortedVec", uv_p1[1], uv_tr[1], uv_ir[1], uv_bytes, uv_p1[0], uv_p1[2]
        );

        // --- SortedPrunedVec ---
        let mut sv = SortedPrunedVecRmap::from_entries(&entries);
        let sv_bytes = sv.heap_bytes();
        let (mut sv_p1, mut sv_tr, mut sv_ir) = (Vec::new(), Vec::new(), Vec::new());
        for _ in 0..trials {
            let mut qi = 0usize;
            sv_p1.push(bench_ns(q_iters, || {
                let p = page_queries[qi & 1023];
                qi += 1;
                black_box(sv.count_overlapping(black_box(p), black_box(p + 1)));
            }));
            sv_tr.push(bench_ns(q_iters, || {
                black_box(sv.count_overlapping(black_box(tail_start), u64::MAX));
            }));
            sv_ir.push(bench_ns(mut_iters, || {
                sv.insert(black_box(probe_entry));
                black_box(sv.remove(
                    probe_entry.file_page_start,
                    probe_entry.as_handle,
                    probe_entry.vma_handle,
                ));
            }));
        }
        sv_p1.sort_by(f64::total_cmp);
        sv_tr.sort_by(f64::total_cmp);
        sv_ir.sort_by(f64::total_cmp);
        println!(
            "{:<6} | {:<16} | {:>11.2} | {:>11.2} | {:>11.2} | {:>10} | spread p1=[{:.2}..{:.2}]",
            n, "SortedPrunedVec", sv_p1[1], sv_tr[1], sv_ir[1], sv_bytes, sv_p1[0], sv_p1[2]
        );

        // --- BTreePrunedMap ---
        let mut bt = BTreePrunedRmap::from_entries(&entries);
        let bt_bytes = bt.est_bytes();
        let (mut bt_p1, mut bt_tr, mut bt_ir) = (Vec::new(), Vec::new(), Vec::new());
        for _ in 0..trials {
            let mut qi = 0usize;
            bt_p1.push(bench_ns(q_iters, || {
                let p = page_queries[qi & 1023];
                qi += 1;
                black_box(bt.count_overlapping(black_box(p), black_box(p + 1)));
            }));
            bt_tr.push(bench_ns(q_iters, || {
                black_box(bt.count_overlapping(black_box(tail_start), u64::MAX));
            }));
            bt_ir.push(bench_ns(mut_iters, || {
                bt.insert(black_box(probe_entry));
                black_box(bt.remove(
                    probe_entry.file_page_start,
                    probe_entry.as_handle,
                    probe_entry.vma_handle,
                ));
            }));
        }
        bt_p1.sort_by(f64::total_cmp);
        bt_tr.sort_by(f64::total_cmp);
        bt_ir.sort_by(f64::total_cmp);
        println!(
            "{:<6} | {:<16} | {:>11.2} | {:>11.2} | {:>11.2} | {:>10} | spread p1=[{:.2}..{:.2}]",
            n, "BTreePrunedMap", bt_p1[1], bt_tr[1], bt_ir[1], bt_bytes, bt_p1[0], bt_p1[2]
        );
    }
}
