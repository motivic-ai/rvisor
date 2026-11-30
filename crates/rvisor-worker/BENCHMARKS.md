# `rvisor-worker` Benchmarks

Committed, reproducible optimized benchmark comparing **fresh warden process spawn** (`Command::spawn` + Unix control-socket bind + `connect` + `StartColdBoot -> Ready`) against **pre-started idle `WardenPool` acquire** (`WardenPool::try_acquire` + `StartColdBoot -> Ready`, with process launch and socket bind amortized off the critical path) in the same binary and same run.

## Command

```sh
cargo bench -p rvisor-worker --bench warden_pool
```

Benchmark source: [`benches/warden_pool.rs`](benches/warden_pool.rs) (`harness = false`, `#![forbid(unsafe_code)]`). Both arms invoke the compiled benchmark binary directly via self-reexec backed by the real `rvisor_warden_control::WardenControlServer` (no shell wrapper overhead).

---

## Run — Linux 6.18.58 (3 back-to-back trials)

- **Commit:** `9c0da68c088c15ceca0864d9df1532e68f965fd5` (`9c0da68`, branch `control-c6-worker`, clean working tree)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `bench` (`--release` optimized)
- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D` (16 cores / 32 threads; 768 KiB L1d, 16 MiB L2, 96 MiB L3), 78 GiB RAM
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`)

### Summary & Spread Across 3 Trials

| Workload (`N=40` seq, `K=8 × 5` burst) | Trial 1 | Trial 2 | Trial 3 | Min–Max Spread |
|---|---:|---:|---:|---:|
| Sequential fresh spawn → `Ready` (p50 / p99) | 1,889 µs / 2,420 µs | 1,895 µs / 1,997 µs | 1,899 µs / 2,366 µs | 1,889–1,899 µs / 1,997–2,420 µs |
| Sequential `WardenPool` acquire → `Ready` (p50 / p99) | 154 µs / 208 µs | 162 µs / 347 µs | 171 µs / 237 µs | **154–171 µs / 208–347 µs** |
| Sequential speedup (`fresh / pool`, p50 / p99) | 12.27× / 11.63× | 11.70× / 5.76× | 11.11× / 9.98× | **11.11×–12.27× / 5.76×–11.63×** |
| Sequential mean (`fresh` vs `pool`) | 1,739.5 µs vs 159.4 µs | 1,499.3 µs vs 171.1 µs | 1,699.7 µs vs 174.9 µs | 1,499.3–1,739.5 µs vs **159.4–174.9 µs** |
| Burst (`K=8`) fresh wall p50 (item p50 / p99) | 2,869 µs (2,013 / 2,720 µs) | 3,190 µs (2,194 / 3,004 µs) | 3,176 µs (2,307 / 2,717 µs) | 2,869–3,190 µs (2,013–2,307 / 2,717–3,004 µs) |
| Burst (`K=8`) `WardenPool` wall p50 (item p50 / p99) | 764 µs (214 / 332 µs) | 823 µs (226 / 332 µs) | 760 µs (216 / 339 µs) | **760–823 µs (214–226 / 332–339 µs)** |
| Burst (`K=8`) speedup (`fresh / pool`, wall p50 / item p99) | 3.76× / 8.19× | 3.88× / 9.05× | 4.18× / 8.01× | **3.76×–4.18× / 8.01×–9.05×** |
| Pool hit rate (off-path refill wait p50) | 85/85 (0 µs) | 85/85 (0 µs) | 85/85 (0 µs) | 100% hits (0 µs wait) |

### Raw Output (Verbatim)

```text
--- Trial 1 ---
=== rvisor-worker Warden Start Benchmark: Fresh Spawn vs Pre-Started WardenPool ===
config: warmup=5 seq_iters=40 burst_size=8 burst_rounds=5
seq fresh_spawn_to_ready  (N=40): min=   812 us  p50=  1889 us  p95=  2262 us  p99=  2420 us  max=  2420 us  mean= 1739.5 us
seq pooled_acquire_ready  (N=40): min=   138 us  p50=   154 us  p95=   199 us  p99=   208 us  max=   208 us  mean=  159.4 us
seq speedup (fresh/pool): p50=12.27x  p99=11.63x  mean=10.91x  (off-path refill wait p50=0 us)
burst(K=8) fresh_wall   (R=5): min=  2411 us  p50=  2869 us  max=  3020 us  mean= 2786.4 us  (item p50=  2013 us, p99=  2720 us)
burst(K=8) pooled_wall  (R=5): min=   543 us  p50=   764 us  max=   952 us  mean=  757.8 us  (item p50=   214 us, p99=   332 us)
burst(K=8) speedup (fresh/pool): wall_p50=3.76x  item_p50=9.41x  item_p99=8.19x
pool_stats: hits=85 misses=0 total_prestarted=93
--- Trial 2 ---
=== rvisor-worker Warden Start Benchmark: Fresh Spawn vs Pre-Started WardenPool ===
config: warmup=5 seq_iters=40 burst_size=8 burst_rounds=5
seq fresh_spawn_to_ready  (N=40): min=   803 us  p50=  1895 us  p95=  1993 us  p99=  1997 us  max=  1997 us  mean= 1499.3 us
seq pooled_acquire_ready  (N=40): min=   140 us  p50=   162 us  p95=   243 us  p99=   347 us  max=   347 us  mean=  171.1 us
seq speedup (fresh/pool): p50=11.70x  p99=5.76x  mean=8.76x  (off-path refill wait p50=0 us)
burst(K=8) fresh_wall   (R=5): min=  2693 us  p50=  3190 us  max=  3287 us  mean= 3080.4 us  (item p50=  2194 us, p99=  3004 us)
burst(K=8) pooled_wall  (R=5): min=   703 us  p50=   823 us  max=   920 us  mean=  813.8 us  (item p50=   226 us, p99=   332 us)
burst(K=8) speedup (fresh/pool): wall_p50=3.88x  item_p50=9.71x  item_p99=9.05x
pool_stats: hits=85 misses=0 total_prestarted=93
--- Trial 3 ---
=== rvisor-worker Warden Start Benchmark: Fresh Spawn vs Pre-Started WardenPool ===
config: warmup=5 seq_iters=40 burst_size=8 burst_rounds=5
seq fresh_spawn_to_ready  (N=40): min=   812 us  p50=  1899 us  p95=  2282 us  p99=  2366 us  max=  2366 us  mean= 1699.7 us
seq pooled_acquire_ready  (N=40): min=   145 us  p50=   171 us  p95=   224 us  p99=   237 us  max=   237 us  mean=  174.9 us
seq speedup (fresh/pool): p50=11.11x  p99=9.98x  mean=9.72x  (off-path refill wait p50=0 us)
burst(K=8) fresh_wall   (R=5): min=  2672 us  p50=  3176 us  max=  3462 us  mean= 3132.0 us  (item p50=  2307 us, p99=  2717 us)
burst(K=8) pooled_wall  (R=5): min=   709 us  p50=   760 us  max=   843 us  mean=  774.8 us  (item p50=   216 us, p99=   339 us)
burst(K=8) speedup (fresh/pool): wall_p50=4.18x  item_p50=10.68x  item_p99=8.01x
pool_stats: hits=85 misses=0 total_prestarted=93
```

---

## Decision Settled: Pre-Started `WardenPool` vs Fresh Process Spawn

1. **Clear, repeatable latency reduction:** Across 3 back-to-back trials, acquiring a pre-started idle warden cuts process-start + control-socket handshake latency from **1,889–1,899 µs → 154–171 µs at p50 (`11.11×–12.27×` faster)** and from **1,997–2,420 µs → 208–347 µs at p99 (`5.76×–11.63×` faster)**. The 3-trial spread (`17 µs` pooled p50, `10 µs` fresh p50) is negligible compared to the ~1.73 ms gap.
2. **Burst resilience:** Under an 8-way concurrent spawn burst, `WardenPool` reduces total burst completion wall time by **3.76×–4.18×** (`760–823 µs` vs `2,869–3,190 µs`) and cuts per-sandbox p99 start-to-ready latency from **2,717–3,004 µs** down to **332–339 µs (`8.01×–9.05×` faster)**, with `0 µs` off-path refill wait at p50.
3. **Configuration decision:** Retain `WardenPool` as an opt-in worker feature (`--warden-pool-size <N>`, default `0`), started strictly **off the `join` critical path** with asynchronous replenishment, O(1) non-blocking acquire, transparent fallback to fresh spawn when depleted, and RAII kill-and-reap cleanup on drain/self-fence/shutdown. Keeping the default at `0` avoids idle process/memory footprint on lightweight or test nodes while giving production clone-heavy workers the full 8–12× warden start-up win.

## Not Measured on This Host

- Full guest manifest restore / clone fault-in cost inside the complete `rvisor-warden` runtime (this crate-level benchmark isolates worker process spawn, Unix control-socket bind/connect, and `WardenControlServer` `StartColdBoot -> Ready` RPC cost; a larger warden binary with host/KVM initialization will show an even larger absolute spawn cost).
- Bare-metal Linux and native `arm64` Linux `fork`/`exec` scaling (measurements above ran on `x86_64` Linux `6.18.58.1` inside WSL2).
- End-to-end guest comparison against `runsc` (belongs to the end-to-end suite in `rvisor-bench`).

## Spawn-from-manifest to Ready through the worker

The benchmark lives in `rvisor-warden`, which owns the warden binary it drives. Command, raw output and decision are in `crates/rvisor-warden/BENCHMARKS.md`, section "Spawn-to-Ready through `rvisor-worker`".


---

# Console: what the control plane adds (issue #356)

## Command

```sh
cargo bench -p rvisor-worker --bench console
```

Source: [`benches/console.rs`](benches/console.rs) (`harness = false`). One invocation runs three trials back to back of each part:

- **keystroke**: one byte in, its echo out, 2000 per trial, measured at the client. `api+worker` goes through the in-process `rvisor-infra-api` (HTTP Upgrade relay) and the real `rvisor-worker` binary to a stand-in warden (this binary re-executed) whose guest echoes its stdin to its stdout; `bare pipe` is the same echo loop as a child with a stdin and a stdout pipe. Keystrokes alternate between the two paths in the same loop.
- **bulk**: the guest writes 64 MiB after one input byte; the client reads until the last byte. Over `api+worker` the worker never blocks the guest, so a client that falls 1 MiB behind loses bytes and gets a `Start` frame; the line says how many bytes arrived.
- **consoles**: 1000 idle consoles, as a reader thread per job (std default stack, blocked in `read` on a pipe) against the worker's `ConsoleHub` (one poll thread, `Console` + two registered pipe ends per job); RSS delta per job, then the wake-up latency of one more job from a guest write to the bytes on an attached TCP socket, 2000 samples.

## Run

- **Commit:** `cbe32f3` (branch `control-console`, clean tree)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, profile `bench`
- **Machine:** x86-64, AMD Ryzen 9 9950X3D 16C/32T, 78 GiB, Ubuntu 24.04 under WSL2, Linux 6.18; shared with other agents, load average 64-120 during the run.

| | trial 1 | trial 2 | trial 3 | spread |
|---|---:|---:|---:|---:|
| keystroke bare pipe p50 / p99 | 12.5 / 101.0 us | 12.8 / 36.2 us | 12.4 / 37.0 us | 12.4-12.8 / 36.2-101.0 us |
| keystroke api+worker p50 / p99 | 75.6 / 377.2 us | 74.2 / 156.6 us | 74.6 / 250.8 us | 74.2-75.6 / 156.6-377.2 us |
| bulk bare pipe | 2258 MiB/s | 2223 MiB/s | 1968 MiB/s | 1968-2258 MiB/s |
| bulk api+worker | 587 MiB/s, all bytes | 721 MiB/s, 196,608 bytes dropped (1 `Start`) | 621 MiB/s, all bytes | 587-721 MiB/s |
| idle memory per job: thread / poll loop | 14.09 / 0.36 KiB | 11.82 / 0.36 KiB | 11.81 / 0.36 KiB | 11.81-14.09 / 0.36 KiB |
| wake p50 / p99: thread | 14.7 / 69.7 us | 15.0 / 94.1 us | 99.1 / 293.3 us | 14.7-99.1 / 69.7-293.3 us |
| wake p50 / p99: poll loop | 21.8 / 75.9 us | 18.9 / 69.4 us | 19.0 / 177.9 us | 18.9-21.8 / 69.4-177.9 us |

## Decided

- **One poll loop for all consoles, not a reader thread per job.** Idle memory is 0.36 KiB per job against 11.8-14.1 KiB of RSS per thread (and the thread's kernel stack and task, which RSS does not count, comes on top); at thousands of sandboxes that is the difference between a few MiB and tens. Wake-up latency does not decide it: the spreads overlap (thread p50 14.7-99.1 us, poll loop 18.9-21.8 us). The poll loop is also the one that can drain every pipe without ever waiting on a client.
- **What the control plane adds to a keystroke:** p50 74.2-75.6 us through API and worker against 12.4-12.8 us over a bare pipe, so about 62 us at the median on this loaded host; p99 156.6-377.2 us against 36.2-101.0 us. Nothing was tuned on this number.
- **Bulk:** 587-721 MiB/s to the client against 1968-2258 MiB/s over a pipe. In one trial of three the client fell behind the 1 MiB ring once and lost 192 KiB, which is the designed behaviour (the guest is never held up).

Raw output:

```text
=== rvisor-worker console benchmark ===
keystrokes per trial: 2000, bulk: 64 MiB, idle consoles: 1000
join_trace worker_id=11 lease_term=5 proto=3 probe_us=304 bind_us=249 connect_us=140 join_rtt_us=355 total_us=1084
--- trial 1 ---
keystroke bare pipe: p50 12.5 us, p99 101.0 us
keystroke api+worker: p50 75.6 us, p99 377.2 us
bulk bare pipe: 64 MiB in 28.3 ms = 2258 MiB/s
bulk api+worker: 67108864 of 67108864 bytes (0 Start frames) in 109.0 ms = 587 MiB/s
--- trial 2 ---
keystroke bare pipe: p50 12.8 us, p99 36.2 us
keystroke api+worker: p50 74.2 us, p99 156.6 us
bulk bare pipe: 64 MiB in 28.8 ms = 2223 MiB/s
bulk api+worker: 66912256 of 67108864 bytes (1 Start frames) in 88.5 ms = 721 MiB/s
--- trial 3 ---
keystroke bare pipe: p50 12.4 us, p99 37.0 us
keystroke api+worker: p50 74.6 us, p99 250.8 us
bulk bare pipe: 64 MiB in 32.5 ms = 1968 MiB/s
bulk api+worker: 67108864 of 67108864 bytes (0 Start frames) in 103.0 ms = 621 MiB/s
--- consoles trial 1 ---
idle reader thread per job: 14.09 KiB per job (RSS 5120 -> 19212 KiB)
wake guest->socket, reader thread per job: p50 14.7 us, p99 69.7 us
idle console in one poll loop: 0.36 KiB per job (RSS 7588 -> 7948 KiB)
wake guest->socket, one poll loop (ring + frame): p50 21.8 us, p99 75.9 us
--- consoles trial 2 ---
idle reader thread per job: 11.82 KiB per job (RSS 7952 -> 19768 KiB)
wake guest->socket, reader thread per job: p50 15.0 us, p99 94.1 us
idle console in one poll loop: 0.36 KiB per job (RSS 8064 -> 8424 KiB)
wake guest->socket, one poll loop (ring + frame): p50 18.9 us, p99 69.4 us
--- consoles trial 3 ---
idle reader thread per job: 11.81 KiB per job (RSS 8428 -> 20236 KiB)
wake guest->socket, reader thread per job: p50 99.1 us, p99 293.3 us
idle console in one poll loop: 0.36 KiB per job (RSS 8532 -> 8888 KiB)
wake guest->socket, one poll loop (ring + frame): p50 19.0 us, p99 177.9 us
```
