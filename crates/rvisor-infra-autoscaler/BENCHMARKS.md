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

- **Commit:** `831148ee22172e47fc92a299aaa3d1ad4a38cde1` (`831148ee`, branch `control-des-backtester-687`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, LLVM `23.1.5`
- **Build profile:** `bench` (`--release` / optimized)
- **Machine:** `x86_64`, AMD Ryzen 9 9950X3D (16 cores / 32 threads; 768 KiB L1d, 512 KiB L1i, 16 MiB L2, 96 MiB L3), 78 GiB RAM
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`, WSL2 VM)

### Summary & Spread Across 3 Trials

| Metric | Trial 1 | Trial 2 | Trial 3 | 3-Trial Spread |
|---|---:|---:|---:|---:|
| 24h trace latency (mean) | 10.835 ms | 10.461 ms | 10.549 ms | **10.461–10.835 ms** |
| 24h trace latency (p50 \| p99) | 10.834 ms \| 10.940 ms | 10.436 ms \| 10.640 ms | 10.520 ms \| 10.808 ms | **10.436–10.834 ms** (p50) |
| Throughput (`sim-hours/sec`) | 2,215.0 | 2,294.2 | 2,275.2 | **2,215.0–2,294.2 sim-hours/sec** |
| Throughput (`events/sec`) | 1,234,864 | 1,279,007 | 1,268,407 | **1,234,864–1,279,007 events/sec** |
| Replay `state_digest` | `0xf87315b67ee1fcaf` | `0xf87315b67ee1fcaf` | `0xf87315b67ee1fcaf` | **PASS (bit-for-bit identical)** |

### Raw Output (Verbatim)

```text
--- Trial 1 ---
    Finished `bench` profile [optimized] target(s) in 0.05s
     Running benches/des_backtest.rs (target/release/build/rvisor-infra-autoscaler/8918157535fb2ace/out/des_backtest-8918157535fb2ace)
=== rvisor-infra-autoscaler DES backtester release benchmark (#687 Section 7) ===
Scenario: diurnal_traffic | horizon=24.0h | jobs=3689 | events/run=13380 | peak_workers=8 | digest=0xf87315b67ee1fcaf
Iterations: 25 measured (3 warmup) | Determinism: PASS (all digests identical)
24h trace latency: mean=10.835 ms | p50=10.834 ms | p99=10.940 ms
Throughput: 2215.0 sim-hours/sec (p50: 2215.2 sim-hours/sec) | 1234864 events/sec
--- Trial 2 ---
    Finished `bench` profile [optimized] target(s) in 0.05s
     Running benches/des_backtest.rs (target/release/build/rvisor-infra-autoscaler/8918157535fb2ace/out/des_backtest-8918157535fb2ace)
=== rvisor-infra-autoscaler DES backtester release benchmark (#687 Section 7) ===
Scenario: diurnal_traffic | horizon=24.0h | jobs=3689 | events/run=13380 | peak_workers=8 | digest=0xf87315b67ee1fcaf
Iterations: 25 measured (3 warmup) | Determinism: PASS (all digests identical)
24h trace latency: mean=10.461 ms | p50=10.436 ms | p99=10.640 ms
Throughput: 2294.2 sim-hours/sec (p50: 2299.8 sim-hours/sec) | 1279007 events/sec
--- Trial 3 ---
    Finished `bench` profile [optimized] target(s) in 0.06s
     Running benches/des_backtest.rs (target/release/build/rvisor-infra-autoscaler/8918157535fb2ace/out/des_backtest-8918157535fb2ace)
=== rvisor-infra-autoscaler DES backtester release benchmark (#687 Section 7) ===
Scenario: diurnal_traffic | horizon=24.0h | jobs=3689 | events/run=13380 | peak_workers=8 | digest=0xf87315b67ee1fcaf
Iterations: 25 measured (3 warmup) | Determinism: PASS (all digests identical)
24h trace latency: mean=10.549 ms | p50=10.520 ms | p99=10.808 ms
Throughput: 2275.2 sim-hours/sec (p50: 2281.4 sim-hours/sec) | 1268407 events/sec
```

### Design & Performance Notes

- Removing terminal (`Exited` / `Cancelled`) jobs from the simulator's live job table keeps `build_demand_snapshot` `O(live_jobs)` per autoscaler tick rather than `O(total_jobs)`, allowing a full 24-hour regional fleet trace with 3,689 jobs and 5,760 autoscaler ticks to complete in **~10.5 ms** (**~92–95 simulated days per wall-second**).
- Offline A/B policy sweeps (`compare_policies`) across dozens of candidate configurations and multi-day traces can therefore run synchronously in CI or pre-rollout gates in well under a second.

### Not Measured on This Host

- Native `arm64` Linux throughput (this host is `x86_64` under WSL2).
- Bare-metal Linux timing (measured inside a shared WSL2 VM).
