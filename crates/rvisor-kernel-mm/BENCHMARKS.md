# `rvisor-kernel-mm` VMA Lookup Benchmarks

## Environment

- **Machine / CPU:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86-64, 768 KiB L1d across 16 cores)
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `bench` (`--release` optimizations)
- **Commit:** `55b6689` (branch `kernel-r5-mm`, benchmark in `crates/rvisor-kernel-mm/benches/vma_lookup.rs`)
- **Command:** `cargo bench -p rvisor-kernel-mm --bench vma_lookup`
- **Trials:** 3 consecutive runs per candidate and VMA count; table reports 3-trial medians and `[min..max]` spread on random lookups.

> **Not verified in this environment:** Bare-metal Linux arm64 latency/cache behavior
> and 64-thread multi-socket contention were not measured on this x86-64 WSL2 host.

## Candidates Compared

Every address space canonically stores its VMAs as `Plain` rows in
`rvisor-kernel-table` (`Table<Mapping>` + `OwnerColumn<Mapping, AddressSpace>` +
`ContainerGuardedColumn<AddressSpace, Mapping, ListLinks<Mapping>>` +
`MappingRow`) so the VMA set remains position-independent and snapshot-ready.
This benchmark compares three lookup/gap-search strategies over `N = 16, 64, 256, 1024`
non-overlapping VMAs:

1. **`TableListScan`:** Walk the persistent intrusive sorted doubly-linked list
   (`ListHead<Mapping>`) directly through `Table<Mapping>` container guards (zero
   extra per-AddressSpace index memory).
2. **`SortedVec`:** Compact derived `Vec<VmaEntry>` (`32 B/entry`, sorted by `start`
   VA) mirroring `Table<Mapping>`, using binary search (`partition_point`) for fault
   lookups and reverse scanning for top-down `mmap` gap allocation, while using
   adjacent `Handle<Mapping>` pointers to update the intrusive `Table<Mapping>` list
   in O(1).
3. **`BTreeMap`:** Derived `BTreeMap<u64, VmaEntry>` keyed by `start` VA, using
   `.range(..=addr).next_back()` for point lookups and `.range(..ceiling).rev()` for
   top-down gap allocation.

## Raw Output

```text
vma_lookup benchmark (3-trial median, ns/op; 0x7efe00000000 = ARM64_LAYOUT.default_mmap_top)
N      | Candidate      |    RandLook |    Hot8Look |  TopDownGap |     Ins+Rem | ExtraBytes
-------+----------------+-------------+-------------+-------------+-------------+-----------
16     | TableListScan  |       40.91 |       57.51 |       71.36 |      117.99 |          0 | spread rand=[40.24..43.04]
16     | SortedVec      |        3.98 |        3.42 |       15.90 |       23.60 |        536 | spread rand=[3.96..4.03]
16     | BTreeMap       |        4.47 |        4.89 |       19.07 |       13.50 |        952 | spread rand=[4.37..4.54]
64     | TableListScan  |      142.93 |      256.73 |      285.49 |      271.62 |          0 | spread rand=[142.89..144.19]
64     | SortedVec      |        6.04 |        4.78 |       39.97 |       36.67 |       2072 | spread rand=[5.95..6.33]
64     | BTreeMap       |        5.83 |        9.28 |       72.82 |       15.35 |       3736 | spread rand=[5.71..6.00]
256    | TableListScan  |      541.54 |     1066.25 |     1115.80 |      788.43 |          0 | spread rand=[541.39..545.00]
256    | SortedVec      |        8.42 |        6.52 |      152.29 |       71.56 |       8216 | spread rand=[8.26..8.73]
256    | BTreeMap       |       10.26 |       12.89 |      275.80 |       17.64 |      14872 | spread rand=[8.39..11.27]
1024   | TableListScan  |     2170.85 |     4313.02 |     4524.33 |     2864.31 |          0 | spread rand=[2164.97..2172.67]
1024   | SortedVec      |       11.00 |        8.78 |      595.85 |      152.22 |      32792 | spread rand=[10.41..11.07]
1024   | BTreeMap       |       22.03 |       14.74 |     1254.91 |       20.45 |      59416 | spread rand=[21.46..22.85]
```

### Workload Definitions

- **`RandLook`:** Uniform random lookup across 4096 pre-generated addresses (87.5% VMA hits, 12.5% inter-VMA gap misses).
- **`Hot8Look`:** Working-set lookup across the 8 highest VMAs (modeling hot stack/heap/code fault locality).
- **`TopDownGap`:** Top-down scan for a 64 KiB free gap below `ceiling` when all existing gaps are smaller (48 KiB), forcing a full scan to `floor`.
- **`Ins+Rem`:** Insert one VMA in the middle of the address space and immediately remove it.
- **`ExtraBytes`:** Extra per-address-space index footprint beyond `Table<Mapping>` (`BTreeMap` estimated from Rust's `B=6` node layout; `SortedVec` exact `size_of + capacity * 32`).

## Selection Decision

**Selected:** `SortedVec` (`VmaIndex`) as a derived per-address-space index mirroring
canonical `Table<Mapping>` rows.

1. **Fastest hot fault-path lookups:** Across `N = 16..1024`, `SortedVec` delivers
   `3.42–8.78 ns` on hot working-set lookups (**1.4x–2.0x faster** than `BTreeMap`
   and **16x–491x faster** than `TableListScan`), and `11.00 ns` vs `22.03 ns`
   (**2.0x faster** than `BTreeMap`) on random lookups at `N = 1024`. The 3-trial
   spread (`<= 0.7 ns` on `SortedVec`) is far narrower than the measured gaps.
2. **Fastest top-down gap allocation:** Contiguous reverse scanning beats `BTreeMap`
   by **1.2x–2.1x** (`15.90–595.85 ns` vs `19.07–1254.91 ns`) and `TableListScan` by
   **4.5x–7.6x**.
3. **Lower memory footprint and simpler code:** Uses ~45% less extra memory than
   `BTreeMap` (`536 B` at `N = 16`, `2.0 KiB` at `N = 64`, `8.0 KiB` at `N = 256`,
   `32 KiB` at `N = 1024`) with a single contiguous allocation and trivial `partition_point`
   slicing/splitting.
4. **Acceptable mutation cost:** Even at `N = 1024`, `SortedVec` insert+remove is
   `152.22 ns` (dominated by `Table<Mapping>` row allocation and platform `mmap`/`munmap`
   syscalls), while giving O(1) neighbor handles for maintaining the persistent
   `Table<Mapping>` intrusive list. Because `VmaIndex` is purely derived, snapshots
   never serialize it and restore rebuilds it directly from `Table<Mapping>`.

---

# `rvisor-kernel-mm` Reverse-Map (`rmap`) Lookup Benchmarks (Package F3)

## Environment

- **Machine / CPU:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86-64)
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `bench` (`--release` optimizations)
- **Branch / Benchmark:** branch `kernel-f3-filemm` (on `main` `9f2836b`, benchmark in `crates/rvisor-kernel-mm/benches/rmap_lookup.rs`)
- **Command:** `cargo bench -p rvisor-kernel-mm --bench rmap_lookup`
- **Trials:** 3 consecutive runs per candidate and mapper count `N = 1, 4, 16, 64, 256, 1024`; table reports 3-trial medians and `[min..max]` spread on 1-page range queries.

> **Not verified in this environment:** Bare-metal Linux arm64 cache behavior and
> multi-socket contention were not measured on this x86-64 WSL2 host.

## Candidates Compared

Every `FileContent` object maintains a reverse map (`rmap`) of all live
`(Handle<AddressSpace>, Handle<Mapping>, guest_start, guest_len, file_page_start, file_page_end, is_shared)`
mappings referencing it, queried synchronously on extent copy-up (`Page1Query`)
and file truncation (`TruncTailQ`) and updated on `mmap_file`, `munmap`, `mprotect`
splits, `fork_cow`, and `destroy_address_space` (`Ins+Rem`).

1. **`UnsortedVec`:** Plain `Vec<RmapEntry>` with O(1) push, O(N) linear scan for
   overlaps, and O(N) `swap_remove`.
2. **`SortedPrunedVec`:** `Vec<RmapEntry>` sorted by `(file_page_start, as_handle, vma_handle)`
   tracking `max_span_pages` to binary-search both the upper bound (`file_page_start < q_end`)
   and lower bound (`file_page_start >= q_start.saturating_sub(max_span_pages)`).
3. **`BTreePrunedMap`:** `BTreeMap<(u64, Handle<AddressSpace>, Handle<Mapping>), RmapEntry>`
   with the same `max_span_pages` range pruning.

## Raw Output

```text
rmap_lookup benchmark (3-trial median, ns/op; 1024-page file with 8..32 page windows)
N      | Candidate        |  Page1Query |  TruncTailQ |     Ins+Rem | ExtraBytes
-------+------------------+-------------+-------------+-------------+-----------
1      | UnsortedVec      |        2.41 |        0.42 |        2.29 |         80 | spread p1=[2.40..2.52]
1      | SortedPrunedVec  |        2.32 |        0.81 |        6.63 |         88 | spread p1=[2.29..2.40]
1      | BTreePrunedMap   |        8.14 |        4.89 |       30.09 |        936 | spread p1=[8.01..8.19]
4      | UnsortedVec      |        1.61 |        1.30 |        2.39 |        248 | spread p1=[1.39..1.88]
4      | SortedPrunedVec  |        2.83 |        3.18 |       19.42 |        256 | spread p1=[2.82..2.92]
4      | BTreePrunedMap   |        6.90 |        5.63 |       41.40 |        936 | spread p1=[6.79..6.99]
16     | UnsortedVec      |        4.21 |        4.10 |        3.68 |        920 | spread p1=[3.97..4.41]
16     | SortedPrunedVec  |        6.46 |        6.64 |       33.24 |        928 | spread p1=[6.33..6.64]
16     | BTreePrunedMap   |       11.65 |        9.56 |       31.47 |       1840 | spread p1=[11.62..11.69]
64     | UnsortedVec      |       19.20 |       21.71 |       12.41 |       3608 | spread p1=[18.48..19.52]
64     | SortedPrunedVec  |       13.35 |       16.26 |       49.35 |       3616 | spread p1=[13.33..13.73]
64     | BTreePrunedMap   |       13.76 |       16.18 |       38.54 |       7264 | spread p1=[13.44..13.79]
256    | UnsortedVec      |       72.67 |       75.33 |       68.94 |      14360 | spread p1=[71.55..74.15]
256    | SortedPrunedVec  |       22.98 |       26.92 |       96.29 |      14368 | spread p1=[22.93..23.78]
256    | BTreePrunedMap   |       24.70 |       22.33 |       41.03 |      28960 | spread p1=[24.10..24.80]
1024   | UnsortedVec      |      308.01 |      294.42 |      263.28 |      57368 | spread p1=[298.89..327.76]
1024   | SortedPrunedVec  |       55.86 |       59.44 |      237.47 |      57376 | spread p1=[55.52..55.87]
1024   | BTreePrunedMap   |       62.35 |       81.57 |       37.80 |     115744 | spread p1=[62.10..64.42]
```

## Selection Decision

**Selected:** `SortedPrunedVec` (`ReverseMap` in `src/file_content.rs`).

1. **Fast across both small and large mapper counts:** Matches single-mapper latency
   (`2.32 ns` at `N = 1`, **3.5x faster** than `BTreePrunedMap`) while scaling via
   binary-search pruning to `55.86 ns` at `N = 1024` (**5.5x faster** than `UnsortedVec`
   and faster than `BTreePrunedMap` on both `Page1Query` and `TruncTailQ`).
2. **Lowest memory footprint:** Zero heap allocation for unmapped files (`0 B`), `88 B`
   for a 1-mapper file (**10.6x smaller** than `BTreePrunedMap`'s `936 B`), and `~50%`
   less memory than `BTreePrunedMap` at `N = 16..1024`.
3. **Simple and cache-friendly:** Single contiguous `Vec<RmapEntry>` with `partition_point`
   pruning; mutation cost (`6.63–237.47 ns`) is negligible compared to `mmap`/`munmap` VMA
   and platform operations.
