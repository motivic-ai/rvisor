# NVIDIA ABI Dispatch Benchmarks (`rvisor-warden-gpu::abi`)

This document records the competing ABI lookup dispatch benchmarks conducted to select
the production lookup structure for `DriverAbi` in `crates/rvisor-warden-gpu/src/abi/`.

## Environment

- **CPU:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86_64, 768 KiB L1d, 16 MiB L2, 96 MiB L3)
- **OS / Kernel:** Linux 6.6.87.2-microsoft-standard-WSL2 (`x86_64`, little-endian)
- **Compiler:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` profile
- **Safety:** `#![forbid(unsafe_code)]`, zero external crate dependencies
- **Target ABI Table:** NVIDIA `620.70.10` (`AbiProfile::R620`) — 280 total allowlisted entries:
  - Frontend ioctl escapes: 26
  - RM control commands: 153
  - RM allocation classes: 73
  - UVM ioctl commands: 28

> **Not verified on this host:** Native `aarch64` runtime dispatch latency was not
> measured on this `x86_64` host (although Clang layout extraction verified identical
> LP64 struct layouts and constants for both `x86_64-unknown-linux-gnu` and
> `aarch64-unknown-linux-gnu`).

## Competing Designs

1. **Design A — Compile-time generated `match`:**
   Per-category `const fn` `match` statements generated at codegen time indexing into
   static `&'static [Spec]` slices (`versions::bench_lookup_*_match_latest`). Zero heap
   allocations; LLVM lowers arms into jump tables and branch decision trees in `.text`.
2. **Design B — Sorted `&'static [Spec]` slice with `binary_search_by_key`:**
   Zero-heap lookup using Rust std's `slice::binary_search_by_key` directly over the
   sorted `&'static [Spec]` tables.
3. **Design C — Materialized `HashMap<u32, Spec>` via version-tree replay:**
   Models gVisor's `version.go` approach: walks the sparse version ancestry
   (`550.54.15 -> 570.133.07 -> 580.196.11 -> 595.112.13 -> 615.78.08 -> 620.70.10`),
   allocating and populating 4 `std::collections::HashMap<u32, Spec>` tables (SipHash-1-3)
   per resolved `DriverAbi` instance.
4. **Design D — Compile-time static compact `.rodata` open-addressed index (`StaticIndex`) [Selected]:**
   At codegen time, `tools/extract_nvidia_abi.py` searches deterministic odd Fibonacci
   multipliers to pack each command table into a power-of-two `&'static [(u32, u16)]`
   index in `.rodata` (8 bytes/slot, `u16::MAX` empty sentinel, load factor <= 30%):
   - Frontend (26 entries, 64 slots = 512 B): **0 collisions** (1.000 avg probes)
   - UVM (28 entries, 64 slots = 512 B): **0 collisions** (1.000 avg probes)
   - RM alloc (73 entries, 256 slots = 2,048 B): max 1 extra probe (1.055 avg probes)
   - RM control (153 entries, 512 slots = 4,096 B): max 2 extra probes (1.111 avg probes)
   Lookup is a 15-line `#![forbid(unsafe_code)]` `const fn`: one 32-bit multiply, one
   shift, and a direct L1-resident slot load into the shared `&'static [Spec]` table.

## Methodology

Command:

```bash
cargo run --release -p rvisor-warden-gpu --example bench_abi_dispatch
```

Each lookup workload runs 3 warmup passes followed by **9 timed trials × 8,192,000 lookups**
(2,000 rounds over a pre-shuffled 4,096-entry trace generated with deterministic `xorshift64`
to defeat short-cycle CPU branch-predictor memorization). Values below are the **median**
nanoseconds per lookup across the 9 trials.

## Results

### Version Resolution Latency & Memory Footprint (`DriverVersion::new(620, 70, 10)`)

| Design | `for_version` Latency | Handle Size | Per-Instance Heap | Shared `.rodata` (R620) |
|---|---:|---:|---:|---:|
| **A: Generated `match`** | 1.42 ns | 40 B | 0 B | 15,680 B (+ `.text` match trees) |
| **B: Sorted slice `binary_search`** | 1.48 ns | 64 B | 0 B | 15,680 B |
| **C: `HashMap<u32, Spec>` tree replay** | 16,945.39 ns (~16.9 µs) | 192 B | ~27,300 B | 0 B |
| **D: `StaticIndex` `.rodata` (Selected)** | **1.42 ns** | **40 B** | **0 B** | **22,848 B** (15,680 B specs + 7,168 B index) |

### Lookup Latency (Median ns/lookup)

| Workload | Match (A) | BSearch (B) | HashMap (C) | **StaticIndex (D)** | Speedup vs HashMap | Speedup vs Match |
|---|---:|---:|---:|---:|---:|---:|
| **Hot CUDA RM controls (12 hot)** | 3.10 ns | 10.82 ns | 7.69 ns | **3.95 ns** | 1.95× | 0.78× |
| **Uniform all RM controls (153)** | 7.30 ns | 13.52 ns | 5.32 ns | **2.44 ns** | 2.18× | 2.99× |
| **Frontend ioctl escapes (10 hot)** | 2.12 ns | 6.76 ns | 8.26 ns | **2.46 ns** | 3.36× | 0.86× |
| **RM alloc classes (10 hot)** | 4.19 ns | 11.48 ns | 9.58 ns | **3.17 ns** | 3.02× | 1.32× |
| **UVM ioctls (10 hot)** | 7.15 ns | 6.87 ns | 7.41 ns | **2.55 ns** | 2.91× | 2.80× |
| **Rejected/unknown RM controls** | 3.67 ns | 9.86 ns | 6.41 ns | **2.91 ns** | 2.20× | 1.26× |
| **Mixed CUDA workload (50/20/10/10/10)** | 7.92 ns | 14.97 ns | 10.78 ns | **4.40 ns** | **2.45×** | **1.80×** |

## Selection Rationale

**Design D (`StaticIndex` in `.rodata`)** is selected for `DriverAbi`:

1. **Fastest realistic mixed throughput:** `4.40 ns/lookup` on the shuffled 50/20/10/10/10
   CUDA workload — **1.80× faster than compiled `match`**, **2.45× faster than `HashMap`**,
   and **3.40× faster than `binary_search_by_key`**.
2. **Eliminates branch-misprediction cliffs on sparse command spaces:** NVIDIA's UVM ioctls
   (`0x30000001` alongside `23..75`) and 153 sparse 32-bit RM control codes force compiled
   `match` into deep branch trees (`7.15–7.30 ns`), whereas `StaticIndex` stays flat at
   `2.44–2.55 ns`.
3. **Zero heap allocation and instant sandbox startup:** `DriverAbi::for_version` completes
   in **1.42 ns** with **0 bytes of heap** (vs ~16.9 µs and ~27.3 KiB heap per sandbox for
   `HashMap`), sharing the 22.3 KiB `.rodata` tables across all sandboxes in the process.
4. **Simple and `#![forbid(unsafe_code)]`:** One 15-line `const fn` lookup method replaces
   6×280-arm generated `match` trees in `.text`, keeping binary size and compile times low.
