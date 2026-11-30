# NVIDIA ABI Dispatch Benchmarks (`rvisor-warden-gpu::abi`)

This document records the competing ABI lookup dispatch benchmarks conducted to select
the production lookup structure for `DriverAbi` in `crates/rvisor-warden-gpu/src/abi/`.

## Environment & Reproduction

- **Commit Measured:** `1eeb2a4dc3c2947d1e6e6d4bfecc172dbc2ae487`
- **Command:** `cargo run --release -p rvisor-warden-gpu --example bench_abi_dispatch`
- **CPU:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86_64, 768 KiB L1d, 16 MiB L2, 96 MiB L3)
- **OS / Kernel:** Linux 6.18.58.1-microsoft-standard-WSL2 (`x86_64`, little-endian)
- **Toolchain / Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` profile
- **Safety:** `#![forbid(unsafe_code)]`, zero external crate dependencies
- **Target ABI Table:** NVIDIA `620.70.10` (`AbiProfile::R620`) — 280 total allowlisted entries:
  - Frontend ioctl escapes: 26
  - RM control commands: 153
  - RM allocation classes: 73
  - UVM ioctl commands: 28

> **Not verified on this host:** Native `aarch64` runtime dispatch latency was not
> measured on this `x86_64` host (although Clang layout extraction cross-verified
> identical LP64 struct layouts and constants for both `x86_64-unknown-linux-gnu` and
> `aarch64-unknown-linux-gnu`).

## Competing Designs

1. **Design A — Compile-time generated `match`:**
   Per-category `const fn` `match` statements generated at codegen time indexing into
   static `&'static [Spec]` slices (`versions::bench_lookup_*_match_latest`). Zero heap
   allocations; LLVM lowers arms into jump tables and branch decision trees in `.text`.
2. **Design B — Sorted `&'static [Spec]` slice with `binary_search_by_key`:**
   Zero-heap lookup using Rust std's `slice::binary_search_by_key` directly over the
   sorted `&'static [Spec]` tables.
3. **Design C — Materialized `HashMap<u32, Spec>` (SipHash-1-3):**
   Evaluated under two resolution modes for fairness:
   - *Single-pass materialization (`resolve_single_pass`):* pre-sizes each
     `HashMap::with_capacity` and populates once directly from the resolved profile's tables.
   - *6-hop ancestry replay (`resolve_ancestry_replay`):* replays all 6 versions along
     R620's inheritance chain (`550 -> 570 -> 580 -> 595 -> 615 -> 620`), modeling
     gVisor's `version.go` parent-to-child map construction.
   Lookup measurements below use the `resolve_single_pass` instance.
4. **Design D — Compile-time static compact `.rodata` open-addressed index (`StaticIndex`) [Selected]:**
   At codegen time, `tools/extract_nvidia_abi.py` allocates a power-of-two slot array
   satisfying `cap >= n * 2` (**load factor <= 50%**, guaranteeing at least 50% empty
   `u16::MAX` sentinel slots so linear probing always terminates) and searches deterministic
   odd Fibonacci multipliers to minimize probe length. On R620 (`620.70.10`), actual per-table
   sizing is:
   - Frontend (26 entries, 64 slots = 512 B, 40.6% load): **0 collisions** (1.000 avg probes)
   - UVM (28 entries, 64 slots = 512 B, 43.8% load): **0 collisions** (1.000 avg probes)
   - RM alloc (73 entries, 256 slots = 2,048 B, 28.5% load): max 1 extra probe (1.055 avg probes)
   - RM control (153 entries, 512 slots = 4,096 B, 29.9% load): max 2 extra probes (1.111 avg probes)
   `StaticIndex` and `ProfileTables` are crate-private (`pub(crate)`), exposed solely
   through the safe `DriverAbi` facade. Since "Load-time relocations" below, the records,
   indices and profile tables hold no pointers.

## Methodology

Each lookup workload runs 3 warmup passes followed by **9 timed trials × 8,192,000 lookups**
(2,000 rounds over a pre-shuffled 4,096-entry trace generated with deterministic `xorshift64`
to defeat short-cycle CPU branch-predictor memorization). Values below are the **median**
nanoseconds per lookup across the 9 trials.

## Results (Linux 6.18.58.1-microsoft-standard-WSL2, Commit `1eeb2a4`)

### Version Resolution Latency & Memory Footprint (`DriverVersion::new(620, 70, 10)`)

| Design | `for_version` Latency | Handle Size | Per-Instance Heap | Shared `.rodata` (R620) |
|---|---:|---:|---:|---:|
| **A: Generated `match`** | 1.40 ns | 40 B | 0 B | 15,680 B (+ `.text` match trees) |
| **B: Sorted slice `binary_search`** | 1.40 ns | 64 B | 0 B | 15,680 B |
| **C: `HashMap<u32, Spec>` (single-pass)** | 2,364.73 ns (~2.36 µs) | 192 B | ~25,480 B | 0 B |
| **C: `HashMap<u32, Spec>` (6-hop replay)** | 16,832.64 ns (~16.83 µs) | 192 B | ~25,480 B | 0 B |
| **D: `StaticIndex` `.rodata` (Selected)** | **1.40 ns** | **40 B** | **0 B** | **22,848 B** (15,680 B specs + 7,168 B index) |

### Lookup Latency (Median ns/lookup)

| Workload | Match (A) | BSearch (B) | HashMap (C) | **StaticIndex (D)** | Speedup vs HashMap | Speedup vs Match |
|---|---:|---:|---:|---:|---:|---:|
| **Hot CUDA RM controls (12 hot)** | 2.71 ns | 6.95 ns | 5.20 ns | **2.04 ns** | 2.55× | 1.33× |
| **Uniform all RM controls (153)** | 5.92 ns | 7.17 ns | 4.69 ns | **2.02 ns** | 2.32× | 2.93× |
| **Frontend ioctl escapes (10 hot)** | 1.57 ns | 4.24 ns | 4.38 ns | **1.57 ns** | 2.79× | 1.00× |
| **RM alloc classes (10 hot)** | 2.24 ns | 5.96 ns | 4.37 ns | **1.58 ns** | 2.77× | 1.42× |
| **UVM ioctls (10 hot)** | 6.35 ns | 4.14 ns | 5.01 ns | **1.58 ns** | 3.17× | 4.02× |
| **Rejected/unknown RM controls** | 2.12 ns | 6.57 ns | 5.06 ns | **1.49 ns** | 3.40× | 1.42× |
| **Mixed CUDA workload (50/20/10/10/10)** | 6.50 ns | 7.75 ns | 6.92 ns | **4.19 ns** | **1.65×** | **1.55×** |

### Raw Output (`1eeb2a4dc3c2947d1e6e6d4bfecc172dbc2ae487`)

```text
=== rvisor-warden-gpu ABI Dispatch Benchmark (target: 620.70.10) ===
Table sizes: frontend=26, rm_control=153, rm_alloc=73, uvm=28 (total=280)

--- Memory Footprint (R620 resolved instance) ---
  Design A (generated match)    : handle=40 B, heap=0 B, shared_rodata=15680 B (+ .text match trees)
  Design B (sorted slice bsearch): handle=64 B, heap=0 B, shared_rodata=15680 B
  Design C (HashMap SipHash)    : handle=192 B, heap=~25480 B
  Design D (StaticIndex .rodata): handle=40 B, heap=0 B, shared_rodata=22848 B (tables 15680 B + idx 7168 B)

--- DriverAbi::for_version(620.70.10) Resolution Latency ---
  Design A (generated match)         :     1.40 ns/resolve
  Design B (sorted slice bsearch)    :     1.40 ns/resolve
  Design C (HashMap single-pass)     :  2364.73 ns/resolve
  Design C (HashMap 6-hop replay)    : 16832.64 ns/resolve
  Design D (StaticIndex .rodata)     :     1.40 ns/resolve

--- Lookup Latency (median ns/lookup over 9 trials x 8192000 lookups) ---
Workload                             |  Match (A) | BSearch(B) | HashMap(C) | StaticI(D)
----------------------------------------------------------------------------------------
Hot CUDA RM controls (12 hot)        |     2.71ns |     6.95ns |     5.20ns |     2.04ns
Uniform all RM controls (153)        |     5.92ns |     7.17ns |     4.69ns |     2.02ns
Frontend ioctl escapes (10 hot)      |     1.57ns |     4.24ns |     4.38ns |     1.57ns
RM alloc classes (10 hot)            |     2.24ns |     5.96ns |     4.37ns |     1.58ns
UVM ioctls (10 hot)                  |     6.35ns |     4.14ns |     5.01ns |     1.58ns
Rejected/unknown RM controls         |     2.12ns |     6.57ns |     5.06ns |     1.49ns
Mixed CUDA workload (50/20/10/10/10) |     6.50ns |     7.75ns |     6.92ns |     4.19ns
```

*(Earlier baseline on the same CPU under Linux `6.6.87.2-microsoft-standard-WSL2` at
commit `9e63bae` showed the same ranking on the mixed CUDA workload: `StaticIndex` 4.40 ns
vs `match` 7.92 ns vs `HashMap` 10.78 ns vs `binary_search` 14.97 ns.)*

## Selection Rationale

**Design D (`StaticIndex` in `.rodata`)** is selected for `DriverAbi`:

1. **Fastest across all workloads:** Wins or ties every benchmarked workload (`1.49–2.04 ns`
   per-category, `4.19 ns` mixed CUDA workload — **1.55× faster than compiled `match`**,
   **1.65× faster than `HashMap`**, and **1.85× faster than `binary_search_by_key`**).
2. **Eliminates branch-misprediction cliffs on sparse command spaces:** NVIDIA's UVM ioctls
   (`0x30000001` alongside `23..75`) and 153 sparse 32-bit RM control codes force compiled
   `match` into deep branch trees (`5.92–6.35 ns`), whereas `StaticIndex` stays flat at
   `1.58–2.02 ns`.
3. **Zero heap allocation and instant sandbox startup:** `DriverAbi::for_version` completes
   in **1.40 ns** with **0 bytes of heap** (vs **2.36 µs** single-pass or **16.83 µs**
   6-hop replay and `~25.5 KiB` heap per sandbox for `HashMap`), sharing the 22.3 KiB
   `.rodata` tables across all sandboxes in the process.
4. **Simple, encapsulated, and `#![forbid(unsafe_code)]`:** One 15-line crate-private
   `const fn` lookup method replaces 6×280-arm generated `match` trees in `.text`, keeping
   binary size and compile times low while preventing external misuse of unchecked indices.

## Load-time relocations: pointer-free tables

### Why

Linking `rvisor-warden-gpu` into `rvisor-warden` (PR #489) made every exec of the warden
slower, with GPUs or without. The spec records held `&'static str` names and
`Option<&'static str>` struct names, and each profile's `ProfileTables` held `&'static [..]`
slices. In a PIE, each of those pointers is an `R_X86_64_RELATIVE` relocation. `ld.so`
applies them before `main`, at every exec, and so writes every page of `.data.rel.ro`
they land in.

### Where the relocations came from (before the change)

`tools/reloc_report.py` links the warden with a linker map and attributes each
relocation to the crate and input section it lands in. The numbers below are from the
`before` binary in the run that follows. The gpu crates own 3,968 relocations:

| Owner | Relocations | `.data.rel.ro` bytes |
|---|---:|---:|
| ABI spec arrays (`IoctlSpec`, `RmControlSpec`, `RmAllocSpec`, `UvmIoctlSpec` x 6 profiles, 18 arrays): `name` and `struct_name` pointers, 56 B records | 3,515 | 101,696 |
| `ProfileTables` slices (8 per profile) | 48 | 1,152 |
| switch tables (`profile_tables` in `for_version`, one in `staged_ioctl`) | 10 | 152 |
| everything else in `rvisor-warden-gpu` (225 sections): `dyn` vtables, `derive(Debug)` field-name tables, panic `Location`s | 298 | 6,408 |
| `rvisor-warden-gpuio` (64 sections): the same kinds | 97 | 2,144 |

So the ABI tables were 3,569 of the 3,968 (spec arrays, `ProfileTables`, the 6-entry
`for_version` switch table): 90 %. The about 400 that remain are spread over about 290
small sections, each a vtable, a list of field names or a panic location. They are left
alone: they are what any Rust crate with trait objects and `Debug` derives costs.

### What changed

`tools/extract_nvidia_abi.py` (the `gen_versions_rs` emitter only) now emits tables
that hold no pointers:

- **Names** are a `NameRef { off: u16, len: u16 }` into one string blob (`versions::NAMES`).
  It holds 634 distinct names, about 19 KB, and a name that is a substring of one already
  in the blob points into it. The blob is returned by one `#[inline(never)]` function,
  so only one copy is linked. The records shrink from 56 to 28 B. `spec.name` and
  `spec.struct_name` become the methods `spec.name()` and `spec.struct_name()`, with the
  same types as before.
- **Profiles** are spans `(start, end)` into one `static` array per kind (`FRONTEND`,
  `RM_ALLOC`, `RM_CONTROL`, `UVM`). Two profiles whose tables are identical share a span.
- **Indices**: every `StaticIndex` keeps its `mult` / `shift` / `mask` and adds a `base`
  into one `static SLOTS` array. A slot holds the absolute index into its kind's array.
  The lookup is the same probe loop as before, with the same signature.
- `PROFILES` is a `static` array indexed by `AbiProfile`, so the switch table of
  pointers is gone too.

The public `DriverAbi` API is unchanged (`for_version`, the lookups, `check_*`,
`all_*`, which still return `&'static` records and slices), except that `name` and
`struct_name` are now methods. The crate stays `#![forbid(unsafe_code)]` and has no
new dependencies.

### Measurement

All three binaries are release builds of `rvisor-warden`, built and measured in one run
(load average 37 to 69):

- **nogpu:** `main` at `eeb5283c`, the merge base of #489.
- **before:** #489 (`gpu-warden-wire` at `a9b86e6a`) merged with #408 (`gpu-rm-alloc` at
  `b26a7cef`). These are the tables this change starts from.
- **after:** the same merge with this branch at `b224808e`.

The two merges are throwaway: they were never pushed. Once #489 has merged, the same
commands run on `main`.

Commands:

- `python3 crates/rvisor-warden-gpu/tools/reloc_report.py <nogpu> <before> <after>`
  (section sizes, relocations, owners).
- `cargo run --release -p rvisor-warden-gpu --example bench_abi_dispatch`, at before and at
  after, alternated over 3 rounds.
- `PERF=<perf> RVISOR_WARDEN_BASELINE=<baseline binary> cargo bench -p rvisor-warden --bench gpu_startup -- 300 100 3`,
  run in the after checkout from #489's branch. It was run twice back to back: with the
  before binary as the baseline, then with the nogpu binary.
- Compile time: one comment line appended to `src/lib.rs`, then
  `cargo build --release -p rvisor-warden-gpu`, before and after alternated over 3 rounds.

Environment:

- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `release` and `bench` profiles,
  lld 18 (rustc's default linker for this target).
- **perf:** `linux-tools-generic` 6.8.0-151, with `perf_event_paranoid` 2 (user-space
  instructions only).
- **Machine:** x86-64, AMD Ryzen 9 9950X3D 16C/32T, Ubuntu 24.04 under WSL2, Linux 6.18.
  The host was shared and loaded.

#### (a) Sections and relocations (`reloc_report.py`)

| | nogpu | before | after | after - before |
|---|---:|---:|---:|---:|
| `R_X86_64_RELATIVE`, whole binary | 8,832 | 12,944 | 9,389 | **-3,555** |
| of which `rvisor-warden-gpu` | 0 | 3,871 | 305 | -3,566 |
| of which `rvisor-warden-gpuio` | 0 | 97 | 97 | 0 |
| distinct 4 KiB pages they write | 42 | 70 | 44 | -26 |
| `.data.rel.ro` | 146,432 | 258,032 | 155,192 | -102,840 |
| `.rela.dyn` | 214,416 | 313,200 | 227,880 | -85,320 |
| `.rodata` | 130,264 | 201,136 | 264,256 | +63,120 |
| `.text` | 5,353,833 | 5,841,673 | 5,848,217 | +6,544 |
| `.got` | 15,272 | 16,440 | 16,528 | +88 (11 entries for the new statics) |
| file size | 9,028,032 | 10,137,144 | 9,960,296 | -176,848 |

The GPU code's relocations over nogpu go from +4,112 to +557 (-86 %).

#### (b) Lookups (`bench_abi_dispatch`, median ns per lookup, 3 rounds alternated)

| Workload (Design D, `DriverAbi`) | before | after |
|---|---|---|
| Hot CUDA RM controls | 3.15, 2.65, 3.93 | 4.65, 4.83, 3.06 |
| Uniform all RM controls | 4.00, 3.34, 3.34 | 4.71, 3.93, 2.95 |
| Frontend ioctl escapes | 2.99, 3.40, 2.49 | 2.85, 3.12, 2.77 |
| RM alloc classes | 2.26, 3.73, 2.57 | 3.75, 2.23, 2.94 |
| UVM ioctls | 2.95, 3.83, 1.96 | 2.46, 2.69, 2.76 |
| Rejected/unknown RM controls | 4.06, 3.49, 2.48 | 3.55, 2.40, 4.58 |
| **Mixed CUDA workload** | **6.37, 5.85, 5.91** | **6.13, 5.77, 8.28** |
| `for_version` (+ `all_rm_controls().len()`) | 1.61, 3.33, 2.94 | 3.38, 2.00, 1.93 |

The ranges overlap on every row, and the run-to-run spread on this host (up to 2 ns) is
wider than any gap, so this run does not show a difference. The probe loop does the same
work as before, with a 28 B record instead of a 56 B one. The R620 tables the bench
resolves take 9,436 B instead of 18,872 B.

An earlier build without `#[inline]` on `all_*` lost about 6 ns per `for_version` +
`all_rm_controls()` call. Slicing the shared array had pushed the call out of line. It
is `#[inline]` now, and the `for_version` row above includes it.

#### (c) Load-time cost (`gpu_startup`, medians of 3 rounds)

`--version` (exec, load, relocation; 300 runs per binary per round):

| | nogpu | before | after |
|---|---:|---:|---:|
| user instructions | 440.2k | 496.1k | **449.9k** |
| page faults | 115 | 145 | **120** |

- The p10 to p90 ranges of after and before never overlap, in either counter, in any
  round.
- Against nogpu, the GPU code now costs +9.7k instructions and +5 page faults. Before this
  change it cost +56k and +30.
- Wall-time medians moved by up to 300 µs between rounds in both directions, with p90s of
  4 to 10 ms. At this load nothing is decided by wall time. The claim rests on the
  counters and the section sizes.

`--run <probe> -- none` (the smallest no-GPU sandbox, 100 runs per binary per round):

- Page faults go from 2,093 / 2,093 / 2,094 (before) to 2,089 / 2,088 / 2,089 (after).
- In the second invocation, nogpu is at 2,060 / 2,053 / 2,064 and after at
  2,087 / 2,075 / 2,090.
- So the sandbox start keeps about +25 page faults over nogpu that do not come from
  relocations. `--version` only keeps +5. This was not investigated; the larger `.text`
  moving hot kernel code across more pages is a guess.
- Instructions and wall time overlap within each round.

#### Compile time and size

- **Release build of `rvisor-warden-gpu` alone:** before 8.9, 10.5, 10.1 s; after 8.3, 13.7,
  8.7 s. That is the same within the noise.
- **rlib:** 13,508,226 B to 12,007,826 B.
- **Generated `versions.rs`:** 777 KB to about 750 KB.

### Raw output

`reloc_report.py`:

```text
# load average: 57.20 64.85 52.63
# checkout at eeb5283c [network] Loopback delivery drains past 64 frames (stall with a full queue) (#507)
== rvisor-warden (9028032 bytes)
sections: .rela.dyn=214416, .rodata=130264, .text=5353833, .data.rel.ro=146432, .got=15272
R_*_RELATIVE: 8832, distinct 4 KiB pages written: 42
rvisor_warden_gpu: relocations=0, pages=0, .data.rel.ro bytes=0
rvisor_warden_gpuio: relocations=0, pages=0, .data.rel.ro bytes=0
largest relocated input sections of those crates (relocations, bytes, crate, section):
# checkout at 51951030 Merge commit 'b26a7cef' into HEAD
== rvisor-warden (10137144 bytes)
sections: .rela.dyn=313200, .rodata=201136, .text=5841673, .data.rel.ro=258032, .got=16440
R_*_RELATIVE: 12944, distinct 4 KiB pages written: 70
rvisor_warden_gpu: relocations=3871, pages=27, .data.rel.ro bytes=109408
rvisor_warden_gpuio: relocations=97, pages=2, .data.rel.ro bytes=2144
largest relocated input sections of those crates (relocations, bytes, crate, section):
    405   11536 rvisor_warden_gpu .data.rel.ro.anon.0ec9fcf34a3b768dd2af331cc8d70683.675.llvm.1578095081643675322
    405   11536 rvisor_warden_gpu .data.rel.ro.anon.0ec9fcf34a3b768dd2af331cc8d70683.681.llvm.1578095081643675322
    399   11368 rvisor_warden_gpu .data.rel.ro.anon.0ec9fcf34a3b768dd2af331cc8d70683.661.llvm.1578095081643675322
    395   11256 rvisor_warden_gpu .data.rel.ro.anon.0ec9fcf34a3b768dd2af331cc8d70683.653.llvm.1578095081643675322
    383   10920 rvisor_warden_gpu .data.rel.ro.anon.0ec9fcf34a3b768dd2af331cc8d70683.636.llvm.1578095081643675322
    357   10192 rvisor_warden_gpu .data.rel.ro.anon.0ec9fcf34a3b768dd2af331cc8d70683.528.llvm.1578095081643675322
    143    4312 rvisor_warden_gpu .data.rel.ro.anon.0ec9fcf34a3b768dd2af331cc8d70683.606.llvm.1578095081643675322
    143    4312 rvisor_warden_gpu .data.rel.ro.anon.0ec9fcf34a3b768dd2af331cc8d70683.640.llvm.1578095081643675322
    143    4312 rvisor_warden_gpu .data.rel.ro.anon.0ec9fcf34a3b768dd2af331cc8d70683.656.llvm.1578095081643675322
    143    4312 rvisor_warden_gpu .data.rel.ro.anon.0ec9fcf34a3b768dd2af331cc8d70683.667.llvm.1578095081643675322
    143    4312 rvisor_warden_gpu .data.rel.ro.anon.0ec9fcf34a3b768dd2af331cc8d70683.680.llvm.1578095081643675322
    125    3808 rvisor_warden_gpu .data.rel.ro.anon.0ec9fcf34a3b768dd2af331cc8d70683.169.llvm.1578095081643675322
# checkout at 2f55c3c7 Merge commit 'b224808e' into HEAD
== rvisor-warden (9960296 bytes)
sections: .rela.dyn=227880, .rodata=264256, .text=5848217, .data.rel.ro=155192, .got=16528
R_*_RELATIVE: 9389, distinct 4 KiB pages written: 44
rvisor_warden_gpu: relocations=305, pages=2, .data.rel.ro bytes=6568
rvisor_warden_gpuio: relocations=97, pages=2, .data.rel.ro bytes=2144
largest relocated input sections of those crates (relocations, bytes, crate, section):
     20     176 rvisor_warden_gpu .data.rel.ro.anon.3ae14fd45168188f45cdbbb3be33a1fe.4.llvm.10626679040505835948
     20     176 rvisor_warden_gpu .data.rel.ro..Lanon.3ae14fd45168188f45cdbbb3be33a1fe.6
     12     192 rvisor_warden_gpu .data.rel.ro..Lanon.4794900055db69a4ef303e1b88b91b5a.76
     12     192 rvisor_warden_gpuio .data.rel.ro..Lanon.5ea4e29ecc42fb857bc3a82d83c45b21.88
      7     112 rvisor_warden_gpu .data.rel.ro..Lanon.4794900055db69a4ef303e1b88b91b5a.82
      7     112 rvisor_warden_gpuio .data.rel.ro..Lanon.5ea4e29ecc42fb857bc3a82d83c45b21.94
      4      48 rvisor_warden_gpu .data.rel.ro..Lanon.5c7495680d12c1f8102216d516fcbcba.64
      4      56 rvisor_warden_gpu .data.rel.ro..Lanon.d7a84f2aaa53e7f8fc7a909cf1ffbaef.180
      4      48 rvisor_warden_gpu .data.rel.ro..Lanon.d7a84f2aaa53e7f8fc7a909cf1ffbaef.355
      4     104 rvisor_warden_gpu .data.rel.ro..Lswitch.table._RNCINvMs_NtNtCsfzRaauRYtIU_17rvisor_warden_gpu6nvidia6stagedINtB9_11NvidiaProxyNtNtBb_16broker_transport20GpuioBrokerTransportE12staged_ioctlNtNtBb_7chardev10SeamMemoryEs3_0Bb_
      4      48 rvisor_warden_gpu .data.rel.ro.anon.b7f07fe302ea05168c4323893edb19b5.47.llvm.8260738367464994052
      4      48 rvisor_warden_gpuio .data.rel.ro..Lanon.a40b31a06dd89517acaa30b9bc7a4d2b.27
exit=0
# load average: 57.67 64.82 52.69
```

`bench_abi_dispatch` (before = #489 + #408, after = #489 + this branch):

```text
### round 1 before 57.67 64.82 52.69
=== rvisor-warden-gpu ABI Dispatch Benchmark (target: 620.70.10) ===
Table sizes: frontend=26, rm_control=206, rm_alloc=77, uvm=28 (total=337)

--- Memory Footprint (R620 resolved instance) ---
  Design A (generated match)    : handle=40 B, heap=0 B, shared_rodata=18872 B (+ .text match trees)
  Design B (sorted slice bsearch): handle=64 B, heap=0 B, shared_rodata=18872 B
  Design C (HashMap SipHash)    : handle=192 B, heap=~25480 B
  Design D (StaticIndex .rodata): handle=40 B, heap=0 B, shared_rodata=26040 B (tables 18872 B + idx 7168 B)

--- DriverAbi::for_version(620.70.10) Resolution Latency ---
  Design A (generated match)         :     1.61 ns/resolve
  Design B (sorted slice bsearch)    :     1.72 ns/resolve
  Design C (HashMap single-pass)     :  3496.34 ns/resolve
  Design C (HashMap 6-hop replay)    : 28360.80 ns/resolve
  Design D (StaticIndex .rodata)     :     1.61 ns/resolve

--- Lookup Latency (median ns/lookup over 9 trials x 8192000 lookups) ---
Workload                             |  Match (A) | BSearch(B) | HashMap(C) | StaticI(D)
----------------------------------------------------------------------------------------
Hot CUDA RM controls (12 hot)        |     5.44ns |    12.65ns |     8.86ns |     3.15ns
Uniform all RM controls (153)        |    10.31ns |    15.50ns |     9.88ns |     4.00ns
Frontend ioctl escapes (10 hot)      |     3.07ns |    10.46ns |     8.01ns |     2.99ns
RM alloc classes (10 hot)            |     5.71ns |     9.90ns |     7.05ns |     2.26ns
UVM ioctls (10 hot)                  |     8.21ns |     7.49ns |     8.87ns |     2.95ns
Rejected/unknown RM controls         |     5.89ns |    15.23ns |    10.74ns |     4.06ns
Mixed CUDA workload (50/20/10/10/10) |    10.20ns |    14.80ns |    13.03ns |     6.37ns
exit=0
### round 1 after 52.29 62.93 52.38
=== rvisor-warden-gpu ABI Dispatch Benchmark (target: 620.70.10) ===
Table sizes: frontend=26, rm_control=206, rm_alloc=77, uvm=28 (total=337)

--- Memory Footprint (R620 resolved instance) ---
  Design A (generated match)    : handle=40 B, heap=0 B, shared_rodata=9436 B (+ .text match trees)
  Design B (sorted slice bsearch): handle=64 B, heap=0 B, shared_rodata=9436 B
  Design C (HashMap SipHash)    : handle=192 B, heap=~12936 B
  Design D (StaticIndex .rodata): handle=40 B, heap=0 B, shared_rodata=16604 B (tables 9436 B + idx 7168 B)

--- DriverAbi::for_version(620.70.10) Resolution Latency ---
  Design A (generated match)         :     3.38 ns/resolve
  Design B (sorted slice bsearch)    :     4.41 ns/resolve
  Design C (HashMap single-pass)     :  4763.74 ns/resolve
  Design C (HashMap 6-hop replay)    : 31017.02 ns/resolve
  Design D (StaticIndex .rodata)     :     3.38 ns/resolve

--- Lookup Latency (median ns/lookup over 9 trials x 8192000 lookups) ---
Workload                             |  Match (A) | BSearch(B) | HashMap(C) | StaticI(D)
----------------------------------------------------------------------------------------
Hot CUDA RM controls (12 hot)        |     5.43ns |    19.30ns |    11.79ns |     4.65ns
Uniform all RM controls (153)        |    13.44ns |    20.41ns |    11.35ns |     4.71ns
Frontend ioctl escapes (10 hot)      |     2.86ns |     9.66ns |     7.50ns |     2.85ns
RM alloc classes (10 hot)            |     4.91ns |    14.45ns |    10.43ns |     3.75ns
UVM ioctls (10 hot)                  |    10.11ns |     7.92ns |    10.50ns |     2.46ns
Rejected/unknown RM controls         |     4.28ns |    12.64ns |     9.24ns |     3.55ns
Mixed CUDA workload (50/20/10/10/10) |    10.96ns |    16.56ns |     9.62ns |     6.13ns
exit=0
### round 2 before 49.20 61.43 52.17
=== rvisor-warden-gpu ABI Dispatch Benchmark (target: 620.70.10) ===
Table sizes: frontend=26, rm_control=206, rm_alloc=77, uvm=28 (total=337)

--- Memory Footprint (R620 resolved instance) ---
  Design A (generated match)    : handle=40 B, heap=0 B, shared_rodata=18872 B (+ .text match trees)
  Design B (sorted slice bsearch): handle=64 B, heap=0 B, shared_rodata=18872 B
  Design C (HashMap SipHash)    : handle=192 B, heap=~25480 B
  Design D (StaticIndex .rodata): handle=40 B, heap=0 B, shared_rodata=26040 B (tables 18872 B + idx 7168 B)

--- DriverAbi::for_version(620.70.10) Resolution Latency ---
  Design A (generated match)         :     3.33 ns/resolve
  Design B (sorted slice bsearch)    :     4.07 ns/resolve
  Design C (HashMap single-pass)     :  5750.24 ns/resolve
  Design C (HashMap 6-hop replay)    : 36147.36 ns/resolve
  Design D (StaticIndex .rodata)     :     3.33 ns/resolve

--- Lookup Latency (median ns/lookup over 9 trials x 8192000 lookups) ---
Workload                             |  Match (A) | BSearch(B) | HashMap(C) | StaticI(D)
----------------------------------------------------------------------------------------
Hot CUDA RM controls (12 hot)        |     5.00ns |    12.00ns |     6.79ns |     2.65ns
Uniform all RM controls (153)        |     9.35ns |    15.02ns |    12.24ns |     3.34ns
Frontend ioctl escapes (10 hot)      |     2.90ns |     9.43ns |    10.78ns |     3.40ns
RM alloc classes (10 hot)            |     5.35ns |    14.06ns |    10.01ns |     3.73ns
UVM ioctls (10 hot)                  |    10.22ns |     9.73ns |    12.15ns |     3.83ns
Rejected/unknown RM controls         |     5.79ns |    16.31ns |    11.27ns |     3.49ns
Mixed CUDA workload (50/20/10/10/10) |    10.42ns |    12.57ns |    12.07ns |     5.85ns
exit=0
### round 2 after 48.50 60.16 51.98
=== rvisor-warden-gpu ABI Dispatch Benchmark (target: 620.70.10) ===
Table sizes: frontend=26, rm_control=206, rm_alloc=77, uvm=28 (total=337)

--- Memory Footprint (R620 resolved instance) ---
  Design A (generated match)    : handle=40 B, heap=0 B, shared_rodata=9436 B (+ .text match trees)
  Design B (sorted slice bsearch): handle=64 B, heap=0 B, shared_rodata=9436 B
  Design C (HashMap SipHash)    : handle=192 B, heap=~12936 B
  Design D (StaticIndex .rodata): handle=40 B, heap=0 B, shared_rodata=16604 B (tables 9436 B + idx 7168 B)

--- DriverAbi::for_version(620.70.10) Resolution Latency ---
  Design A (generated match)         :     2.00 ns/resolve
  Design B (sorted slice bsearch)    :     3.39 ns/resolve
  Design C (HashMap single-pass)     :  4318.25 ns/resolve
  Design C (HashMap 6-hop replay)    : 32044.52 ns/resolve
  Design D (StaticIndex .rodata)     :     2.00 ns/resolve

--- Lookup Latency (median ns/lookup over 9 trials x 8192000 lookups) ---
Workload                             |  Match (A) | BSearch(B) | HashMap(C) | StaticI(D)
----------------------------------------------------------------------------------------
Hot CUDA RM controls (12 hot)        |     5.61ns |    18.61ns |    11.22ns |     4.83ns
Uniform all RM controls (153)        |    12.33ns |    18.12ns |    10.66ns |     3.93ns
Frontend ioctl escapes (10 hot)      |     3.30ns |    10.57ns |    11.26ns |     3.12ns
RM alloc classes (10 hot)            |     6.30ns |    16.47ns |     8.41ns |     2.23ns
UVM ioctls (10 hot)                  |     8.74ns |     7.73ns |     6.54ns |     2.69ns
Rejected/unknown RM controls         |     3.58ns |    12.10ns |     6.53ns |     2.40ns
Mixed CUDA workload (50/20/10/10/10) |     9.84ns |    20.15ns |     9.80ns |     5.77ns
exit=0
### round 3 before 44.66 58.34 51.60
=== rvisor-warden-gpu ABI Dispatch Benchmark (target: 620.70.10) ===
Table sizes: frontend=26, rm_control=206, rm_alloc=77, uvm=28 (total=337)

--- Memory Footprint (R620 resolved instance) ---
  Design A (generated match)    : handle=40 B, heap=0 B, shared_rodata=18872 B (+ .text match trees)
  Design B (sorted slice bsearch): handle=64 B, heap=0 B, shared_rodata=18872 B
  Design C (HashMap SipHash)    : handle=192 B, heap=~25480 B
  Design D (StaticIndex .rodata): handle=40 B, heap=0 B, shared_rodata=26040 B (tables 18872 B + idx 7168 B)

--- DriverAbi::for_version(620.70.10) Resolution Latency ---
  Design A (generated match)         :     2.94 ns/resolve
  Design B (sorted slice bsearch)    :     2.99 ns/resolve
  Design C (HashMap single-pass)     :  3778.39 ns/resolve
  Design C (HashMap 6-hop replay)    : 26735.06 ns/resolve
  Design D (StaticIndex .rodata)     :     2.94 ns/resolve

--- Lookup Latency (median ns/lookup over 9 trials x 8192000 lookups) ---
Workload                             |  Match (A) | BSearch(B) | HashMap(C) | StaticI(D)
----------------------------------------------------------------------------------------
Hot CUDA RM controls (12 hot)        |     4.54ns |    13.03ns |    11.10ns |     3.93ns
Uniform all RM controls (153)        |    11.91ns |    15.77ns |    10.11ns |     3.34ns
Frontend ioctl escapes (10 hot)      |     2.53ns |     6.89ns |     7.28ns |     2.49ns
RM alloc classes (10 hot)            |     3.76ns |     9.62ns |     8.33ns |     2.57ns
UVM ioctls (10 hot)                  |     8.16ns |     6.44ns |     6.81ns |     1.96ns
Rejected/unknown RM controls         |     3.47ns |     9.72ns |     7.81ns |     2.48ns
Mixed CUDA workload (50/20/10/10/10) |     8.85ns |    11.02ns |     9.34ns |     5.91ns
exit=0
### round 3 after 38.15 55.99 50.97
=== rvisor-warden-gpu ABI Dispatch Benchmark (target: 620.70.10) ===
Table sizes: frontend=26, rm_control=206, rm_alloc=77, uvm=28 (total=337)

--- Memory Footprint (R620 resolved instance) ---
  Design A (generated match)    : handle=40 B, heap=0 B, shared_rodata=9436 B (+ .text match trees)
  Design B (sorted slice bsearch): handle=64 B, heap=0 B, shared_rodata=9436 B
  Design C (HashMap SipHash)    : handle=192 B, heap=~12936 B
  Design D (StaticIndex .rodata): handle=40 B, heap=0 B, shared_rodata=16604 B (tables 9436 B + idx 7168 B)

--- DriverAbi::for_version(620.70.10) Resolution Latency ---
  Design A (generated match)         :     1.93 ns/resolve
  Design B (sorted slice bsearch)    :     2.34 ns/resolve
  Design C (HashMap single-pass)     :  3913.51 ns/resolve
  Design C (HashMap 6-hop replay)    : 23675.71 ns/resolve
  Design D (StaticIndex .rodata)     :     1.93 ns/resolve

--- Lookup Latency (median ns/lookup over 9 trials x 8192000 lookups) ---
Workload                             |  Match (A) | BSearch(B) | HashMap(C) | StaticI(D)
----------------------------------------------------------------------------------------
Hot CUDA RM controls (12 hot)        |     4.39ns |    12.45ns |     6.74ns |     3.06ns
Uniform all RM controls (153)        |     9.07ns |    12.90ns |     7.36ns |     2.95ns
Frontend ioctl escapes (10 hot)      |     2.42ns |     7.35ns |     6.90ns |     2.77ns
RM alloc classes (10 hot)            |     4.87ns |    11.42ns |     7.47ns |     2.94ns
UVM ioctls (10 hot)                  |     8.93ns |     8.33ns |     7.61ns |     2.76ns
Rejected/unknown RM controls         |     3.97ns |    13.28ns |    12.76ns |     4.58ns
Mixed CUDA workload (50/20/10/10/10) |    14.58ns |    24.52ns |    14.70ns |     8.28ns
exit=0
```

`gpu_startup` with the before binary as the baseline ("with-gpu-code" is after):

```text
# baseline=before
# load average: 37.49 54.25 50.52
with-gpu-code: <after checkout>/target/release/rvisor-warden (9955952 bytes)
baseline: <scratch>/rvisor-warden-before (10137144 bytes)
perf: /usr/lib/linux-tools/6.8.0-151-generic/perf stat -e instructions:u,page-faults:u,task-clock:u
== --version: 300 runs per binary per round, alternating
round 1 with-gpu-code wall_us: median=2970.5 p10=1621.7 p90=7062.9 min=1286.0 max=19205.9
round 1 with-gpu-code instructions: median=449870.0 p10=449437.0 p90=450395.0 min=447298.0 max=450818.0
round 1 with-gpu-code page_faults: median=120.0 p10=118.0 p90=122.0 min=117.0 max=125.0
round 1 with-gpu-code task_clock_ms: median=1.4 p10=1.1 p90=2.3 min=0.9 max=7.6
round 1 baseline wall_us: median=2676.7 p10=1627.9 p90=6325.5 min=1325.7 max=15233.2
round 1 baseline instructions: median=496100.0 p10=495766.0 p90=496508.0 min=495478.0 max=496898.0
round 1 baseline page_faults: median=145.0 p10=143.0 p90=147.0 min=142.0 max=148.0
round 1 baseline task_clock_ms: median=1.3 p10=1.1 p90=2.4 min=0.9 max=9.0
round 2 with-gpu-code wall_us: median=1936.9 p10=1487.3 p90=4422.2 min=1204.4 max=12967.5
round 2 with-gpu-code instructions: median=449891.0 p10=449537.0 p90=450296.0 min=449299.0 max=450645.0
round 2 with-gpu-code page_faults: median=120.0 p10=118.0 p90=122.0 min=117.0 max=124.0
round 2 with-gpu-code task_clock_ms: median=1.3 p10=1.0 p90=1.9 min=0.9 max=4.0
round 2 baseline wall_us: median=2006.8 p10=1504.2 p90=4129.7 min=1209.5 max=11461.3
round 2 baseline instructions: median=496131.0 p10=495779.0 p90=496538.0 min=495503.0 max=496968.0
round 2 baseline page_faults: median=145.0 p10=143.0 p90=147.0 min=142.0 max=148.0
round 2 baseline task_clock_ms: median=1.3 p10=1.1 p90=1.9 min=0.9 max=6.7
round 3 with-gpu-code wall_us: median=1857.2 p10=1490.2 p90=4105.7 min=1272.1 max=18552.1
round 3 with-gpu-code instructions: median=449914.0 p10=449551.0 p90=450383.0 min=447482.0 max=450934.0
round 3 with-gpu-code page_faults: median=120.0 p10=118.0 p90=122.0 min=117.0 max=124.0
round 3 with-gpu-code task_clock_ms: median=1.2 p10=1.0 p90=1.8 min=0.8 max=6.9
round 3 baseline wall_us: median=1871.9 p10=1504.3 p90=4472.2 min=1340.3 max=10138.5
round 3 baseline instructions: median=496151.0 p10=495711.0 p90=496535.0 min=493581.0 max=496868.0
round 3 baseline page_faults: median=145.0 p10=143.0 p90=146.0 min=142.0 max=148.0
round 3 baseline task_clock_ms: median=1.3 p10=1.1 p90=1.8 min=0.9 max=5.4
== --run none: 100 runs per binary per round, alternating
round 1 with-gpu-code wall_us: median=27750.1 p10=21556.2 p90=46190.6 min=18203.2 max=124073.3
round 1 with-gpu-code instructions: median=4181523.0 p10=4045484.0 p90=4585357.0 min=3898709.0 max=4886458.0
round 1 with-gpu-code page_faults: median=2089.0 p10=2071.0 p90=2129.0 min=2068.0 max=2133.0
round 1 with-gpu-code task_clock_ms: median=30.2 p10=25.4 p90=38.7 min=23.4 max=61.7
round 1 baseline wall_us: median=27646.0 p10=21647.8 p90=41324.4 min=18214.6 max=70939.2
round 1 baseline instructions: median=4223052.0 p10=4082761.0 p90=4487267.0 min=4040308.0 max=4787097.0
round 1 baseline page_faults: median=2093.0 p10=2074.0 p90=2114.0 min=2069.0 max=2138.0
round 1 baseline task_clock_ms: median=30.4 p10=25.5 p90=37.7 min=22.1 max=137.1
round 2 with-gpu-code wall_us: median=29575.9 p10=24237.8 p90=45725.5 min=20715.3 max=67552.6
round 2 with-gpu-code instructions: median=4199750.0 p10=4059389.0 p90=4548114.0 min=4031487.0 max=4681779.0
round 2 with-gpu-code page_faults: median=2088.0 p10=2070.0 p90=2118.0 min=2066.0 max=2133.0
round 2 with-gpu-code task_clock_ms: median=30.5 p10=26.5 p90=37.6 min=23.1 max=47.5
round 2 baseline wall_us: median=28538.8 p10=22593.8 p90=42327.1 min=19537.5 max=53514.2
round 2 baseline instructions: median=4259474.0 p10=4117028.0 p90=4474041.0 min=3965972.0 max=4796841.0
round 2 baseline page_faults: median=2093.0 p10=2075.0 p90=2116.0 min=2069.0 max=2156.0
round 2 baseline task_clock_ms: median=30.7 p10=25.7 p90=36.6 min=22.2 max=45.6
round 3 with-gpu-code wall_us: median=29737.7 p10=22950.3 p90=48159.4 min=20256.3 max=109480.2
round 3 with-gpu-code instructions: median=4225941.0 p10=4063680.0 p90=4554233.0 min=3968991.0 max=4920601.0
round 3 with-gpu-code page_faults: median=2089.0 p10=2069.0 p90=2130.0 min=2068.0 max=2133.0
round 3 with-gpu-code task_clock_ms: median=30.2 p10=26.7 p90=38.8 min=23.1 max=59.2
round 3 baseline wall_us: median=28733.4 p10=22013.1 p90=44390.4 min=19874.1 max=72653.0
round 3 baseline instructions: median=4304381.0 p10=4094871.0 p90=4606310.0 min=4006086.0 max=4992318.0
round 3 baseline page_faults: median=2094.0 p10=2073.0 p90=2134.0 min=2071.0 max=2155.0
round 3 baseline task_clock_ms: median=30.3 p10=26.0 p90=37.6 min=23.2 max=69.1
exit=0
# load average: 54.43 56.29 51.88
```

`gpu_startup` with the nogpu binary as the baseline ("with-gpu-code" is after):

```text
# baseline=nogpu
# load average: 54.43 56.29 51.88
with-gpu-code: <after checkout>/target/release/rvisor-warden (9955952 bytes)
baseline: <scratch>/rvisor-warden-nogpu (9028032 bytes)
perf: /usr/lib/linux-tools/6.8.0-151-generic/perf stat -e instructions:u,page-faults:u,task-clock:u
== --version: 300 runs per binary per round, alternating
round 1 with-gpu-code wall_us: median=2455.3 p10=1542.0 p90=6713.1 min=1373.8 max=19424.7
round 1 with-gpu-code instructions: median=449904.0 p10=449532.0 p90=450300.0 min=449222.0 max=450754.0
round 1 with-gpu-code page_faults: median=120.0 p10=118.0 p90=122.0 min=117.0 max=123.0
round 1 with-gpu-code task_clock_ms: median=1.3 p10=1.0 p90=1.9 min=0.8 max=7.5
round 1 baseline wall_us: median=2182.5 p10=1394.2 p90=6676.4 min=1193.1 max=29424.1
round 1 baseline instructions: median=440161.0 p10=439800.0 p90=440577.0 min=437534.0 max=441009.0
round 1 baseline page_faults: median=115.0 p10=114.0 p90=117.0 min=112.0 max=120.0
round 1 baseline task_clock_ms: median=1.1 p10=1.0 p90=2.2 min=0.8 max=7.5
round 2 with-gpu-code wall_us: median=4211.8 p10=1952.5 p90=10208.6 min=1310.8 max=25752.0
round 2 with-gpu-code instructions: median=449883.0 p10=449502.0 p90=450301.0 min=447621.0 max=450804.0
round 2 with-gpu-code page_faults: median=120.0 p10=118.0 p90=122.0 min=117.0 max=124.0
round 2 with-gpu-code task_clock_ms: median=1.4 p10=1.1 p90=2.8 min=0.9 max=7.6
round 2 baseline wall_us: median=4533.1 p10=1780.3 p90=9557.4 min=1177.5 max=24704.8
round 2 baseline instructions: median=440206.0 p10=439805.0 p90=440645.0 min=439493.0 max=441190.0
round 2 baseline page_faults: median=115.0 p10=114.0 p90=117.0 min=112.0 max=120.0
round 2 baseline task_clock_ms: median=1.3 p10=1.0 p90=2.9 min=0.9 max=8.3
round 3 with-gpu-code wall_us: median=4169.2 p10=1948.5 p90=9428.8 min=1460.9 max=28496.6
round 3 with-gpu-code instructions: median=449928.0 p10=449515.0 p90=450331.0 min=449204.0 max=450714.0
round 3 with-gpu-code page_faults: median=120.0 p10=118.0 p90=122.0 min=117.0 max=123.0
round 3 with-gpu-code task_clock_ms: median=1.4 p10=1.1 p90=2.8 min=0.9 max=7.0
round 3 baseline wall_us: median=4455.7 p10=1814.3 p90=8604.5 min=1152.8 max=25132.1
round 3 baseline instructions: median=440156.0 p10=439812.0 p90=440585.0 min=437334.0 max=441286.0
round 3 baseline page_faults: median=115.0 p10=114.0 p90=117.0 min=113.0 max=119.0
round 3 baseline task_clock_ms: median=1.3 p10=1.0 p90=2.5 min=0.8 max=8.2
== --run none: 100 runs per binary per round, alternating
round 1 with-gpu-code wall_us: median=30470.4 p10=23640.5 p90=47681.3 min=20626.5 max=85265.0
round 1 with-gpu-code instructions: median=4256624.0 p10=4051187.0 p90=4586903.0 min=3919762.0 max=4811666.0
round 1 with-gpu-code page_faults: median=2087.0 p10=2069.0 p90=2130.0 min=2067.0 max=2134.0
round 1 with-gpu-code task_clock_ms: median=32.5 p10=27.1 p90=37.9 min=22.8 max=54.0
round 1 baseline wall_us: median=30584.3 p10=22573.5 p90=44093.3 min=19317.4 max=83442.5
round 1 baseline instructions: median=4210498.0 p10=4065916.0 p90=4493314.0 min=3855735.0 max=5149916.0
round 1 baseline page_faults: median=2060.0 p10=2042.0 p90=2088.0 min=2037.0 max=2123.0
round 1 baseline task_clock_ms: median=31.2 p10=25.8 p90=36.5 min=22.4 max=41.1
round 2 with-gpu-code wall_us: median=42287.8 p10=30132.6 p90=66374.5 min=23108.2 max=110931.6
round 2 with-gpu-code instructions: median=4298714.0 p10=4072113.0 p90=4665917.0 min=3910198.0 max=5044706.0
round 2 with-gpu-code page_faults: median=2075.0 p10=2068.0 p90=2125.0 min=2067.0 max=2133.0
round 2 with-gpu-code task_clock_ms: median=33.9 p10=28.1 p90=42.7 min=25.2 max=76.4
round 2 baseline wall_us: median=40947.5 p10=29062.5 p90=64242.9 min=21217.3 max=120335.8
round 2 baseline instructions: median=4287050.0 p10=4044250.0 p90=4594785.0 min=3831913.0 max=5231020.0
round 2 baseline page_faults: median=2053.0 p10=2039.0 p90=2092.0 min=2035.0 max=2108.0
round 2 baseline task_clock_ms: median=33.7 p10=27.1 p90=44.3 min=22.8 max=82.3
round 3 with-gpu-code wall_us: median=35719.6 p10=25694.8 p90=50867.8 min=22314.3 max=115154.2
round 3 with-gpu-code instructions: median=4323791.0 p10=4051699.0 p90=4613377.0 min=3830522.0 max=4985836.0
round 3 with-gpu-code page_faults: median=2090.0 p10=2069.0 p90=2130.0 min=2067.0 max=2133.0
round 3 with-gpu-code task_clock_ms: median=33.1 p10=27.5 p90=43.0 min=24.7 max=63.7
round 3 baseline wall_us: median=36464.0 p10=24412.8 p90=52701.1 min=21471.8 max=70118.8
round 3 baseline instructions: median=4268653.0 p10=4085911.0 p90=4543606.0 min=3898379.0 max=4833164.0
round 3 baseline page_faults: median=2064.0 p10=2043.0 p90=2091.0 min=2038.0 max=2106.0
round 3 baseline task_clock_ms: median=33.2 p10=26.9 p90=39.9 min=23.9 max=58.6
exit=0
# load average: 69.19 65.59 56.25
```

Compile time:

```text
round 1 before release lib build: 8.920406005 s, load 47.15
round 1 after release lib build: 8.332567233 s, load 41.90
round 2 before release lib build: 10.479042225 s, load 37.68
round 2 after release lib build: 13.678591252 s, load 42.28
round 3 before release lib build: 10.111680612 s, load 39.00
round 3 after release lib build: 8.672685842 s, load 37.16
```

### Decision

The ABI tables are pointer-free from now on. Linking them costs no load-time
relocations and no relocated pages. The lookups use the same probe as before and this
run shows no difference in their speed. The relocations the gpu crates still bring are
about 400, all vtables and `Debug` tables, against 3,968 before.
