# `rvisor-infra-autoscaler` Benchmarks

Committed, reproducible `--release` benchmark for the deterministic Discrete-Event Simulation (DES) fleet autoscaler backtester (`src/des.rs`, architecture issue #687 Section 7).

Drives the exact compiled sans-I/O `AutoscalerCore` over the canonical 24-hour `diurnal_traffic` workload trace (`3,689` jobs, `5,760` autoscaler ticks at 15 s intervals, `13,380` total discrete events per 24-hour run) with zero wall-clock or OS randomness (`SplitMix64` PRNG) and verifies bit-for-bit `state_digest` equality on every iteration.

## Command

```sh
cargo bench -p rvisor-infra-autoscaler --bench des_backtest
```

Benchmark source: [`benches/des_backtest.rs`](benches/des_backtest.rs).

---

## Run — Linux 6.18.58.1 (3 back-to-back trials)

- **Commit:** `a9fdefa35340796e7cb009df9a9feaa8d9bc7175` (`a9fdefa3`, branch `control-des-backtester-687`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, LLVM `23.1.5`
- **Build profile:** `bench` (`--release` / optimized)
- **Machine:** `x86_64`, AMD Ryzen 9 9950X3D (16 cores / 32 threads; 768 KiB L1d, 512 KiB L1i, 16 MiB L2, 96 MiB L3), 78 GiB RAM
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`, WSL2 VM)

### Summary & Spread Across 3 Trials

| Metric | Trial 1 | Trial 2 | Trial 3 | 3-Trial Spread |
|---|---:|---:|---:|---:|
| 24h trace latency (mean) | 10.965 ms | 10.828 ms | 10.337 ms | **10.337–10.965 ms** |
| 24h trace latency (p50 \| p99) | 10.816 ms \| 13.774 ms | 10.805 ms \| 11.533 ms | 10.329 ms \| 10.477 ms | **10.329–10.816 ms** (p50) |
| Throughput (`sim-hours/sec`) | 2,188.9 | 2,216.5 | 2,321.7 | **2,188.9–2,321.7 sim-hours/sec** |
| Throughput (`events/sec`) | 1,220,300 | 1,235,678 | 1,294,358 | **1,220,300–1,294,358 events/sec** |
| Replay `state_digest` | `0xf87315b67ee1fcaf` | `0xf87315b67ee1fcaf` | `0xf87315b67ee1fcaf` | **PASS (bit-for-bit identical)** |

### Raw Output (Verbatim)

```text
--- Trial 1 ---
    Finished `bench` profile [optimized] target(s) in 0.05s
     Running benches/des_backtest.rs (target/release/build/rvisor-infra-autoscaler/8918157535fb2ace/out/des_backtest-8918157535fb2ace)
=== rvisor-infra-autoscaler DES backtester release benchmark (#687 Section 7) ===
Scenario: diurnal_traffic | horizon=24.0h | jobs=3689 | events/run=13380 | peak_workers=8 | digest=0xf87315b67ee1fcaf
Iterations: 25 measured (3 warmup) | Determinism: PASS (all digests identical)
24h trace latency: mean=10.965 ms | p50=10.816 ms | p99=13.774 ms
Throughput: 2188.9 sim-hours/sec (p50: 2219.0 sim-hours/sec) | 1220300 events/sec
--- Trial 2 ---
    Finished `bench` profile [optimized] target(s) in 0.05s
     Running benches/des_backtest.rs (target/release/build/rvisor-infra-autoscaler/8918157535fb2ace/out/des_backtest-8918157535fb2ace)
=== rvisor-infra-autoscaler DES backtester release benchmark (#687 Section 7) ===
Scenario: diurnal_traffic | horizon=24.0h | jobs=3689 | events/run=13380 | peak_workers=8 | digest=0xf87315b67ee1fcaf
Iterations: 25 measured (3 warmup) | Determinism: PASS (all digests identical)
24h trace latency: mean=10.828 ms | p50=10.805 ms | p99=11.533 ms
Throughput: 2216.5 sim-hours/sec (p50: 2221.2 sim-hours/sec) | 1235678 events/sec
--- Trial 3 ---
    Finished `bench` profile [optimized] target(s) in 0.05s
     Running benches/des_backtest.rs (target/release/build/rvisor-infra-autoscaler/8918157535fb2ace/out/des_backtest-8918157535fb2ace)
=== rvisor-infra-autoscaler DES backtester release benchmark (#687 Section 7) ===
Scenario: diurnal_traffic | horizon=24.0h | jobs=3689 | events/run=13380 | peak_workers=8 | digest=0xf87315b67ee1fcaf
Iterations: 25 measured (3 warmup) | Determinism: PASS (all digests identical)
24h trace latency: mean=10.337 ms | p50=10.329 ms | p99=10.477 ms
Throughput: 2321.7 sim-hours/sec (p50: 2323.6 sim-hours/sec) | 1294358 events/sec
```

### Design & Performance Notes

- Removing terminal (`Exited` / `Cancelled`) jobs from the simulator's live job table keeps `build_demand_snapshot` `O(live_jobs)` per autoscaler tick rather than `O(total_jobs)`, allowing a full 24-hour regional fleet trace with 3,689 jobs and 5,760 autoscaler ticks to complete in **~10.3–11.0 ms** (**~91–97 simulated days per wall-second**).
- Offline A/B policy sweeps (`compare_policies`) across dozens of candidate configurations and multi-day traces can therefore run synchronously in CI or pre-rollout gates in well under a second.

### Not Measured on This Host

- Native `arm64` Linux throughput (this host is `x86_64` under WSL2).
- Bare-metal Linux timing (measured inside a shared WSL2 VM).
