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
   through the safe `DriverAbi` facade.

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
