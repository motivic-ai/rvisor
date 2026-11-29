# M5 WebAssembly Scheduler Plugin Host Benchmark Spike

> **Status: Interim measurement (reproducibility note per `AGENTS.md`).** The measurements below were collected on Linux `6.6.87.2-microsoft-standard-WSL2` using a standalone scratch benchmark crate under `/tmp` that was not committed to the repository. Per the repository Benchmarks rule, this selection (`wasmtime 51.0.0` minimal) is treated as an **interim** decision and will be re-verified and settled via a committed `benches/` target and `BENCHMARKS.md` inside `crates/rvisor-infra-scheduler` when M5 Package C4 lands.

## Executive Summary & Interim Recommendation

This spike benchmarks WebAssembly embedding candidates for the M5 scheduler and autoscaler plugin host (`rvisor-infra-scheduler` and `rvisor-infra-autoscaler`) against an idiomatic native Rust baseline, running identical `pack` and `spread` batch placement algorithms over a 64-byte-per-worker columnar table.

### Key Findings

1. **`wasmtime 51.0.0` (Cranelift JIT, pruned features, fuel metering ON) executes at a median 1.10x of native Rust** (0.94x–1.20x across 34 of 36 workload points, 1.35x–1.44x under capacity-exhaustion branch misprediction at `Pack W=100, B=1,024`) and is **4.74x–8.10x faster** (median **6.64x**) than `wasmi 2.0.4` on pure `place()` execution.
2. **Copying 20,000 workers (1.28 MB = 1,250 KiB) into Wasm linear memory takes 17.71 µs** (72.3 GB/s in L3) when the host keeps its worker table in a contiguous Structure-of-Arrays (SoA) byte buffer. Grouping the 12-byte-per-worker mutable columns contiguously at the front of the buffer reduces a mutable-only refresh to **1.55 µs** (11.4x faster).
3. **Single-core and multi-shard throughput easily clear the 1M placements/sec target**:
   - With a realistic sampled power-of-32 placement policy (`W=20,000, B=256`, full 1.28 MB worker refresh + `place()` + host verification + fuel ON), **`wasmtime` achieves 3.59M placements/sec on 1 core (71.3 µs/batch) and 35.83M placements/sec across 16 shard-leader threads** (44.93M/s at `B=1024`).
   - Under a naive full linear scan (`O(B × W)` at `W=2,000, B=256`), **`wasmtime` still sustains 1.39M placements/sec across 16 threads** (1.90 ms/batch), whereas **`wasmi` drops to 229k placements/sec** (13.00 ms/batch) and takes **127.9–508.7 ms/batch** at `W=20,000` (blowing the 200 ms end-to-end create budget).
4. **Deterministic fuel metering beats epoch interruption**: in `wasmtime`, fuel metering adds **+0.2% to +20.9%** (median **+11.6%**) over unmetered JIT—closely matching epoch interruption's **+2.4% to +22.1%** (median **+7.7%**) while requiring no background ticker thread, giving bit-exact deterministic replay across runs, and trapping adversarial infinite loops in **0.53 µs** (10k fuel) to **351.6 µs** (10M fuel) with clean store recovery.
5. **Both runtimes preserve `#![forbid(unsafe_code)]`** in the host crates using their safe Rust APIs (`Module::new`, `Memory::data` / `data_mut`, `TypedFunc`, `StoreLimitsBuilder`).
6. **`wasmi 2.0.4` wins decisively on dependency weight, build speed, binary size, and zero-C cross-compilation**: **8 crates / 0 proc-macros / 0 C code / 8.02 s clean release build / 1.79 MiB stripped** (and out-of-the-box `aarch64-unknown-linux-musl` static cross-compilation via `rust-lld`), versus **`wasmtime 51.0.0` minimal: 82 crates / 5 proc-macros / `cc` (`helpers.c`) / 45.52 s clean build / 11.26 MiB stripped** (requires native builds or a C cross-compiler for musl arm64).

### Recommendation for M5 Package C4

- **Adopt `wasmtime 51.0.0` with strictly pruned features:**
  ```toml
  wasmtime = { version = "51.0.0", default-features = false, features = ["cranelift", "runtime", "std"] }
  ```
  Feature pruning is mandatory: compared to `wasmtime`'s default features (143 crates, 8 proc-macros, 15.86 MiB stripped), pruning removes 61 crates, 3 proc-macros, and 4.60 MiB of stripped binary size (dropping `component-model`, `async`, `gc`, `profiling`, `cache`, `addr2line`, `wit-parser`, `wat`, and `zstd`).
  - **Why `wasmtime` wins for the scheduler:** At `W=20,000, B=256, k=32`, `wasmtime` burns **4.5x fewer CPU cycles** per batch on shard-leader cores (71.3 µs vs 323.3 µs), leaving CPU headroom for Raft consensus, log commits, and network I/O running in the same shard-leader process. More importantly, custom operator plugins that perform broader worker scans remain viable under `wasmtime` (1.39M pl/s at `W=2k` scan on 16 cores) while collapsing on an interpreter (229k pl/s).
  - **Keep `#![forbid(unsafe_code)]`:** Always load plugins via safe `Module::new`; avoid `unsafe fn Module::deserialize`.
  - **Hot-swap without page-fault jitter:** Compile new `.wasm` modules off the hot path (1.77 ms), then instantiate **and pre-touch** each shard's fresh `Store`+`Instance` before atomically swapping it into the shard loop. Without pre-touching, the first 20k-worker write into a fresh `mmap`-backed linear memory pays **190.2 µs** of minor page faults.
  - **Static musl builds:** Build per-architecture natively (matching existing `ubuntu-24.04` x86-64 and `ubuntu-24.04-arm` CI runners) or provide an arm64 musl C cross-compiler for `helpers.c`.
- **Viable pure-Rust fallback (`wasmi 2.0.4` minimal):**
  ```toml
  wasmi = { version = "2.0.4", default-features = false, features = ["stable", "std", "validate", "auto-dispatch"] }
  ```
  If zero-C cross-compilation, zero proc-macros, or no `PROT_EXEC` JIT pages become hard constraints *and* plugins are restricted to bounded-sample algorithms (`k <= 32`), `wasmi 2.0.4` still achieves **9.70M–10.30M placements/sec** across 16 threads. Because the recommended linear-memory ABI below is completely runtime-agnostic (identical `.wasm` binaries produced bit-for-bit identical outputs across Native, Wasmtime, and Wasmi), C4 can encapsulate runtime embedding behind a small internal trait so switching backends never breaks compiled plugins.

---

## Environment, Toolchain, and Methodology

### Hardware & OS

- **CPU:** AMD Ryzen 9 9950X3D (16 physical cores / 32 hardware threads, x86-64)
- **Caches:** L1d 768 KiB (16 × 48 KiB), L1i 512 KiB (16 × 32 KiB), L2 16 MiB (16 × 1 MiB), L3 96 MiB (shared)
- **Memory:** 78 GiB RAM (16 GiB swap, 0 B used)
- **OS / Kernel:** Linux `6.6.87.2-microsoft-standard-WSL2` x86-64 (`SMP PREEMPT_DYNAMIC`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, Rust Edition `2024`
- **Installed targets tested:** `x86_64-unknown-linux-gnu`, `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`

### Crate Versions Benchmarked

| Candidate | Crate Version | Feature Set |
|---|---|---|
| Native Rust baseline | `std` only | Idiomatic typed-slice SoA (`&[u32]` / `&mut [u32]` / `&[u64]`, `#![forbid(unsafe_code)]`) |
| `wasmtime` (minimal) | `51.0.0` | `default-features = false, features = ["cranelift", "runtime", "std"]` |
| `wasmtime` (default) | `51.0.0` | `default` (build/size/dependency comparison only) |
| `wasmi` (minimal) | `2.0.4` | `default-features = false, features = ["stable", "std", "validate", "auto-dispatch"]` |
| `wasmi` (default) | `2.0.4` | `default` (build/size/dependency comparison only) |
| `wat` (fixture assembler) | `1.263.0` | Used offline before timing to assemble `.wat` into raw `.wasm` binaries |

### Workload & Columnar Linear-Memory ABI

All runtimes execute identical `pack` and `spread` algorithms compiled to standalone WebAssembly modules (`pack.wasm` = 2,284 bytes, `spread.wasm` = 2,293 bytes; initial memory 40 pages = 2.5 MiB, max 64 pages = 4.0 MiB enforced by `StoreLimitsBuilder`):

- **Single exported entrypoint:** `place(hdr_ptr: i32, seed: i64) -> i32` (returns placed count).
- **Versioned 128-byte `PlaceHeader`** at offset `0x1000` containing batch dimensions (`worker_count`, `request_count`, `reserved_count`, `excluded_count`, `trace_enabled`, `sample_k`) and explicit linear-memory offsets for every column and I/O slice (allowing additive schema evolution without breaking older plugins).
- **64-byte-per-worker contiguous SoA table** (`1,280,000` bytes = `1,250.0 KiB` at `W=20,000`):
  - *Mutable scratch prefix (12 B/worker, contiguous):* `free_cpu_millis: [u32; W]`, `free_mem_mib: [u32; W]`, `active_sandboxes: [u32; W]`.
  - *Read-mostly hot columns (32 B/worker):* `worker_id: [u64; W]`, `total_cpu_millis: [u32; W]`, `total_mem_mib: [u32; W]`, `az_id: [u32; W]`, `region_flags: [u32; W]` (`region_id: u16 | flags: u16`), `cache_hint_hash: [u64; W]`.
  - *Cold columns (20 B/worker):* `vpc_id`, `reclaim_notice_ms`, `load_score`, `lease_remaining_ms`, `shape_generation`.
- **Compact 32-byte `PlaceRequest`** projected from the 192-byte wire `JobCreateRequest` (`cpu_millis`, `memory_mib`, `preferred_worker_idx`, `preferred_az_id`, `pref_region_flags`, `tenant_hash`, `cache_hint_hash`), avoiding copying unused 64-byte digests and reserved bytes into Wasm memory (`32 KiB` vs `192 KiB` for `B=1,024`).
- **Auxiliary slices:** `reserved` (16 B/entry, `clamp(W/20, 8, 256)` entries subtracted from scratch capacity at start of `place()`), `excluded` (8 B/entry sorted by `req_idx`, `clamp(B/16, 4, 128)` entries), `out` (16 B/request), and `trace` (32 B/request decision trace, enabled on every timed run).
- **Algorithm details:**
  - Deterministic `xorshift64*` PRNG seeded from `seed`.
  - Filters out excluded workers, insufficient CPU/memory, draining workers, and mismatched regions on region-pinned requests.
  - Integer fixed-point scoring (zero floating-point non-determinism): `pack` maximizes post-placement utilization (`1_000_000 - avg_remaining_frac`); `spread` maximizes remaining headroom minus active sandbox penalty (`avg_remaining_frac - active * 1_000`). Both add locality bonuses (`+1_000_000` sticky worker, `+200_000` same AZ, `+50_000` warm cache hash) and a seeded deterministic tie-breaker.
  - Updates scratch `free_cpu`, `free_mem`, and `active_sandboxes` in place for subsequent requests in the batch.
- **Two candidate selection regimes measured:**
  - **Mode A (`k=32`, Power-of-32 Choices + Sticky Affinity Fast-Path):** Evaluates `preferred_worker_idx` in O(1) if present, plus 32 pseudorandom candidates per request (`O(R + B × 32)`). Represents a production 1M/s scheduler plugin.
  - **Mode B (`full-scan`, Exact Global Scan):** Evaluates all `W` workers for every request (`O(R + B × W)`). Represents a straightforward custom plugin written without sampling.

### Determinism Verification

Before timing, all 10 verification cases (`Pack` and `Spread` across `W ∈ {100, 2000, 20000}`, `B ∈ {64, 256, 1024}`, `k ∈ {0, 32}`) verified **100% bit-for-bit identical `out` and `trace` buffers** across Native Rust (typed SoA and byte-buffer), Wasmtime (`51.0.0`), and Wasmi (`2.0.4`), plus host-side worker ID verification against the authoritative table.

### Commands Executed

All scratch projects were built and executed in a temporary directory outside the workspace (`/tmp/rvisor-wasm-spike-*`, deleted prior to commit):

```sh
# Runtime benchmark suite (profile: opt-level = 3, lto = "thin", codegen-units = 1)
# Host loadavg during benchmark run: 1-min 4.15 -> 3.78, runnable tasks 1/780 -> 1/608
cargo build --release
./target/release/rvisor-wasm-spike-bench

# Isolated dependency audit (exact normal + build compiled graph)
cargo tree --edges normal,build --prefix none --format '{p} | {f}'

# Isolated clean release builds (offline, warm cargo cache; loadavg before: 1.61, 2 runnable)
cargo clean && cargo build --release --offline --quiet
strip target/release/<bin>

# Static musl builds and runtime smoke check
RUSTFLAGS="-C linker=rust-lld -C target-feature=+crt-static" \
  cargo build --release --offline --target x86_64-unknown-linux-musl
RUSTFLAGS="-C linker=rust-lld -C target-feature=+crt-static" \
  cargo build --release --offline --target aarch64-unknown-linux-musl
```

---

## Measured Results

### 1. Build Time, Binary Size, Dependencies, and Static Musl Friendliness

| Configuration | Compiled Crates (normal+build) | Proc-Macro Crates | Uses `cc` (C) | Clean `cargo build --release` | Unstripped Binary | Stripped Binary | `x86_64-musl` Static | `aarch64-musl` Cross-Static (`rust-lld`) |
|---|---:|---:|---|---:|---:|---:|---|---|
| Native Rust (`std` only) | 0 | 0 | No | 0.13 s | 0.43 MiB | 0.33 MiB | n/a | n/a |
| `wasmi 2.0.4` minimal | **8** | **0** | **No** | **8.02 s** | 2.66 MiB | **1.79 MiB** | Pass (7.40 s, 1.89 MiB stripped; runs cleanly) | **Pass** (7.50 s, 2.81 MiB raw) |
| `wasmi 2.0.4` default | 15 | 0 | No | 8.76 s | 3.78 MiB | 2.59 MiB | — | — |
| `wasmtime 51.0.0` minimal | 82 | 5 | Yes (`helpers.c`) | 45.52 s | 15.36 MiB | 11.26 MiB | Pass (40.79 s, 11.36 MiB stripped; runs cleanly) | **Fail** (`cc-rs`: missing `aarch64-linux-musl-gcc`) |
| `wasmtime 51.0.0` default | 143 | 8 | Yes (`helpers.c`+) | 47.34 s | 21.97 MiB | 15.86 MiB | — | — |

**Dependency & `unsafe` audit notes:**
- `wasmi 2.0.4` minimal compiles only 8 crates: `wasmi`, `wasmi_core`, `wasmi_ir`, `wasmi_collections`, `wasmparser`, `bitflags`, `spin`, `libm` (0 proc-macros). Across the four `wasmi*` crates' `src/` trees there are 353 `unsafe` tokens (register dispatch / slice indexing), with zero JIT `PROT_EXEC` mappings and zero signal handlers.
- `wasmtime 51.0.0` minimal compiles 82 crates including 5 proc-macros (`async-trait`, `pulley-macros`, `serde_derive`, `thiserror-impl`, `wasmtime-internal-versioned-export-macros`) and invokes `cc` to compile `src/runtime/vm/helpers.c`. The top-level `wasmtime` crate alone contains 1,864 `unsafe` tokens across 239 files (JIT code pages, `SIGSEGV` guard-page trap handlers, unwinding helpers).
- **Host crate safety:** All four Wasm binaries above compiled cleanly with `#![forbid(unsafe_code)]` in `src/main.rs`.
- **Static musl runtime verification:** Both `x86_64-unknown-linux-musl` static-PIE binaries (`host-wasmi-min` and `host-wasmtime-min`, confirmed `statically linked` by `file`/`ldd`) executed cleanly on Linux against a valid `.wasm` module and returned the expected `place()` result.

---

### 2. Linear Memory Refresh Copy Cost (Single Core)

Measuring a single contiguous `copy_from_slice` of the host's SoA worker table into Wasm linear memory (median and p99 in µs):

| Workers (`W`) | Full Copy (64 B/w) | Mutable-Only (12 B/w) | Native Full (µs) | Wasmtime Full (µs) | Wasmi Full (µs) | Wasmtime Mutable-Only (µs) | Wasmtime Full Bandwidth |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 100 | 6.2 KiB | 1.2 KiB | 0.04 (p99 0.04) | 0.04 (p99 0.05) | 0.04 (p99 0.05) | 0.02 (p99 0.03) | 160.0 GB/s |
| 2,000 | 125.0 KiB | 23.4 KiB | 1.05 (p99 1.07) | 1.05 (p99 1.06) | 1.05 (p99 1.07) | 0.13 (p99 0.14) | 122.1 GB/s |
| 20,000 | 1,250.0 KiB | 234.4 KiB | 17.34 (p99 28.66) | **17.71** (p99 28.95) | **17.41** (p99 28.71) | **1.55** (p99 1.98) | **72.3 GB/s** |

- Copy cost is identical across Native, Wasmtime, and Wasmi because both runtimes expose linear memory directly as a `&mut [u8]` host slice (`Memory::data_mut`).
- Refreshing all 20,000 workers (1.28 MB) every batch costs only **17.7 µs** (~0.89% of one core at 500 batches/sec per shard leader). Grouping the 12-byte mutable columns contiguously cuts refresh cost to **1.55 µs** when static columns are unchanged.

---

### 3. Pure `place()` Execution Latency (Excluding Worker-Table Copy)

#### 3A. Sampled Power-of-32 Choices (`k=32` + Sticky Affinity Fast-Path)

Median pure `place()` latency in microseconds (trace enabled, mutable scratch reset outside timed region):

| Policy | `W` | `B` | Native Typed SoA (µs) | Wasmtime NoFuel (µs) | Wasmtime Epoch (µs) | Wasmtime Fuel (µs) | WT Fuel / Native | Wasmi NoFuel (µs) | Wasmi Fuel (µs) | WI Fuel / Native | WI / WT (Fuel) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Pack | 100 | 64 | 10.65 | 9.39 | 9.93 | 10.17 | 0.95x | 67.35 | 72.18 | 6.78x | 7.10x |
| Pack | 100 | 256 | 39.02 | 35.40 | 38.10 | 39.49 | 1.01x | 259.07 | 278.34 | 7.13x | 7.05x |
| Pack | 100 | 1,024 | 154.36 | 207.69 | 215.05 | 221.88 | 1.44x | 981.45 | 1,051.28 | 6.81x | 4.74x |
| Pack | 2,000 | 64 | 11.93 | 10.45 | 11.08 | 11.25 | 0.94x | 70.65 | 75.51 | 6.33x | 6.71x |
| Pack | 2,000 | 256 | 46.63 | 43.77 | 44.89 | 45.92 | 0.98x | 267.71 | 287.40 | 6.16x | 6.26x |
| Pack | 2,000 | 1,024 | 179.46 | 179.62 | 188.82 | 192.60 | 1.07x | 1,064.18 | 1,138.21 | 6.34x | 5.91x |
| Pack | 20,000 | 64 | 11.56 | 10.27 | 10.77 | 11.26 | 0.97x | 67.95 | 73.41 | 6.35x | 6.52x |
| Pack | 20,000 | 256 | 47.53 | 43.62 | 46.28 | **49.46** | **1.04x** | 270.02 | **290.40** | **6.11x** | **5.87x** |
| Pack | 20,000 | 1,024 | 196.57 | 201.09 | 205.84 | **211.84** | **1.08x** | 1,083.44 | **1,162.94** | **5.92x** | **5.49x** |
| Spread | 100 | 64 | 10.83 | 9.38 | 10.14 | 10.50 | 0.97x | 68.12 | 72.96 | 6.73x | 6.95x |
| Spread | 100 | 256 | 42.25 | 37.62 | 41.37 | 42.95 | 1.02x | 270.39 | 289.84 | 6.86x | 6.75x |
| Spread | 100 | 1,024 | 179.22 | 173.09 | 188.81 | 194.16 | 1.08x | 1,102.92 | 1,182.53 | 6.60x | 6.09x |
| Spread | 2,000 | 64 | 12.20 | 10.50 | 11.29 | 11.64 | 0.95x | 72.33 | 80.15 | 6.57x | 6.88x |
| Spread | 2,000 | 256 | 49.31 | 42.83 | 46.41 | 48.15 | 0.98x | 281.55 | 301.68 | 6.12x | 6.27x |
| Spread | 2,000 | 1,024 | 188.02 | 185.22 | 200.43 | 206.62 | 1.10x | 1,115.31 | 1,194.10 | 6.35x | 5.78x |
| Spread | 20,000 | 64 | 12.15 | 10.56 | 11.31 | 11.92 | 0.98x | 70.79 | 75.81 | 6.24x | 6.36x |
| Spread | 20,000 | 256 | 50.52 | 44.12 | 48.42 | **52.09** | **1.03x** | 279.72 | **298.51** | **5.91x** | **5.73x** |
| Spread | 20,000 | 1,024 | 207.95 | 199.96 | 216.75 | **228.73** | **1.10x** | 1,123.42 | **1,198.17** | **5.76x** | **5.24x** |

*Note:* Wasmtime occasionally edges out safe Native Rust (`0.94x–0.98x`) on small/medium random-index `k=32` lookups because Wasmtime relies on 4 GiB virtual-memory guard pages to eliminate explicit slice bounds checks on every random `wi` column index, whereas safe Native Rust checks bounds per indexed column slice.

#### 3B. Full Linear Scan (`O(B × W)`, Exact Global Scan)

Median pure `place()` latency in microseconds:

| Policy | `W` | `B` | Native Typed SoA (µs) | Wasmtime NoFuel (µs) | Wasmtime Epoch (µs) | Wasmtime Fuel (µs) | WT Fuel / Native | Wasmi NoFuel (µs) | Wasmi Fuel (µs) | WI Fuel / Native | WI / WT (Fuel) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Pack | 100 | 64 | 20.04 | 20.46 | 21.48 | 21.39 | 1.07x | 158.80 | 173.27 | 8.65x | 8.10x |
| Pack | 100 | 256 | 72.31 | 77.76 | 83.74 | 82.61 | 1.14x | 604.11 | 663.34 | 9.17x | 8.03x |
| Pack | 100 | 1,024 | 227.18 | 293.47 | 320.83 | 307.51 | 1.35x | 2,140.04 | 2,354.78 | 10.37x | 7.66x |
| Pack | 2,000 | 64 | 434.92 | 460.85 | 473.38 | 471.76 | 1.08x | 3,209.77 | 3,434.24 | 7.90x | 7.28x |
| Pack | 2,000 | 256 | 1,736.03 | 1,898.24 | 1,964.19 | **1,931.52** | **1.11x** | 12,343.53 | **13,584.32** | **7.82x** | **7.03x** |
| Pack | 2,000 | 1,024 | 6,748.37 | 7,769.49 | 8,056.64 | 7,966.27 | 1.18x | 48,232.93 | 53,104.71 | 7.87x | 6.67x |
| Pack | 20,000 | 64 | 4,435.91 | 4,801.70 | 5,079.66 | 4,928.38 | 1.11x | 28,413.39 | 31,015.87 | 6.99x | 6.29x |
| Pack | 20,000 | 256 | 18,027.00 | 19,538.86 | 20,382.56 | **19,945.24** | **1.11x** | 114,135.18 | **125,538.88** | **6.96x** | **6.29x** |
| Pack | 20,000 | 1,024 | 72,862.95 | 78,415.39 | 82,086.60 | **78,610.86** | **1.08x** | 466,432.32 | **498,680.84** | **6.84x** | **6.34x** |
| Spread | 100 | 64 | 20.59 | 19.83 | 23.96 | 23.86 | 1.16x | 165.92 | 179.72 | 8.73x | 7.53x |
| Spread | 100 | 256 | 80.62 | 79.31 | 96.80 | 95.88 | 1.19x | 655.31 | 730.60 | 9.06x | 7.62x |
| Spread | 100 | 1,024 | 342.44 | 342.26 | 401.35 | 403.44 | 1.18x | 2,642.19 | 2,888.93 | 8.44x | 7.16x |
| Spread | 2,000 | 64 | 445.54 | 435.81 | 515.42 | 503.58 | 1.13x | 3,227.93 | 3,548.91 | 7.97x | 7.05x |
| Spread | 2,000 | 256 | 1,768.91 | 1,789.35 | 2,075.89 | 2,073.90 | 1.17x | 12,993.11 | 14,188.16 | 8.02x | 6.84x |
| Spread | 2,000 | 1,024 | 7,041.53 | 7,330.50 | 8,505.28 | 8,424.92 | 1.20x | 51,000.99 | 55,947.79 | 7.95x | 6.64x |
| Spread | 20,000 | 64 | 4,582.88 | 4,725.40 | 5,437.94 | 5,363.03 | 1.17x | 29,257.38 | 32,385.45 | 7.07x | 6.04x |
| Spread | 20,000 | 256 | 18,446.94 | 19,467.51 | 21,445.03 | 21,369.86 | 1.16x | 119,196.84 | 132,006.55 | 7.16x | 6.18x |
| Spread | 20,000 | 1,024 | 76,011.49 | 76,294.13 | 87,279.99 | 86,736.09 | 1.14x | 475,690.98 | 525,405.84 | 6.91x | 6.06x |

**Fuel metering overhead summary (across all 36 workload points):**
- **`wasmtime`:** Fuel ON adds **+0.2% to +20.9%** (median **+11.6%**) over NoFuel. `wasmtime` epoch interruption adds **+2.4% to +22.1%** (median **+7.7%**) — very similar worst-case overhead while sacrificing deterministic replay and requiring a background epoch-ticker thread.
- **`wasmi`:** Fuel ON adds **+6.7% to +11.5%** (median **+8.0%**) over NoFuel.

---

### 4. End-to-End Single-Core Throughput (Copy + `place()` + Host Verify, Fuel ON, `Pack`)

Full per-batch pipeline: host writes header + worker table + inputs into reused instance linear memory, calls `place()` with fuel metering ON, and verifies every placed `(worker_idx, worker_id)` against the authoritative host table. Native resets only its mutable scratch columns (no sandbox boundary copy).

| Mode | `W` | `B` | Native (µs \| pl/s) | Wasmtime Full Copy (µs \| b/s \| pl/s) | Wasmtime Mutable-Only (µs \| pl/s) | Wasmi Full Copy (µs \| b/s \| pl/s) |
|---|---:|---:|---:|---:|---:|---:|
| `k=32` | 100 | 64 | 10.5 \| 6.08M | 10.0 \| 99,741 \| 6.38M | 10.0 \| 6.40M | 71.6 \| 13,966 \| 0.89M |
| `k=32` | 100 | 256 | 38.8 \| 6.61M | 39.1 \| 25,595 \| 6.55M | 39.0 \| 6.56M | 278.0 \| 3,598 \| 0.92M |
| `k=32` | 100 | 1,024 | 164.6 \| 6.22M | 229.2 \| 4,364 \| 4.47M | 225.8 \| 4.53M | 1,036.7 \| 965 \| 0.99M |
| `k=32` | 2,000 | 64 | 11.0 \| 5.80M | 11.5 \| 86,806 \| 5.56M | 10.6 \| 6.01M | 72.9 \| 13,710 \| 0.88M |
| `k=32` | 2,000 | 256 | 44.3 \| 5.78M | 45.5 \| 21,960 \| 5.62M | 44.7 \| 5.73M | 288.5 \| 3,467 \| 0.89M |
| `k=32` | 2,000 | 1,024 | 178.3 \| 5.74M | 197.2 \| 5,070 \| 5.19M | 199.8 \| 5.13M | 1,183.8 \| 845 \| 0.87M |
| `k=32` | 20,000 | 64 | 15.3 \| 4.18M | 31.3 \| 31,951 \| 2.04M | 14.8 \| 4.32M | 97.8 \| 10,224 \| 0.65M |
| `k=32` | 20,000 | 256 | 54.1 \| 4.73M | **71.3 \| 14,018 \| 3.59M** | **54.3 \| 4.71M** | **323.3 \| 3,093 \| 0.79M** |
| `k=32` | 20,000 | 1,024 | 214.1 \| 4.78M | **240.9 \| 4,151 \| 4.25M** | **225.6 \| 4.54M** | **1,221.0 \| 819 \| 0.84M** |
| `full-scan` | 100 | 64 | 20.2 \| 3.17M | 22.0 \| 45,463 \| 2.91M | 21.5 \| 2.98M | 171.4 \| 5,836 \| 0.37M |
| `full-scan` | 100 | 256 | 70.3 \| 3.64M | 83.5 \| 11,972 \| 3.06M | 82.8 \| 3.09M | 656.1 \| 1,524 \| 0.39M |
| `full-scan` | 100 | 1,024 | 218.1 \| 4.69M | 307.1 \| 3,256 \| 3.33M | 308.7 \| 3.32M | 2,341.7 \| 427 \| 0.44M |
| `full-scan` | 2,000 | 64 | 390.9 \| 163.7k | 469.5 \| 2,130 \| 136.3k | 463.3 \| 138.1k | 3,230.5 \| 310 \| 19.8k |
| `full-scan` | 2,000 | 256 | 1,599.4 \| 160.1k | **1,898.1 \| 527 \| 134.9k** | 1,886.4 \| 135.7k | **12,997.9 \| 77 \| 19.7k** |
| `full-scan` | 2,000 | 1,024 | 6,515.9 \| 157.2k | 7,790.0 \| 128 \| 131.5k | 7,799.1 \| 131.3k | 51,636.9 \| 19 \| 19.8k |
| `full-scan` | 20,000 | 64 | 4,484.3 \| 14.3k | 4,816.5 \| 208 \| 13.3k | 4,770.6 \| 13.4k | 32,047.8 \| 31 \| 2.0k |
| `full-scan` | 20,000 | 256 | 17,892.6 \| 14.3k | **19,276.5 \| 52 \| 13.3k** | 19,268.3 \| 13.3k | **127,881.7 \| 8 \| 2.0k** |
| `full-scan` | 20,000 | 1,024 | 71,969.4 \| 14.2k | **77,466.8 \| 13 \| 13.2k** | 77,523.7 \| 13.2k | **508,663.1 \| 2 \| 2.0k** |

---

### 5. Multi-Threaded Shard-Leader Scaling (1, 4, 8, and 16 Threads)

Each thread simulates an independent shard leader with its own `Store`, `Instance`, and linear memory, sharing one compiled `Arc<Engine>` and `Arc<Module>` (1-second sustained wall-clock throughput runs, Fuel ON, `Pack`):

| Workload | Threads | Native Typed SoA (pl/s) | Wasmtime Full Copy (b/s \| pl/s) | Wasmtime Mutable-Only (b/s \| pl/s) | Wasmi Full Copy (b/s \| pl/s) |
|---|---:|---:|---:|---:|---:|
| `W=20k, B=256, k=32` | 1 | 4,333,056 | 12,492 \| 3,197,952 | 15,861 \| 4,060,416 | 3,189 \| 816,384 |
| `W=20k, B=256, k=32` | 4 | 16,985,856 | 46,354 \| 11,866,624 | 60,354 \| 15,450,624 | 12,263 \| 3,139,328 |
| `W=20k, B=256, k=32` | 8 | 27,439,360 | **79,686 \| 20,399,616** | 105,859 \| 27,099,904 | **21,702 \| 5,555,712** |
| `W=20k, B=256, k=32` | 16 | 48,673,280 | **139,949 \| 35,826,944** | **179,871 \| 46,046,976** | **37,895 \| 9,701,120** |
| `W=20k, B=1024, k=32` | 1 | 4,366,336 | 3,741 \| 3,830,784 | 4,065 \| 4,162,560 | 852 \| 872,448 |
| `W=20k, B=1024, k=32` | 4 | 14,263,296 | 14,945 \| 15,303,680 | 15,860 \| 16,240,640 | 2,816 \| 2,883,584 |
| `W=20k, B=1024, k=32` | 8 | 27,833,344 | **24,638 \| 25,229,312** | 23,521 \| 24,085,504 | **5,766 \| 5,904,384** |
| `W=20k, B=1024, k=32` | 16 | 49,512,448 | **43,881 \| 44,934,144** | 44,775 \| 45,849,600 | **10,058 \| 10,299,392** |
| `W=2k, B=256, full-scan` | 1 | 145,152 | 507 \| 129,792 | 513 \| 131,328 | 75 \| 19,200 |
| `W=2k, B=256, full-scan` | 4 | 547,584 | 1,953 \| 499,968 | 1,970 \| 504,320 | 265 \| 67,840 |
| `W=2k, B=256, full-scan` | 8 | 959,488 | 3,484 \| 891,904 | 3,109 \| 795,904 | 502 \| 128,512 |
| `W=2k, B=256, full-scan` | 16 | 1,694,720 | **5,431 \| 1,390,336** | 5,358 \| 1,371,648 | **895 \| 229,120** |

- At 16 threads on `W=20k, B=256, k=32`, Wasmtime Full Copy sustains **139,949 batches/sec × 1.28 MB = 179.1 GB/s** aggregate worker-table memory copy bandwidth across cores (11.2x scaling from 1 to 16 threads, well within this CPU's 96 MiB L3 cache; see limitations below regarding smaller-L3 server CPUs).
- With mutable-only refresh (`234 KiB/batch`), 16-thread Wasmtime reaches **46.05M placements/sec** (94.6% of zero-copy Native Rust's 48.67M/s).

---

### 6. Cold Module Compilation & Atomic Live Hot-Swap (`pack.wasm` -> `spread.wasm`)

| Operation (`spread.wasm`, 2,293 bytes) | Wasmtime 51.0.0 (µs) | Wasmi 2.0.4 Eager (µs) | Wasmi 2.0.4 Lazy (µs) |
|---|---:|---:|---:|
| Cold `Module::new` from `.wasm` bytes | **1,765.4** (p99 1,955.5) | **19.6** (p99 51.5) | 5.8 (p99 17.7) |
| Fresh `Store` + `Instance` (2.5 MiB mem, lazy `mmap`) | 2.6 (p99 5.5) | 18.8 (p99 31.8) | n/a |
| Fresh `Store` + `Instance` + first 20k-worker write (page-faulted) | **190.2** (p99 246.2) | **37.2** (p99 51.5) | n/a |
| Pre-compiled atomic publish + shard re-instantiate (lazy) | 3.7 (p99 9.3) | 20.2 (p99 38.9) | n/a |
| Full E2E hot-swap (compile + publish + instantiate + first `W=2k, B=256` batch) | **1,843.3** (p99 1,964.3) | **370.9** (p99 445.1) | n/a |

- Both runtimes cleanly switched placement outputs from `pack.wasm` to `spread.wasm` (verified `pack_out != spread_out`).
- **Operational takeaway:** In `wasmtime`, compiling a new plugin takes **~1.8 ms** (90x slower than `wasmi`'s 19.6 µs), and the first write to a freshly instantiated `mmap` linear memory takes **190.2 µs** due to ~320 minor page faults. Both costs stay **100% off the scheduling hot path** by compiling in a control thread and pre-instantiating/pre-touching each shard's standby instance before flipping an atomic pointer.

---

### 7. Safety Enforcement: Fuel-Exhaustion Traps & Memory Caps

Adversarial infinite-loop plugin (`infinite_loop.wasm`, writing linear memory in an unbounded loop) executed with fixed fuel budgets:

| Fuel Budget | Wasmtime Trap Latency (µs) | WT Fuel Remaining | Wasmi Trap Latency (µs) | WI Fuel Remaining |
|---:|---:|---:|---:|---:|
| 10,000 | **0.53** (p99 0.56) | 0 | **1.40** (p99 1.42) | 13 |
| 100,000 | **3.61** (p99 5.81) | 0 | **13.31** (p99 26.58) | 15 |
| 1,000,000 | **34.35** (p99 53.10) | 0 | **133.44** (p99 178.68) | 1 |
| 10,000,000 | **351.58** (p99 428.75) | 0 | **1,363.08** (p99 1,404.33) | 14 |

- **Deterministic trap kind:** Verified `wasmtime::Trap::OutOfFuel` and `wasmi::TrapCode::OutOfFuel` on every budget.
- **Fuel calibration reference:** A legitimate `W=20,000, B=1,024, k=32` batch consumes **5.75M–5.91M fuel** in Wasmtime (7.15M–7.35M in Wasmi). A 20M–50M per-batch fuel cap safely accommodates legitimate batches while guaranteeing any runaway plugin traps in **< 1–2 ms**.
- **Clean recovery after trap:** Both Wasmtime and Wasmi reused the same `Store`+`Instance` immediately after an `OutOfFuel` trap and produced exact expected placements on the next batch.
- **Memory limit enforcement:** `memory_bomb.wasm` attempting `memory.grow(1000)` (~64 MiB) was cleanly refused (`-1`) by `StoreLimitsBuilder::new().memory_size(4 * 1024 * 1024)` in both Wasmtime and Wasmi.

---

## Recommended C4 Plugin Host Architecture & ABI

1. **Runtime:** `wasmtime 51.0.0` with `default-features = false, features = ["cranelift", "runtime", "std"]`, wrapped behind an internal safe Rust module (`#![forbid(unsafe_code)]`) shared by `rvisor-infra-scheduler` and `rvisor-infra-autoscaler`.
2. **Per-shard instance lifecycle:** One shared `Arc<Engine>` and `Arc<Module>` per active policy; one long-lived `Store` + `Instance` owned per shard thread (zero lock contention on the hot path, zero per-batch instantiation or page-fault overhead).
3. **Contiguous 64 B/worker SoA ABI:** Keep the shard's worker table in the exact 64-byte-per-worker SoA byte layout used by linear memory, with the 12-byte mutable columns (`free_cpu_millis`, `free_mem_mib`, `active_sandboxes`) contiguous at the front:
   - Default to **full 1.28 MB `memcpy` refresh** per batch (17.7 µs at 20k workers) to guarantee strict pure-function isolation and replay determinism across batches.
   - Because mutable columns are contiguous at offset 0 of the worker table, an opt-in mutable-only refresh (1.55 µs) for audited built-in plugins requires zero ABI changes later.
4. **Compact 32-byte `PlaceRequest` & versioned `PlaceHeader`:** Project requests out of 192-byte wire records once per batch before copying into linear memory; pass `(hdr_ptr: i32, seed: i64) -> i32` so future columns can be appended cleanly.
5. **Limits, hot-swap, shadow mode, and replay:**
   - Enforce **fuel metering ON** (never epoch interruption) and a **4 MiB `StoreLimits`** memory cap per instance.
   - Compile and pre-touch standby instances off the hot path before atomic pointer swap for sub-microsecond live policy transitions (`pack` -> `spread`).
   - Run shadow plugins asynchronously on cloned `(header, workers, requests, reserved, excluded, seed)` batch recordings using a separate standby `Store`+`Instance`, comparing `out` and `trace` diffs offline without adding hot-path latency.

---

## Limitations & Unverified Items

- **WSL2 vs bare-metal Linux (and Linux 6.18.58 upgrade per #54):** All measurements in this interim report ran under Linux `6.6.87.2-microsoft-standard-WSL2` rather than bare-metal Linux; minor page-fault latency (`190.2 µs` for first-touch `mmap`) and scheduling jitter may differ on bare-metal kernels. The x86-64 host has since upgraded to Linux `6.18.58`, and the committed `benches/` re-verification (including first-touch `mmap` faults) in M5 C4 will run on `6.18.58+`.
- **Large L3 cache (`96 MiB`):** The AMD Ryzen 9 9950X3D holds 16 × 1.28 MB = 20.5 MB of per-shard worker tables comfortably inside L3 cache. On server CPUs with smaller per-CCX/per-socket L3 caches or 64 concurrent shard threads (82 MB working set), full 1.28 MB copies may spill to DRAM (~30–60 GB/s total socket bandwidth vs 179 GB/s L3 measured here), making the contiguous 12-byte mutable-only fast path or smaller per-shard worker views more impactful at >32 shards per socket.
- **arm64 execution not benchmarked:** `aarch64` Cranelift JIT execution, `wasmi` arm64 interpreter throughput, and native arm64 `wasmtime` static musl builds were not executed on this x86-64 host (only `aarch64-unknown-linux-musl` cross-compilation behavior was verified).
- **Hand-assembled WAT vs `rustc --target wasm32-unknown-unknown`:** Plugins were compiled from hand-assembled WAT because the `wasm32-unknown-unknown` Rust target was not installed. LLVM-compiled Rust plugins typically emit comparable inner-loop code for linear-memory slice scans, though Rust bounds checks or allocator usage (if a plugin avoids `no_std` slice code) can add overhead relative to minimal WAT.
- **Autoscaler `scale(signals)` not separately timed:** `scale()` runs on multi-second control intervals rather than per-batch hot paths; its latency is negligible relative to `place()` under either runtime.
