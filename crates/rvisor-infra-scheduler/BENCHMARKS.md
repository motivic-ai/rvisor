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
