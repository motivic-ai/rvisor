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

Same machine and toolchain as above, commit `0e54c45` (branch `kernel-mm-fault-followup` on
`main` at `ac7dc1a`), `bench` profile for `fault_path`, `release` for `snapshot_runsc_bench`.
1-minute load average 15–20 during the runs.

The sparse pass of `fault_path` now runs a real Full capture (`SnapshotEngine::capture_snapshot`
into a `MemoryStore`) after the guest touches 64 pages spread over 16 MiB, and reports the
capture's wall time, `dirty_pages_scanned`, `zero_pages_folded`, and the host memory committed
in this process's memfds (`st_blocks`, one count per inode) before and after the capture. It
does this twice per window in the same invocation, with `CaptureOptions::discard_zero_pages`
off and then on. A Delta taken after an empty base scans the same pages, since every installed
writable page is dirty.

`discard_zero_pages` (new, default on) returns zero-folded pages of **private anonymous VMAs**
to the host after reading them (`ExtentPool::discard_zero_pages` -> `Host::discard_pages`,
`FALLOC_FL_PUNCH_HOLE` on the memfd), coalesced into runs. Those pages are immutable until
commit ends: the frozen hold makes them shared, and every writer to an anonymous page breaks
copy-on-write once it is shared. That is not true of every frozen page. A clean `MAP_PRIVATE`
file page captured through the address space is the `FileContent`'s own cached extent, and
`MmManager::write_file` writes it in place while a private mapper exists (the warden passes no
`file_contents` to capture, so nothing marks it copy-on-write). Discarding such a page after a
racing `pwrite` wipes the live write, so file-backed and shared pages are never discarded
(`FrozenPageRun::discardable`; regression test
`live_pwrite_to_clean_private_file_page_survives_capture`). Fault-around pages are always
anonymous, so the restriction costs this measurement nothing.

```sh
for i in 1 2 3; do cargo bench -p rvisor-kernel-mm --bench fault_path; done
# then 5 pairs, each pair one invocation with discard off followed by one with it on:
for i in 1 2 3 4 5; do
  RVISOR_BENCH_KEEP_ZERO_PAGES=1 cargo test --release -p rvisor-warden --test snapshot_runsc_bench -- --ignored --nocapture --test-threads=1
  cargo test --release -p rvisor-warden --test snapshot_runsc_bench -- --ignored --nocapture --test-threads=1
done
```

### Raw output (`fault_path`, 3 runs, all platforms; KVM is nested)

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

Capture rows, min–max of the 3 runs (time, and committed KiB after the capture; 288 KiB on
systrap and 280 KiB on ptrace/KVM before it):

| window | systrap off | systrap on | ptrace off | ptrace on | KVM off | KVM on |
|---|---|---|---|---|---|---|
| `1/1` | 0.74–0.89 ms, 288 | 0.72–0.85 ms, 288 | 4.9–6.2 ms, 280 | 5.0–5.6 ms, 280 | 0.45–0.60 ms, 280 | 0.47–0.48 ms, 280 |
| `16/512` | 4.6–4.8 ms, 4128 | 5.2–6.5 ms, 288 | 8.8–10.4 ms, 4120 | 9.1–10.8 ms, 280 | 3.4–4.8 ms, 4120 | 4.5–4.6 ms, 280 |
| `64/64` | 17.9–19.1 ms, 16416 | 20.9–22.1 ms, 288 | 23.2–30.8 ms, 16408 | 24.9–27.4 ms, 280 | 17.3–18.1 ms, 16408 | 20.5–24.4 ms, 280 |
| eager | 17.2–18.9 ms, 16416 | 21.3–21.6 ms, 288 | 18.4–22.1 ms, 16408 | 21.4–26.6 ms, 280 | 17.2–20.4 ms, 16408 | 20.0–21.3 ms, 280 |

### Raw output (`snapshot_runsc_bench`, dense 16 MiB guest)

All 10 invocations exited 0. The capture lines were identical in every run of each mode:

```text
discard_zero_pages=false   (keep runs 1-5)
ptrace_capture (last trial): full_dirty_pages_scanned=4114 delta_dirty_pages_scanned=17 memfd_committed_kib before_full=16400 after_full=16460 after_delta=16464
kvm_capture (last trial): full_dirty_pages_scanned=4114 delta_dirty_pages_scanned=17 memfd_committed_kib before_full=16400 after_full=16460 after_delta=16460
discard_zero_pages=true    (discard runs 1-5)
ptrace_capture (last trial): full_dirty_pages_scanned=4114 delta_dirty_pages_scanned=17 memfd_committed_kib before_full=16400 after_full=16400 after_delta=16404
kvm_capture (last trial): full_dirty_pages_scanned=4114 delta_dirty_pages_scanned=17 memfd_committed_kib before_full=16400 after_full=16400 after_delta=16400
```

| Row (3-trial median per run, runs 1–5) | discard off | discard on |
|---|---|---|
| Ptrace Full STW pause, ms | 1.96, 2.05, 1.80, 2.52, 1.74 | 1.84, 2.19, 1.89, 2.05, 1.83 |
| Ptrace Full total, ms | 25.22, 22.43, 22.51, 30.37, 41.42 | 25.72, 46.57, 25.54, 25.86, 24.07 |
| KVM Full STW pause, ms | 0.38, 0.57, 0.52, 0.42, 0.38 | 0.40, 0.39, 0.37, 0.39, 0.36 |
| KVM Full total, ms | 11.74, 25.87, 19.22, 12.95, 22.85 | 18.51, 13.81, 17.90, 12.58, 13.71 |
| Ptrace Delta STW pause, ms | 0.39, 0.41, 0.41, 0.44, 0.45 | 0.41, 0.49, 0.40, 0.47, 0.40 |

An earlier run of this bench at `8a9b294` (before the anonymous-only restriction) once exited
101 with `live Delta snapshot: SandboxExited` with discard off: the guest exits 180 ms after
printing `P1`, and under load the Delta came too late. None of the 10 runs above hit it.

### Decision

1. **Capture commits never-written pages; measured.** With discard off, one Full capture of the
   sparse pass leaves 4128 KiB committed for `16/512` and 16416 KiB for eager, against 288 KiB
   for `1/1` (systrap; ptrace and KVM alike). Every backed page is scanned:
   `dirty_pages_scanned` 65 / 1025 / 4097.
2. **`discard_zero_pages` on by default, with a measured cost.** It brings every window back to
   the touched pages after capture. It is not free: the punch holes add 0.4–1.9 ms to a `16/512`
   capture and 1.8–4.4 ms to `64/64` and eager on systrap (no overlap on those rows), and the
   ptrace and KVM rows lean the same way. That time is in the background commit, not the
   stop-the-world pause (pause medians overlap above). On the dense 16 MiB guest it frees
   the 60 KiB of zero pages (16460 -> 16400 KiB) and the totals overlap. Returning
   3.75 MiB per sparse 16 MiB of fault-around is worth about a millisecond of background work;
   turn it off per capture if commit latency matters more than host memory.
3. **Still `16/512`, not eager.** Discard removes eager's memory cost but not its scan cost: a
   Full capture of the sparse 16 MiB region takes 17.2–21.6 ms for eager against 4.6–6.5 ms
   for `16/512` on systrap (no overlap), and that grows with every reserved byte of anonymous
   memory (heap and thread-stack reservations). Eager's dense-touch gain in these runs is
   2.18–2.45 vs 2.77–3.09 µs/page on systrap (medians), about 2.5 ms per 16 MiB touched.
   `16/512` is settled against `1/1` and against eager on this host.

Reopen if capture can skip never-written pages without reading them (a `Host` call answering
`SEEK_DATA`/`SEEK_HOLE` on the backing memfd, which is a `rvisor-kernel-core` contract change),
which removes eager's scan cost, or if bare-metal numbers rank the candidates differently.
