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


---

# Live Worker Self-Upgrade Cutover Pause (`U5`, `#687` §6 / `#799`)

Committed, reproducible optimized benchmark comparing three worker live-upgrade cutover mechanisms at **1, 16, and 64 live file descriptors** (1 `TcpListener` + `N - 1` connected `UnixStream` warden control channels) in the same binary and same run:

1. **`scm_rights_side_by_side`**: `send_handover` / `recv_handover` + `HandoverAck` over `AF_UNIX` `SCM_RIGHTS` (`rustix`, `#![forbid(unsafe_code)]`) with in-band binary `HandoverEnvelope`.
2. **`fdstore_file_plus_scm`**: atomic state file (`fs::write` + `fs::rename`) + `SCM_RIGHTS` FD transfer + standby state-file `fs::read`/decode + `HandoverAck`.
3. **`state_file_plus_rebind`**: cold state-file serialize + listener drop/rebind + control-channel re-establish (baseline without FD passing).

## Command

```sh
cargo bench -p rvisor-worker --bench live_upgrade_cutover
```

Benchmark source: [`benches/live_upgrade_cutover.rs`](benches/live_upgrade_cutover.rs) (`harness = false`, `#![forbid(unsafe_code)]`, `warmup = 20`, `iters = 200` per arm per FD count).

## Run — Linux 6.18.58 (3 consecutive trials)

- **Commit:** recorded in the same commit that introduces `benches/live_upgrade_cutover.rs` on branch `control-worker-live-upgrade-687` (parent `9e836b29`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `bench` (`--release` optimized)
- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D` (16 cores / 32 threads), 78 GiB RAM
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`)

### Summary & Spread Across 3 Trials (`N = 200` per arm)

| Mechanism & Live FDs | Trial 1 (p50 / p95 / p99) | Trial 2 (p50 / p95 / p99) | Trial 3 (p50 / p95 / p99) | p50 Spread |
|---|---:|---:|---:|---:|
| `scm_rights_side_by_side` (`fds=1`) | 58.7 / 114.7 / 184.1 µs | 42.1 / 92.3 / 113.1 µs | 47.9 / 99.5 / 151.9 µs | **42.1–58.7 µs** |
| `fdstore_file_plus_scm` (`fds=1`) | 181.1 / 226.3 / 242.6 µs | 194.5 / 286.5 / 339.5 µs | 204.4 / 259.3 / 309.4 µs | 181.1–204.4 µs |
| `state_file_plus_rebind` (`fds=1`) | 120.6 / 217.5 / 308.1 µs | 130.5 / 206.6 / 272.3 µs | 129.9 / 197.4 / 261.1 µs | 120.6–130.5 µs |
| `scm_rights_side_by_side` (`fds=16`) | 66.4 / 92.2 / 105.8 µs | 65.8 / 96.2 / 108.9 µs | 67.6 / 103.7 / 151.1 µs | **65.8–67.6 µs** |
| `fdstore_file_plus_scm` (`fds=16`) | 192.5 / 246.1 / 377.9 µs | 191.2 / 242.2 / 341.6 µs | 205.7 / 258.2 / 338.8 µs | 191.2–205.7 µs |
| `state_file_plus_rebind` (`fds=16`) | 159.0 / 223.9 / 246.0 µs | 163.3 / 216.0 / 246.1 µs | 161.3 / 210.0 / 255.5 µs | 159.0–163.3 µs |
| `scm_rights_side_by_side` (`fds=64`) | 80.6 / 126.4 / 163.4 µs | 79.9 / 132.6 / 189.5 µs | 98.6 / 168.1 / 238.1 µs | **79.9–98.6 µs** |
| `fdstore_file_plus_scm` (`fds=64`) | 208.5 / 269.2 / 393.9 µs | 202.6 / 254.6 / 347.0 µs | 226.2 / 298.2 / 376.7 µs | 202.6–226.2 µs |
| `state_file_plus_rebind` (`fds=64`) | 507.9 / 577.4 / 1742.1 µs | 573.1 / 642.8 / 1333.7 µs | 522.9 / 580.3 / 1683.5 µs | 507.9–573.1 µs |

### Raw Output (Verbatim)

```text
--- Trial 1 ---
=== rvisor-worker Live Upgrade Cutover Pause Benchmark (warmup=20, iters=200) ===
scm_rights_side_by_side  fds= 1 (N=200): p50=   58.7 us  p95=  114.7 us  p99=  184.1 us  mean=   64.7 us
fdstore_file_plus_scm    fds= 1 (N=200): p50=  181.1 us  p95=  226.3 us  p99=  242.6 us  mean=  187.6 us
state_file_plus_rebind   fds= 1 (N=200): p50=  120.6 us  p95=  217.5 us  p99=  308.1 us  mean=  135.9 us
scm_rights_side_by_side  fds=16 (N=200): p50=   66.4 us  p95=   92.2 us  p99=  105.8 us  mean=   67.6 us
fdstore_file_plus_scm    fds=16 (N=200): p50=  192.5 us  p95=  246.1 us  p99=  377.9 us  mean=  204.2 us
state_file_plus_rebind   fds=16 (N=200): p50=  159.0 us  p95=  223.9 us  p99=  246.0 us  mean=  171.5 us
scm_rights_side_by_side  fds=64 (N=200): p50=   80.6 us  p95=  126.4 us  p99=  163.4 us  mean=  103.1 us
fdstore_file_plus_scm    fds=64 (N=200): p50=  208.5 us  p95=  269.2 us  p99=  393.9 us  mean=  220.3 us
state_file_plus_rebind   fds=64 (N=200): p50=  507.9 us  p95=  577.4 us  p99= 1742.1 us  mean=  549.7 us
--- Trial 2 ---
=== rvisor-worker Live Upgrade Cutover Pause Benchmark (warmup=20, iters=200) ===
scm_rights_side_by_side  fds= 1 (N=200): p50=   42.1 us  p95=   92.3 us  p99=  113.1 us  mean=   44.9 us
fdstore_file_plus_scm    fds= 1 (N=200): p50=  194.5 us  p95=  286.5 us  p99=  339.5 us  mean=  204.7 us
state_file_plus_rebind   fds= 1 (N=200): p50=  130.5 us  p95=  206.6 us  p99=  272.3 us  mean=  127.6 us
scm_rights_side_by_side  fds=16 (N=200): p50=   65.8 us  p95=   96.2 us  p99=  108.9 us  mean=   64.9 us
fdstore_file_plus_scm    fds=16 (N=200): p50=  191.2 us  p95=  242.2 us  p99=  341.6 us  mean=  200.3 us
state_file_plus_rebind   fds=16 (N=200): p50=  163.3 us  p95=  216.0 us  p99=  246.1 us  mean=  173.1 us
scm_rights_side_by_side  fds=64 (N=200): p50=   79.9 us  p95=  132.6 us  p99=  189.5 us  mean=   90.2 us
fdstore_file_plus_scm    fds=64 (N=200): p50=  202.6 us  p95=  254.6 us  p99=  347.0 us  mean=  212.4 us
state_file_plus_rebind   fds=64 (N=200): p50=  573.1 us  p95=  642.8 us  p99= 1333.7 us  mean=  609.5 us
--- Trial 3 ---
=== rvisor-worker Live Upgrade Cutover Pause Benchmark (warmup=20, iters=200) ===
scm_rights_side_by_side  fds= 1 (N=200): p50=   47.9 us  p95=   99.5 us  p99=  151.9 us  mean=   59.3 us
fdstore_file_plus_scm    fds= 1 (N=200): p50=  204.4 us  p95=  259.3 us  p99=  309.4 us  mean=  211.5 us
state_file_plus_rebind   fds= 1 (N=200): p50=  129.9 us  p95=  197.4 us  p99=  261.1 us  mean=  134.8 us
scm_rights_side_by_side  fds=16 (N=200): p50=   67.6 us  p95=  103.7 us  p99=  151.1 us  mean=   70.5 us
fdstore_file_plus_scm    fds=16 (N=200): p50=  205.7 us  p95=  258.2 us  p99=  338.8 us  mean=  209.3 us
state_file_plus_rebind   fds=16 (N=200): p50=  161.3 us  p95=  210.0 us  p99=  255.5 us  mean=  172.0 us
scm_rights_side_by_side  fds=64 (N=200): p50=   98.6 us  p95=  168.1 us  p99=  238.1 us  mean=  111.6 us
fdstore_file_plus_scm    fds=64 (N=200): p50=  226.2 us  p95=  298.2 us  p99=  376.7 us  mean=  230.0 us
state_file_plus_rebind   fds=64 (N=200): p50=  522.9 us  p95=  580.3 us  p99= 1683.5 us  mean=  558.2 us
```

### Decision Settled: Side-by-Side `AF_UNIX` `SCM_RIGHTS` Handover

1. **Sub-100 µs cutover with zero dropped connections:** In-band binary `HandoverEnvelope` + `SCM_RIGHTS` + `HandoverAck` completes in **42.1–58.7 µs** (1 FD), **65.8–67.6 µs** (16 FDs), and **79.9–98.6 µs** (64 FDs) at p50, with **163.4–238.1 µs** p99 at 64 FDs.
2. **2.3–4.6× faster than disk-staged `fdstore_file_plus_scm`:** Avoiding `fs::write` + `fs::rename` + `fs::read` on the critical path saves ~125–150 µs at every FD count (`79.9–98.6 µs` vs `202.6–226.2 µs` at 64 FDs; spreads are completely disjoint).
3. **5.3–7.2× faster than cold `state_file_plus_rebind` at 64 FDs (and zero connection drops):** Cold listener drop/rebind + channel re-establishment takes `507.9–573.1 µs` p50 (`1,333.7–1,742.1 µs` p99) at 64 FDs and briefly drops the listening socket, whereas `scm_rights_side_by_side` preserves the kernel accept queue and every live warden control socket across cutover with atomic `HandoverAck` rollback on standby failure.

### Not Measured on This Host

- Bare-metal Linux and `arm64` Linux `SCM_RIGHTS` scaling (measurements ran on `x86_64` Linux `6.18.58.1` under WSL2).
- Multi-batch (> 64 FDs) cutover latency under active high-QPS TCP accept load.

---

# Per-Job Cgroup Sampling and Bounded Job Series (`job_series`)

Committed, reproducible optimized benchmark measuring held-FD per-round cgroup telemetry sampling (`JobSeriesStore::collect_due_fds` + `CgroupSeriesFds::sample_with_buf` reading `memory.current`, `memory.peak` + per-FD `"1"` reset, and `cpu.stat` `usage_usec` via `pread`/`pwrite` into a 1 KiB stack buffer), steady-state `JobSeriesStore::record_samples_batch` append, immediate halving at `SERIES_MAX_POINTS` (720 → 360), computed resident memory per live attempt at 720-slot capacity (including held `Arc<CgroupSeriesFds>`), and full-range 719-point `JobSeriesStore::read` (maximum live series length before halving) at **100, 1,000, and 5,000 live attempts**.

## Command

```sh
cargo bench -p rvisor-worker --bench job_series
```

Benchmark source: [`benches/job_series.rs`](benches/job_series.rs) (`harness = false`, `#![forbid(unsafe_code)]`; optional `RVISOR_SERIES_INTERVAL_MS` overrides `SERIES_POINT_INTERVAL`).

## Run — Linux 7.0.0 (3 consecutive runs)

- **Commit:** `5460b1d6cb3981f214fa6659390fa0daa48bb2d0` (`5460b1d6`, branch `control/worker-job-series`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `bench` (`--release` optimized)
- **Machine:** `x86_64`, `Intel(R) Xeon(R) 6975P-C` (96 on-line cores, 1 thread per core), 743 GiB RAM, KVM full virtualization
- **OS / Kernel:** Linux `7.0.0-1017-aws` (`x86_64`); temporary directory on `ext4`

> **Caveats:** Fake cgroup directories live as regular files on `ext4` in a fresh temporary directory, not real Linux cgroupfs, so `sample_p50` is a lower bound (real cgroupfs `cpu.stat` reads trigger kernel rstat flushes and cgroup locks). Resident memory per attempt (`mem_per_att`) is computed from container capacities and struct sizes (excluding allocator metadata).

### Summary & Spread Across 3 Runs

| Metric | Run 1 | Run 2 | Run 3 | Min–Max Spread |
|---|---:|---:|---:|---:|
| Single halving (720 → 360 via 720th `record_sample`, p50 / p99) | 0.75 / 0.81 µs | 0.75 / 0.81 µs | 0.76 / 0.82 µs | **0.75–0.76 / 0.81–0.82 µs** |
| 100 attempts: sample round p50 (fake `ext4` files) | 0.14 ms | 0.17 ms | 0.15 ms | **0.14–0.17 ms** |
| 100 attempts: append round p50 | 2.31 µs | 2.40 µs | 2.26 µs | **2.26–2.40 µs** |
| 100 attempts: halve all 100 in one round | 65.73 µs | 98.02 µs | 63.38 µs | **63.38–98.02 µs** |
| 100 attempts: full 719-pt `read` p50 / p99 | 0.80 / 1.12 µs | 0.90 / 4.35 µs | 0.79 / 0.98 µs | **0.79–0.90 / 0.98–4.35 µs** |
| 100 attempts: computed memory / live attempt (720-slot cap) | 23,275 B | 23,275 B | 23,275 B | **23,275 B** (22.73 KiB) |
| 1,000 attempts: sample round p50 (fake `ext4` files) | 3.08 ms | 3.40 ms | 3.34 ms | **3.08–3.40 ms** |
| 1,000 attempts: append round p50 | 31.42 µs | 31.42 µs | 31.65 µs | **31.42–31.65 µs** |
| 1,000 attempts: halve all 1,000 in one round | 837.55 µs | 821.32 µs | 827.94 µs | **821.32–837.55 µs** |
| 1,000 attempts: full 719-pt `read` p50 / p99 | 1.27 / 1.74 µs | 1.19 / 1.62 µs | 1.18 / 1.59 µs | **1.18–1.27 / 1.59–1.74 µs** |
| 1,000 attempts: computed memory / live attempt (720-slot cap) | 23,399 B | 23,399 B | 23,399 B | **23,399 B** (22.85 KiB) |
| 5,000 attempts: sample round p50 (fake `ext4` files) | 22.37 ms | 34.79 ms | 68.01 ms | **22.37–68.01 ms** |
| 5,000 attempts: append round p50 | 432.76 µs | 458.72 µs | 503.09 µs | **432.76–503.09 µs** |
| 5,000 attempts: halve all 5,000 in one round | 6,732.27 µs | 7,013.18 µs | 7,434.72 µs | **6.73–7.43 ms** |
| 5,000 attempts: full 719-pt `read` p50 / p99 | 1.66 / 2.25 µs | 1.81 / 2.50 µs | 1.90 / 2.54 µs | **1.66–1.90 / 2.25–2.54 µs** |
| 5,000 attempts: computed memory / live attempt (720-slot cap) | 23,333 B | 23,333 B | 23,333 B | **23,333 B** (22.79 KiB) |

### Raw Output (Verbatim)

```text
--- Run 1 ---
=== rvisor-worker JobSeriesStore & held-FD cgroup sampling benchmark ===
note: fake cgroup files live in a fresh temp dir (tmpfs or disk, not real cgroupfs); sample-round read times are a lower bound.
note: resident memory per attempt is computed from container capacities and struct sizes (excluding allocator metadata); each live attempt holds 3 cgroup descriptors.
single_halve (720 -> 360 points, N=1000): p50=0.75 us  p99=0.81 us  mean=0.77 us
attempts   sample_p50(ms)   append_p50(us)    halve_all(us)  read719_p50(us)    read719_p99(us)     mem_per_att(B)
100                  0.14             2.31            65.73             0.80               1.12              23275
1000                 3.08            31.42           837.55             1.27               1.74              23399
5000                22.37           432.76          6732.27             1.66               2.25              23333
--- Run 2 ---
=== rvisor-worker JobSeriesStore & held-FD cgroup sampling benchmark ===
note: fake cgroup files live in a fresh temp dir (tmpfs or disk, not real cgroupfs); sample-round read times are a lower bound.
note: resident memory per attempt is computed from container capacities and struct sizes (excluding allocator metadata); each live attempt holds 3 cgroup descriptors.
single_halve (720 -> 360 points, N=1000): p50=0.75 us  p99=0.81 us  mean=0.76 us
attempts   sample_p50(ms)   append_p50(us)    halve_all(us)  read719_p50(us)    read719_p99(us)     mem_per_att(B)
100                  0.17             2.40            98.02             0.90               4.35              23275
1000                 3.40            31.42           821.32             1.19               1.62              23399
5000                34.79           458.72          7013.18             1.81               2.50              23333
--- Run 3 ---
=== rvisor-worker JobSeriesStore & held-FD cgroup sampling benchmark ===
note: fake cgroup files live in a fresh temp dir (tmpfs or disk, not real cgroupfs); sample-round read times are a lower bound.
note: resident memory per attempt is computed from container capacities and struct sizes (excluding allocator metadata); each live attempt holds 3 cgroup descriptors.
single_halve (720 -> 360 points, N=1000): p50=0.76 us  p99=0.82 us  mean=0.78 us
attempts   sample_p50(ms)   append_p50(us)    halve_all(us)  read719_p50(us)    read719_p99(us)     mem_per_att(B)
100                  0.15             2.26            63.38             0.79               0.98              23275
1000                 3.34            31.65           827.94             1.18               1.59              23399
5000                68.01           503.09          7434.72             1.90               2.54              23333
```

### Decision Settled

1. **Cost per second of series sampling at the 10 s `SERIES_POINT_INTERVAL` cadence (fake `ext4` files, lower bound for real cgroupfs):**
   - **100 live attempts:** **0.014–0.017 ms/s** (`0.14–0.17 ms` sample round + `2.26–2.40 µs` append every 10 s).
   - **1,000 live attempts:** **0.31–0.34 ms/s** (`3.08–3.40 ms` sample round + `31.42–31.65 µs` append every 10 s).
   - **5,000 live attempts:** **2.28–6.85 ms/s** (`22.37–68.01 ms` sample round + `432.76–503.09 µs` append every 10 s).
   Holding up to three cgroup descriptors (`memory.current`, `memory.peak`, `cpu.stat`) per live attempt in `JobSeriesStore`, sampling via `pread`/`pwrite` at offset 0 into a 1 KiB stack buffer, and sampling on a fixed grid once per `SERIES_POINT_INTERVAL` (10 s, doubling on halving) keeps steady-state sampling overhead to a few milliseconds per second at 5,000 live attempts while preserving per-descriptor Linux 6.12+ `memory.peak` interval resets.
2. **Memory and descriptor footprint per attempt:**
   - **Computed resident memory:** **23,275–23,399 B** (~22.8 KiB) per live attempt at full 720-slot capacity (`23,040 B` across the four `Vec<u64>` columns, `HashMap` bucket overhead, and the live `Arc<CgroupSeriesFds>` heap allocation; excluding allocator metadata), i.e. ~111 MiB for 5,000 live attempts and at most ~91 MiB for `SERIES_MAX_EXITED = 4096` exited attempts.
   - **Descriptors:** 3 open FDs per live attempt (2 when `memory.peak` is absent or read-only), or 15,000 FDs at 5,000 live attempts — dropped outside the store write lock on exit/teardown (exited retention holds 0 FDs) and well within the worker's `raise_nofile_soft_limit_to_hard()` limit (`524,288` on this host).
3. **In-memory operations remain negligible:** Single halving (720th `record_sample`, 720 → 360) takes **0.75–0.76 µs** p50; simultaneous halving of all 5,000 attempts takes **6.73–7.43 ms**; full-range 719-point `read` takes **1.66–1.90 µs** p50 (**2.25–2.54 µs** p99) at 5,000 live attempts.

### Not Measured on This Host

- Real Linux cgroupfs (`/sys/fs/cgroup`) virtual file read and `cpu.stat` rstat flush latency at 5,000 concurrent cgroups (fake regular files on `ext4` are a lower bound for real cgroupfs).
- Concurrent multi-reader contention against the sampler thread under live dashboard traffic.

---

# Two-Phase Live Worker Handover Latency (`#2586`)

Committed benchmark measuring real end-to-end two-phase active <-> standby handover latency (`WorkerUpgradeCoordinator::execute_handover_with_net` + `StandbyHandoverSession::{prepare, accept_and_commit}` + live `WorkerNet` / `StandbyWorkerNet` with `SharedMemNicPort` rings) across **0, 4, 16, and 64 live sandboxes**.

## Command

```sh
cargo bench -p rvisor-worker --bench live_upgrade_handover
```

Benchmark source: [`benches/live_upgrade_handover.rs`](benches/live_upgrade_handover.rs) (`harness = false`, `#![forbid(unsafe_code)]`, `warmup = 5`, `iters = 30` per sandbox count).

## Run — Linux 6.18.58 (`x86_64`)

- **Commit:** `122e234bf` (branch `control/w3a-d9-handover-2586`, clean working tree)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `bench` (`--release` optimized)
- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D 16-Core Processor` (16 cores / 32 threads), 78 GiB RAM
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`)

### Summary

| Live Sandboxes | `standby_prepare` p50 / p99 | `standby_commit` p50 / p99 | `total_handover` p50 / p99 (mean) |
|---:|---:|---:|---:|
| 0 | 77.7 µs / 119.8 µs | 191.4 µs / 221.3 µs | **246.7 µs / 297.3 µs** (258.3 µs) |
| 4 | 117.9 µs / 202.9 µs | 271.1 µs / 321.3 µs | **344.7 µs / 449.0 µs** (357.8 µs) |
| 16 | 266.4 µs / 315.7 µs | 440.4 µs / 502.2 µs | **620.1 µs / 695.3 µs** (628.7 µs) |
| 64 | 901.7 µs / 1,367.1 µs | 1,082.2 µs / 1,439.8 µs | **1,781.0 µs / 2,269.0 µs** (1,838.9 µs) |

### Raw Output (Verbatim)

```text
=== rvisor-worker Two-Phase Live Handover Benchmark (warmup=5, iters=30) ===
total_handover   jobs= 0 (N=30): min=  221.0 us  p50=  246.7 us  p95=  291.8 us  p99=  297.3 us  max=  496.7 us  mean=  258.3 us
standby_prepare  jobs= 0 (N=30): min=   60.2 us  p50=   77.7 us  p95=   95.5 us  p99=  119.8 us  max=  226.5 us  mean=   84.1 us
standby_commit   jobs= 0 (N=30): min=  185.3 us  p50=  191.4 us  p95=  206.8 us  p99=  221.3 us  max=  225.1 us  mean=  194.6 us
total_handover   jobs= 4 (N=30): min=  337.8 us  p50=  344.7 us  p95=  423.1 us  p99=  449.0 us  max=  460.4 us  mean=  357.8 us
standby_prepare  jobs= 4 (N=30): min=  111.8 us  p50=  117.9 us  p95=  154.5 us  p99=  202.9 us  max=  205.9 us  mean=  126.6 us
standby_commit   jobs= 4 (N=30): min=  257.5 us  p50=  271.1 us  p95=  290.0 us  p99=  321.3 us  max=  371.9 us  mean=  277.0 us
total_handover   jobs=16 (N=30): min=  595.2 us  p50=  620.1 us  p95=  687.0 us  p99=  695.3 us  max=  720.9 us  mean=  628.7 us
standby_prepare  jobs=16 (N=30): min=  247.0 us  p50=  266.4 us  p95=  313.9 us  p99=  315.7 us  max=  317.9 us  mean=  272.3 us
standby_commit   jobs=16 (N=30): min=  402.3 us  p50=  440.4 us  p95=  492.3 us  p99=  502.2 us  max=  614.9 us  mean=  442.1 us
total_handover   jobs=64 (N=30): min= 1663.1 us  p50= 1781.0 us  p95= 2163.7 us  p99= 2269.0 us  max= 2462.1 us  mean= 1838.9 us
standby_prepare  jobs=64 (N=30): min=  829.9 us  p50=  901.7 us  p95= 1353.6 us  p99= 1367.1 us  max= 1468.3 us  mean=  977.3 us
standby_commit   jobs=64 (N=30): min=  955.3 us  p50= 1082.2 us  p95= 1250.5 us  p99= 1439.8 us  max= 2776.2 us  mean= 1149.0 us
```

### Decision Settled

Pre-preparing the standby egress uplink (`DeferredEgressReturn` + `prepare_uplink_if_configured`) and pre-spawning the parked `worker-switch` dataplane thread during Phase 1 (`prepare_from_peer`) BEFORE sending `HandoverAck::Accepted` keeps end-to-end two-phase worker handover under **0.62 ms p50** at 16 sandboxes and **1.78 ms p50** at 64 sandboxes (~24 µs marginal cost per sandbox across `prepare` + `commit`), while guaranteeing zero-write rollback if uplink setup or switch thread startup fails before the point of no return.

### Not Measured on This Host

- Bare-metal Linux arm64 handover latency (covered on the integration train).
- Active heavy packet forwarding across live KVM/warden guests during cutover (this benchmark exercises real `WorkerNet` / `StandbyWorkerNet` `SharedMemNicPort` rings and two-phase socket handover without external guest traffic load).

---

## Dataplane Idle Telemetry (`dataplane_idle_telemetry`, Wave 3B D3 / `#2891` + `#3119`)

Measures `TelemetryBatch` build, wire encode, and wire decode latency across `0`, `64`, `512`, and `2,048` active jobs (comparing empty vs populated `job_activity` in the same run), plus `JobActivityTracker::observe_network_frames` throughput.

- **Command:** `cargo bench -p rvisor-worker --bench dataplane_idle_telemetry`
- **Commit:** `cb456561c` (branch `contract/w3b-d3-dataplane-idle-2891`, identical `rvisor-worker` code to tip)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `bench` (`--release` optimized)
- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D 16-Core Processor` (16 cores / 32 threads), 78 GiB RAM, Linux `6.18.58.1-microsoft-standard-WSL2`

### Raw Output (Verbatim)

```text
== rvisor-worker dataplane_idle_telemetry benchmark ==
empty_job_activity     jobs=   0 wire_bytes=   102 | build p50=     30ns p95=     40ns mean=     34ns | encode p50=     70ns p95=     91ns mean=     76ns | decode p50=     40ns p95=     50ns mean=     43ns
empty_job_activity     jobs=  64 wire_bytes=   182 | build p50=     40ns p95=     41ns mean=     39ns | encode p50=     91ns p95=    161ns mean=    242ns | decode p50=     50ns p95=     61ns mean=     53ns
populated_job_activity jobs=  64 wire_bytes=  1334 | build p50=    100ns p95=    101ns mean=     97ns | encode p50=    181ns p95=    201ns mean=    188ns | decode p50=    130ns p95=    140ns mean=    130ns
net_delta_observe      jobs=  64 | p50=   1493ns p95=   1503ns mean=   1537ns
empty_job_activity     jobs= 512 wire_bytes=   182 | build p50=     40ns p95=     41ns mean=     39ns | encode p50=    100ns p95=    120ns mean=    103ns | decode p50=     50ns p95=     61ns mean=     54ns
populated_job_activity jobs= 512 wire_bytes=  9398 | build p50=    481ns p95=    491ns mean=    500ns | encode p50=    802ns p95=   1162ns mean=    886ns | decode p50=    581ns p95=    591ns mean=    579ns
net_delta_observe      jobs= 512 | p50=  14097ns p95=  23234ns mean=  15380ns
empty_job_activity     jobs=2048 wire_bytes=   182 | build p50=     40ns p95=     41ns mean=     39ns | encode p50=    101ns p95=    120ns mean=    103ns | decode p50=     50ns p95=     70ns mean=     55ns
populated_job_activity jobs=2048 wire_bytes= 37046 | build p50=   1944ns p95=   1964ns mean=   1941ns | encode p50=   2896ns p95=   2966ns mean=   2976ns | decode p50=   2234ns p95=   2254ns mean=   2271ns
net_delta_observe      jobs=2048 | p50= 114356ns p95= 145865ns mean= 117115ns
```

### Decision Settled

Carrying compact 18-byte `JobActivitySample` (`JobId` + `last_active_ms`) entries inline on `TelemetryBatch` keeps build + encode + decode total overhead under **0.41 µs** at 64 active sandboxes, **1.86 µs** at 512 sandboxes, and **7.07 µs** at 2,048 sandboxes (~3.5 ns/job), with `net_delta_observe` at **114.4 µs** p50 for 2,048 active jobs (~56 ns/job) — negligible at multi-second telemetry intervals. Not measured here: arm64 Linux (covered by the integration train).
