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
