# `rvisor-worker` Benchmarks

Committed, reproducible optimized benchmark comparing **fresh warden process spawn** (`Command::spawn` + Unix control-socket bind + `connect` + `StartColdBoot -> Ready`) against **pre-started idle `WardenPool` acquire** (`WardenPool::try_acquire` + `StartColdBoot -> Ready`, with process launch and socket bind amortized off the critical path) in the same binary and same run.

## Command

```sh
cargo bench -p rvisor-worker --bench warden_pool
```

Benchmark source: [`benches/warden_pool.rs`](benches/warden_pool.rs) (`harness = false`, `#![forbid(unsafe_code)]`). Both arms invoke the compiled benchmark binary directly via self-reexec backed by the real `rvisor_warden_control::WardenControlServer` (no shell wrapper overhead).

---

## Run — Linux 6.18.58 (3 back-to-back trials)

- **Commit:** `68300bc5fb5d2751cd2f4dca15ac583ebc2abbeb` (`68300bc`, branch `control-c6-worker`, clean working tree)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `bench` (`--release` optimized)
- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D` (16 cores / 32 threads; 768 KiB L1d, 16 MiB L2, 96 MiB L3), 78 GiB RAM
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`)

### Summary & Spread Across 3 Trials

| Workload (`N=40` seq, `K=8 × 5` burst) | Trial 1 | Trial 2 | Trial 3 | Min–Max Spread |
|---|---:|---:|---:|---:|
| Sequential fresh spawn → `Ready` (p50 / p99) | 1,882 µs / 2,219 µs | 1,878 µs / 2,310 µs | 1,903 µs / 2,426 µs | 1,878–1,903 µs / 2,219–2,426 µs |
| Sequential `WardenPool` acquire → `Ready` (p50 / p99) | 155 µs / 276 µs | 155 µs / 261 µs | 156 µs / 305 µs | **155–156 µs / 261–305 µs** |
| Sequential speedup (`fresh / pool`, p50 / p99) | 12.14× / 8.04× | 12.12× / 8.85× | 12.20× / 7.95× | **12.12×–12.20× / 7.95×–8.85×** |
| Sequential mean (`fresh` vs `pool`) | 1,659.6 µs vs 167.7 µs | 1,626.3 µs vs 163.6 µs | 1,622.3 µs vs 168.6 µs | 1,622–1,660 µs vs **164–169 µs** |
| Burst (`K=8`) fresh wall p50 (item p50 / p99) | 2,939 µs (1,968 / 2,794 µs) | 2,856 µs (2,113 / 2,833 µs) | 2,937 µs (2,134 / 2,780 µs) | 2,856–2,939 µs (1,968–2,134 / 2,780–2,833 µs) |
| Burst (`K=8`) `WardenPool` wall p50 (item p50 / p99) | 802 µs (210 / 335 µs) | 775 µs (240 / 293 µs) | 768 µs (182 / 290 µs) | **768–802 µs (182–240 / 290–335 µs)** |
| Burst (`K=8`) speedup (`fresh / pool`, wall p50 / item p99) | 3.66× / 8.34× | 3.69× / 9.67× | 3.82× / 9.59× | **3.66×–3.82× / 8.34×–9.67×** |
| Pool hit rate (off-path refill wait p50) | 85/85 (0 µs) | 85/85 (0 µs) | 85/85 (0 µs) | 100% hits (0 µs wait) |

### Raw Output (Verbatim)

```text
--- Trial 1 ---
=== rvisor-worker Warden Start Benchmark: Fresh Spawn vs Pre-Started WardenPool ===
config: warmup=5 seq_iters=40 burst_size=8 burst_rounds=5
seq fresh_spawn_to_ready  (N=40): min=   808 us  p50=  1882 us  p95=  2172 us  p99=  2219 us  max=  2219 us  mean= 1659.6 us
seq pooled_acquire_ready  (N=40): min=   140 us  p50=   155 us  p95=   240 us  p99=   276 us  max=   276 us  mean=  167.7 us
seq speedup (fresh/pool): p50=12.14x  p99=8.04x  mean=9.89x  (off-path refill wait p50=0 us)
burst(K=8) fresh_wall   (R=5): min=  2552 us  p50=  2939 us  max=  3339 us  mean= 2963.8 us  (item p50=  1968 us, p99=  2794 us)
burst(K=8) pooled_wall  (R=5): min=   567 us  p50=   802 us  max=   873 us  mean=  776.4 us  (item p50=   210 us, p99=   335 us)
burst(K=8) speedup (fresh/pool): wall_p50=3.66x  item_p50=9.37x  item_p99=8.34x
pool_stats: hits=85 misses=0 total_prestarted=93
--- Trial 2 ---
=== rvisor-worker Warden Start Benchmark: Fresh Spawn vs Pre-Started WardenPool ===
config: warmup=5 seq_iters=40 burst_size=8 burst_rounds=5
seq fresh_spawn_to_ready  (N=40): min=   816 us  p50=  1878 us  p95=  2012 us  p99=  2310 us  max=  2310 us  mean= 1626.3 us
seq pooled_acquire_ready  (N=40): min=   136 us  p50=   155 us  p95=   245 us  p99=   261 us  max=   261 us  mean=  163.6 us
seq speedup (fresh/pool): p50=12.12x  p99=8.85x  mean=9.94x  (off-path refill wait p50=0 us)
burst(K=8) fresh_wall   (R=5): min=  2553 us  p50=  2856 us  max=  3243 us  mean= 2864.4 us  (item p50=  2113 us, p99=  2833 us)
burst(K=8) pooled_wall  (R=5): min=   649 us  p50=   775 us  max=   944 us  mean=  792.8 us  (item p50=   240 us, p99=   293 us)
burst(K=8) speedup (fresh/pool): wall_p50=3.69x  item_p50=8.80x  item_p99=9.67x
pool_stats: hits=85 misses=0 total_prestarted=93
--- Trial 3 ---
=== rvisor-worker Warden Start Benchmark: Fresh Spawn vs Pre-Started WardenPool ===
config: warmup=5 seq_iters=40 burst_size=8 burst_rounds=5
seq fresh_spawn_to_ready  (N=40): min=   819 us  p50=  1903 us  p95=  2339 us  p99=  2426 us  max=  2426 us  mean= 1622.3 us
seq pooled_acquire_ready  (N=40): min=   143 us  p50=   156 us  p95=   275 us  p99=   305 us  max=   305 us  mean=  168.6 us
seq speedup (fresh/pool): p50=12.20x  p99=7.95x  mean=9.62x  (off-path refill wait p50=0 us)
burst(K=8) fresh_wall   (R=5): min=  2590 us  p50=  2937 us  max=  3427 us  mean= 2964.6 us  (item p50=  2134 us, p99=  2780 us)
burst(K=8) pooled_wall  (R=5): min=   576 us  p50=   768 us  max=   902 us  mean=  758.8 us  (item p50=   182 us, p99=   290 us)
burst(K=8) speedup (fresh/pool): wall_p50=3.82x  item_p50=11.73x  item_p99=9.59x
pool_stats: hits=85 misses=0 total_prestarted=93
```

---

## Decision Settled: Pre-Started `WardenPool` vs Fresh Process Spawn

1. **Clear, repeatable latency reduction:** Across 3 back-to-back trials, acquiring a pre-started idle warden cuts process-start + control-socket handshake latency from **1,878–1,903 µs → 155–156 µs at p50 (`12.12×–12.20×` faster)** and from **2,219–2,426 µs → 261–305 µs at p99 (`7.95×–8.85×` faster)**. The 3-trial spread (`1 µs` pooled p50, `25 µs` fresh p50) is negligible compared to the ~1.73 ms gap.
2. **Burst resilience:** Under an 8-way concurrent spawn burst, `WardenPool` reduces total burst completion wall time by **3.66×–3.82×** (`768–802 µs` vs `2,856–2,939 µs`) and cuts per-sandbox p99 start-to-ready latency from **2,780–2,833 µs** down to **290–335 µs (`8.34×–9.67×` faster)**, with `0 µs` off-path refill wait at p50.
3. **Configuration decision:** Retain `WardenPool` as an opt-in worker feature (`--warden-pool-size <N>`, default `0`), started strictly **off the `join` critical path** with asynchronous replenishment, O(1) non-blocking acquire, transparent fallback to fresh spawn when depleted, and RAII kill-and-reap cleanup on drain/self-fence/shutdown. Keeping the default at `0` avoids idle process/memory footprint on lightweight or test nodes while giving production clone-heavy workers the full 8–12× warden start-up win.

## Not Measured on This Host

- Full guest manifest restore / clone fault-in cost inside the complete `rvisor-warden` runtime (this crate-level benchmark isolates worker process spawn, Unix control-socket bind/connect, and `WardenControlServer` `StartColdBoot -> Ready` RPC cost; a larger warden binary with host/KVM initialization will show an even larger absolute spawn cost).
- Bare-metal Linux and native `arm64` Linux `fork`/`exec` scaling (measurements above ran on `x86_64` Linux `6.18.58.1` inside WSL2).
- End-to-end guest comparison against `runsc` (belongs to the end-to-end suite in `rvisor-bench`).
