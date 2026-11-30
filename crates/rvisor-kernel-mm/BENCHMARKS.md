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

# `rvisor-kernel-mm` Anonymous Page-Fault Path (Issue #200)

## Environment

- **Machine / CPU:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86-64), ~80 GB RAM
- **OS / Kernel:** Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`; `/dev/kvm` is
  nested AMD-V, so KVM rows are correctness checks, not realistic timings
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `bench` (`fault_path`), `release` (warden for the scoreboard)
- **Commit:** `5f0dd13` (branch `kernel-mm-eager-fault`, on top of `main` at `61f006a`)
- **Load:** the host was shared with other builds throughout; 1-minute load average 25–65 on
  32 threads (printed with every run below). Absolute numbers are inflated by it; read the
  ranking and the spread.

## Where the 11 µs goes

Each demand-zero fault on `SeccompTrapPlatform` costs one trap round trip (guest `SIGSEGV`
in the stub, shared-memory handoff to the warden and back) plus one `Platform::map`, which
is a second cross-process RPC (`sendmsg(SCM_RIGHTS)` of the memfd, stub MM-thread wake,
`recvmsg` + `mmap(MAP_FIXED)` + `close`, ack). `MmManager`'s own work is small: the
`fault_path` bench measures a bare 1-page `Platform::map` at 8.4–11.9 µs (one 113 µs outlier
run) against 0.34–0.41 µs for `ExtentPool::alloc_extent` + `extent_run` + `mark_slice_dirty`.
The pool also zeroed every page it carved from a slab's free tail, i.e. pages it had never
handed out, which adds a warden-side shmem write fault and commits the page in the warden
(not timed separately). The per-fault cost is two cross-process round trips, so the fix is
fewer faults per touched page, not a cheaper `handle_fault`.

## Candidates Compared

All candidates live behind one knob pair, `MmConfig::{fault_around_pages, fault_around_max_pages}`
(base/max). On a demand-zero anonymous fault `handle_fault` backs the unbacked run around the
fault with one extent and installs it with one `Platform::map`:

1. **`1/1` (before):** one page per fault.
2. **`16/16`:** aligned 16-page (64 KiB) window, clipped to the VMA and to existing backing.
3. **`64/64`:** aligned 64-page (256 KiB) window.
4. **`16/512` (selected):** aligned 16-page window, but a fault at the edge of contiguous
   backing extends it by that backing's length (16, 32, 64, … capped at 512 pages = 2 MiB),
   so sequential touchers fault `O(log n)` times while isolated faults back 16 pages.
5. **`1024/1024` (eager):** the window covers the whole 4 MiB VMA, i.e. eager installation on
   first touch (one trap more than installing at `mmap` time: ~0.01 µs/page here).

Untouched pages inside a window are backed by the sparse memfd and installed in the stub, but
stay host zero-fill until the guest touches them. The sparse pass (64 pages touched, stride 64,
over 16 MiB) shows identical stub RSS and zero warden RSS growth for every candidate; what grows
is the number of *backed* frames, which is what snapshot capture and fork see (see Decision).

Both binaries also carry: `ExtentPool` skips zeroing pages that were never handed out
(`BackingRegion::used_end`), and `munmap` issues one `Platform::unmap` per contiguous installed
span instead of one per run.

## Commands

```sh
cargo bench -p rvisor-kernel-mm --bench fault_path        # run 3 times back to back

# Scoreboard, before vs after at the same session, interleaved 5x:
git checkout 61f006a -- crates/rvisor-kernel-mm crates/rvisor-kernel-frames
cargo build --release --bin rvisor-warden && cp target/release/rvisor-warden target/release/rvisor-warden-baseline
git checkout HEAD -- .
cargo build --release --bin rvisor-warden && cp target/release/rvisor-warden target/release/rvisor-warden-after
for i in 1 2 3 4 5; do for v in baseline after; do
  timeout 300 cargo xtask bench runtime --warden-bin target/release/rvisor-warden-$v
done; done
```

## Raw Output (`fault_path`, 3 runs, medians of 7 reps per row; ptrace/kvm 3 reps)

Dense rows from each run; sparse rows were identical in all three runs and are shown once.

```text
=== fault_path run 1 11:56:41 loadavg: 53.01 49.23 38.19
systrap     bare Platform::map 1 page =   8.388 us | pool alloc+extent_run+mark_dirty 1 page =   0.405 us
systrap     fault_around=   1/1    touch= 30.312 us/page (min  16.781, max  82.534) | mmap+touch= 30.313 us/page | handle_fault= 15.760 us/fault | faults=1024
systrap     fault_around=  16/16   touch= 13.470 us/page (min  12.460, max  19.449) | mmap+touch= 13.471 us/page | handle_fault= 73.432 us/fault | faults=64
systrap     fault_around=  64/64   touch=  5.341 us/page (min   5.257, max   7.348) | mmap+touch=  5.342 us/page | handle_fault= 78.948 us/fault | faults=16
systrap     fault_around=  16/512  touch=  4.182 us/page (min   3.631, max   9.863) | mmap+touch=  4.183 us/page | handle_fault= 85.872 us/fault | faults=7
systrap     fault_around=1024/1024 touch=  2.860 us/page (min   2.306, max   7.634) | mmap+touch=  2.861 us/page | handle_fault=194.789 us/fault | faults=1
ptrace      fault_around=   1/1    touch= 45.071 us/page (min  41.975, max  51.226) | mmap+touch= 45.071 us/page | handle_fault= 20.736 us/fault | faults=1024
ptrace      fault_around=  16/16   touch=  9.793 us/page (min   5.978, max  10.339) | mmap+touch=  9.801 us/page | handle_fault= 24.603 us/fault | faults=64
ptrace      fault_around=  64/64   touch=  4.897 us/page (min   3.966, max   5.604) | mmap+touch=  4.898 us/page | handle_fault= 45.511 us/fault | faults=16
ptrace      fault_around=  16/512  touch=  3.840 us/page (min   3.757, max   4.549) | mmap+touch=  3.841 us/page | handle_fault= 79.395 us/fault | faults=7
ptrace      fault_around=1024/1024 touch=  3.312 us/page (min   2.615, max   6.880) | mmap+touch=  3.313 us/page | handle_fault= 84.860 us/fault | faults=1
kvm         fault_around=   1/1    touch= 36.969 us/page (min  33.544, max  87.287) | mmap+touch= 36.972 us/page | handle_fault=  2.035 us/fault | faults=1024
kvm         fault_around=  16/16   touch= 18.713 us/page (min  16.757, max  21.319) | mmap+touch= 18.715 us/page | handle_fault= 11.761 us/fault | faults=64
kvm         fault_around=  64/64   touch= 15.597 us/page (min  14.937, max  29.954) | mmap+touch= 15.598 us/page | handle_fault= 19.572 us/fault | faults=16
kvm         fault_around=  16/512  touch= 16.355 us/page (min  15.266, max  17.297) | mmap+touch= 16.356 us/page | handle_fault= 30.931 us/fault | faults=7
kvm         fault_around=1024/1024 touch= 16.468 us/page (min  14.402, max  16.552) | mmap+touch= 16.470 us/page | handle_fault= 64.812 us/fault | faults=1
=== fault_path run 2 11:56:51 loadavg: 60.16 50.89 38.84
systrap     bare Platform::map 1 page = 113.223 us | pool alloc+extent_run+mark_dirty 1 page =   0.338 us
systrap     fault_around=   1/1    touch=217.428 us/page (min  24.262, max 334.011) | mmap+touch=217.429 us/page | handle_fault=116.490 us/fault | faults=1024
systrap     fault_around=  16/16   touch= 19.745 us/page (min  13.773, max  25.857) | mmap+touch= 19.745 us/page | handle_fault= 85.639 us/fault | faults=64
systrap     fault_around=  64/64   touch=  8.310 us/page (min   5.514, max  13.175) | mmap+touch=  8.312 us/page | handle_fault= 87.903 us/fault | faults=16
systrap     fault_around=  16/512  touch=  5.015 us/page (min   4.113, max  16.228) | mmap+touch=  5.018 us/page | handle_fault=132.091 us/fault | faults=7
systrap     fault_around=1024/1024 touch=  4.068 us/page (min   3.320, max   9.183) | mmap+touch=  4.070 us/page | handle_fault= 95.641 us/fault | faults=1
ptrace      fault_around=   1/1    touch= 43.611 us/page (min  42.688, max  48.553) | mmap+touch= 43.612 us/page | handle_fault= 20.212 us/fault | faults=1024
ptrace      fault_around=  16/16   touch= 10.163 us/page (min   7.494, max  10.204) | mmap+touch= 10.166 us/page | handle_fault= 30.687 us/fault | faults=64
ptrace      fault_around=  64/64   touch=  4.362 us/page (min   4.246, max   5.797) | mmap+touch=  4.363 us/page | handle_fault= 38.118 us/fault | faults=16
ptrace      fault_around=  16/512  touch=  3.413 us/page (min   3.093, max   3.456) | mmap+touch=  3.413 us/page | handle_fault= 33.134 us/fault | faults=7
ptrace      fault_around=1024/1024 touch=  2.977 us/page (min   2.519, max   3.618) | mmap+touch=  2.978 us/page | handle_fault=157.837 us/fault | faults=1
kvm         fault_around=   1/1    touch= 39.466 us/page (min  31.831, max  51.984) | mmap+touch= 39.472 us/page | handle_fault=  2.357 us/fault | faults=1024
kvm         fault_around=  16/16   touch= 19.869 us/page (min  17.864, max  22.592) | mmap+touch= 19.877 us/page | handle_fault= 12.127 us/fault | faults=64
kvm         fault_around=  64/64   touch= 18.740 us/page (min  18.317, max  23.441) | mmap+touch= 18.743 us/page | handle_fault= 31.632 us/fault | faults=16
kvm         fault_around=  16/512  touch= 19.585 us/page (min  13.487, max  21.588) | mmap+touch= 19.587 us/page | handle_fault= 56.326 us/fault | faults=7
kvm         fault_around=1024/1024 touch= 20.599 us/page (min  17.560, max  29.412) | mmap+touch= 20.600 us/page | handle_fault=109.036 us/fault | faults=1
=== fault_path run 3 11:56:55 loadavg: 65.75 52.20 39.33
systrap     bare Platform::map 1 page =  11.885 us | pool alloc+extent_run+mark_dirty 1 page =   0.379 us
systrap     fault_around=   1/1    touch=150.753 us/page (min  27.535, max 272.970) | mmap+touch=150.755 us/page | handle_fault= 73.570 us/fault | faults=1024
systrap     fault_around=  16/16   touch= 20.007 us/page (min  14.229, max  37.307) | mmap+touch= 20.008 us/page | handle_fault=152.761 us/fault | faults=64
systrap     fault_around=  64/64   touch=  7.664 us/page (min   5.227, max  23.332) | mmap+touch=  7.665 us/page | handle_fault=153.976 us/fault | faults=16
systrap     fault_around=  16/512  touch=  6.877 us/page (min   5.567, max  28.774) | mmap+touch=  6.880 us/page | handle_fault=137.334 us/fault | faults=7
systrap     fault_around=1024/1024 touch=  5.533 us/page (min   2.906, max  12.084) | mmap+touch=  5.535 us/page | handle_fault= 83.537 us/fault | faults=1
ptrace      fault_around=   1/1    touch= 52.400 us/page (min  47.655, max  55.104) | mmap+touch= 52.402 us/page | handle_fault= 25.387 us/fault | faults=1024
ptrace      fault_around=  16/16   touch=  7.880 us/page (min   6.850, max   9.111) | mmap+touch=  7.883 us/page | handle_fault= 28.736 us/fault | faults=64
ptrace      fault_around=  64/64   touch=  5.427 us/page (min   4.561, max  10.111) | mmap+touch=  5.428 us/page | handle_fault= 41.494 us/fault | faults=16
ptrace      fault_around=  16/512  touch=  4.481 us/page (min   4.285, max  11.132) | mmap+touch=  4.482 us/page | handle_fault= 52.754 us/fault | faults=7
ptrace      fault_around=1024/1024 touch=  4.261 us/page (min   3.409, max   7.499) | mmap+touch=  4.262 us/page | handle_fault= 92.986 us/fault | faults=1
kvm         fault_around=   1/1    touch= 38.626 us/page (min  35.409, max  64.598) | mmap+touch= 38.627 us/page | handle_fault=  2.013 us/fault | faults=1024
kvm         fault_around=  16/16   touch= 30.912 us/page (min  25.169, max  33.102) | mmap+touch= 30.915 us/page | handle_fault= 30.841 us/fault | faults=64
kvm         fault_around=  64/64   touch= 20.320 us/page (min  20.253, max  23.315) | mmap+touch= 20.323 us/page | handle_fault= 24.597 us/fault | faults=16
kvm         fault_around=  16/512  touch= 19.285 us/page (min  18.714, max  27.463) | mmap+touch= 19.289 us/page | handle_fault= 83.281 us/fault | faults=7
kvm         fault_around=1024/1024 touch= 19.396 us/page (min  17.812, max  21.345) | mmap+touch= 19.399 us/page | handle_fault=153.285 us/fault | faults=1
--- sparse pass (identical in runs 1-3) ---
systrap     fault_around=   1/1    sparse 64 touched / 4096 pages: faults=64 backed_frames=66 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=  16/16   sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=  64/64   sparse 64 touched / 4096 pages: faults=64 backed_frames=4098 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=  16/512  sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=1024/1024 sparse 64 touched / 4096 pages: faults=4 backed_frames=4098 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
ptrace      (same faults/backed_frames as systrap, warden_rss_shmem_delta=0 KiB, stub_rss not sampled)
kvm         (same faults/backed_frames as systrap, warden_rss_shmem_delta=264 KiB for every row: the 66 touched pages, which KVM reaches through the warden mapping)
```

`handle_fault` µs/fault for windows `> 1` includes the first slab's `Host::alloc_backing`,
amortised over 1–64 faults instead of 512; it is not a per-page cost.

## Runtime Scoreboard, Before vs After (`rvisor` column, `SeccompTrapPlatform`)

Five interleaved before/after runs at `5f0dd13` (after) and `61f006a` (before), same session:

| Row | before (5 runs) | after (5 runs) |
|---|---|---|
| Page fault, µs/4 KiB | 26.38, 20.06, 15.75, 54.70, 40.87 (median 26.38) | 4.00, 4.00, 3.57, 13.07, 12.68 (median 4.00) |
| `runsc` page fault in the same runs | 2.84, 2.65, 2.60, 3.52, 4.24 | 2.51, 2.99, 2.52, 3.60, 3.63 |
| Start-up p50, ms | 4.39, 5.50, 4.47, 13.25, 12.71 | 5.97, 4.02, 4.31, 6.76, 17.09 |
| Host PSS, KiB | 4733, 4698, 4646, 4581, 4693 | 4930, 4734, 4740, 4933, 4923 |
| Snapshot STW pause, ms | 3.49, 5.63, 6.87, 53.21, 5.27 | 0.47, 0.34, 0.56, 0.63, 1.53 |

- **Page fault:** decided; the slowest after-run beats the fastest before-run. Load drives the
  absolute numbers (`runsc` itself moved 2.5–4.2 µs).
- **Start-up:** spreads overlap; no regression is visible.
- **Host PSS:** the after median is ~230 KiB higher. Per-mapping `smaps` of the idle `hold`
  sandbox puts all of it in the warden executable's file-backed text (2920 vs 3172 KiB in one
  sample); the guest memfd PSS is identical (14 KiB warden + 6 KiB stub) for both binaries, and
  four more samples per binary with fresh copies of each overlapped (before 4597–4633, after
  4505–4757 KiB warden PSS). Guest memory is not what moved.
- **Snapshot STW:** fewer, larger active runs mean fewer write-protect calls during capture.

## Decision

**Selected:** `fault_around_pages = 16`, `fault_around_max_pages = 512` (defaults in `MmConfig`).

1. **Close to eager on dense access:** `16/512` is 4.2–6.9 µs/page against eager's 2.9–5.5 in
   the same runs (min–max spreads overlap in all three runs), and 7–43× faster than `1/1`
   on systrap, 12–13× on ptrace.
2. **Bounded over-backing on sparse access:** isolated faults back 16 pages, like Linux's
   64 KiB file fault-around, where `64/64` and eager back the whole 16 MiB region in the sparse
   pass. Backed-but-untouched pages cost no host memory while idle (stub RSS and warden shmem
   unchanged), but snapshot capture reads every one of them. See "Snapshot Capture Cost" below
   for the measurement (it was a claim when this section was written).
3. **Correctness model unchanged:** every installed writable page is marked dirty at install,
   exactly as before; fork shares the backed pages copy-on-write; `mprotect`/`munmap`/
   `PROT_NONE` operate on the same `ActiveState` runs.

Reopen conditions are under "Snapshot Capture Cost".

## Snapshot Capture Cost (follow-up to #280)

Same machine and toolchain as above. Main numbers at commit `95d7d43` (branch
`kernel-mm-fault-followup` merged with `main` at `3cd2f55`, which includes #237's capture
rewrite), `bench` profile for `fault_path`, `release` for `snapshot_runsc_bench`. 1-minute load
average 20–30 during those runs. An earlier, quieter run at `0e54c45` (before the merge) is
kept below because it is the one that separates discard's cost.

The sparse pass of `fault_path` runs a real Full capture (`SnapshotEngine::capture_snapshot`
into a `MemoryStore`) after the guest touches 64 pages spread over 16 MiB, and reports the
capture's wall time, `dirty_pages_scanned`, `zero_pages_folded`, `zero_pages_discarded`, and the
host memory committed in this process's memfds (`st_blocks`, one count per inode) before and
after the capture. It does this twice per window in the same invocation, with
`CaptureOptions::discard_zero_pages` off and then on. A Delta taken after an empty base scans the
same pages, since every installed writable page is dirty.

`discard_zero_pages` (default on) returns zero-folded pages of **private anonymous VMAs** to the
host after reading them (`ExtentPool::discard_zero_pages` -> `Host::discard_pages`,
`FALLOC_FL_PUNCH_HOLE` on the memfd), coalesced into runs, and counts them in
`SnapshotCommitStats::zero_pages_discarded`. Those pages are immutable until commit ends: the
frozen hold makes them shared, and every writer to an anonymous page breaks copy-on-write once
it is shared. That is not true of every frozen page. A clean `MAP_PRIVATE` file page captured
through the address space is the `FileContent`'s own cached extent, and `MmManager::write_file`
writes it in place while a private mapper exists (the warden passes no `file_contents` to
capture, so nothing marks it copy-on-write; see #347). Discarding such a page after a racing
`pwrite` wipes the live write, so file-backed and shared pages, and pages materialised from the
previous tree, are never discarded (`FrozenPageRun::discardable`; regression test
`live_pwrite_to_clean_private_file_page_survives_capture`).

**Scope of the saving:** restore maps every VMA it rebuilds (anonymous, brk, ELF) through
`mmap_file` of the lazy `FileContent`, so restored VMAs are file-backed and never discarded. The
saving applies only to anonymous VMAs created since the last restore. Fault-around pages are
always anonymous.

```sh
for i in 1 2 3; do cargo bench -p rvisor-kernel-mm --bench fault_path; done
# then 5 pairs, each pair one invocation with discard off followed by one with it on:
for i in 1 2 3 4 5; do
  RVISOR_BENCH_KEEP_ZERO_PAGES=1 cargo test --release -p rvisor-warden --test snapshot_runsc_bench -- --ignored --nocapture --test-threads=1
  cargo test --release -p rvisor-warden --test snapshot_runsc_bench -- --ignored --nocapture --test-threads=1
done
```

### Raw output (`fault_path` at `95d7d43`, 3 runs, all platforms; KVM is nested)

```text
=== fault_path run 1 14:26:14 loadavg: 22.57 17.32 15.22
systrap     bare Platform::map 1 page =   3.019 us | pool alloc+extent_run+mark_dirty 1 page =   0.351 us
systrap     fault_around=   1/1    touch=144.489 us/page (min  11.028, max 257.468) | mmap+touch=144.490 us/page | handle_fault= 75.388 us/fault | faults=1024
systrap     fault_around=  16/16   touch= 14.410 us/page (min  11.729, max  31.129) | mmap+touch= 14.411 us/page | handle_fault= 86.254 us/fault | faults=64
systrap     fault_around=  64/64   touch=  7.253 us/page (min   5.164, max  20.737) | mmap+touch=  7.256 us/page | handle_fault=112.204 us/fault | faults=16
systrap     fault_around=  16/512  touch=  7.654 us/page (min   3.565, max   9.819) | mmap+touch=  7.655 us/page | handle_fault=119.244 us/fault | faults=7
systrap     fault_around=1024/1024 touch=  3.116 us/page (min   3.051, max   3.696) | mmap+touch=  3.119 us/page | handle_fault= 98.455 us/fault | faults=1
systrap     fault_around=   1/1    sparse 64 touched / 4096 pages: faults=64 backed_frames=66 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=   1/1    sparse Full capture discard_zero_pages=false:    927 us dirty_pages_scanned=65 zero_pages_folded=0 zero_pages_discarded=0 memfd_committed=296 -> 296 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=  16/16   sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=  16/16   sparse Full capture discard_zero_pages=false:   6853 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=0 memfd_committed=296 -> 4136 KiB warden_rss_shmem_delta=4096 KiB
systrap     fault_around=  64/64   sparse 64 touched / 4096 pages: faults=64 backed_frames=4098 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=  64/64   sparse Full capture discard_zero_pages=false:  25715 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=0 memfd_committed=296 -> 16424 KiB warden_rss_shmem_delta=16384 KiB
systrap     fault_around=  16/512  sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=  16/512  sparse Full capture discard_zero_pages=false:   7047 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=0 memfd_committed=296 -> 4136 KiB warden_rss_shmem_delta=4096 KiB
systrap     fault_around=1024/1024 sparse 64 touched / 4096 pages: faults=4 backed_frames=4098 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=1024/1024 sparse Full capture discard_zero_pages=false:  28434 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=0 memfd_committed=296 -> 16424 KiB warden_rss_shmem_delta=16384 KiB
systrap     fault_around=   1/1    sparse Full capture discard_zero_pages=true :   2889 us dirty_pages_scanned=65 zero_pages_folded=0 zero_pages_discarded=0 memfd_committed=296 -> 296 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=  16/16   sparse Full capture discard_zero_pages=true :  14176 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=960 memfd_committed=296 -> 296 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=  64/64   sparse Full capture discard_zero_pages=true :  39376 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=4032 memfd_committed=296 -> 296 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=  16/512  sparse Full capture discard_zero_pages=true :   9311 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=960 memfd_committed=296 -> 296 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=1024/1024 sparse Full capture discard_zero_pages=true :  33158 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=4032 memfd_committed=296 -> 296 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=   1/1    touch= 93.155 us/page (min  90.592, max 147.447) | mmap+touch= 93.155 us/page | handle_fault= 56.540 us/fault | faults=1024
ptrace      fault_around=  16/16   touch= 12.702 us/page (min   7.885, max  12.911) | mmap+touch= 12.704 us/page | handle_fault=110.650 us/fault | faults=64
ptrace      fault_around=  64/64   touch=  5.173 us/page (min   3.964, max   6.573) | mmap+touch=  5.173 us/page | handle_fault= 39.292 us/fault | faults=16
ptrace      fault_around=  16/512  touch=  4.034 us/page (min   3.539, max   4.369) | mmap+touch=  4.036 us/page | handle_fault=104.347 us/fault | faults=7
ptrace      fault_around=1024/1024 touch=  3.229 us/page (min   2.561, max   3.521) | mmap+touch=  3.231 us/page | handle_fault= 98.886 us/fault | faults=1
ptrace      fault_around=   1/1    sparse 64 touched / 4096 pages: faults=64 backed_frames=66 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=   1/1    sparse Full capture discard_zero_pages=false:   6312 us dirty_pages_scanned=65 zero_pages_folded=0 zero_pages_discarded=0 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=  16/16   sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=  16/16   sparse Full capture discard_zero_pages=false:  15488 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=0 memfd_committed=280 -> 4120 KiB warden_rss_shmem_delta=4096 KiB
ptrace      fault_around=  64/64   sparse 64 touched / 4096 pages: faults=64 backed_frames=4098 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=  64/64   sparse Full capture discard_zero_pages=false:  35082 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=0 memfd_committed=280 -> 16408 KiB warden_rss_shmem_delta=16384 KiB
ptrace      fault_around=  16/512  sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=  16/512  sparse Full capture discard_zero_pages=false:   8026 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=0 memfd_committed=280 -> 4120 KiB warden_rss_shmem_delta=4096 KiB
ptrace      fault_around=1024/1024 sparse 64 touched / 4096 pages: faults=4 backed_frames=4098 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=1024/1024 sparse Full capture discard_zero_pages=false:  31932 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=0 memfd_committed=280 -> 16408 KiB warden_rss_shmem_delta=16384 KiB
ptrace      fault_around=   1/1    sparse Full capture discard_zero_pages=true :   3505 us dirty_pages_scanned=65 zero_pages_folded=0 zero_pages_discarded=0 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=  16/16   sparse Full capture discard_zero_pages=true :   8932 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=960 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=  64/64   sparse Full capture discard_zero_pages=true :  54382 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=4032 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=  16/512  sparse Full capture discard_zero_pages=true :  37916 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=960 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=1024/1024 sparse Full capture discard_zero_pages=true :  37141 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=4032 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=   1/1    touch= 33.555 us/page (min  25.831, max  35.346) | mmap+touch= 33.557 us/page | handle_fault=  1.557 us/fault | faults=1024
kvm         fault_around=  16/16   touch= 17.730 us/page (min  15.039, max  19.036) | mmap+touch= 17.732 us/page | handle_fault=  8.068 us/fault | faults=64
kvm         fault_around=  64/64   touch= 16.308 us/page (min  13.260, max  18.078) | mmap+touch= 16.311 us/page | handle_fault= 26.192 us/fault | faults=16
kvm         fault_around=  16/512  touch= 14.681 us/page (min  11.698, max  17.675) | mmap+touch= 14.684 us/page | handle_fault= 56.553 us/fault | faults=7
kvm         fault_around=1024/1024 touch= 16.377 us/page (min  12.927, max  16.598) | mmap+touch= 16.380 us/page | handle_fault=106.324 us/fault | faults=1
kvm         fault_around=   1/1    sparse 64 touched / 4096 pages: faults=64 backed_frames=66 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=   1/1    sparse Full capture discard_zero_pages=false:   1796 us dirty_pages_scanned=65 zero_pages_folded=0 zero_pages_discarded=0 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=  16/16   sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=  16/16   sparse Full capture discard_zero_pages=false:   4997 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=0 memfd_committed=280 -> 4120 KiB warden_rss_shmem_delta=4096 KiB
kvm         fault_around=  64/64   sparse 64 touched / 4096 pages: faults=64 backed_frames=4098 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=  64/64   sparse Full capture discard_zero_pages=false:  20350 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=0 memfd_committed=280 -> 16408 KiB warden_rss_shmem_delta=16384 KiB
kvm         fault_around=  16/512  sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=  16/512  sparse Full capture discard_zero_pages=false:   6546 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=0 memfd_committed=280 -> 4120 KiB warden_rss_shmem_delta=4096 KiB
kvm         fault_around=1024/1024 sparse 64 touched / 4096 pages: faults=4 backed_frames=4098 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=1024/1024 sparse Full capture discard_zero_pages=false:  23150 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=0 memfd_committed=280 -> 16408 KiB warden_rss_shmem_delta=16384 KiB
kvm         fault_around=   1/1    sparse Full capture discard_zero_pages=true :   1375 us dirty_pages_scanned=65 zero_pages_folded=0 zero_pages_discarded=0 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=  16/16   sparse Full capture discard_zero_pages=true :   5231 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=960 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=  64/64   sparse Full capture discard_zero_pages=true :  30736 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=4032 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=  16/512  sparse Full capture discard_zero_pages=true :   6345 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=960 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=1024/1024 sparse Full capture discard_zero_pages=true :  20562 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=4032 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
=== fault_path run 2 14:26:18 loadavg: 24.69 17.85 15.40
systrap     bare Platform::map 1 page =   2.496 us | pool alloc+extent_run+mark_dirty 1 page =   0.272 us
systrap     fault_around=   1/1    touch=  9.269 us/page (min   8.166, max  11.400) | mmap+touch=  9.270 us/page | handle_fault=  3.553 us/fault | faults=1024
systrap     fault_around=  16/16   touch=  4.705 us/page (min   3.091, max   6.068) | mmap+touch=  4.706 us/page | handle_fault= 17.655 us/fault | faults=64
systrap     fault_around=  64/64   touch=  4.556 us/page (min   4.179, max   5.040) | mmap+touch=  4.557 us/page | handle_fault= 57.725 us/fault | faults=16
systrap     fault_around=  16/512  touch=  3.288 us/page (min   2.975, max   3.909) | mmap+touch=  3.288 us/page | handle_fault= 57.103 us/fault | faults=7
systrap     fault_around=1024/1024 touch=  2.396 us/page (min   2.281, max   2.778) | mmap+touch=  2.397 us/page | handle_fault= 88.577 us/fault | faults=1
systrap     fault_around=   1/1    sparse 64 touched / 4096 pages: faults=64 backed_frames=66 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=   1/1    sparse Full capture discard_zero_pages=false:    701 us dirty_pages_scanned=65 zero_pages_folded=0 zero_pages_discarded=0 memfd_committed=296 -> 296 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=  16/16   sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=  16/16   sparse Full capture discard_zero_pages=false:   5588 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=0 memfd_committed=296 -> 4136 KiB warden_rss_shmem_delta=4096 KiB
systrap     fault_around=  64/64   sparse 64 touched / 4096 pages: faults=64 backed_frames=4098 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=  64/64   sparse Full capture discard_zero_pages=false:  19955 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=0 memfd_committed=296 -> 16424 KiB warden_rss_shmem_delta=16384 KiB
systrap     fault_around=  16/512  sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=  16/512  sparse Full capture discard_zero_pages=false:   4482 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=0 memfd_committed=296 -> 4136 KiB warden_rss_shmem_delta=4096 KiB
systrap     fault_around=1024/1024 sparse 64 touched / 4096 pages: faults=4 backed_frames=4098 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=1024/1024 sparse Full capture discard_zero_pages=false:  16612 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=0 memfd_committed=296 -> 16424 KiB warden_rss_shmem_delta=16384 KiB
systrap     fault_around=   1/1    sparse Full capture discard_zero_pages=true :    704 us dirty_pages_scanned=65 zero_pages_folded=0 zero_pages_discarded=0 memfd_committed=296 -> 296 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=  16/16   sparse Full capture discard_zero_pages=true :   5784 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=960 memfd_committed=296 -> 296 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=  64/64   sparse Full capture discard_zero_pages=true :  20134 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=4032 memfd_committed=296 -> 296 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=  16/512  sparse Full capture discard_zero_pages=true :   6665 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=960 memfd_committed=296 -> 296 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=1024/1024 sparse Full capture discard_zero_pages=true :  21407 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=4032 memfd_committed=296 -> 296 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=   1/1    touch=151.850 us/page (min 149.174, max 153.744) | mmap+touch=151.851 us/page | handle_fault=100.657 us/fault | faults=1024
ptrace      fault_around=  16/16   touch= 11.844 us/page (min  11.773, max  12.069) | mmap+touch= 11.845 us/page | handle_fault=101.138 us/fault | faults=64
ptrace      fault_around=  64/64   touch=  5.026 us/page (min   4.899, max   5.548) | mmap+touch=  5.027 us/page | handle_fault=103.163 us/fault | faults=16
ptrace      fault_around=  16/512  touch=  4.016 us/page (min   3.379, max   4.159) | mmap+touch=  4.017 us/page | handle_fault=116.530 us/fault | faults=7
ptrace      fault_around=1024/1024 touch=  2.634 us/page (min   2.501, max   2.943) | mmap+touch=  2.636 us/page | handle_fault=121.332 us/fault | faults=1
ptrace      fault_around=   1/1    sparse 64 touched / 4096 pages: faults=64 backed_frames=66 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=   1/1    sparse Full capture discard_zero_pages=false:   6079 us dirty_pages_scanned=65 zero_pages_folded=0 zero_pages_discarded=0 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=  16/16   sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=  16/16   sparse Full capture discard_zero_pages=false:  10352 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=0 memfd_committed=280 -> 4120 KiB warden_rss_shmem_delta=4096 KiB
ptrace      fault_around=  64/64   sparse 64 touched / 4096 pages: faults=64 backed_frames=4098 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=  64/64   sparse Full capture discard_zero_pages=false:  25796 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=0 memfd_committed=280 -> 16408 KiB warden_rss_shmem_delta=16384 KiB
ptrace      fault_around=  16/512  sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=  16/512  sparse Full capture discard_zero_pages=false:  10672 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=0 memfd_committed=280 -> 4120 KiB warden_rss_shmem_delta=4096 KiB
ptrace      fault_around=1024/1024 sparse 64 touched / 4096 pages: faults=4 backed_frames=4098 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=1024/1024 sparse Full capture discard_zero_pages=false:  17413 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=0 memfd_committed=280 -> 16408 KiB warden_rss_shmem_delta=16384 KiB
ptrace      fault_around=   1/1    sparse Full capture discard_zero_pages=true :   6197 us dirty_pages_scanned=65 zero_pages_folded=0 zero_pages_discarded=0 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=  16/16   sparse Full capture discard_zero_pages=true :  11645 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=960 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=  64/64   sparse Full capture discard_zero_pages=true :  26644 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=4032 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=  16/512  sparse Full capture discard_zero_pages=true :  11343 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=960 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=1024/1024 sparse Full capture discard_zero_pages=true :  20280 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=4032 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=   1/1    touch= 22.382 us/page (min  22.278, max  23.502) | mmap+touch= 22.383 us/page | handle_fault=  0.929 us/fault | faults=1024
kvm         fault_around=  16/16   touch= 12.264 us/page (min  11.747, max  13.342) | mmap+touch= 12.265 us/page | handle_fault=  5.178 us/fault | faults=64
kvm         fault_around=  64/64   touch= 11.582 us/page (min  11.119, max  13.853) | mmap+touch= 11.583 us/page | handle_fault= 18.978 us/fault | faults=16
kvm         fault_around=  16/512  touch= 10.972 us/page (min  10.961, max  10.998) | mmap+touch= 10.973 us/page | handle_fault= 31.875 us/fault | faults=7
kvm         fault_around=1024/1024 touch= 10.823 us/page (min  10.566, max  10.883) | mmap+touch= 10.824 us/page | handle_fault=100.388 us/fault | faults=1
kvm         fault_around=   1/1    sparse 64 touched / 4096 pages: faults=64 backed_frames=66 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=   1/1    sparse Full capture discard_zero_pages=false:    268 us dirty_pages_scanned=65 zero_pages_folded=0 zero_pages_discarded=0 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=  16/16   sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=  16/16   sparse Full capture discard_zero_pages=false:   3376 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=0 memfd_committed=280 -> 4120 KiB warden_rss_shmem_delta=4096 KiB
kvm         fault_around=  64/64   sparse 64 touched / 4096 pages: faults=64 backed_frames=4098 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=  64/64   sparse Full capture discard_zero_pages=false:  13679 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=0 memfd_committed=280 -> 16408 KiB warden_rss_shmem_delta=16384 KiB
kvm         fault_around=  16/512  sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=  16/512  sparse Full capture discard_zero_pages=false:   3632 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=0 memfd_committed=280 -> 4120 KiB warden_rss_shmem_delta=4096 KiB
kvm         fault_around=1024/1024 sparse 64 touched / 4096 pages: faults=4 backed_frames=4098 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=1024/1024 sparse Full capture discard_zero_pages=false:  14155 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=0 memfd_committed=280 -> 16408 KiB warden_rss_shmem_delta=16384 KiB
kvm         fault_around=   1/1    sparse Full capture discard_zero_pages=true :    279 us dirty_pages_scanned=65 zero_pages_folded=0 zero_pages_discarded=0 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=  16/16   sparse Full capture discard_zero_pages=true :   5175 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=960 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=  64/64   sparse Full capture discard_zero_pages=true :  17611 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=4032 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=  16/512  sparse Full capture discard_zero_pages=true :   4732 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=960 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=1024/1024 sparse Full capture discard_zero_pages=true :  20512 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=4032 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
=== fault_path run 3 14:26:21 loadavg: 24.69 17.85 15.40
systrap     bare Platform::map 1 page =   2.093 us | pool alloc+extent_run+mark_dirty 1 page =   0.234 us
systrap     fault_around=   1/1    touch=  8.496 us/page (min   8.213, max   9.074) | mmap+touch=  8.498 us/page | handle_fault=  3.355 us/fault | faults=1024
systrap     fault_around=  16/16   touch=  3.604 us/page (min   3.151, max   4.011) | mmap+touch=  3.604 us/page | handle_fault= 10.504 us/fault | faults=64
systrap     fault_around=  64/64   touch=  4.209 us/page (min   4.013, max   4.522) | mmap+touch=  4.210 us/page | handle_fault= 51.116 us/fault | faults=16
systrap     fault_around=  16/512  touch=  2.758 us/page (min   2.706, max   2.886) | mmap+touch=  2.758 us/page | handle_fault= 45.105 us/fault | faults=7
systrap     fault_around=1024/1024 touch=  2.274 us/page (min   2.201, max   2.393) | mmap+touch=  2.274 us/page | handle_fault= 79.159 us/fault | faults=1
systrap     fault_around=   1/1    sparse 64 touched / 4096 pages: faults=64 backed_frames=66 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=   1/1    sparse Full capture discard_zero_pages=false:    660 us dirty_pages_scanned=65 zero_pages_folded=0 zero_pages_discarded=0 memfd_committed=296 -> 296 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=  16/16   sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=  16/16   sparse Full capture discard_zero_pages=false:   4957 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=0 memfd_committed=296 -> 4136 KiB warden_rss_shmem_delta=4096 KiB
systrap     fault_around=  64/64   sparse 64 touched / 4096 pages: faults=64 backed_frames=4098 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=  64/64   sparse Full capture discard_zero_pages=false:  18599 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=0 memfd_committed=296 -> 16424 KiB warden_rss_shmem_delta=16384 KiB
systrap     fault_around=  16/512  sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=  16/512  sparse Full capture discard_zero_pages=false:   4403 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=0 memfd_committed=296 -> 4136 KiB warden_rss_shmem_delta=4096 KiB
systrap     fault_around=1024/1024 sparse 64 touched / 4096 pages: faults=4 backed_frames=4098 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=1024/1024 sparse Full capture discard_zero_pages=false:  16730 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=0 memfd_committed=296 -> 16424 KiB warden_rss_shmem_delta=16384 KiB
systrap     fault_around=   1/1    sparse Full capture discard_zero_pages=true :    571 us dirty_pages_scanned=65 zero_pages_folded=0 zero_pages_discarded=0 memfd_committed=296 -> 296 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=  16/16   sparse Full capture discard_zero_pages=true :   5512 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=960 memfd_committed=296 -> 296 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=  64/64   sparse Full capture discard_zero_pages=true :  21809 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=4032 memfd_committed=296 -> 296 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=  16/512  sparse Full capture discard_zero_pages=true :   5407 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=960 memfd_committed=296 -> 296 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=1024/1024 sparse Full capture discard_zero_pages=true :  19764 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=4032 memfd_committed=296 -> 296 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=   1/1    touch=141.905 us/page (min 132.173, max 143.853) | mmap+touch=141.905 us/page | handle_fault= 93.970 us/fault | faults=1024
ptrace      fault_around=  16/16   touch= 11.474 us/page (min  11.426, max  12.334) | mmap+touch= 11.474 us/page | handle_fault= 96.116 us/fault | faults=64
ptrace      fault_around=  64/64   touch=  4.731 us/page (min   4.620, max   5.172) | mmap+touch=  4.732 us/page | handle_fault=102.094 us/fault | faults=16
ptrace      fault_around=  16/512  touch=  3.335 us/page (min   3.299, max   3.436) | mmap+touch=  3.335 us/page | handle_fault=103.436 us/fault | faults=7
ptrace      fault_around=1024/1024 touch=  2.451 us/page (min   2.339, max   2.464) | mmap+touch=  2.452 us/page | handle_fault= 98.194 us/fault | faults=1
ptrace      fault_around=   1/1    sparse 64 touched / 4096 pages: faults=64 backed_frames=66 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=   1/1    sparse Full capture discard_zero_pages=false:   5777 us dirty_pages_scanned=65 zero_pages_folded=0 zero_pages_discarded=0 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=  16/16   sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=  16/16   sparse Full capture discard_zero_pages=false:   9467 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=0 memfd_committed=280 -> 4120 KiB warden_rss_shmem_delta=4096 KiB
ptrace      fault_around=  64/64   sparse 64 touched / 4096 pages: faults=64 backed_frames=4098 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=  64/64   sparse Full capture discard_zero_pages=false:  21343 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=0 memfd_committed=280 -> 16408 KiB warden_rss_shmem_delta=16384 KiB
ptrace      fault_around=  16/512  sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=  16/512  sparse Full capture discard_zero_pages=false:   9098 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=0 memfd_committed=280 -> 4120 KiB warden_rss_shmem_delta=4096 KiB
ptrace      fault_around=1024/1024 sparse 64 touched / 4096 pages: faults=4 backed_frames=4098 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=1024/1024 sparse Full capture discard_zero_pages=false:  20279 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=0 memfd_committed=280 -> 16408 KiB warden_rss_shmem_delta=16384 KiB
ptrace      fault_around=   1/1    sparse Full capture discard_zero_pages=true :   5697 us dirty_pages_scanned=65 zero_pages_folded=0 zero_pages_discarded=0 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=  16/16   sparse Full capture discard_zero_pages=true :  11850 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=960 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=  64/64   sparse Full capture discard_zero_pages=true :  31418 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=4032 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=  16/512  sparse Full capture discard_zero_pages=true :  10809 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=960 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=1024/1024 sparse Full capture discard_zero_pages=true :  23285 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=4032 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=   1/1    touch= 23.262 us/page (min  22.759, max  23.581) | mmap+touch= 23.263 us/page | handle_fault=  0.970 us/fault | faults=1024
kvm         fault_around=  16/16   touch= 12.067 us/page (min  11.744, max  12.150) | mmap+touch= 12.068 us/page | handle_fault=  5.056 us/fault | faults=64
kvm         fault_around=  64/64   touch= 11.097 us/page (min  10.930, max  11.416) | mmap+touch= 11.098 us/page | handle_fault= 16.534 us/fault | faults=16
kvm         fault_around=  16/512  touch= 10.932 us/page (min  10.921, max  11.785) | mmap+touch= 10.932 us/page | handle_fault= 27.751 us/fault | faults=7
kvm         fault_around=1024/1024 touch= 11.011 us/page (min  11.011, max  11.150) | mmap+touch= 11.012 us/page | handle_fault= 98.151 us/fault | faults=1
kvm         fault_around=   1/1    sparse 64 touched / 4096 pages: faults=64 backed_frames=66 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=   1/1    sparse Full capture discard_zero_pages=false:    367 us dirty_pages_scanned=65 zero_pages_folded=0 zero_pages_discarded=0 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=  16/16   sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=  16/16   sparse Full capture discard_zero_pages=false:   3653 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=0 memfd_committed=280 -> 4120 KiB warden_rss_shmem_delta=4096 KiB
kvm         fault_around=  64/64   sparse 64 touched / 4096 pages: faults=64 backed_frames=4098 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=  64/64   sparse Full capture discard_zero_pages=false:  13562 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=0 memfd_committed=280 -> 16408 KiB warden_rss_shmem_delta=16384 KiB
kvm         fault_around=  16/512  sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=  16/512  sparse Full capture discard_zero_pages=false:   3131 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=0 memfd_committed=280 -> 4120 KiB warden_rss_shmem_delta=4096 KiB
kvm         fault_around=1024/1024 sparse 64 touched / 4096 pages: faults=4 backed_frames=4098 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=1024/1024 sparse Full capture discard_zero_pages=false:  15330 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=0 memfd_committed=280 -> 16408 KiB warden_rss_shmem_delta=16384 KiB
kvm         fault_around=   1/1    sparse Full capture discard_zero_pages=true :    347 us dirty_pages_scanned=65 zero_pages_folded=0 zero_pages_discarded=0 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=  16/16   sparse Full capture discard_zero_pages=true :   4556 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=960 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=  64/64   sparse Full capture discard_zero_pages=true :  16086 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=4032 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=  16/512  sparse Full capture discard_zero_pages=true :   5396 us dirty_pages_scanned=1025 zero_pages_folded=960 zero_pages_discarded=960 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=1024/1024 sparse Full capture discard_zero_pages=true :  18515 us dirty_pages_scanned=4097 zero_pages_folded=4032 zero_pages_discarded=4032 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
```

Capture rows at `95d7d43`, min–max of the 3 runs (time, pages discarded, committed KiB after the
capture; before it: 296 KiB on systrap, 280 KiB on ptrace/KVM):

| window | systrap off | systrap on | ptrace off | ptrace on | KVM off | KVM on |
|---|---|---|---|---|---|---|
| `1/1` | 0.66–0.93 ms, 0, 296 | 0.57–2.89 ms, 0, 296 | 5.8–6.3 ms, 0, 280 | 3.5–6.2 ms, 0, 280 | 0.27–1.80 ms, 0, 280 | 0.28–1.38 ms, 0, 280 |
| `16/512` | 4.4–7.0 ms, 0, 4136 | 5.4–9.3 ms, 960, 296 | 8.0–10.7 ms, 0, 4120 | 10.8–37.9 ms, 960, 280 | 3.1–6.5 ms, 0, 4120 | 4.7–6.3 ms, 960, 280 |
| `64/64` | 18.6–25.7 ms, 0, 16424 | 20.1–39.4 ms, 4032, 296 | 21.3–35.1 ms, 0, 16408 | 26.6–54.4 ms, 4032, 280 | 13.6–20.4 ms, 0, 16408 | 16.1–30.7 ms, 4032, 280 |
| eager | 16.6–28.4 ms, 0, 16424 | 19.8–33.2 ms, 4032, 296 | 17.4–31.9 ms, 0, 16408 | 20.3–37.1 ms, 4032, 280 | 14.2–23.2 ms, 0, 16408 | 18.5–20.6 ms, 4032, 280 |

Every off/on time pair overlaps in this run except ptrace `16/512` (8.0–10.7 vs 10.8–37.9 ms,
by 0.1 ms).

### Earlier run at `0e54c45` (before the merge with #237; load 15–20)

```text
=== fault_path run 1 13:25:43 loadavg: 18.95 26.86 25.38
systrap     bare Platform::map 1 page =   4.862 us | pool alloc+extent_run+mark_dirty 1 page =   0.446 us
systrap     fault_around=   1/1    touch= 10.800 us/page (min  10.480, max  11.567) | mmap+touch= 10.801 us/page | handle_fault=  6.007 us/fault | faults=1024
systrap     fault_around=  16/16   touch=  3.434 us/page (min   2.895, max   4.329) | mmap+touch=  3.435 us/page | handle_fault= 12.041 us/fault | faults=64
systrap     fault_around=  64/64   touch=  4.155 us/page (min   3.882, max   4.417) | mmap+touch=  4.156 us/page | handle_fault= 56.310 us/fault | faults=16
systrap     fault_around=  16/512  touch=  2.768 us/page (min   2.601, max   3.027) | mmap+touch=  2.769 us/page | handle_fault= 49.485 us/fault | faults=7
systrap     fault_around=1024/1024 touch=  2.229 us/page (min   2.167, max   2.674) | mmap+touch=  2.229 us/page | handle_fault= 61.797 us/fault | faults=1
systrap     fault_around=   1/1    sparse 64 touched / 4096 pages: faults=64 backed_frames=66 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=   1/1    sparse Full capture discard_zero_pages=false:    741 us dirty_pages_scanned=65 zero_pages_folded=0 memfd_committed=288 -> 288 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=  16/16   sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=  16/16   sparse Full capture discard_zero_pages=false:   4720 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=288 -> 4128 KiB warden_rss_shmem_delta=4096 KiB
systrap     fault_around=  64/64   sparse 64 touched / 4096 pages: faults=64 backed_frames=4098 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=  64/64   sparse Full capture discard_zero_pages=false:  17919 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=288 -> 16416 KiB warden_rss_shmem_delta=16384 KiB
systrap     fault_around=  16/512  sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=  16/512  sparse Full capture discard_zero_pages=false:   4849 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=288 -> 4128 KiB warden_rss_shmem_delta=4096 KiB
systrap     fault_around=1024/1024 sparse 64 touched / 4096 pages: faults=4 backed_frames=4098 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=1024/1024 sparse Full capture discard_zero_pages=false:  17369 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=288 -> 16416 KiB warden_rss_shmem_delta=16384 KiB
systrap     fault_around=   1/1    sparse Full capture discard_zero_pages=true :    718 us dirty_pages_scanned=65 zero_pages_folded=0 memfd_committed=288 -> 288 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=  16/16   sparse Full capture discard_zero_pages=true :   5485 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=288 -> 288 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=  64/64   sparse Full capture discard_zero_pages=true :  20895 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=288 -> 288 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=  16/512  sparse Full capture discard_zero_pages=true :   5496 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=288 -> 288 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=1024/1024 sparse Full capture discard_zero_pages=true :  21277 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=288 -> 288 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=   1/1    touch=123.383 us/page (min 121.450, max 124.928) | mmap+touch=123.384 us/page | handle_fault= 80.562 us/fault | faults=1024
ptrace      fault_around=  16/16   touch=  9.875 us/page (min   9.772, max  10.003) | mmap+touch=  9.876 us/page | handle_fault= 80.500 us/fault | faults=64
ptrace      fault_around=  64/64   touch=  4.092 us/page (min   3.968, max   4.375) | mmap+touch=  4.093 us/page | handle_fault= 82.930 us/fault | faults=16
ptrace      fault_around=  16/512  touch=  3.031 us/page (min   2.983, max   3.103) | mmap+touch=  3.032 us/page | handle_fault= 91.247 us/fault | faults=7
ptrace      fault_around=1024/1024 touch=  2.161 us/page (min   2.148, max   2.395) | mmap+touch=  2.162 us/page | handle_fault= 90.382 us/fault | faults=1
ptrace      fault_around=   1/1    sparse 64 touched / 4096 pages: faults=64 backed_frames=66 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=   1/1    sparse Full capture discard_zero_pages=false:   4899 us dirty_pages_scanned=65 zero_pages_folded=0 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=  16/16   sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=  16/16   sparse Full capture discard_zero_pages=false:   8455 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=280 -> 4120 KiB warden_rss_shmem_delta=4096 KiB
ptrace      fault_around=  64/64   sparse 64 touched / 4096 pages: faults=64 backed_frames=4098 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=  64/64   sparse Full capture discard_zero_pages=false:  23180 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=280 -> 16408 KiB warden_rss_shmem_delta=16384 KiB
ptrace      fault_around=  16/512  sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=  16/512  sparse Full capture discard_zero_pages=false:   8778 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=280 -> 4120 KiB warden_rss_shmem_delta=4096 KiB
ptrace      fault_around=1024/1024 sparse 64 touched / 4096 pages: faults=4 backed_frames=4098 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=1024/1024 sparse Full capture discard_zero_pages=false:  18431 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=280 -> 16408 KiB warden_rss_shmem_delta=16384 KiB
ptrace      fault_around=   1/1    sparse Full capture discard_zero_pages=true :   4962 us dirty_pages_scanned=65 zero_pages_folded=0 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=  16/16   sparse Full capture discard_zero_pages=true :   9436 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=  64/64   sparse Full capture discard_zero_pages=true :  24850 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=  16/512  sparse Full capture discard_zero_pages=true :   9141 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=1024/1024 sparse Full capture discard_zero_pages=true :  21351 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=   1/1    touch= 20.901 us/page (min  20.897, max  21.591) | mmap+touch= 20.902 us/page | handle_fault=  0.611 us/fault | faults=1024
kvm         fault_around=  16/16   touch= 12.302 us/page (min  11.682, max  12.586) | mmap+touch= 12.303 us/page | handle_fault=  2.196 us/fault | faults=64
kvm         fault_around=  64/64   touch= 10.893 us/page (min  10.654, max  11.682) | mmap+touch= 10.894 us/page | handle_fault=  6.863 us/fault | faults=16
kvm         fault_around=  16/512  touch= 11.153 us/page (min  10.690, max  11.166) | mmap+touch= 11.154 us/page | handle_fault= 13.331 us/fault | faults=7
kvm         fault_around=1024/1024 touch= 10.661 us/page (min  10.644, max  10.710) | mmap+touch= 10.662 us/page | handle_fault= 35.877 us/fault | faults=1
kvm         fault_around=   1/1    sparse 64 touched / 4096 pages: faults=64 backed_frames=66 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=   1/1    sparse Full capture discard_zero_pages=false:    453 us dirty_pages_scanned=65 zero_pages_folded=0 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=  16/16   sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=  16/16   sparse Full capture discard_zero_pages=false:   3414 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=280 -> 4120 KiB warden_rss_shmem_delta=4096 KiB
kvm         fault_around=  64/64   sparse 64 touched / 4096 pages: faults=64 backed_frames=4098 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=  64/64   sparse Full capture discard_zero_pages=false:  17342 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=280 -> 16408 KiB warden_rss_shmem_delta=16384 KiB
kvm         fault_around=  16/512  sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=  16/512  sparse Full capture discard_zero_pages=false:   3429 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=280 -> 4120 KiB warden_rss_shmem_delta=4096 KiB
kvm         fault_around=1024/1024 sparse 64 touched / 4096 pages: faults=4 backed_frames=4098 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=1024/1024 sparse Full capture discard_zero_pages=false:  17207 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=280 -> 16408 KiB warden_rss_shmem_delta=16384 KiB
kvm         fault_around=   1/1    sparse Full capture discard_zero_pages=true :    465 us dirty_pages_scanned=65 zero_pages_folded=0 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=  16/16   sparse Full capture discard_zero_pages=true :   4602 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=  64/64   sparse Full capture discard_zero_pages=true :  20509 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=  16/512  sparse Full capture discard_zero_pages=true :   4580 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=1024/1024 sparse Full capture discard_zero_pages=true :  21273 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
=== fault_path run 2 13:25:49 loadavg: 17.39 26.27 25.21
systrap     bare Platform::map 1 page =   7.006 us | pool alloc+extent_run+mark_dirty 1 page =   0.351 us
systrap     fault_around=   1/1    touch= 12.400 us/page (min  10.616, max  19.630) | mmap+touch= 12.400 us/page | handle_fault=  6.593 us/fault | faults=1024
systrap     fault_around=  16/16   touch=  6.675 us/page (min   3.982, max  10.545) | mmap+touch=  6.676 us/page | handle_fault= 33.588 us/fault | faults=64
systrap     fault_around=  64/64   touch=  4.729 us/page (min   4.133, max   4.949) | mmap+touch=  4.729 us/page | handle_fault= 59.163 us/fault | faults=16
systrap     fault_around=  16/512  touch=  3.093 us/page (min   2.793, max   3.415) | mmap+touch=  3.093 us/page | handle_fault= 59.772 us/fault | faults=7
systrap     fault_around=1024/1024 touch=  2.450 us/page (min   2.177, max   3.105) | mmap+touch=  2.451 us/page | handle_fault= 74.110 us/fault | faults=1
systrap     fault_around=   1/1    sparse 64 touched / 4096 pages: faults=64 backed_frames=66 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=   1/1    sparse Full capture discard_zero_pages=false:    851 us dirty_pages_scanned=65 zero_pages_folded=0 memfd_committed=288 -> 288 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=  16/16   sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=  16/16   sparse Full capture discard_zero_pages=false:   5430 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=288 -> 4128 KiB warden_rss_shmem_delta=4096 KiB
systrap     fault_around=  64/64   sparse 64 touched / 4096 pages: faults=64 backed_frames=4098 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=  64/64   sparse Full capture discard_zero_pages=false:  19088 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=288 -> 16416 KiB warden_rss_shmem_delta=16384 KiB
systrap     fault_around=  16/512  sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=  16/512  sparse Full capture discard_zero_pages=false:   4694 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=288 -> 4128 KiB warden_rss_shmem_delta=4096 KiB
systrap     fault_around=1024/1024 sparse 64 touched / 4096 pages: faults=4 backed_frames=4098 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=1024/1024 sparse Full capture discard_zero_pages=false:  17206 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=288 -> 16416 KiB warden_rss_shmem_delta=16384 KiB
systrap     fault_around=   1/1    sparse Full capture discard_zero_pages=true :    854 us dirty_pages_scanned=65 zero_pages_folded=0 memfd_committed=288 -> 288 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=  16/16   sparse Full capture discard_zero_pages=true :   6414 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=288 -> 288 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=  64/64   sparse Full capture discard_zero_pages=true :  21841 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=288 -> 288 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=  16/512  sparse Full capture discard_zero_pages=true :   6504 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=288 -> 288 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=1024/1024 sparse Full capture discard_zero_pages=true :  21615 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=288 -> 288 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=   1/1    touch=136.327 us/page (min 134.293, max 137.788) | mmap+touch=136.329 us/page | handle_fault= 87.959 us/fault | faults=1024
ptrace      fault_around=  16/16   touch= 10.695 us/page (min  10.226, max  11.397) | mmap+touch= 10.696 us/page | handle_fault= 88.855 us/fault | faults=64
ptrace      fault_around=  64/64   touch=  4.606 us/page (min   4.408, max   4.623) | mmap+touch=  4.607 us/page | handle_fault= 96.702 us/fault | faults=16
ptrace      fault_around=  16/512  touch=  3.308 us/page (min   3.277, max   3.333) | mmap+touch=  3.310 us/page | handle_fault= 98.544 us/fault | faults=7
ptrace      fault_around=1024/1024 touch=  2.288 us/page (min   2.272, max   2.436) | mmap+touch=  2.289 us/page | handle_fault=108.917 us/fault | faults=1
ptrace      fault_around=   1/1    sparse 64 touched / 4096 pages: faults=64 backed_frames=66 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=   1/1    sparse Full capture discard_zero_pages=false:   5313 us dirty_pages_scanned=65 zero_pages_folded=0 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=  16/16   sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=  16/16   sparse Full capture discard_zero_pages=false:   9704 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=280 -> 4120 KiB warden_rss_shmem_delta=4096 KiB
ptrace      fault_around=  64/64   sparse 64 touched / 4096 pages: faults=64 backed_frames=4098 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=  64/64   sparse Full capture discard_zero_pages=false:  30815 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=280 -> 16408 KiB warden_rss_shmem_delta=16384 KiB
ptrace      fault_around=  16/512  sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=  16/512  sparse Full capture discard_zero_pages=false:   9689 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=280 -> 4120 KiB warden_rss_shmem_delta=4096 KiB
ptrace      fault_around=1024/1024 sparse 64 touched / 4096 pages: faults=4 backed_frames=4098 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=1024/1024 sparse Full capture discard_zero_pages=false:  20808 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=280 -> 16408 KiB warden_rss_shmem_delta=16384 KiB
ptrace      fault_around=   1/1    sparse Full capture discard_zero_pages=true :   5572 us dirty_pages_scanned=65 zero_pages_folded=0 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=  16/16   sparse Full capture discard_zero_pages=true :  12174 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=  64/64   sparse Full capture discard_zero_pages=true :  27442 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=  16/512  sparse Full capture discard_zero_pages=true :  10377 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=1024/1024 sparse Full capture discard_zero_pages=true :  26634 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=   1/1    touch= 26.096 us/page (min  23.274, max  27.973) | mmap+touch= 26.097 us/page | handle_fault=  0.921 us/fault | faults=1024
kvm         fault_around=  16/16   touch= 12.649 us/page (min  12.069, max  13.232) | mmap+touch= 12.650 us/page | handle_fault=  5.032 us/fault | faults=64
kvm         fault_around=  64/64   touch= 13.880 us/page (min  12.194, max  15.288) | mmap+touch= 13.882 us/page | handle_fault= 23.153 us/fault | faults=16
kvm         fault_around=  16/512  touch= 12.723 us/page (min  11.923, max  14.271) | mmap+touch= 12.723 us/page | handle_fault= 32.680 us/fault | faults=7
kvm         fault_around=1024/1024 touch= 11.954 us/page (min  11.453, max  13.560) | mmap+touch= 11.955 us/page | handle_fault=127.291 us/fault | faults=1
kvm         fault_around=   1/1    sparse 64 touched / 4096 pages: faults=64 backed_frames=66 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=   1/1    sparse Full capture discard_zero_pages=false:    599 us dirty_pages_scanned=65 zero_pages_folded=0 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=  16/16   sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=  16/16   sparse Full capture discard_zero_pages=false:   4976 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=280 -> 4120 KiB warden_rss_shmem_delta=4096 KiB
kvm         fault_around=  64/64   sparse 64 touched / 4096 pages: faults=64 backed_frames=4098 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=  64/64   sparse Full capture discard_zero_pages=false:  17679 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=280 -> 16408 KiB warden_rss_shmem_delta=16384 KiB
kvm         fault_around=  16/512  sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=  16/512  sparse Full capture discard_zero_pages=false:   3771 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=280 -> 4120 KiB warden_rss_shmem_delta=4096 KiB
kvm         fault_around=1024/1024 sparse 64 touched / 4096 pages: faults=4 backed_frames=4098 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=1024/1024 sparse Full capture discard_zero_pages=false:  20444 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=280 -> 16408 KiB warden_rss_shmem_delta=16384 KiB
kvm         fault_around=   1/1    sparse Full capture discard_zero_pages=true :    476 us dirty_pages_scanned=65 zero_pages_folded=0 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=  16/16   sparse Full capture discard_zero_pages=true :   5219 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=  64/64   sparse Full capture discard_zero_pages=true :  24390 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=  16/512  sparse Full capture discard_zero_pages=true :   4524 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=1024/1024 sparse Full capture discard_zero_pages=true :  19965 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
=== fault_path run 3 13:25:51 loadavg: 17.39 26.27 25.21
systrap     bare Platform::map 1 page =   5.144 us | pool alloc+extent_run+mark_dirty 1 page =   0.347 us
systrap     fault_around=   1/1    touch= 11.458 us/page (min  10.211, max  12.690) | mmap+touch= 11.459 us/page | handle_fault=  6.161 us/fault | faults=1024
systrap     fault_around=  16/16   touch=  4.100 us/page (min   2.923, max   5.313) | mmap+touch=  4.101 us/page | handle_fault= 17.058 us/fault | faults=64
systrap     fault_around=  64/64   touch=  4.220 us/page (min   3.874, max   4.527) | mmap+touch=  4.221 us/page | handle_fault= 57.277 us/fault | faults=16
systrap     fault_around=  16/512  touch=  2.768 us/page (min   2.647, max   3.281) | mmap+touch=  2.769 us/page | handle_fault= 48.414 us/fault | faults=7
systrap     fault_around=1024/1024 touch=  2.178 us/page (min   2.168, max   2.364) | mmap+touch=  2.179 us/page | handle_fault= 61.396 us/fault | faults=1
systrap     fault_around=   1/1    sparse 64 touched / 4096 pages: faults=64 backed_frames=66 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=   1/1    sparse Full capture discard_zero_pages=false:    887 us dirty_pages_scanned=65 zero_pages_folded=0 memfd_committed=288 -> 288 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=  16/16   sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=  16/16   sparse Full capture discard_zero_pages=false:   5428 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=288 -> 4128 KiB warden_rss_shmem_delta=4096 KiB
systrap     fault_around=  64/64   sparse 64 touched / 4096 pages: faults=64 backed_frames=4098 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=  64/64   sparse Full capture discard_zero_pages=false:  18469 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=288 -> 16416 KiB warden_rss_shmem_delta=16384 KiB
systrap     fault_around=  16/512  sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=  16/512  sparse Full capture discard_zero_pages=false:   4613 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=288 -> 4128 KiB warden_rss_shmem_delta=4096 KiB
systrap     fault_around=1024/1024 sparse 64 touched / 4096 pages: faults=4 backed_frames=4098 stub_rss=296 KiB warden_rss_shmem_delta=0 KiB
systrap     fault_around=1024/1024 sparse Full capture discard_zero_pages=false:  18930 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=288 -> 16416 KiB warden_rss_shmem_delta=16384 KiB
systrap     fault_around=   1/1    sparse Full capture discard_zero_pages=true :    725 us dirty_pages_scanned=65 zero_pages_folded=0 memfd_committed=288 -> 288 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=  16/16   sparse Full capture discard_zero_pages=true :   5366 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=288 -> 288 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=  64/64   sparse Full capture discard_zero_pages=true :  22122 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=288 -> 288 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=  16/512  sparse Full capture discard_zero_pages=true :   5204 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=288 -> 288 KiB warden_rss_shmem_delta=256 KiB
systrap     fault_around=1024/1024 sparse Full capture discard_zero_pages=true :  21418 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=288 -> 288 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=   1/1    touch=128.801 us/page (min 126.166, max 130.077) | mmap+touch=128.802 us/page | handle_fault= 83.957 us/fault | faults=1024
ptrace      fault_around=  16/16   touch= 10.677 us/page (min  10.170, max  12.868) | mmap+touch= 10.678 us/page | handle_fault= 89.708 us/fault | faults=64
ptrace      fault_around=  64/64   touch=  4.671 us/page (min   4.656, max   4.985) | mmap+touch=  4.671 us/page | handle_fault= 96.839 us/fault | faults=16
ptrace      fault_around=  16/512  touch=  3.387 us/page (min   3.137, max   3.685) | mmap+touch=  3.388 us/page | handle_fault=103.510 us/fault | faults=7
ptrace      fault_around=1024/1024 touch=  2.402 us/page (min   2.221, max   2.510) | mmap+touch=  2.403 us/page | handle_fault= 96.132 us/fault | faults=1
ptrace      fault_around=   1/1    sparse 64 touched / 4096 pages: faults=64 backed_frames=66 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=   1/1    sparse Full capture discard_zero_pages=false:   6192 us dirty_pages_scanned=65 zero_pages_folded=0 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=  16/16   sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=  16/16   sparse Full capture discard_zero_pages=false:  10531 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=280 -> 4120 KiB warden_rss_shmem_delta=4096 KiB
ptrace      fault_around=  64/64   sparse 64 touched / 4096 pages: faults=64 backed_frames=4098 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=  64/64   sparse Full capture discard_zero_pages=false:  25534 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=280 -> 16408 KiB warden_rss_shmem_delta=16384 KiB
ptrace      fault_around=  16/512  sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=  16/512  sparse Full capture discard_zero_pages=false:  10436 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=280 -> 4120 KiB warden_rss_shmem_delta=4096 KiB
ptrace      fault_around=1024/1024 sparse 64 touched / 4096 pages: faults=4 backed_frames=4098 stub_rss=n/a KiB warden_rss_shmem_delta=0 KiB
ptrace      fault_around=1024/1024 sparse Full capture discard_zero_pages=false:  22058 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=280 -> 16408 KiB warden_rss_shmem_delta=16384 KiB
ptrace      fault_around=   1/1    sparse Full capture discard_zero_pages=true :   5496 us dirty_pages_scanned=65 zero_pages_folded=0 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=  16/16   sparse Full capture discard_zero_pages=true :  11476 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=  64/64   sparse Full capture discard_zero_pages=true :  27290 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=  16/512  sparse Full capture discard_zero_pages=true :  10760 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
ptrace      fault_around=1024/1024 sparse Full capture discard_zero_pages=true :  25975 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=   1/1    touch= 25.514 us/page (min  24.138, max  27.017) | mmap+touch= 25.515 us/page | handle_fault=  0.957 us/fault | faults=1024
kvm         fault_around=  16/16   touch= 12.161 us/page (min  12.106, max  13.137) | mmap+touch= 12.162 us/page | handle_fault=  5.289 us/fault | faults=64
kvm         fault_around=  64/64   touch= 12.242 us/page (min  11.571, max  13.097) | mmap+touch= 12.243 us/page | handle_fault= 18.917 us/fault | faults=16
kvm         fault_around=  16/512  touch= 11.966 us/page (min  11.846, max  12.105) | mmap+touch= 11.967 us/page | handle_fault= 36.601 us/fault | faults=7
kvm         fault_around=1024/1024 touch= 11.214 us/page (min  10.787, max  13.416) | mmap+touch= 11.215 us/page | handle_fault= 90.375 us/fault | faults=1
kvm         fault_around=   1/1    sparse 64 touched / 4096 pages: faults=64 backed_frames=66 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=   1/1    sparse Full capture discard_zero_pages=false:    482 us dirty_pages_scanned=65 zero_pages_folded=0 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=  16/16   sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=  16/16   sparse Full capture discard_zero_pages=false:   3752 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=280 -> 4120 KiB warden_rss_shmem_delta=4096 KiB
kvm         fault_around=  64/64   sparse 64 touched / 4096 pages: faults=64 backed_frames=4098 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=  64/64   sparse Full capture discard_zero_pages=false:  18072 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=280 -> 16408 KiB warden_rss_shmem_delta=16384 KiB
kvm         fault_around=  16/512  sparse 64 touched / 4096 pages: faults=64 backed_frames=1026 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=  16/512  sparse Full capture discard_zero_pages=false:   4765 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=280 -> 4120 KiB warden_rss_shmem_delta=4096 KiB
kvm         fault_around=1024/1024 sparse 64 touched / 4096 pages: faults=4 backed_frames=4098 stub_rss=n/a KiB warden_rss_shmem_delta=264 KiB
kvm         fault_around=1024/1024 sparse Full capture discard_zero_pages=false:  19088 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=280 -> 16408 KiB warden_rss_shmem_delta=16384 KiB
kvm         fault_around=   1/1    sparse Full capture discard_zero_pages=true :    470 us dirty_pages_scanned=65 zero_pages_folded=0 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=  16/16   sparse Full capture discard_zero_pages=true :   5066 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=  64/64   sparse Full capture discard_zero_pages=true :  21052 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=  16/512  sparse Full capture discard_zero_pages=true :   4472 us dirty_pages_scanned=1025 zero_pages_folded=960 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
kvm         fault_around=1024/1024 sparse Full capture discard_zero_pages=true :  21267 us dirty_pages_scanned=4097 zero_pages_folded=4032 memfd_committed=280 -> 280 KiB warden_rss_shmem_delta=256 KiB
```

| window | systrap off | systrap on | ptrace off | ptrace on | KVM off | KVM on |
|---|---|---|---|---|---|---|
| `16/512` | 4.6–4.8 ms | 5.2–6.5 ms | 8.8–10.4 ms | 9.1–10.8 ms | 3.4–4.8 ms | 4.5–4.6 ms |
| `64/64` | 17.9–19.1 ms | 20.9–22.1 ms | 23.2–30.8 ms | 24.9–27.4 ms | 17.3–18.1 ms | 20.5–24.4 ms |
| eager | 17.2–18.9 ms | 21.3–21.6 ms | 18.4–22.1 ms | 21.4–26.6 ms | 17.2–20.4 ms | 20.0–21.3 ms |

Here the systrap rows separate (discard adds 0.4–1.9 ms to `16/512`, 1.8–4.2 ms to `64/64`,
2.4–4.4 ms to eager). The ptrace and KVM rows overlap and decide nothing, except KVM `64/64`
(17.3–18.1 vs 20.5–24.4 ms).

### Raw output (`snapshot_runsc_bench` at `95d7d43`, dense 16 MiB guest)

All 10 invocations exited 0. The capture lines, last trial of each run:

```text
discard_zero_pages=false   (keep runs 1-5, identical every run)
ptrace_capture (last trial): full_dirty_pages_scanned=4114 delta_dirty_pages_scanned=17 memfd_committed_kib before_full=16400 after_full=16460 after_delta=16464
kvm_capture (last trial): full_dirty_pages_scanned=4114 delta_dirty_pages_scanned=17 memfd_committed_kib before_full=16400 after_full=16460 after_delta=16464
discard_zero_pages=true    (discard runs 1-2)
ptrace_capture (last trial): full_dirty_pages_scanned=4114 delta_dirty_pages_scanned=17 memfd_committed_kib before_full=16400 after_full=16400 after_delta=16404
kvm_capture (last trial): full_dirty_pages_scanned=4114 delta_dirty_pages_scanned=17 memfd_committed_kib before_full=16400 after_full=16400 after_delta=16404
discard_zero_pages=true    (discard runs 3-5)
ptrace_capture (last trial): full_dirty_pages_scanned=4114 delta_dirty_pages_scanned=17 memfd_committed_kib before_full=16400 after_full=16400 after_delta=16400
kvm_capture (last trial): full_dirty_pages_scanned=4114 delta_dirty_pages_scanned=17 memfd_committed_kib before_full=16400 after_full=16400 after_delta=16404
```

| Row (3-trial median per run, runs 1–5) | discard off | discard on |
|---|---|---|
| Ptrace Full STW pause, ms | 1.92, 1.82, 2.41, 1.48, 2.12 | 1.76, 1.70, 1.73, 1.85, 1.62 |
| Ptrace Full total, ms | 64.29, 30.47, 97.47, 150.19, 51.55 | 32.17, 38.91, 61.81, 54.30, 126.06 |
| KVM Full STW pause, ms | 0.18, 0.29, 0.17, 0.19, 0.18 | 0.17, 0.18, 0.24, 0.18, 0.27 |
| KVM Full total, ms | 19.72, 28.21, 23.78, 23.96, 22.95 | 23.01, 28.07, 76.32, 26.83, 103.58 |

### Decision

1. **Capture commits never-written pages; measured.** With discard off, one Full capture of the
   sparse pass leaves about 4.1 MiB committed for `16/512` and 16.4 MiB for eager, against the
   ~0.3 MiB of touched pages for `1/1`, on all three platforms. Every backed page is scanned:
   `dirty_pages_scanned` 65 / 1025 / 4097.
2. **`discard_zero_pages` on by default.** It returns the window pages (960 for `16/512`, 4032
   for eager) and leaves only the touched pages committed. Its time cost is not decided at
   `95d7d43`: every off/on range overlaps but one, by 0.1 ms. The quieter run at `0e54c45`,
   before the merge with #237, separated it on systrap only (+0.4–1.9 ms for `16/512`,
   +1.8–4.4 ms for `64/64` and eager). The default rests on the memory figure, a page count
   that does not move with load: 960 pages (3.75 MiB) per sparse 16 MiB for `16/512`. Turn it
   off per capture if commit latency matters more than host memory.
3. **Still `16/512`, not eager.** Discard removes eager's memory cost but not its scan cost: a
   Full capture of the sparse 16 MiB region takes 16.6–33.2 ms for eager against 4.4–9.3 ms for
   `16/512` on systrap at `95d7d43` (17.2–21.6 vs 4.6–6.5 ms at `0e54c45`; no overlap in
   either), and that grows with every reserved byte of anonymous memory. Eager's dense-touch
   gain is 2.2–2.8 vs 2.7–3.9 µs/page on systrap (the two runs at `95d7d43` that do not overlap),
   2–4 ms per 16 MiB touched. `16/512` is settled against `1/1` and against eager on this
   host.

Reopen if capture can skip never-written pages without reading them (a `Host` call answering
`SEEK_DATA`/`SEEK_HOLE` on the backing memfd, which is a `rvisor-kernel-core` contract change),
which removes eager's scan cost, or if bare-metal numbers rank the candidates differently.

## Device Mappings: Cost for a Space Without One (#477)

Question: what do the device-mapping hunks (the `DeviceRuns` list beside `ActiveState`, the
`MappingKind::Device` checks) cost an address space that never maps a device? By reading the
code, these are the only additions on those paths:
- `unmap_active_ranges_locked` (every `munmap`, `MAP_FIXED` replacement, `brk` shrink and
  `madvise` discard): one `try_write` of the empty `DeviceRuns` and one empty scan per range,
  with no allocation.
- `mprotect`: one `try_read` and one empty filter.
- `handle_fault`: one kind compare.
- `fork_cow`: one compare per VMA.
- `destroy_address_space`: one `try_write` and an empty drain.

Measured only for the fault path, the one path an existing benchmark covers here.

- **Command:** `cargo bench -p rvisor-kernel-mm --bench fault_path`, in six back-to-back
  invocations alternating with / without.
  - "with" is branch `gpu-guest-mmap` at `e8e51a72`.
  - "without" is the same checkout with `crates/rvisor-kernel-mm` and
    `crates/rvisor-warden-snapshot` replaced by `origin/main` `03f3b932`, which is the same mm
    and snapshot code as this branch's merge base `f7ea4cb9`:
    `git checkout origin/main -- crates/rvisor-kernel-mm crates/rvisor-warden-snapshot`, run, then
    `git checkout HEAD -- …`.
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile.
- **Machine:** AMD Ryzen 9 9950X3D (16C/32T), Ubuntu 24.04 under WSL2, Linux
  6.18.58.1-microsoft-standard-WSL2, nested virtualisation. Shared host: the 1-minute load
  average was 23–25 throughout, as printed with each round.

Raw output (dense rows only, medians of the bench's 7 repetitions):

```
# round 1 with load 23.57 29.31 45.84
systrap     fault_around=   1/1    touch= 10.877 us/page (min   9.733, max  11.454) | mmap+touch= 10.878 us/page | handle_fault=  4.151 us/fault | faults=1024
systrap     fault_around=  16/16   touch=  4.820 us/page (min   3.194, max   7.532) | mmap+touch=  4.820 us/page | handle_fault= 22.626 us/fault | faults=64
systrap     fault_around=  64/64   touch=  4.927 us/page (min   4.440, max   5.010) | mmap+touch=  4.928 us/page | handle_fault= 55.145 us/fault | faults=16
systrap     fault_around=  16/512  touch=  3.171 us/page (min   2.938, max   4.307) | mmap+touch=  3.171 us/page | handle_fault= 59.487 us/fault | faults=7
systrap     fault_around=1024/1024 touch=  2.878 us/page (min   2.457, max   3.847) | mmap+touch=  2.878 us/page | handle_fault= 74.561 us/fault | faults=1
ptrace      fault_around=   1/1    touch=146.895 us/page (min 143.464, max 156.695) | mmap+touch=146.896 us/page | handle_fault= 95.781 us/fault | faults=1024
ptrace      fault_around=  16/16   touch= 11.622 us/page (min  11.456, max  12.098) | mmap+touch= 11.623 us/page | handle_fault= 97.253 us/fault | faults=64
ptrace      fault_around=  64/64   touch=  4.796 us/page (min   4.554, max   4.904) | mmap+touch=  4.796 us/page | handle_fault= 97.452 us/fault | faults=16
ptrace      fault_around=  16/512  touch=  3.448 us/page (min   3.350, max   3.486) | mmap+touch=  3.449 us/page | handle_fault=103.153 us/fault | faults=7
ptrace      fault_around=1024/1024 touch=  2.445 us/page (min   2.441, max   2.484) | mmap+touch=  2.446 us/page | handle_fault=111.325 us/fault | faults=1
kvm         fault_around=   1/1    touch= 30.512 us/page (min  29.456, max  37.506) | mmap+touch= 30.515 us/page | handle_fault=  1.850 us/fault | faults=1024
kvm         fault_around=  16/16   touch= 17.732 us/page (min  13.736, max  21.259) | mmap+touch= 17.735 us/page | handle_fault=  8.104 us/fault | faults=64
kvm         fault_around=  64/64   touch= 16.149 us/page (min  14.242, max  16.319) | mmap+touch= 16.151 us/page | handle_fault= 25.471 us/fault | faults=16
kvm         fault_around=  16/512  touch= 14.796 us/page (min  13.765, max  18.011) | mmap+touch= 14.799 us/page | handle_fault= 55.036 us/fault | faults=7
kvm         fault_around=1024/1024 touch= 12.014 us/page (min  11.991, max  14.146) | mmap+touch= 12.016 us/page | handle_fault=134.038 us/fault | faults=1
# round 1 without load 23.57 29.31 45.84
systrap     fault_around=   1/1    touch=  8.697 us/page (min   7.842, max   9.719) | mmap+touch=  8.697 us/page | handle_fault=  3.344 us/fault | faults=1024
systrap     fault_around=  16/16   touch=  3.836 us/page (min   3.008, max   4.387) | mmap+touch=  3.838 us/page | handle_fault= 12.647 us/fault | faults=64
systrap     fault_around=  64/64   touch=  4.179 us/page (min   3.797, max   4.314) | mmap+touch=  4.179 us/page | handle_fault= 51.239 us/fault | faults=16
systrap     fault_around=  16/512  touch=  2.966 us/page (min   2.760, max   3.149) | mmap+touch=  2.966 us/page | handle_fault= 44.570 us/fault | faults=7
systrap     fault_around=1024/1024 touch=  2.307 us/page (min   2.248, max   2.912) | mmap+touch=  2.309 us/page | handle_fault= 71.135 us/fault | faults=1
ptrace      fault_around=   1/1    touch=145.760 us/page (min 145.591, max 147.604) | mmap+touch=145.761 us/page | handle_fault= 95.393 us/fault | faults=1024
ptrace      fault_around=  16/16   touch= 11.871 us/page (min  11.679, max  12.032) | mmap+touch= 11.871 us/page | handle_fault= 97.504 us/fault | faults=64
ptrace      fault_around=  64/64   touch=  4.854 us/page (min   4.851, max   5.218) | mmap+touch=  4.854 us/page | handle_fault=101.649 us/fault | faults=16
ptrace      fault_around=  16/512  touch=  3.404 us/page (min   3.333, max   3.753) | mmap+touch=  3.404 us/page | handle_fault= 96.024 us/fault | faults=7
ptrace      fault_around=1024/1024 touch=  2.514 us/page (min   2.482, max   2.637) | mmap+touch=  2.514 us/page | handle_fault=122.976 us/fault | faults=1
kvm         fault_around=   1/1    touch= 23.428 us/page (min  23.354, max  23.782) | mmap+touch= 23.429 us/page | handle_fault=  0.798 us/fault | faults=1024
kvm         fault_around=  16/16   touch= 12.019 us/page (min  11.941, max  12.917) | mmap+touch= 12.020 us/page | handle_fault=  4.192 us/fault | faults=64
kvm         fault_around=  64/64   touch= 11.501 us/page (min  11.377, max  11.562) | mmap+touch= 11.502 us/page | handle_fault= 16.918 us/fault | faults=16
kvm         fault_around=  16/512  touch= 11.033 us/page (min  11.009, max  11.371) | mmap+touch= 11.034 us/page | handle_fault= 28.782 us/fault | faults=7
kvm         fault_around=1024/1024 touch= 10.898 us/page (min  10.685, max  11.113) | mmap+touch= 10.899 us/page | handle_fault= 88.537 us/fault | faults=1
# round 2 with load 23.66 29.15 45.61
systrap     fault_around=   1/1    touch=  9.068 us/page (min   7.790, max   9.768) | mmap+touch=  9.069 us/page | handle_fault=  3.568 us/fault | faults=1024
systrap     fault_around=  16/16   touch=  3.731 us/page (min   2.788, max   4.763) | mmap+touch=  3.733 us/page | handle_fault= 11.983 us/fault | faults=64
systrap     fault_around=  64/64   touch=  4.280 us/page (min   3.842, max   4.740) | mmap+touch=  4.280 us/page | handle_fault= 52.981 us/fault | faults=16
systrap     fault_around=  16/512  touch=  3.344 us/page (min   2.858, max   3.549) | mmap+touch=  3.344 us/page | handle_fault= 55.443 us/fault | faults=7
systrap     fault_around=1024/1024 touch=  2.412 us/page (min   2.244, max   2.601) | mmap+touch=  2.412 us/page | handle_fault= 71.486 us/fault | faults=1
ptrace      fault_around=   1/1    touch= 55.578 us/page (min  50.863, max 146.655) | mmap+touch= 55.581 us/page | handle_fault= 27.918 us/fault | faults=1024
ptrace      fault_around=  16/16   touch=  8.320 us/page (min   6.213, max   8.676) | mmap+touch=  8.322 us/page | handle_fault= 48.732 us/fault | faults=64
ptrace      fault_around=  64/64   touch=  5.913 us/page (min   4.059, max   9.315) | mmap+touch=  5.914 us/page | handle_fault= 61.638 us/fault | faults=16
ptrace      fault_around=  16/512  touch=  4.297 us/page (min   3.285, max   4.451) | mmap+touch=  4.298 us/page | handle_fault= 93.186 us/fault | faults=7
ptrace      fault_around=1024/1024 touch=  3.921 us/page (min   3.328, max   3.964) | mmap+touch=  3.922 us/page | handle_fault=126.939 us/fault | faults=1
kvm         fault_around=   1/1    touch= 36.226 us/page (min  32.249, max  38.278) | mmap+touch= 36.227 us/page | handle_fault=  1.475 us/fault | faults=1024
kvm         fault_around=  16/16   touch= 19.888 us/page (min  17.639, max  19.897) | mmap+touch= 19.892 us/page | handle_fault=  8.076 us/fault | faults=64
kvm         fault_around=  64/64   touch= 18.693 us/page (min  14.835, max  18.835) | mmap+touch= 18.694 us/page | handle_fault= 25.168 us/fault | faults=16
kvm         fault_around=  16/512  touch= 16.242 us/page (min  15.975, max  17.644) | mmap+touch= 16.244 us/page | handle_fault= 24.539 us/fault | faults=7
kvm         fault_around=1024/1024 touch= 15.378 us/page (min  14.531, max  17.024) | mmap+touch= 15.380 us/page | handle_fault= 59.482 us/fault | faults=1
# round 2 without load 25.13 29.36 45.59
systrap     fault_around=   1/1    touch= 10.563 us/page (min   7.908, max  29.142) | mmap+touch= 10.563 us/page | handle_fault=  4.525 us/fault | faults=1024
systrap     fault_around=  16/16   touch=  4.793 us/page (min   3.870, max   8.475) | mmap+touch=  4.793 us/page | handle_fault= 18.846 us/fault | faults=64
systrap     fault_around=  64/64   touch=  4.655 us/page (min   4.484, max   4.740) | mmap+touch=  4.655 us/page | handle_fault= 58.397 us/fault | faults=16
systrap     fault_around=  16/512  touch=  3.186 us/page (min   2.898, max   3.642) | mmap+touch=  3.191 us/page | handle_fault= 62.494 us/fault | faults=7
systrap     fault_around=1024/1024 touch=  2.371 us/page (min   2.298, max   3.619) | mmap+touch=  2.373 us/page | handle_fault= 79.139 us/fault | faults=1
ptrace      fault_around=   1/1    touch=144.541 us/page (min  98.533, max 145.127) | mmap+touch=144.542 us/page | handle_fault= 94.888 us/fault | faults=1024
ptrace      fault_around=  16/16   touch= 12.297 us/page (min  10.661, max  12.782) | mmap+touch= 12.298 us/page | handle_fault=103.788 us/fault | faults=64
ptrace      fault_around=  64/64   touch=  5.277 us/page (min   5.035, max   5.701) | mmap+touch=  5.277 us/page | handle_fault=105.680 us/fault | faults=16
ptrace      fault_around=  16/512  touch=  3.724 us/page (min   3.367, max   3.887) | mmap+touch=  3.725 us/page | handle_fault=106.335 us/fault | faults=7
ptrace      fault_around=1024/1024 touch=  2.529 us/page (min   2.523, max   3.247) | mmap+touch=  2.529 us/page | handle_fault=108.680 us/fault | faults=1
kvm         fault_around=   1/1    touch= 27.288 us/page (min  26.130, max  31.309) | mmap+touch= 27.289 us/page | handle_fault=  1.056 us/fault | faults=1024
kvm         fault_around=  16/16   touch= 13.573 us/page (min  13.377, max  15.859) | mmap+touch= 13.574 us/page | handle_fault=  5.472 us/fault | faults=64
kvm         fault_around=  64/64   touch= 12.593 us/page (min  11.543, max  12.844) | mmap+touch= 12.593 us/page | handle_fault= 15.442 us/fault | faults=16
kvm         fault_around=  16/512  touch= 12.161 us/page (min  11.614, max  12.280) | mmap+touch= 12.162 us/page | handle_fault= 30.891 us/fault | faults=7
kvm         fault_around=1024/1024 touch= 11.994 us/page (min  11.686, max  12.070) | mmap+touch= 11.995 us/page | handle_fault= 86.428 us/fault | faults=1
# round 3 with load 24.47 29.16 45.44
systrap     fault_around=   1/1    touch= 11.903 us/page (min   9.400, max  14.123) | mmap+touch= 11.904 us/page | handle_fault=  5.244 us/fault | faults=1024
systrap     fault_around=  16/16   touch=  5.114 us/page (min   3.089, max  11.794) | mmap+touch=  5.116 us/page | handle_fault= 21.240 us/fault | faults=64
systrap     fault_around=  64/64   touch=  4.865 us/page (min   4.410, max   6.090) | mmap+touch=  4.866 us/page | handle_fault= 61.235 us/fault | faults=16
systrap     fault_around=  16/512  touch=  3.501 us/page (min   2.819, max   4.526) | mmap+touch=  3.501 us/page | handle_fault= 59.716 us/fault | faults=7
systrap     fault_around=1024/1024 touch=  2.975 us/page (min   2.331, max   3.573) | mmap+touch=  2.977 us/page | handle_fault=104.268 us/fault | faults=1
ptrace      fault_around=   1/1    touch=158.074 us/page (min 156.707, max 160.853) | mmap+touch=158.075 us/page | handle_fault=103.889 us/fault | faults=1024
ptrace      fault_around=  16/16   touch= 12.749 us/page (min  12.704, max  12.861) | mmap+touch= 12.751 us/page | handle_fault=104.261 us/fault | faults=64
ptrace      fault_around=  64/64   touch=  5.862 us/page (min   5.303, max   6.009) | mmap+touch=  5.864 us/page | handle_fault=117.565 us/fault | faults=16
ptrace      fault_around=  16/512  touch=  3.987 us/page (min   3.549, max   4.158) | mmap+touch=  3.989 us/page | handle_fault=110.278 us/fault | faults=7
ptrace      fault_around=1024/1024 touch=  3.252 us/page (min   2.828, max   3.338) | mmap+touch=  3.253 us/page | handle_fault=166.059 us/fault | faults=1
kvm         fault_around=   1/1    touch= 26.099 us/page (min  24.645, max  28.074) | mmap+touch= 26.100 us/page | handle_fault=  1.243 us/fault | faults=1024
kvm         fault_around=  16/16   touch= 13.101 us/page (min  13.062, max  13.358) | mmap+touch= 13.102 us/page | handle_fault=  5.861 us/fault | faults=64
kvm         fault_around=  64/64   touch= 12.037 us/page (min  11.922, max  12.216) | mmap+touch= 12.039 us/page | handle_fault= 19.325 us/fault | faults=16
kvm         fault_around=  16/512  touch= 12.412 us/page (min  12.077, max  15.419) | mmap+touch= 12.415 us/page | handle_fault= 39.049 us/fault | faults=7
kvm         fault_around=1024/1024 touch= 11.962 us/page (min  11.765, max  13.304) | mmap+touch= 11.963 us/page | handle_fault=118.119 us/fault | faults=1
# round 3 without load 24.76 29.14 45.34
systrap     fault_around=   1/1    touch=  9.415 us/page (min   9.206, max  11.495) | mmap+touch=  9.416 us/page | handle_fault=  3.770 us/fault | faults=1024
systrap     fault_around=  16/16   touch=  4.387 us/page (min   2.873, max   5.056) | mmap+touch=  4.390 us/page | handle_fault= 16.252 us/fault | faults=64
systrap     fault_around=  64/64   touch=  4.293 us/page (min   4.009, max   4.485) | mmap+touch=  4.294 us/page | handle_fault= 51.230 us/fault | faults=16
systrap     fault_around=  16/512  touch=  3.150 us/page (min   2.947, max   3.498) | mmap+touch=  3.152 us/page | handle_fault= 45.888 us/fault | faults=7
systrap     fault_around=1024/1024 touch=  2.699 us/page (min   2.463, max   2.858) | mmap+touch=  2.701 us/page | handle_fault= 68.610 us/fault | faults=1
ptrace      fault_around=   1/1    touch=156.330 us/page (min 149.197, max 158.322) | mmap+touch=156.331 us/page | handle_fault=102.590 us/fault | faults=1024
ptrace      fault_around=  16/16   touch= 12.164 us/page (min  12.018, max  13.684) | mmap+touch= 12.164 us/page | handle_fault=100.165 us/fault | faults=64
ptrace      fault_around=  64/64   touch=  5.132 us/page (min   4.946, max   5.187) | mmap+touch=  5.132 us/page | handle_fault=108.346 us/fault | faults=16
ptrace      fault_around=  16/512  touch=  3.814 us/page (min   3.446, max   4.785) | mmap+touch=  3.815 us/page | handle_fault=108.238 us/fault | faults=7
ptrace      fault_around=1024/1024 touch=  2.741 us/page (min   2.555, max   2.819) | mmap+touch=  2.742 us/page | handle_fault=115.544 us/fault | faults=1
kvm         fault_around=   1/1    touch= 34.757 us/page (min  29.777, max  36.103) | mmap+touch= 34.762 us/page | handle_fault=  2.322 us/fault | faults=1024
kvm         fault_around=  16/16   touch= 19.816 us/page (min  18.608, max  20.058) | mmap+touch= 19.818 us/page | handle_fault=  9.320 us/fault | faults=64
kvm         fault_around=  64/64   touch= 17.093 us/page (min  16.061, max  17.138) | mmap+touch= 17.096 us/page | handle_fault= 24.737 us/fault | faults=16
kvm         fault_around=  16/512  touch= 15.707 us/page (min  15.557, max  19.623) | mmap+touch= 15.708 us/page | handle_fault= 45.253 us/fault | faults=7
kvm         fault_around=1024/1024 touch= 16.486 us/page (min  16.143, max  16.744) | mmap+touch= 16.488 us/page | handle_fault=115.649 us/fault | faults=1
```

**Decision: none.** Between rounds of the same variant the spread is wider than any gap between
the variants. For example, kvm `handle_fault` at `fault_around=1/1` was 1.850 / 1.475 / 1.243
µs with and 0.798 / 1.056 / 2.322 µs without; ptrace touch at `1/1` was 146.9 / 55.6 / 158.1
with and 145.8 / 144.5 / 156.3 without. The added work, one compare per fault, is not
measurable on this host. `munmap` and `mprotect` have no benchmark in this crate, so their
cost is stated from the code above and not measured.
---

# Resident File Fault-Around & `destroy_address_space` Teardown (`fork_exec_cost`, 2026-11-30)

## Context & Changes Measured

1. **Resident contiguous file fault-around (`MmManager::handle_file_fault`, `MmConfig::file_fault_around_pages`):**
   On non-write resident file faults (`MAP_PRIVATE` read/exec before CoW, and `MAP_SHARED` read/exec
   when `!target_prot.write()`), maps up to `file_fault_around_pages` already-cached contiguous
   pages from the containing `FileExtent` in a single `Platform::map`, clamped to `[vma.start, vma.end)`,
   `valid_file_pages(file_size)` (preserving `SIGBUS`), and the unoccupied `ActiveState` gap (never
   overwriting existing or CoW-private runs, never invoking `FileBacking::page_in`, and dropping
   `FileContent` lock before `Platform::map`).
2. **One-shot `destroy_address_space` teardown (`MmManager::destroy_address_space`):**
   Removed the per-run `Platform::unmap` loop immediately preceding `Platform::destroy_address_space`
   (after auditing all backends: `systrap/x86_64`, `systrap/arm64`, `kvm/x86_64`, `ptrace/x86_64`,
   `ptrace/arm64`, and `MockPlatform`), and ordered `Platform::destroy_address_space` before
   `release_pending_rmap_unpins` and `ExtentPool::release_range`.

## Command & Environment

- **Command:** `cargo bench -p rvisor-kernel-sys --bench fork_exec_cost`
- **Base commit:** `b091ee22` (branch `kernel-file-fault-around`, `bench` profile `[optimized]`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Machine:** Linux `6.18.58.1-microsoft-standard-WSL2` x86_64, AMD Ryzen 9 9950X3D 16-Core Processor (32 logical CPUs)
- **Load average at start:** `27.03 19.61 12.52` (interleaved across all 4 windows, 3 repeats per window)

## Raw Output

```text
=== fork_exec_cost (SeccompTrapPlatform, reps=3) loadavg: 27.03 19.61 12.52 7/1419 1639443 ===

[1] Isolated 256-page resident FileContent dense read-fault + destroy_address_space:
window         min_us     med_us     max_us  med_us/pg   faults     maps   unmaps
1              1957.9     2098.0     2175.9       8.20      256      256        0
16             1067.1     1211.7     1440.2       4.73       16       16        0
64             1010.7     1117.5     1427.4       4.37        4        4        0
256             885.5      953.7     1002.4       3.73        1        1        0

[2] 50 x /bin/true (fork + execve + wait4, 2074 KiB static busybox):
window         min_ms     med_ms     max_ms    ms/iter     faults       maps     unmaps
1              188.14     198.86     199.16      3.977       6359       6408          0
16             166.16     171.95     177.94      3.439       2842       2884          0
64             166.28     170.25     197.63      3.405       2023       2067          0
256            156.78     159.25     436.36      3.185       2023       2068          0
```

## Decision

**Selected:** `DEFAULT_FILE_FAULT_AROUND_PAGES = 64` (256 KiB, matching `MAX_COW_BATCH_PAGES`).

1. **Captures 100% of the fault & `Platform::map` reduction on `50 x /bin/true`:**
   - Faults drop from **6,359** (`window = 1`) to **2,023** (`window = 64`, **-68.2%**, ~40.5 faults/iter),
     identical to `window = 256` (2,023) because `write_file` allocates extents in `MAX_COW_BATCH_PAGES = 64`-page
     chunks, while `window = 16` leaves 819 extra faults/maps (2,842).
   - `Platform::map` RPCs drop from **6,408** to **2,067** (**-67.7%**).
   - `Platform::unmap` RPCs during `destroy_address_space` drop to **0** (down from ~72/iter = ~3,600 total).
   - Median wall time on `50 x /bin/true` improves from **198.86 ms (3.977 ms/iter)** to **170.25 ms (3.405 ms/iter)**
     (-14.4%, with `window = 16` / `64` / `256` wall spreads overlapping under high shared-host load; the fault and
     `Platform::map` counts are deterministic).
2. **Dense resident file read-fault microbench (256 pages):**
   - `window = 64` cuts faults and `Platform::map` calls by **98.4%** (256 -> 4) and median wall time by
     **46.7%** (2,098.0 µs -> 1,117.5 µs, 8.20 -> 4.37 µs/page).
3. **Bounded over-mapping:**
   - 256 KiB avoids mapping 1 MiB of unused PTEs on sparse accesses into large resident files while still
     mapping full 64-page `write_file` extents in a single RPC.

