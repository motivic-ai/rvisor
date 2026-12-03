# `rvisor-infra-scheduler` Benchmarks

Committed, reproducible `--release` benchmarks for the M5 Packages C3 & C4 columnar worker table (`64 B/worker` SoA), copy-per-call Wasm linear-memory refresh with cross-call scratch/tail zeroing, Wasmtime Cranelift JIT plugin host (`pack.wasm` and `spread.wasm` with fail-closed deterministic fuel metering ON, multi-memory OFF, and 4 MiB / 1024-table-element `StoreLimits`), `OnDemand` reclaimable-worker linear-memory scrubbing, live atomic plugin swaps, and adversarial `OutOfFuel` containment.

This benchmark settles the interim Wasmtime selection from PR #47 (`docs/benchmarks/m5-wasm-spike.md`) per `AGENTS.md` and Issue #51.

## Command

```sh
cargo bench -p rvisor-infra-scheduler --bench plugin_host
```

Benchmark source: [`benches/plugin_host.rs`](benches/plugin_host.rs).

---

## Run — Linux 6.18.58.1 (3 back-to-back trials)

- **Commit:** `3929b7f3f1fa41be486a94849d6afa767d375d6a` (`3929b7f`, branch `control-c3-c4-scheduler`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, LLVM `23.1.5`
- **Build profile:** `bench` (`--release` / optimized)
- **Dependency:** `wasmtime 51.0.0` (`default-features = false, features = ["cranelift", "runtime", "std"]`)
- **Machine:** `x86_64`, AMD Ryzen 9 9950X3D (16 cores / 32 threads; 768 KiB L1d, 512 KiB L1i, 16 MiB L2, 96 MiB L3), 78 GiB RAM
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`SMP PREEMPT_DYNAMIC`, WSL2 VM)

### Summary & Spread Across 3 Trials

#### 1. Linear-Memory Copy-Per-Call Cost (`64 B/worker` SoA)

| Workers (`W`) | Copy Size | Trial 1 (p50 \| p99) | Trial 2 (p50 \| p99) | Trial 3 (p50 \| p99) | 3-Trial p50 Spread (Bandwidth) |
|---:|---:|---:|---:|---:|---:|
| 1,000 | 64,000 B (62.5 KiB) | 0.55 µs \| 0.56 µs | 0.55 µs \| 0.64 µs | 0.53 µs \| 0.54 µs | **0.53–0.55 µs** (116.2–120.5 GB/s) |
| 20,000 | 1,280,000 B (1,250.0 KiB) | 17.91 µs \| 30.57 µs | 17.90 µs \| 30.93 µs | 17.65 µs \| 29.84 µs | **17.65–17.91 µs** (71.5–72.5 GB/s) |

#### 2. Batch Placement — Production Sampled Mode (`k=32` + Sticky Fast-Path, Fuel ON, Full Copy + Cross-Call Zeroing + 6-Stage Host Verify)

| `W` | `B` | Native `pack` p50 (Spread) | Wasmtime `pack` p50 (Spread) | Wasmtime `spread` p50 (Spread) | Wasmtime `pack` Throughput | WT / Native |
|---:|---:|---:|---:|---:|---:|---:|
| 1,000 | 1 | 1.90–1.93 µs | 2.65–2.75 µs | 2.69–2.77 µs | 363.0k–376.8k pl/s | 1.39x–1.42x |
| 1,000 | 64 | 42.23–42.83 µs | **23.60–24.12 µs** | **23.73–24.38 µs** | **2.65M–2.71M pl/s** | 0.56x |
| 1,000 | 512 | 345.42–360.85 µs | **190.54–194.36 µs** | **191.67–196.16 µs** | **2.63M–2.69M pl/s** | 0.54x–0.55x |
| 20,000 | 1 | 6.84–7.07 µs | 25.33–25.91 µs | 25.60–25.88 µs | 38.6k–39.5k pl/s | 3.64x–3.73x |
| 20,000 | 64 | 58.44–59.81 µs | **54.77–55.33 µs** | **54.60–55.40 µs** | **1.16M–1.17M pl/s** | 0.92x–0.94x |
| 20,000 | 512 | 431.68–435.09 µs | **261.47–271.91 µs** | **264.75–273.41 µs** | **1.88M–1.96M pl/s** (`spread`: **1.87M–1.93M**) | 0.60x–0.63x |

#### 2b. `OnDemand` Reclaimable-Scrubbing Overhead (`W=20,000, B=64, k=32`, 6,667 Reclaimable Workers Scrubbed/Call)

| `W` | `B` | Native `pack` p50 (Spread) | Wasmtime `pack` p50 (Spread) | Wasmtime `spread` p50 (Spread) | Wasmtime Throughput (`pack` \| `spread`) | WT / Native |
|---:|---:|---:|---:|---:|---:|---:|
| 20,000 | 64 | 57.79–59.23 µs | **58.84–61.22 µs** | **58.80–59.89 µs** | **1.05M–1.09M** \| **1.07M–1.09M pl/s** | 1.02x–1.03x |

#### 3. Batch Placement — Exact Full Scan (`k=0`, Fuel ON, Full Copy + Cross-Call Zeroing + 6-Stage Host Verify)

| `W` | `B` | Native `pack` p50 (Spread) | Wasmtime `pack` p50 (Spread) | Wasmtime `spread` p50 (Spread) | WT / Native |
|---:|---:|---:|---:|---:|---:|
| 1,000 | 1 | 21.52–21.94 µs | 8.85–9.19 µs | 8.82–9.16 µs | 0.41x–0.42x |
| 1,000 | 64 | 1,149.52–1,170.58 µs | 349.33–356.11 µs | 349.58–356.53 µs | 0.30x |
| 1,000 | 512 | 9,457.00–9,857.28 µs | 2,826.22–2,903.12 µs | 2,807.87–2,871.81 µs | 0.29x–0.30x |
| 20,000 | 1 | 371.58–381.03 µs | 155.14–159.92 µs | 155.05–159.03 µs | 0.42x |
| 20,000 | 64 | 23,061.81–23,617.08 µs | 28,189.80–28,980.63 µs | 28,582.54–29,114.18 µs | 1.21x–1.23x |

*Why Wasmtime outperforms the Native path at `W=1,000` and sampled `B >= 64`:* The Native path evaluates all 6 Repo Rule 6 generated `BUILTIN_STAGES` function pointers and checks `SparseCapacityOverlay` per candidate worker, whereas Wasmtime runs a compact Cranelift-compiled linear-memory loop with guard-page bounds checks during candidate selection and runs the 6 host stages once per accepted placement during authoritative host post-validation. At `W=20,000, B=1`, Wasmtime pays the fixed ~17.8 µs `1.28 MiB` linear-memory refresh copy on a single request (`3.64x–3.73x` Native), which amortizes cleanly by `B=64` (`0.92x–0.94x`).

#### 4. Cold Compilation, Live Atomic Swap, and Hostile Fuel Containment

| Operation | Trial 1 (p50 \| p99) | Trial 2 (p50 \| p99) | Trial 3 (p50 \| p99) | 3-Trial p50 Spread |
|---|---:|---:|---:|---:|
| Cold `Module::new` (`spread.wasm`, 1,554 B) | 2,238.93 µs \| 2,647.25 µs | 2,051.45 µs \| 2,191.33 µs | 2,154.48 µs \| 3,397.64 µs | **2.05–2.24 ms** |
| Pre-compiled live swap (instantiate + pre-grow 20k + pre-touch + atomic flip) | 401.62 µs \| 459.14 µs | 379.56 µs \| 520.95 µs | 401.83 µs \| 466.13 µs | **379.6–401.8 µs** |
| Swap + immediate first `W=20k, B=64, k=32` batch | 468.62 µs \| 832.86 µs | 450.47 µs \| 539.73 µs | 475.26 µs \| 563.32 µs | **450.5–475.3 µs** (~67–73 µs batch) |
| Hostile `infinite_loop.wasm` (`fuel = 100k`, trap + reset + fallback) | 69.19 µs \| 423.94 µs | 67.29 µs \| 103.85 µs | 70.01 µs \| 105.67 µs | **67.3–70.0 µs** |
| Hostile `infinite_loop.wasm` (`fuel = 1M`, trap + reset + fallback) | 139.06 µs \| 665.12 µs | 133.42 µs \| 178.06 µs | 139.93 µs \| 225.63 µs | **133.4–139.9 µs** |

---

### Raw Output (Verbatim)

```text
--- Trial 1 ---
    Finished `bench` profile [optimized] target(s) in 0.05s
     Running benches/plugin_host.rs (target/release/build/rvisor-infra-scheduler/d8625e89286b7647/out/plugin_host-d8625e89286b7647)
=== rvisor-infra-scheduler M5 C3/C4 plugin host release benchmark ===
ABI: 64 B/worker SoA | Fuel metering: ON (budget=50000000) | Memory cap: 4 MiB
Determinism check: PASS (Native == Wasmtime pack & spread bit-for-bit, W=1000, B=64, k=32)

[1] Linear-Memory Worker-Table Copy Cost (64 B/worker SoA)
  W=  1000 (  64000 B =   62.5 KiB): p50=   0.55 us | p99=   0.56 us | bw= 116.2 GB/s
  W= 20000 (1280000 B = 1250.0 KiB): p50=  17.91 us | p99=  30.57 us | bw=  71.5 GB/s

[2] Batch Placement — Production Sampled Mode (k=32 + sticky fast-path, Fuel ON, full copy + host verify)
       W    B |        Native pack |        Wasmtime pack |      Wasmtime spread | WT/Native
    1000    1 |    1.91 us ( 522.5k/s) |    2.71 us ( 368.3k/s) |    2.77 us ( 361.7k/s) |     1.42x
    1000   64 |   42.83 us (1494.5k/s) |   24.12 us (2653.6k/s) |   24.32 us (2631.7k/s) |     0.56x
    1000  512 |  350.81 us (1459.5k/s) |  194.36 us (2634.3k/s) |  196.16 us (2610.1k/s) |     0.55x
   20000    1 |    7.07 us ( 141.4k/s) |   25.91 us (  38.6k/s) |   25.88 us (  38.6k/s) |     3.66x
   20000   64 |   59.04 us (1084.0k/s) |   55.33 us (1156.8k/s) |   55.40 us (1155.3k/s) |     0.94x
   20000  512 |  431.68 us (1186.1k/s) |  271.91 us (1883.0k/s) |  273.41 us (1872.6k/s) |     0.63x

[2b] OnDemand Reclaimable-Scrubbing Overhead (W=20000, B=64, k=32, 6667 reclaimable scrubbed/call)
       W    B |        Native pack |        Wasmtime pack |      Wasmtime spread | WT/Native
   20000   64 |   59.23 us (1080.5k/s) |   61.22 us (1045.5k/s) |   59.89 us (1068.6k/s) |     1.03x

[3] Batch Placement — Exact Full Scan (k=0, Fuel ON, full copy + host verify)
       W    B |        Native pack |        Wasmtime pack |      Wasmtime spread | WT/Native
    1000    1 |   21.94 us (  45.6k/s) |    9.19 us ( 108.9k/s) |    9.16 us ( 109.2k/s) |     0.42x
    1000   64 | 1170.58 us (  54.7k/s) |  356.11 us ( 179.7k/s) |  356.53 us ( 179.5k/s) |     0.30x
    1000  512 | 9857.28 us (  51.9k/s) | 2903.12 us ( 176.4k/s) | 2871.81 us ( 178.3k/s) |     0.29x
   20000    1 |  381.03 us (   2.6k/s) |  159.92 us (   6.3k/s) |  159.03 us (   6.3k/s) |     0.42x
   20000   64 | 23617.08 us (   2.7k/s) | 28980.63 us (   2.2k/s) | 29114.18 us (   2.2k/s) |     1.23x

[4] Cold Compilation & Live Atomic Plugin Swap (`pack` <-> `spread`)
  Cold Module::new (spread.wasm, 1554 B): p50=2238.93 us | p99=2647.25 us
  Built-in Wasm binary sizes: pack.wasm=1554 B, spread.wasm=1554 B
  Pre-compiled live swap (instantiate + pre-grow 20k + pre-touch + atomic flip): p50= 401.62 us | p99= 459.14 us
  Swap + immediate first batch (W=20k, B=64, k=32): p50= 468.62 us | p99= 832.86 us

[5] Adversarial Infinite-Loop Containment (`OutOfFuel` Trap + Fallback)
  fuel=   100000: trap + reset + fallback p50=  69.19 us | p99= 423.94 us
  fuel=  1000000: trap + reset + fallback p50= 139.06 us | p99= 665.12 us
--- Trial 2 ---
    Finished `bench` profile [optimized] target(s) in 0.05s
     Running benches/plugin_host.rs (target/release/build/rvisor-infra-scheduler/d8625e89286b7647/out/plugin_host-d8625e89286b7647)
=== rvisor-infra-scheduler M5 C3/C4 plugin host release benchmark ===
ABI: 64 B/worker SoA | Fuel metering: ON (budget=50000000) | Memory cap: 4 MiB
Determinism check: PASS (Native == Wasmtime pack & spread bit-for-bit, W=1000, B=64, k=32)

[1] Linear-Memory Worker-Table Copy Cost (64 B/worker SoA)
  W=  1000 (  64000 B =   62.5 KiB): p50=   0.55 us | p99=   0.64 us | bw= 116.2 GB/s
  W= 20000 (1280000 B = 1250.0 KiB): p50=  17.90 us | p99=  30.93 us | bw=  71.5 GB/s

[2] Batch Placement — Production Sampled Mode (k=32 + sticky fast-path, Fuel ON, full copy + host verify)
       W    B |        Native pack |        Wasmtime pack |      Wasmtime spread | WT/Native
    1000    1 |    1.93 us ( 517.1k/s) |    2.75 us ( 363.0k/s) |    2.74 us ( 365.5k/s) |     1.42x
    1000   64 |   42.73 us (1497.6k/s) |   24.05 us (2661.3k/s) |   24.38 us (2625.3k/s) |     0.56x
    1000  512 |  360.85 us (1418.9k/s) |  193.15 us (2650.8k/s) |  194.44 us (2633.1k/s) |     0.54x
   20000    1 |    6.95 us ( 143.8k/s) |   25.33 us (  39.5k/s) |   25.60 us (  39.1k/s) |     3.64x
   20000   64 |   58.44 us (1095.2k/s) |   54.86 us (1166.6k/s) |   55.13 us (1160.9k/s) |     0.94x
   20000  512 |  434.98 us (1177.1k/s) |  268.65 us (1905.8k/s) |  272.13 us (1881.5k/s) |     0.62x

[2b] OnDemand Reclaimable-Scrubbing Overhead (W=20000, B=64, k=32, 6667 reclaimable scrubbed/call)
       W    B |        Native pack |        Wasmtime pack |      Wasmtime spread | WT/Native
   20000   64 |   58.03 us (1102.8k/s) |   59.40 us (1077.5k/s) |   59.00 us (1084.8k/s) |     1.02x

[3] Batch Placement — Exact Full Scan (k=0, Fuel ON, full copy + host verify)
       W    B |        Native pack |        Wasmtime pack |      Wasmtime spread | WT/Native
    1000    1 |   21.74 us (  46.0k/s) |    8.98 us ( 111.4k/s) |    9.05 us ( 110.5k/s) |     0.41x
    1000   64 | 1167.53 us (  54.8k/s) |  354.82 us ( 180.4k/s) |  355.42 us ( 180.1k/s) |     0.30x
    1000  512 | 9633.62 us (  53.1k/s) | 2865.00 us ( 178.7k/s) | 2824.19 us ( 181.3k/s) |     0.30x
   20000    1 |  374.09 us (   2.7k/s) |  157.08 us (   6.4k/s) |  156.81 us (   6.4k/s) |     0.42x
   20000   64 | 23265.37 us (   2.8k/s) | 28189.80 us (   2.3k/s) | 28582.54 us (   2.2k/s) |     1.21x

[4] Cold Compilation & Live Atomic Plugin Swap (`pack` <-> `spread`)
  Cold Module::new (spread.wasm, 1554 B): p50=2051.45 us | p99=2191.33 us
  Built-in Wasm binary sizes: pack.wasm=1554 B, spread.wasm=1554 B
  Pre-compiled live swap (instantiate + pre-grow 20k + pre-touch + atomic flip): p50= 379.56 us | p99= 520.95 us
  Swap + immediate first batch (W=20k, B=64, k=32): p50= 450.47 us | p99= 539.73 us

[5] Adversarial Infinite-Loop Containment (`OutOfFuel` Trap + Fallback)
  fuel=   100000: trap + reset + fallback p50=  67.29 us | p99= 103.85 us
  fuel=  1000000: trap + reset + fallback p50= 133.42 us | p99= 178.06 us
--- Trial 3 ---
    Finished `bench` profile [optimized] target(s) in 0.04s
     Running benches/plugin_host.rs (target/release/build/rvisor-infra-scheduler/d8625e89286b7647/out/plugin_host-d8625e89286b7647)
=== rvisor-infra-scheduler M5 C3/C4 plugin host release benchmark ===
ABI: 64 B/worker SoA | Fuel metering: ON (budget=50000000) | Memory cap: 4 MiB
Determinism check: PASS (Native == Wasmtime pack & spread bit-for-bit, W=1000, B=64, k=32)

[1] Linear-Memory Worker-Table Copy Cost (64 B/worker SoA)
  W=  1000 (  64000 B =   62.5 KiB): p50=   0.53 us | p99=   0.54 us | bw= 120.5 GB/s
  W= 20000 (1280000 B = 1250.0 KiB): p50=  17.65 us | p99=  29.84 us | bw=  72.5 GB/s

[2] Batch Placement — Production Sampled Mode (k=32 + sticky fast-path, Fuel ON, full copy + host verify)
       W    B |        Native pack |        Wasmtime pack |      Wasmtime spread | WT/Native
    1000    1 |    1.90 us ( 525.5k/s) |    2.65 us ( 376.8k/s) |    2.69 us ( 371.1k/s) |     1.39x
    1000   64 |   42.23 us (1515.4k/s) |   23.60 us (2711.7k/s) |   23.73 us (2696.9k/s) |     0.56x
    1000  512 |  345.42 us (1482.2k/s) |  190.54 us (2687.1k/s) |  191.67 us (2671.3k/s) |     0.55x
   20000    1 |    6.84 us ( 146.2k/s) |   25.51 us (  39.2k/s) |   25.74 us (  38.8k/s) |     3.73x
   20000   64 |   59.81 us (1070.0k/s) |   54.77 us (1168.6k/s) |   54.60 us (1172.1k/s) |     0.92x
   20000  512 |  435.09 us (1176.8k/s) |  261.47 us (1958.2k/s) |  264.75 us (1933.9k/s) |     0.60x

[2b] OnDemand Reclaimable-Scrubbing Overhead (W=20000, B=64, k=32, 6667 reclaimable scrubbed/call)
       W    B |        Native pack |        Wasmtime pack |      Wasmtime spread | WT/Native
   20000   64 |   57.79 us (1107.5k/s) |   58.84 us (1087.7k/s) |   58.80 us (1088.4k/s) |     1.02x

[3] Batch Placement — Exact Full Scan (k=0, Fuel ON, full copy + host verify)
       W    B |        Native pack |        Wasmtime pack |      Wasmtime spread | WT/Native
    1000    1 |   21.52 us (  46.5k/s) |    8.85 us ( 113.1k/s) |    8.82 us ( 113.3k/s) |     0.41x
    1000   64 | 1149.52 us (  55.7k/s) |  349.33 us ( 183.2k/s) |  349.58 us ( 183.1k/s) |     0.30x
    1000  512 | 9457.00 us (  54.1k/s) | 2826.22 us ( 181.2k/s) | 2807.87 us ( 182.3k/s) |     0.30x
   20000    1 |  371.58 us (   2.7k/s) |  155.14 us (   6.4k/s) |  155.05 us (   6.4k/s) |     0.42x
   20000   64 | 23061.81 us (   2.8k/s) | 28351.53 us (   2.3k/s) | 28858.65 us (   2.2k/s) |     1.23x

[4] Cold Compilation & Live Atomic Plugin Swap (`pack` <-> `spread`)
  Cold Module::new (spread.wasm, 1554 B): p50=2154.48 us | p99=3397.64 us
  Built-in Wasm binary sizes: pack.wasm=1554 B, spread.wasm=1554 B
  Pre-compiled live swap (instantiate + pre-grow 20k + pre-touch + atomic flip): p50= 401.83 us | p99= 466.13 us
  Swap + immediate first batch (W=20k, B=64, k=32): p50= 475.26 us | p99= 563.32 us

[5] Adversarial Infinite-Loop Containment (`OutOfFuel` Trap + Fallback)
  fuel=   100000: trap + reset + fallback p50=  70.01 us | p99= 105.67 us
  fuel=  1000000: trap + reset + fallback p50= 139.93 us | p99= 225.63 us
```

---

## Decisions Settled

1. **Interim Wasmtime Selection from PR #47 is Settled (Adopt `wasmtime 51.0.0`, pruned features, Fuel ON, multi-memory OFF, 4 MiB / 1024-table-element `StoreLimits`):**
   - Confirmed on Linux `6.18.58.1` with committed hardened production code (`benches/plugin_host.rs`) across 3 consecutive trials with tight spread:
     - **Copy-per-call isolation:** Refreshing the entire 20,000-worker 64 B/worker SoA table (`1.28 MiB`) takes **17.65–17.91 µs** (`71.5–72.5 GB/s`), confirming that pure-function copy isolation per batch (including zeroing the 4 KiB scratch prefix and up to 64 KiB tail bytes) is inexpensive and requires no unsafe shared-memory tricks.
     - **Single-core throughput clears M5 1M/s target:** With fail-closed fuel metering ON, full per-call copy + cross-call linear-memory zeroing, decision traces, and authoritative 6-stage host post-validation, a single shard core achieves **1.16M–1.17M pl/s** (`W=20,000, B=64`) and **1.87M–1.96M pl/s** (`W=20,000, B=512`, `spread`/`pack`) in production sampled mode (`k=32`), and **2.63M–2.71M pl/s** at `W=1,000`.
     - **`OnDemand` reclaimable scrubbing stays above 1M/s:** Scrubbing 6,667 reclaimable workers (33% of a 20,000-worker fleet) from Wasm linear memory on every `OnDemand` batch adds only ~4–6 µs (`58.80–61.22 µs`, **1.05M–1.09M pl/s**, `1.02x–1.03x` Native).
     - **Exact full-scan plugins remain viable:** Even an unoptimized `O(B * W)` full-scan plugin (`k=0`) executes `W=1,000, B=64` in **0.35–0.36 ms** and `W=20,000, B=64` in **28.2–29.1 ms** (`1.21x–1.23x` Native), safely within the 200 ms end-to-end create budget.
     - **Zero-downtime live swap & hostile containment:** Off-hot-path compilation (`2.05–2.24 ms`) + pre-grown/pre-touched 20k-worker instantiation (`379.6–401.8 µs`) enables sub-half-millisecond atomic policy swaps (`pack` <-> `spread`) with no first-batch minor page-fault spike. Adversarial infinite loops trap deterministically via `Trap::OutOfFuel` and fall back to the built-in native placer in **67.3–70.0 µs** (`100k` fuel) or **133.4–139.9 µs** (`1M` fuel).
2. **Pure-Rust MVP Wasm Emitter for Built-In Plugins:**
   - Emitting `pack.wasm` (`1,554 B`) and `spread.wasm` (`1,554 B`) directly from pure safe Rust (`src/plugin/wasm_gen.rs`) avoids pulling `wat` into `[workspace.dependencies]` while producing bit-for-bit identical placements to Native Rust across both `Pack` and `Spread`.

## Not Measured on This Host

- Native `arm64` Linux Cranelift JIT execution and cache-line behavior (this host is `x86_64` WSL2).
- Bare-metal Linux minor page-fault latency (WSL2 virtualizes memory management; pre-growing and pre-touching linear memory off the hot path mitigates page-fault jitter regardless).
- Multi-shard scaling on server CPUs with smaller per-socket L3 caches (this CPU has a 96 MiB shared L3 cache; on smaller L3 caches with >32 concurrent shards at `W=20,000`, full `1.28 MiB` copies may become DRAM-bandwidth-bound).

---

# Lease renewal round trip under a create burst (issue #393)

```sh
cargo bench -p rvisor-infra-scheduler --bench lease_renew
```

Source: [`benches/lease_renew.rs`](benches/lease_renew.rs). An in-process scheduler with a durable embedded log (`SyncMode::Always`, one fsync per append) and one scripted v2 worker that sends a `LeaseRenewRequest` every 10 ms and measures each round trip to its `LeaseRenewResponse`. Arms: idle for 500 ms; a burst of 500 creates whose spawns the worker admits and readies at once; the same burst with an exit report for every job right after ready. A burst arm ends when every renewal sent during it has been answered. Three trials per invocation.

The two invocations ran back to back, one per commit, since the alternatives cannot share a binary:

- `eee98554`: the scheduler answers renewals on the session's read thread, in order with every other frame (spawn replies, ready events and exit reports each cause a log append on that thread).
- `0fc01860`: the read thread answers renewals itself and hands every other frame, in order, to one thread per session through a bounded channel.

Toolchain `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile. Machine: x86-64, AMD Ryzen 9 9950X3D 16C/32T, 78 GiB, Ubuntu 24.04 under WSL2, Linux 6.18, shared with other builds; the one-minute load average was 186 at the start of the first invocation and 122 at the start of the second.

```text
=== tree at eee98554
lease_renew: renewal every 10ms, burst 500 creates, 3 trials
trial 1 idle                             n=49    p50=   134.6 us p99=  3140.2 us max=  3140.2 us window=  500.1 ms
trial 1 create burst, admit+ready        n=799   p50=   134.1 us p99=220065.8 us max=295496.3 us window= 8492.4 ms
trial 1 create burst, admit+ready+exit   n=1175  p50=3703762.7 us p99=5832493.1 us max=5955471.3 us window=12219.2 ms
trial 2 idle                             n=49    p50=   129.7 us p99=  4050.6 us max=  4050.6 us window=  500.2 ms
trial 2 create burst, admit+ready        n=637   p50=   125.1 us p99=108636.6 us max=169355.4 us window= 6677.3 ms
thread 'main' (2556284) panicked at crates/rvisor-infra-scheduler/benches/lease_renew.rs:242:13:
burst did not finish: 233 of 500 spawned, appends took 18.670843092s
=== tree at 0fc01860
lease_renew: renewal every 10ms, burst 500 creates, 3 trials
trial 1 idle                             n=49    p50=   107.6 us p99=  3080.8 us max=  3080.8 us window=  500.1 ms
trial 1 create burst, admit+ready        n=596   p50=   120.2 us p99=  3380.2 us max= 27216.0 us window= 6147.4 ms
trial 1 create burst, admit+ready+exit   n=683   p50=   113.8 us p99=   623.4 us max=  4057.0 us window= 7122.8 ms
trial 2 idle                             n=45    p50=   117.8 us p99=  9870.9 us max=  9870.9 us window=  500.1 ms
trial 2 create burst, admit+ready        n=548   p50=   119.2 us p99= 29474.2 us max= 80282.3 us window= 5704.5 ms
trial 2 create burst, admit+ready+exit   n=543   p50=   267.4 us p99= 58032.7 us max= 83992.1 us window= 9523.8 ms
trial 3 idle                             n=47    p50=   114.3 us p99= 18246.1 us max= 18246.1 us window=  502.4 ms
trial 3 create burst, admit+ready        n=482   p50=   126.9 us p99= 21936.1 us max= 35638.2 us window= 6951.0 ms
trial 3 create burst, admit+ready+exit   n=784   p50=   121.1 us p99= 12042.2 us max= 27675.7 us window=10594.8 ms
```

At `eee98554` the second exit-arm trial stopped: the scripted worker's connection ended after 233 of 500 spawns, and the run did not record why. An earlier back-to-back pair of the same two designs on uncommitted trees, on the same machine at load 70–120, showed the same shape (exit arm p50 0.79–2.18 s and max 1.38–3.42 s inline, against p50 121–150 µs and max 16–84 ms on a session thread).

**Decided:** renewals are answered on the read thread and every other frame goes to a session thread (`0fc01860`). With exits in the burst, a renewal waited a median of 3.7 s behind the exit appends when handled in line, and 114–267 µs with the split; the gap is far wider than the spread. Without exits, the medians are equal (120–134 µs) and the tails overlap (p99 3–220 ms inline, 3–29 ms split), which decides nothing about that arm on its own. The default lease is 30 s with a 5 s margin and the worker renews halfway through its 25 s window, so a renewal several seconds late still fits by default, but not on a short lease or behind a few thousand exits.

**Not measured:** a real worker (this bench scripts one), more than one worker session, a remote log (`--log`), bare-metal Linux, arm64. The bench does not isolate `WorkerOutbound::enqueue_urgent` (the reply goes ahead of queued spawn batches): it is kept because it costs one branch, not because a number showed it.

---

## Batch backlog: placement throughput with 100,000 waiting `JobTier::Batch` jobs

```sh
cargo bench -p rvisor-infra-scheduler --bench batch_backlog
```

Source: [`benches/batch_backlog.rs`](benches/batch_backlog.rs). It runs a real `SchedulerServer` (embedded in-memory log, its log poller and placement loop, the built-in `spread` Wasm plugin) with 64 loopback mock workers of 1,000,000 CPU millis and 1,000,000 MiB each. Every arm starts a fresh scheduler, pre-fills the fleet to 60% with one on-demand job per worker, then times 20,000 on-demand creates (1 milli, 1 MiB each) from the first append to the last `SpawnItem` received by the workers. The arms differ only in what is in the scheduler and log before the timed creates:

- **no backlog**: nothing else.
- **100k batch waiting**: 100,000 batch creates with a start deadline an hour away, ingested and deferred (the 60% fill leaves no room above the 50% batch headroom, which the arm asserts: no batch job starts, and the backlog is still 100,000 at the end).
- **100k placed**: 100,000 on-demand creates placed (the same number of live jobs in the log and the scheduler's job table, with no batch job). This is the control.
- **batch fill**: no pre-fill; 100,000 batch creates on the idle fleet, timed until all are spawned by the fill pass.

- **Commit:** `9619f09` (branch `control-batch-tier`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised)
- **Machine:** x86-64, AMD Ryzen 9 9950X3D 16C/32T, 78 GiB, Ubuntu 24.04 under WSL2, Linux 6.18, shared with other agents: load average 51–108 during the two invocations
- **Runs:** two back-to-back invocations of the command, 3 trials each

| arm (placements/s) | invocation 1 | invocation 2 | all 6 trials |
|---|---:|---:|---:|
| on-demand, no backlog | 48,065–236,195 | 87,892–251,844 | 48,065–251,844 |
| on-demand, 100k batch waiting | 55,837–79,630 | 73,173–85,334 | 55,837–85,334 |
| on-demand, 100k placed (control) | 39,795–96,618 | 82,343–107,259 | 39,795–107,259 |
| batch fill, idle fleet | 72,273–126,134 | 108,387–161,516 | 72,273–161,516 |

Raw output:

```text
=== rvisor-infra-scheduler batch backlog benchmark (W=64, N=20000, backlog=100000) ===
trial 1: no backlog     48065/s | 100k batch waiting     55837/s | 100k placed     39795/s | batch fill     72273/s
trial 2: no backlog    236195/s | 100k batch waiting     79630/s | 100k placed     96618/s | batch fill    126134/s
trial 3: no backlog    125171/s | 100k batch waiting     62972/s | 100k placed     80987/s | batch fill     72906/s
on-demand, no backlog            placements/s min      48065 max     236195
on-demand, 100k batch waiting    placements/s min      55837 max      79630
on-demand, 100k placed           placements/s min      39795 max      96618
batch fill, idle fleet           placements/s min      72273 max     126134

=== rvisor-infra-scheduler batch backlog benchmark (W=64, N=20000, backlog=100000) ===
trial 1: no backlog    150264/s | 100k batch waiting     74658/s | 100k placed     98064/s | batch fill    161516/s
trial 2: no backlog     87892/s | 100k batch waiting     73173/s | 100k placed     82343/s | batch fill    114218/s
trial 3: no backlog    251844/s | 100k batch waiting     85334/s | 100k placed    107259/s | batch fill    108387/s
on-demand, no backlog            placements/s min      87892 max     251844
on-demand, 100k batch waiting    placements/s min      73173 max      85334
on-demand, 100k placed           placements/s min      82343 max    107259
batch fill, idle fleet           placements/s min     108387 max     161516
```

What it shows, and what it does not:

- A waiting batch job is not in the placement queue. It sits in a deadline-ordered `BatchBacklog`, and a pass touches it only to promote what is due (`O(1)` when nothing is) or, when no other job is left waiting, to offer one window of at most 1,024 entries within the fleet's room (`O(W + window)`). The pass never scans the backlog. In every trial, the 100k-waiting arm sits inside the spread of the 100k-placed control, so with this spread no cost of waiting batch jobs beyond that of the same number of live jobs can be seen.
- Both 100k arms ran slower than no backlog in 5 of 6 trials, but the no-backlog spread (48k–252k) overlaps both, so nothing is decided about that gap either. One likely contributor, found by reading the code and not measured: the embedded log's `collect_pending_creates` (`rvisor-infra-log/src/server.rs`) iterates every job in the log under the log's lock on each poll, whatever its state. That cost grows with live jobs of any tier, not only with batch jobs.
- The fill pass drained 100,000 batch jobs onto an idle fleet at 72k–162k placements/s.
- Decided: nothing beyond "the backlog is not scanned per pass", which comes from the structure of the code and not from these numbers. Settle the gaps on a quiet machine.


### Run at `09a1fb2`, after the review of #428

The fill rule changed in `d00b0fb`. A waiting batch job is now offered after the ordinary pass, in a pass that dispatched nothing else, within this scheduler's share of the room. A fill that places nothing pauses fills for 100 ms. The bench gained trickle arms. Each sends one on-demand create at a time (2,000 of them, each waited for) to a fleet pre-filled to 20%, in three setups:

- no backlog;
- 100,000 batch jobs that fit the room but no worker (a shape class no worker has). This is the worst case for the fill pass: every fill offers a full 1,024-entry window to the plugin and places nothing;
- the control: 100,000 placed on-demand jobs.

- **Commit:** `09a1fb2`. Toolchain, profile and machine are as above. Load average was 24–31.
- **Runs:** two back-to-back invocations, 3 trials each.

| arm | invocation 1 | invocation 2 |
|---|---:|---:|
| on-demand, no backlog (placements/s) | 173,665–303,016 | 201,415–287,864 |
| on-demand, 100k batch waiting (placements/s) | 91,198–143,789 | 49,327–96,361 |
| on-demand, 100k placed, control (placements/s) | 91,536–128,301 | 82,588–139,464 |
| batch fill, idle fleet (placements/s) | 113,989–173,091 | 154,707–173,132 |
| trickle p50, no backlog | 90–215 µs | 90–215 µs |
| trickle p50, 100k unplaceable batch waiting | 793–972 µs | 798–883 µs |
| trickle p50, 100k placed, control | 538–802 µs | 489–623 µs |
| trickle p99, 100k unplaceable batch waiting | 3,665–7,658 µs | 1,943–4,313 µs |
| trickle p99, 100k placed, control | 897–4,107 µs | 741–1,667 µs |

Raw output:

```text
=== rvisor-infra-scheduler batch backlog benchmark (W=64, N=20000, backlog=100000) ===
trial 1: no backlog    303016/s | 100k batch waiting     91198/s | 100k placed    128301/s | batch fill    160061/s
trial 1: trickle, no backlog                      create-to-spawn p50    215 us p99    325 us max   6260 us
trial 1: trickle, 100k unplaceable batch waiting  create-to-spawn p50    793 us p99   6789 us max  13820 us
trial 1: trickle, 100k placed                     create-to-spawn p50    635 us p99   3250 us max  33278 us
trial 2: no backlog    290903/s | 100k batch waiting    111572/s | 100k placed     91536/s | batch fill    173091/s
trial 2: trickle, no backlog                      create-to-spawn p50     90 us p99   1074 us max  12204 us
trial 2: trickle, 100k unplaceable batch waiting  create-to-spawn p50    972 us p99   7658 us max  10105 us
trial 2: trickle, 100k placed                     create-to-spawn p50    802 us p99   4107 us max   9480 us
trial 3: no backlog    173665/s | 100k batch waiting    143789/s | 100k placed    120155/s | batch fill    113989/s
trial 3: trickle, no backlog                      create-to-spawn p50     92 us p99   1924 us max  18004 us
trial 3: trickle, 100k unplaceable batch waiting  create-to-spawn p50    901 us p99   3665 us max   7420 us
trial 3: trickle, 100k placed                     create-to-spawn p50    538 us p99    897 us max   1601 us
on-demand, no backlog            placements/s min     173665 max     303016
on-demand, 100k batch waiting    placements/s min      91198 max     143789
on-demand, 100k placed           placements/s min      91536 max     128301
batch fill, idle fleet           placements/s min     113989 max     173091

=== rvisor-infra-scheduler batch backlog benchmark (W=64, N=20000, backlog=100000) ===
trial 1: no backlog    201415/s | 100k batch waiting     49327/s | 100k placed     89714/s | batch fill    173132/s
trial 1: trickle, no backlog                      create-to-spawn p50    168 us p99    259 us max    352 us
trial 1: trickle, 100k unplaceable batch waiting  create-to-spawn p50    798 us p99   1943 us max   3731 us
trial 1: trickle, 100k placed                     create-to-spawn p50    623 us p99   1603 us max   2685 us
trial 2: no backlog    287864/s | 100k batch waiting     96361/s | 100k placed    139464/s | batch fill    154707/s
trial 2: trickle, no backlog                      create-to-spawn p50    215 us p99    408 us max   5102 us
trial 2: trickle, 100k unplaceable batch waiting  create-to-spawn p50    883 us p99   3200 us max   4376 us
trial 2: trickle, 100k placed                     create-to-spawn p50    620 us p99   1667 us max   3298 us
trial 3: no backlog    209012/s | 100k batch waiting     79564/s | 100k placed     82588/s | batch fill    171588/s
trial 3: trickle, no backlog                      create-to-spawn p50     90 us p99    509 us max  11723 us
trial 3: trickle, 100k unplaceable batch waiting  create-to-spawn p50    843 us p99   4313 us max   9930 us
trial 3: trickle, 100k placed                     create-to-spawn p50    489 us p99    741 us max   1504 us
on-demand, no backlog            placements/s min     201415 max     287864
on-demand, 100k batch waiting    placements/s min      49327 max      96361
on-demand, 100k placed           placements/s min      82588 max     139464
batch fill, idle fleet           placements/s min     154707 max     173132
```

What it shows:

- **Throughput.** 100k waiting batch jobs and 100k placed jobs overlap, in both invocations. Nothing is decided.
- **Trickle latency.**
  - With 100k unplaceable batch jobs waiting, p50 is higher than the control in all 6 trials, by 0.1–0.4 ms: 793–972 µs against 489–802 µs. The ranges touch only at 793–802 µs. The p99 is higher too.
  - Both arms are far above the no-backlog p50 of 90–215 µs. The common part (100k live jobs, of any tier) is the larger cost.
  - The cause of the batch-specific part was not identified. `perf` does not run on this WSL2 kernel, so there is no profile. Before the 100 ms pause a full window went through the plugin on every pass; that was not measured.
- **Decided: nothing.** The fill path's per-pass work is now bounded to one window per 100 ms when it places nothing. The remaining cost of an unplaceable backlog is recorded here, open.

---

## Netfilter-style `HookChain` scaling & CAS swap (issue #687 Section 5)

```sh
cargo bench -p rvisor-infra-scheduler --bench hook_chain
```

Source: [`benches/hook_chain.rs`](benches/hook_chain.rs). Measures:
1. Native Rust [`HookChain`] evaluation latency (`ns/op`, p50/p99, batched 2,000 ops/sample) across `N in {0, 1, 2, 4, 8, 16, 32}` hooks (full fallthrough vs early match at index 0) plus marginal cost per hook.
2. Wasmtime [`WasmHook`] evaluation latency with fuel metering ON (`DEFAULT_WASM_HOOK_FUEL = 100_000`, batched 500 ops/sample) across `N in {0, 1, 2, 4, 8}` hooks.
3. Declarative whole-chain CAS swap (`HookChainHandle::swap_chain` with 4 hooks + SHA-256 chain digest) and concurrent reader throughput across `{1, 2, 4, 8}` reader threads under live swaps every 2 ms.

- **Commit:** `24533842e942c94048e35e4765a977c1d921a418` (`24533842`, branch `control-scheduler-bursting-hooks-687`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, LLVM `23.1.5`
- **Build profile:** `bench` (`--release` / optimized)
- **Machine:** `x86_64`, AMD Ryzen 9 9950X3D (16 cores / 32 threads; 768 KiB L1d, 512 KiB L1i, 16 MiB L2, 96 MiB L3), 78 GiB RAM
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`, WSL2 VM; 1-minute load average 14.83 at start)
- **Runs:** 3 back-to-back invocations

### Summary & Spread Across 3 Trials

| Arm | 3-Trial p50 Spread | Marginal / Hook (3-Trial Spread) |
|---|---:|---:|
| Native `HookChain` fallthrough (`N=0`) | **16.5–16.8 ns** | — |
| Native `HookChain` fallthrough (`N=4`) | **20.0–20.3 ns** | **0.88–0.92 ns/hk** |
| Native `HookChain` fallthrough (`N=32`) | **41.5–42.6 ns** | **0.78–0.80 ns/hk** |
| Native `HookChain` early match (`N=1..32`) | **18.2–18.8 ns** | O(1) short-circuit |
| Wasmtime `WasmHook` fallthrough (`N=1`, Fuel ON) | **35.5–36.2 ns** | **18.53–19.51 ns/hk** |
| Wasmtime `WasmHook` fallthrough (`N=4`, Fuel ON) | **95.1–98.1 ns** | **19.53–20.29 ns/hk** |
| Wasmtime `WasmHook` fallthrough (`N=8`, Fuel ON) | **207.9–261.2 ns** | **23.90–30.53 ns/hk** |
| Wasmtime `WasmHook` early match (`N=1..8`, Fuel ON) | **55.4–58.4 ns** | O(1) short-circuit |
| CAS whole-chain swap (4 hooks + SHA-256 digest) | **319.9–322.9 ns** (**3.10M–3.13M swaps/s**) | — |
| Concurrent readers (`4` native hooks + live swaps every 2 ms): 1T / 2T / 4T / 8T | **50.74–51.63M** / **19.85–22.97M** / **14.97–20.42M** / **9.18–10.11M evals/s** | — |

### Raw Output (Verbatim)

```text
--- Trial 1 ---
=== rvisor-infra-scheduler Netfilter HookChain release benchmark (#687 Sec 5) ===

[1] Native HookChain Evaluation Scaling (ns/op, batched 2000 ops/sample)
     N |  Fallthrough p50 | p99 |   EarlyMatch p50 | p99 |  Marginal/hook
     0 |     16.8 ns |     22.2 ns |     16.7 ns |     22.1 ns |      0.00 ns/hk
     1 |     17.9 ns |     22.9 ns |     18.3 ns |     23.8 ns |      1.06 ns/hk
     2 |     18.7 ns |     23.6 ns |     18.4 ns |     23.6 ns |      0.95 ns/hk
     4 |     20.3 ns |     34.3 ns |     18.5 ns |     23.1 ns |      0.88 ns/hk
     8 |     23.3 ns |     32.2 ns |     18.5 ns |     23.9 ns |      0.82 ns/hk
    16 |     29.6 ns |     45.9 ns |     18.7 ns |     22.0 ns |      0.80 ns/hk
    32 |     42.6 ns |     63.2 ns |     18.7 ns |     21.9 ns |      0.80 ns/hk

[2] Wasmtime WasmHook Chain Evaluation Scaling (Fuel ON, ns/op, batched 500 ops/sample)
     N |  Fallthrough p50 | p99 |   EarlyMatch p50 | p99 |  Marginal/hook
     0 |     17.0 ns |     17.0 ns |     16.9 ns |     17.0 ns |      0.00 ns/hk
     1 |     35.5 ns |     35.6 ns |     55.4 ns |     56.2 ns |     18.53 ns/hk
     2 |     54.1 ns |     75.7 ns |     56.2 ns |     70.8 ns |     18.57 ns/hk
     4 |     98.1 ns |    149.6 ns |     56.1 ns |     56.2 ns |     20.29 ns/hk
     8 |    214.0 ns |    257.8 ns |     58.4 ns |     58.7 ns |     24.63 ns/hk

[3] Declarative Whole-Chain CAS Swap & Concurrent Reader Scaling
  CAS whole-chain swap (4 hooks + SHA-256 hash): p50=  322.9 ns | p99=  462.2 ns |   3096934 swaps/s
  Concurrent readers=1 (4 native hooks + live swaps= 96):  51.08 M evals/s (10226432 ops in 200.2 ms)
  Concurrent readers=2 (4 native hooks + live swaps= 96):  19.85 M evals/s (3975936 ops in 200.3 ms)
  Concurrent readers=4 (4 native hooks + live swaps= 96):  14.97 M evals/s (3000576 ops in 200.4 ms)
  Concurrent readers=8 (4 native hooks + live swaps= 94):   9.18 M evals/s (1846016 ops in 201.0 ms)
--- Trial 2 ---
=== rvisor-infra-scheduler Netfilter HookChain release benchmark (#687 Sec 5) ===

[1] Native HookChain Evaluation Scaling (ns/op, batched 2000 ops/sample)
     N |  Fallthrough p50 | p99 |   EarlyMatch p50 | p99 |  Marginal/hook
     0 |     16.5 ns |     36.9 ns |     16.4 ns |     24.8 ns |      0.00 ns/hk
     1 |     17.7 ns |     26.1 ns |     18.2 ns |     24.2 ns |      1.23 ns/hk
     2 |     18.5 ns |     29.8 ns |     18.2 ns |     27.1 ns |      1.04 ns/hk
     4 |     20.0 ns |     26.9 ns |     18.3 ns |     23.5 ns |      0.90 ns/hk
     8 |     23.2 ns |     60.5 ns |     18.4 ns |     26.7 ns |      0.84 ns/hk
    16 |     29.1 ns |     48.8 ns |     18.5 ns |     26.9 ns |      0.79 ns/hk
    32 |     41.5 ns |     58.9 ns |     18.5 ns |     36.4 ns |      0.78 ns/hk

[2] Wasmtime WasmHook Chain Evaluation Scaling (Fuel ON, ns/op, batched 500 ops/sample)
     N |  Fallthrough p50 | p99 |   EarlyMatch p50 | p99 |  Marginal/hook
     0 |     16.7 ns |     34.6 ns |     16.7 ns |     16.8 ns |      0.00 ns/hk
     1 |     36.2 ns |     62.7 ns |     55.4 ns |     77.3 ns |     19.51 ns/hk
     2 |     56.1 ns |     76.6 ns |     56.0 ns |     91.6 ns |     19.72 ns/hk
     4 |     95.5 ns |    125.6 ns |     56.0 ns |     78.8 ns |     19.71 ns/hk
     8 |    207.9 ns |    244.3 ns |     56.4 ns |     78.9 ns |     23.90 ns/hk

[3] Declarative Whole-Chain CAS Swap & Concurrent Reader Scaling
  CAS whole-chain swap (4 hooks + SHA-256 hash): p50=  319.9 ns | p99=  522.6 ns |   3125977 swaps/s
  Concurrent readers=1 (4 native hooks + live swaps= 96):  51.63 M evals/s (10335488 ops in 200.2 ms)
  Concurrent readers=2 (4 native hooks + live swaps= 96):  22.97 M evals/s (4600576 ops in 200.3 ms)
  Concurrent readers=4 (4 native hooks + live swaps= 96):  17.26 M evals/s (3458560 ops in 200.4 ms)
  Concurrent readers=8 (4 native hooks + live swaps= 94):   9.75 M evals/s (1959424 ops in 201.0 ms)
--- Trial 3 ---
=== rvisor-infra-scheduler Netfilter HookChain release benchmark (#687 Sec 5) ===

[1] Native HookChain Evaluation Scaling (ns/op, batched 2000 ops/sample)
     N |  Fallthrough p50 | p99 |   EarlyMatch p50 | p99 |  Marginal/hook
     0 |     16.5 ns |     25.8 ns |     16.5 ns |     27.4 ns |      0.00 ns/hk
     1 |     17.8 ns |     27.5 ns |     18.2 ns |     26.8 ns |      1.33 ns/hk
     2 |     18.7 ns |     25.1 ns |     18.3 ns |     23.3 ns |      1.13 ns/hk
     4 |     20.1 ns |     30.6 ns |     18.3 ns |     29.5 ns |      0.92 ns/hk
     8 |     23.2 ns |     38.0 ns |     18.4 ns |     27.0 ns |      0.85 ns/hk
    16 |     29.3 ns |     57.4 ns |     18.6 ns |     25.5 ns |      0.80 ns/hk
    32 |     41.7 ns |     56.6 ns |     18.8 ns |     38.0 ns |      0.79 ns/hk

[2] Wasmtime WasmHook Chain Evaluation Scaling (Fuel ON, ns/op, batched 500 ops/sample)
     N |  Fallthrough p50 | p99 |   EarlyMatch p50 | p99 |  Marginal/hook
     0 |     17.0 ns |     17.0 ns |     16.9 ns |     17.0 ns |      0.00 ns/hk
     1 |     35.6 ns |     54.8 ns |     55.9 ns |     80.2 ns |     18.63 ns/hk
     2 |     54.1 ns |     80.7 ns |     56.3 ns |     94.4 ns |     18.55 ns/hk
     4 |     95.1 ns |    131.6 ns |     56.1 ns |     75.9 ns |     19.53 ns/hk
     8 |    261.2 ns |    318.2 ns |     56.0 ns |     76.0 ns |     30.53 ns/hk

[3] Declarative Whole-Chain CAS Swap & Concurrent Reader Scaling
  CAS whole-chain swap (4 hooks + SHA-256 hash): p50=  322.5 ns | p99=  658.8 ns |   3100679 swaps/s
  Concurrent readers=1 (4 native hooks + live swaps= 96):  50.74 M evals/s (10160640 ops in 200.2 ms)
  Concurrent readers=2 (4 native hooks + live swaps= 96):  20.35 M evals/s (4075776 ops in 200.3 ms)
  Concurrent readers=4 (4 native hooks + live swaps= 96):  20.42 M evals/s (4094464 ops in 200.5 ms)
  Concurrent readers=8 (4 native hooks + live swaps= 95):  10.11 M evals/s (2030592 ops in 200.8 ms)
```

### Decision

- **Keep `std::sync::RwLock<ActiveChain>` + `Arc<HookChain>` snapshot reads with zero new dependencies and `#![forbid(unsafe_code)]`:**
  - Single-thread evaluation overhead is **16.5–16.8 ns** at `N=0` and **0.78–0.92 ns/hook** marginal for native hooks (**18.5–20.3 ns/hook** for fuel-metered `WasmHook` up to `N=4`).
  - Whole-chain declarative CAS swap including SHA-256 chain hashing takes **320–323 ns** (>3.1M swaps/s).
  - Under 8 concurrent reader threads with live swaps every 2 ms, per-call `snapshot()` still sustains **9.18–10.11M evals/s** (and in batched scheduler passes, a single `snapshot()` is amortized across the entire batch, avoiding the shared `RwLock`/`Arc` cache-line contention measured here). No external lock-free pointer-swap crate (`arc-swap` / epoch reclamation) is warranted unless future per-item multi-core contention on a single `HookChainHandle` exceeds ~10M evals/s.
- **Not measured on this host:** `arm64` Linux, bare-metal Linux (this host is `x86_64` WSL2), and multi-core scaling with a single `WasmHook` instance under lock contention (each `WasmHook` serializes its `wasmtime::Store` behind a `Mutex`; multi-threaded Wasm hook evaluation would clone/pool per-thread stores if needed).

## Exit reports on one worker session (`benches/exit_drain.rs`, issue #2198)

What it measures: an in-process scheduler with a durable embedded log (`SyncMode::Always`, in the system temporary directory) and one synthetic worker session. The peer observes 2,000 spawn items and sends an admit and a ready event for each; the bench then sleeps one second and writes a pre-encoded burst of 2,000 `ExitReport` frames with one `write_all`. It polls until the peer has counted 2,000 `ExitAck` frames, and reports that time and the WAL syncs the log counted meanwhile. Second arm: a synthetic `TerminateResponse` frame, which no caller waits for, before every exit report. It has no scheduler-side readiness barrier, counts acks without checking their identities, and sends each exit once.

Two modes of the same binary, chosen per scheduler with `SchedulerServer::set_serial_exits`:

- **pipelined**: the session thread hands each submitted exit to the session's finisher thread and reads on.
- **serial**: Serial waits for each submitted exit's finish and eligible ack enqueue attempt before consuming the next session frame. It still uses the split coordinator, finisher and joined outbound queue.

One invocation runs six trials; each trial runs both arms in both modes, and the mode that goes first alternates by trial.

### Command

```sh
cargo bench -p rvisor-infra-scheduler --bench exit_drain
```

### Run at `24e424e3` (round 6)

- **Commit:** `24e424e3` (tree identical to the round-6 implementation commit before this documentation commit). Both modes are that one binary.
- **Sittings:** two invocations back to back, each exit 0. No other build or test of the control swath ran during either sitting.
- **Toolchain and profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, the `bench` profile (`[optimized]`).
- **Machine:** x86-64 Linux `6.18.58.1-microsoft-standard-WSL2` (Ubuntu 24.04 under WSL2), AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, `/tmp` on `ext4`; a shared host. Load average at the start of each sitting and at the end is in the output.

### Raw output

```text
=== sitting 1, load average: 14.52, 11.82, 13.13
exit_drain: 2000 exit reports in one burst, 6 trials
trial 0 serial    exit reports back to back      acknowledged in   2635.7 ms wal_syncs=2000
trial 0 pipelined exit reports back to back      acknowledged in     28.2 ms wal_syncs=6
trial 0 serial    a terminate reply before each  acknowledged in   2337.3 ms wal_syncs=2000
trial 0 pipelined a terminate reply before each  acknowledged in     40.0 ms wal_syncs=16
trial 1 pipelined exit reports back to back      acknowledged in     18.7 ms wal_syncs=5
trial 1 serial    exit reports back to back      acknowledged in   2834.6 ms wal_syncs=2000
trial 1 pipelined a terminate reply before each  acknowledged in     50.0 ms wal_syncs=12
trial 1 serial    a terminate reply before each  acknowledged in   2330.2 ms wal_syncs=2000
trial 2 serial    exit reports back to back      acknowledged in   2875.1 ms wal_syncs=2000
trial 2 pipelined exit reports back to back      acknowledged in     28.7 ms wal_syncs=5
trial 2 serial    a terminate reply before each  acknowledged in   2274.0 ms wal_syncs=2000
trial 2 pipelined a terminate reply before each  acknowledged in     42.1 ms wal_syncs=10
trial 3 pipelined exit reports back to back      acknowledged in     32.2 ms wal_syncs=5
trial 3 serial    exit reports back to back      acknowledged in   4905.4 ms wal_syncs=2000
trial 3 pipelined a terminate reply before each  acknowledged in     47.4 ms wal_syncs=10
trial 3 serial    a terminate reply before each  acknowledged in   2935.5 ms wal_syncs=2000
trial 4 serial    exit reports back to back      acknowledged in   2240.4 ms wal_syncs=2000
rvisor-infra-log: shard 0 slow wal batch: 425 ms (records=1015 ops=1015 waiting=8)
rvisor-infra-scheduler: slow log write append_exits: 426 ms
trial 4 pipelined exit reports back to back      acknowledged in    545.6 ms wal_syncs=4
trial 4 serial    a terminate reply before each  acknowledged in   2594.7 ms wal_syncs=2000
trial 4 pipelined a terminate reply before each  acknowledged in     44.8 ms wal_syncs=17
trial 5 pipelined exit reports back to back      acknowledged in     33.2 ms wal_syncs=6
rvisor-infra-log: shard 0 slow wal batch: 162 ms (records=1 ops=1 waiting=1)
rvisor-infra-scheduler: slow log write append_placements: 704 ms
rvisor-infra-log: shard 0 slow wal batch: 253 ms (records=1 ops=1 waiting=1 suppressed=3)
trial 5 serial    exit reports back to back      acknowledged in   2766.0 ms wal_syncs=2000
trial 5 pipelined a terminate reply before each  acknowledged in     41.9 ms wal_syncs=15
trial 5 serial    a terminate reply before each  acknowledged in   2223.6 ms wal_syncs=2000
=== sitting 2, load average: 7.19, 9.90, 12.25
exit_drain: 2000 exit reports in one burst, 6 trials
trial 0 serial    exit reports back to back      acknowledged in   2415.7 ms wal_syncs=2000
trial 0 pipelined exit reports back to back      acknowledged in     22.8 ms wal_syncs=5
trial 0 serial    a terminate reply before each  acknowledged in   2320.0 ms wal_syncs=2000
trial 0 pipelined a terminate reply before each  acknowledged in     36.2 ms wal_syncs=10
trial 1 pipelined exit reports back to back      acknowledged in     24.6 ms wal_syncs=5
trial 1 serial    exit reports back to back      acknowledged in   2806.2 ms wal_syncs=2000
trial 1 pipelined a terminate reply before each  acknowledged in     52.5 ms wal_syncs=21
trial 1 serial    a terminate reply before each  acknowledged in   2690.0 ms wal_syncs=2000
trial 2 serial    exit reports back to back      acknowledged in   2275.8 ms wal_syncs=2000
trial 2 pipelined exit reports back to back      acknowledged in     26.3 ms wal_syncs=6
trial 2 serial    a terminate reply before each  acknowledged in   3811.6 ms wal_syncs=2000
trial 2 pipelined a terminate reply before each  acknowledged in     48.1 ms wal_syncs=11
trial 3 pipelined exit reports back to back      acknowledged in     26.1 ms wal_syncs=5
trial 3 serial    exit reports back to back      acknowledged in   2821.2 ms wal_syncs=2000
trial 3 pipelined a terminate reply before each  acknowledged in     48.9 ms wal_syncs=13
trial 3 serial    a terminate reply before each  acknowledged in   2802.1 ms wal_syncs=2000
trial 4 serial    exit reports back to back      acknowledged in   2388.9 ms wal_syncs=2000
rvisor-infra-log: shard 0 slow wal batch: 151 ms (records=3 ops=2 waiting=0)
trial 4 pipelined exit reports back to back      acknowledged in     22.3 ms wal_syncs=5
trial 4 serial    a terminate reply before each  acknowledged in   2249.1 ms wal_syncs=2000
trial 4 pipelined a terminate reply before each  acknowledged in     48.8 ms wal_syncs=12
trial 5 pipelined exit reports back to back      acknowledged in     26.6 ms wal_syncs=6
trial 5 serial    exit reports back to back      acknowledged in   2350.0 ms wal_syncs=2000
trial 5 pipelined a terminate reply before each  acknowledged in     41.0 ms wal_syncs=14
trial 5 serial    a terminate reply before each  acknowledged in   2284.1 ms wal_syncs=2000
=== end, load average: 5.95, 8.55, 11.46
```

### Summary

Twelve trials of each cell over the two sittings.

| | serial | pipelined |
|---|---|---|
| exit reports back to back, time to the last ack | 2,240.4 to 4,905.4 ms | 18.7 to 545.6 ms (11 of 12 trials 18.7 to 33.2 ms; one 425 ms WAL fsync spike in sitting 1 trial 4) |
| exit reports back to back, WAL syncs a trial | 2,000 | 4 to 6 |
| a terminate reply before each, time to the last ack | 2,223.6 to 3,811.6 ms | 36.2 to 52.5 ms |
| a terminate reply before each, WAL syncs a trial | 2,000 | 10 to 21 |

### Decision

- **Each worker session has a finisher thread that waits for the session's submitted exits**, and the session thread reads on while it waits. In these runs the serial mode counted 2,000 syncs per trial and the pipelined mode 4 to 6 syncs back to back and 10 to 21 with a reply before each. The ranges of the two modes do not overlap in either arm.
- **Sync counts are not traced.** The harness counts WAL syncs and does not trace group membership or finisher takes. The pipeline caps outstanding items at 1,024. Under continuous alternating replies and exits, at most 512 outstanding items can be exits. These limits do not determine the exact sync counts.
- **The sync count is the log's grouping, not something the scheduler promises.** Each successful group that adds at least one WAL record costs one data sync on this log; a group that adds none costs none. A session's exits can span groups or share one with another writer. The timed workload sends fresh exits on one session and adds no competing group writer; the scheduler's background threads are running.
- **Outbound ack runs are joined up to 64 KiB.** An eligible ack call can extend an existing tail run while its existing length is below 64 KiB (`MAX_RUN_BYTES`). A writer pop, a full run, or an ordinary back enqueue can split one burst across entries. Before joining, each eligible ack in the interleaved arm needed a separate entry. The smoke peer counted 1,635 acks before closure. Overflow fits that observation. Its cause was not instrumented. The stalled-writer unit test forces an overflow without joining.
- **Earlier records of this section are superseded.** The round-5 sitting at `2f546ae4` (before the `exits_in_flight` fence, fallible finisher creation, and 64 KiB run cap) and the earlier source-tree comparisons are in the history of #2488.
- **Not measured:** An admit or ready boundary waits through all preceding submitted exits. Several preceding exits can share the same sync. With one writer, a fresh record-producing exit between every two such boundaries takes one sync on this WAL. A remote submission attempts one logical append with the existing I/O retry after preparation. Also not measured: several sessions or competing writers; a worker that re-sends unacknowledged exits; terminate replies that a caller waits for; arm64; bare-metal Linux; a dashboard-load run, which is the devex lead's on #2198.
