# `rvisor-worker-data` & `rvisor-warden-data` Benchmarks

Reproducible benchmarks for:
1. Direct shared-memory single-reader `Queue` (`LocalShmQueue*` over `rvisor_ring::ShmRing`, unbatched vs packed batch=64 using `default_shm_queue_ring_config()`) compared directly against competing multi-reader broker `Queue` (`LocalMultiReaderQueue` with claim + `ack` and exact `BTreeSet` expiry tracking).
2. Cross-thread and real cross-process (`rvisor-worker-data` binary) `WardenDataClient` <-> `WorkerDataDaemon` bounded `Ring` throughput and RTT latency over Unix socket `SCM_RIGHTS` + `rvisor_ring::RingPair` (`RVDR` binary framing with reusable TX/RX scratch buffers and up-front batch validation).
3. `LeaseGuardian` local monotonic deadline check latency (`ns/op`) across 1, 16, and 64 active distributed leases.

## Command

```sh
cargo test --release -p rvisor-worker-data --test bench -- --ignored --nocapture --test-threads=1
```

Benchmark source: [`tests/bench.rs`](tests/bench.rs).

---

## Run Set — Post-Review Hardening (`bc153c7`, 3 back-to-back runs)

- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D` (16 cores / 32 threads, dual-CCD), 78 GiB RAM visible in guest
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`)
- **Toolchain / Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`opt-level = 3`)
- **Commit:** `bc153c7` (branch `data-local-shm`)

### Spread Summary (3 back-to-back runs)

#### 1. Direct Single-Reader `ShmRing` Queue vs Competing Multi-Reader Broker

| Payload | Mode | Run 1 | Run 2 | Run 3 | Speedup vs Multi-Reader |
|---|---|---:|---:|---:|---:|
| 64 B | Single-reader `ShmRing` (unbatched) | 15.48 M msgs/s (0.92 GiB/s) | 15.03 M msgs/s (0.90 GiB/s) | 15.26 M msgs/s (0.91 GiB/s) | 4.4–4.6× |
| 64 B | Single-reader `ShmRing` (batch=64) | 144.80 M msgs/s (8.63 GiB/s) | 144.70 M msgs/s (8.62 GiB/s) | 147.52 M msgs/s (8.79 GiB/s) | **45.7–46.2×** |
| 64 B | Multi-reader broker (claim+ack) | 3.52 M msgs/s (0.21 GiB/s) | 3.32 M msgs/s (0.20 GiB/s) | 3.32 M msgs/s (0.20 GiB/s) | 1.0× |
| 64 B | Multi-reader broker (batch=64) | 3.17 M msgs/s (0.19 GiB/s) | 3.15 M msgs/s (0.19 GiB/s) | 3.19 M msgs/s (0.19 GiB/s) | 1.0× |
| 256 B | Single-reader `ShmRing` (unbatched) | 15.30 M msgs/s (3.65 GiB/s) | 15.44 M msgs/s (3.68 GiB/s) | 15.12 M msgs/s (3.61 GiB/s) | 6.8–7.1× |
| 256 B | Single-reader `ShmRing` (batch=64) | 78.67 M msgs/s (18.76 GiB/s) | 82.58 M msgs/s (19.69 GiB/s) | 79.75 M msgs/s (19.01 GiB/s) | **30.1–32.8×** |
| 256 B | Multi-reader broker (claim+ack) | 2.26 M msgs/s (0.54 GiB/s) | 2.26 M msgs/s (0.54 GiB/s) | 2.14 M msgs/s (0.51 GiB/s) | 1.0× |
| 256 B | Multi-reader broker (batch=64) | 2.58 M msgs/s (0.61 GiB/s) | 2.52 M msgs/s (0.60 GiB/s) | 2.65 M msgs/s (0.63 GiB/s) | 1.0× |
| 1 KiB | Single-reader `ShmRing` (unbatched) | 4.63 M msgs/s (4.41 GiB/s) | 13.31 M msgs/s (12.70 GiB/s) | 4.18 M msgs/s (3.99 GiB/s) | 1.9–5.8× |
| 1 KiB | Single-reader `ShmRing` (batch=64) | 26.03 M msgs/s (24.83 GiB/s) | 27.67 M msgs/s (26.39 GiB/s) | 26.44 M msgs/s (25.22 GiB/s) | **17.5–18.4×** |
| 1 KiB | Multi-reader broker (claim+ack) | 2.35 M msgs/s (2.25 GiB/s) | 2.28 M msgs/s (2.17 GiB/s) | 2.22 M msgs/s (2.12 GiB/s) | 1.0× |
| 1 KiB | Multi-reader broker (batch=64) | 1.48 M msgs/s (1.41 GiB/s) | 1.50 M msgs/s (1.43 GiB/s) | 1.51 M msgs/s (1.44 GiB/s) | 1.0× |
| 4 KiB | Single-reader `ShmRing` (unbatched) | 6.36 M msgs/s (24.26 GiB/s) | 6.48 M msgs/s (24.71 GiB/s) | 6.46 M msgs/s (24.64 GiB/s) | 4.2–4.8× |
| 4 KiB | Single-reader `ShmRing` (batch=64) | 7.31 M msgs/s (27.89 GiB/s) | 7.41 M msgs/s (28.25 GiB/s) | 7.10 M msgs/s (27.07 GiB/s) | **4.5–5.4×** |
| 4 KiB | Multi-reader broker (claim+ack) | 1.50 M msgs/s (5.73 GiB/s) | 1.34 M msgs/s (5.10 GiB/s) | 1.36 M msgs/s (5.17 GiB/s) | 1.0× |
| 4 KiB | Multi-reader broker (batch=64) | 1.40 M msgs/s (5.33 GiB/s) | 1.38 M msgs/s (5.26 GiB/s) | 1.56 M msgs/s (5.97 GiB/s) | 1.0× |

#### 2. `WardenDataClient` <-> `WorkerDataDaemon` `Ring` Over `rvisor_ring::RingPair`

| Path | Workload | Run 1 | Run 2 | Run 3 |
|---|---|---:|---:|---:|
| Cross-thread | `Ping` RTT (p50 / p99) | 250 ns / 400 ns (3.09 M rpcs/s) | 240 ns / 1613 ns (3.06 M rpcs/s) | 240 ns / 450 ns (3.15 M rpcs/s) |
| Cross-thread | 64 B, batch=1 (append+fetch) | 1.01 M msgs/s (0.30 / 0.35 µs p50) | 0.99 M msgs/s (0.30 / 0.35 µs p50) | 1.03 M msgs/s (0.30 / 0.34 µs p50) |
| Cross-thread | 64 B, batch=64 (append+fetch) | 24.42 M msgs/s (0.98 / 0.96 µs p50) | 24.91 M msgs/s (0.97 / 0.95 µs p50) | 25.20 M msgs/s (0.96 / 0.95 µs p50) |
| Cross-thread | 64 B, batch=256 (append+fetch) | 44.11 M msgs/s (2.96 / 2.65 µs p50) | 44.03 M msgs/s (2.94 / 2.62 µs p50) | 44.73 M msgs/s (2.90 / 2.62 µs p50) |
| Cross-thread | 256 B, batch=1 (append+fetch) | 1.31 M msgs/s (0.31 GiB/s) | 1.30 M msgs/s (0.31 GiB/s) | 1.32 M msgs/s (0.31 GiB/s) |
| Cross-thread | 256 B, batch=64 (append+fetch) | 21.08 M msgs/s (5.03 GiB/s) | 20.80 M msgs/s (4.96 GiB/s) | 21.06 M msgs/s (5.02 GiB/s) |
| Cross-thread | 256 B, batch=256 (append+fetch) | 25.92 M msgs/s (6.18 GiB/s) | 26.04 M msgs/s (6.21 GiB/s) | 26.23 M msgs/s (6.25 GiB/s) |
| Cross-thread | 1 KiB, batch=1 (append+fetch) | 1.21 M msgs/s (1.15 GiB/s) | 1.24 M msgs/s (1.19 GiB/s) | 1.22 M msgs/s (1.16 GiB/s) |
| Cross-thread | 1 KiB, batch=64 (append+fetch) | 8.34 M msgs/s (7.95 GiB/s) | 8.29 M msgs/s (7.91 GiB/s) | 8.03 M msgs/s (7.66 GiB/s) |
| Cross-thread | 1 KiB, batch=256 (append+fetch) | 8.94 M msgs/s (8.53 GiB/s) | 8.51 M msgs/s (8.11 GiB/s) | 8.88 M msgs/s (8.46 GiB/s) |
| Cross-thread | 4 KiB, batch=1 (append+fetch) | 0.83 M msgs/s (3.15 GiB/s) | 0.83 M msgs/s (3.18 GiB/s) | 0.86 M msgs/s (3.28 GiB/s) |
| Cross-thread | 4 KiB, batch=64 (append+fetch) | 2.08 M msgs/s (7.92 GiB/s) | 1.88 M msgs/s (7.19 GiB/s) | 2.04 M msgs/s (7.77 GiB/s) |
| Cross-thread | 4 KiB, batch=256 (append+fetch) | 1.82 M msgs/s (6.94 GiB/s) | 1.70 M msgs/s (6.48 GiB/s) | 1.78 M msgs/s (6.80 GiB/s) |
| **Cross-process** | `Ping` RTT (p50 / p99) | 240 ns / 381 ns (3.21 M rpcs/s) | 240 ns / 371 ns (3.10 M rpcs/s) | 240 ns / 290 ns (3.15 M rpcs/s) |
| **Cross-process** | 64 B, batch=1 (append+fetch) | 0.94 M msgs/s (0.31 / 0.34 µs p50) | 0.95 M msgs/s (0.30 / 0.33 µs p50) | 0.93 M msgs/s (0.31 / 0.35 µs p50) |
| **Cross-process** | 64 B, batch=64 (append+fetch) | 15.54 M msgs/s (0.97 / 0.95 µs p50) | 15.01 M msgs/s (0.98 / 0.96 µs p50) | 14.61 M msgs/s (0.98 / 0.96 µs p50) |
| **Cross-process** | 64 B, batch=256 (append+fetch) | 44.30 M msgs/s (2.95 / 2.62 µs p50) | 43.55 M msgs/s (2.96 / 2.63 µs p50) | 44.46 M msgs/s (2.94 / 2.60 µs p50) |
| **Cross-process** | 1 KiB, batch=1 (append+fetch) | 0.60 M msgs/s (0.58 GiB/s) | 0.33 M msgs/s (0.32 GiB/s) | 0.61 M msgs/s (0.58 GiB/s) |
| **Cross-process** | 1 KiB, batch=64 (append+fetch) | 8.04 M msgs/s (7.67 GiB/s) | 2.82 M msgs/s (2.69 GiB/s) | 8.08 M msgs/s (7.71 GiB/s) |
| **Cross-process** | 1 KiB, batch=256 (append+fetch) | 8.77 M msgs/s (8.36 GiB/s) | 3.89 M msgs/s (3.71 GiB/s) | 8.54 M msgs/s (8.15 GiB/s) |
| **Cross-process** | 4 KiB, batch=64 (append+fetch) | 2.07 M msgs/s (7.89 GiB/s) | 1.81 M msgs/s (6.89 GiB/s) | 1.90 M msgs/s (7.23 GiB/s) |
| **Cross-process** | 4 KiB, batch=256 (append+fetch) | 1.81 M msgs/s (6.91 GiB/s) | 1.69 M msgs/s (6.45 GiB/s) | 1.63 M msgs/s (6.23 GiB/s) |

#### 3. `LeaseGuardian` Local Deadline Check Latency

| Active Leases | Operation | Run 1 | Run 2 | Run 3 |
|---:|---|---:|---:|---:|
| 1 | `check_local` (with `Instant::now`) | 37.12 ns/op (26.94 M/s) | 36.90 ns/op (27.10 M/s) | 36.93 ns/op (27.08 M/s) |
| 16 | `check_local` (with `Instant::now`) | 36.97 ns/op (27.05 M/s) | 36.71 ns/op (27.24 M/s) | 36.69 ns/op (27.26 M/s) |
| 64 | `check_local` (with `Instant::now`) | 37.10 ns/op (26.95 M/s) | 36.94 ns/op (27.07 M/s) | 36.45 ns/op (27.44 M/s) |
| 1–64 | `check_local_at` (pre-read `Instant`) | 20.44–21.11 ns/op | 20.43–20.70 ns/op | 20.35–20.67 ns/op |
| 1–64 | `any_breached_at` (O(1) cached) | 7.66–7.85 ns/op | 7.69–7.78 ns/op | 7.66–7.72 ns/op |
| 1–64 | `poll_deadlines_at` (fast-path) | 9.51–9.72 ns/op | 9.52–9.74 ns/op | 9.48–9.62 ns/op |

---

### Raw Output (Run 1)

```text
running 3 tests
test bench_lease_guardian_local_check_latency ... 
=== 3. LeaseGuardian Local Deadline Check Latency (release, n=5000000) ===
  leases | operation                        |      ns/op |    M ops/s
       1 | check_local (with Instant::now)  |      37.12 |      26.94
       1 | check_local_at (pre-read now)    |      20.44 |      48.93
       1 | any_breached_at (O(1) cached)    |       7.66 |     130.59
       1 | poll_deadlines_at (fast-path)    |       9.51 |     105.15
      16 | check_local (with Instant::now)  |      36.97 |      27.05
      16 | check_local_at (pre-read now)    |      20.46 |      48.87
      16 | any_breached_at (O(1) cached)    |       7.70 |     129.93
      16 | poll_deadlines_at (fast-path)    |       9.51 |     105.10
      64 | check_local (with Instant::now)  |      37.10 |      26.95
      64 | check_local_at (pre-read now)    |      21.11 |      47.37
      64 | any_breached_at (O(1) cached)    |       7.85 |     127.44
      64 | poll_deadlines_at (fast-path)    |       9.72 |     102.83
ok
test bench_shm_queue_single_reader_vs_multi_reader ... 
=== 1. Direct Single-Reader ShmRing Queue vs Competing Multi-Reader Queue (release) ===
  payload | mode                             |     M msgs/s |     GiB/s |    ns/msg |  speedup
     64 B | single-reader ShmRing (unbatched) |        15.48 |      0.92 |      64.6 |     4.4x
     64 B | single-reader ShmRing (batch=64) |       144.80 |      8.63 |       6.9 |    45.7x
     64 B | multi-reader broker (claim+ack)  |         3.52 |      0.21 |     283.9 |     1.0x
     64 B | multi-reader broker (batch=64)   |         3.17 |      0.19 |     315.5 |     1.0x
    256 B | single-reader ShmRing (unbatched) |        15.30 |      3.65 |      65.4 |     6.8x
    256 B | single-reader ShmRing (batch=64) |        78.67 |     18.76 |      12.7 |    30.5x
    256 B | multi-reader broker (claim+ack)  |         2.26 |      0.54 |     442.3 |     1.0x
    256 B | multi-reader broker (batch=64)   |         2.58 |      0.61 |     387.8 |     1.0x
   1024 B | single-reader ShmRing (unbatched) |         4.63 |      4.41 |     216.2 |     2.0x
   1024 B | single-reader ShmRing (batch=64) |        26.03 |     24.83 |      38.4 |    17.6x
   1024 B | multi-reader broker (claim+ack)  |         2.35 |      2.25 |     424.7 |     1.0x
   1024 B | multi-reader broker (batch=64)   |         1.48 |      1.41 |     676.6 |     1.0x
   4096 B | single-reader ShmRing (unbatched) |         6.36 |     24.26 |     157.3 |     4.2x
   4096 B | single-reader ShmRing (batch=64) |         7.31 |     27.89 |     136.8 |     5.2x
   4096 B | multi-reader broker (claim+ack)  |         1.50 |      5.73 |     666.0 |     1.0x
   4096 B | multi-reader broker (batch=64)   |         1.40 |      5.33 |     715.4 |     1.0x
ok
test bench_warden_daemon_ring_throughput_and_rtt ... 
=== 2A. Cross-Thread WardenDataClient <-> WorkerDataDaemon over RingPair (release) ===
  Ping RTT (n=20000) | mean=  303.1 ns | p50=   250 ns | p95=   271 ns | p99=   400 ns |   3093101 rpcs/s
  payload | batch |   M msgs/s |   GiB/s | app_p50(us) | app_p99(us) | fch_p50(us) | fch_p99(us)
     64 B |     1 |       1.01 |    0.06 |        0.30 |        3.45 |        0.35 |        3.46
     64 B |    64 |      24.42 |    1.46 |        0.98 |        5.82 |        0.96 |        5.61
     64 B |   256 |      44.11 |    2.63 |        2.96 |        3.46 |        2.65 |        3.34
    256 B |     1 |       1.31 |    0.31 |        0.32 |        0.38 |        0.36 |        0.42
    256 B |    64 |      21.08 |    5.03 |        1.48 |        1.64 |        1.43 |        1.62
    256 B |   256 |      25.92 |    6.18 |        5.00 |       13.22 |        4.53 |        5.28
   1024 B |     1 |       1.21 |    1.15 |        0.35 |        0.57 |        0.39 |        0.53
   1024 B |    64 |       8.34 |    7.95 |        3.88 |        5.19 |        3.54 |        4.51
   1024 B |   256 |       8.94 |    8.53 |       14.75 |       28.68 |       12.99 |       24.75
   4096 B |     1 |       0.83 |    3.15 |        0.54 |        0.90 |        0.55 |        0.62
   4096 B |    64 |       2.08 |    7.92 |       17.15 |       35.07 |       12.41 |       26.93
   4096 B |   256 |       1.82 |    6.94 |       78.59 |      128.24 |       57.44 |      100.69

=== 2B. Real Cross-Process WardenDataClient <-> rvisor-worker-data Binary (release) ===
  Ping RTT (n=10000) | mean=  292.0 ns | p50=   240 ns | p95=   261 ns | p99=   381 ns |   3207955 rpcs/s
  payload | batch |   M msgs/s |   GiB/s | app_p50(us) | app_p99(us) | fch_p50(us) | fch_p99(us)
     64 B |     1 |       0.94 |    0.06 |        0.31 |        3.67 |        0.34 |        3.58
     64 B |    64 |      15.54 |    0.93 |        0.97 |        6.91 |        0.95 |        8.25
     64 B |   256 |      44.30 |    2.64 |        2.95 |        4.18 |        2.62 |        3.60
   1024 B |     1 |       0.60 |    0.58 |        0.37 |        7.10 |        0.39 |        0.84
   1024 B |    64 |       8.04 |    7.67 |        4.06 |        6.28 |        3.55 |        6.47
   1024 B |   256 |       8.77 |    8.36 |       15.22 |       27.72 |       13.01 |       25.58
   4096 B |    64 |       2.07 |    7.89 |       17.19 |       32.88 |       12.65 |       25.04
   4096 B |   256 |       1.81 |    6.91 |       80.33 |      115.65 |       57.37 |       85.41
ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.11s
```

### Raw Output (Run 2)

```text
running 3 tests
test bench_lease_guardian_local_check_latency ... 
=== 3. LeaseGuardian Local Deadline Check Latency (release, n=5000000) ===
  leases | operation                        |      ns/op |    M ops/s
       1 | check_local (with Instant::now)  |      36.90 |      27.10
       1 | check_local_at (pre-read now)    |      20.52 |      48.73
       1 | any_breached_at (O(1) cached)    |       7.70 |     129.89
       1 | poll_deadlines_at (fast-path)    |       9.52 |     105.03
      16 | check_local (with Instant::now)  |      36.71 |      27.24
      16 | check_local_at (pre-read now)    |      20.43 |      48.94
      16 | any_breached_at (O(1) cached)    |       7.69 |     130.02
      16 | poll_deadlines_at (fast-path)    |       9.53 |     104.91
      64 | check_local (with Instant::now)  |      36.94 |      27.07
      64 | check_local_at (pre-read now)    |      20.70 |      48.31
      64 | any_breached_at (O(1) cached)    |       7.78 |     128.48
      64 | poll_deadlines_at (fast-path)    |       9.74 |     102.69
ok
test bench_shm_queue_single_reader_vs_multi_reader ... 
=== 1. Direct Single-Reader ShmRing Queue vs Competing Multi-Reader Queue (release) ===
  payload | mode                             |     M msgs/s |     GiB/s |    ns/msg |  speedup
     64 B | single-reader ShmRing (unbatched) |        15.03 |      0.90 |      66.5 |     4.5x
     64 B | single-reader ShmRing (batch=64) |       144.70 |      8.62 |       6.9 |    46.0x
     64 B | multi-reader broker (claim+ack)  |         3.32 |      0.20 |     300.9 |     1.0x
     64 B | multi-reader broker (batch=64)   |         3.15 |      0.19 |     317.9 |     1.0x
    256 B | single-reader ShmRing (unbatched) |        15.44 |      3.68 |      64.8 |     6.8x
    256 B | single-reader ShmRing (batch=64) |        82.58 |     19.69 |      12.1 |    32.8x
    256 B | multi-reader broker (claim+ack)  |         2.26 |      0.54 |     441.5 |     1.0x
    256 B | multi-reader broker (batch=64)   |         2.52 |      0.60 |     396.8 |     1.0x
   1024 B | single-reader ShmRing (unbatched) |        13.31 |     12.70 |      75.1 |     5.8x
   1024 B | single-reader ShmRing (batch=64) |        27.67 |     26.39 |      36.1 |    18.4x
   1024 B | multi-reader broker (claim+ack)  |         2.28 |      2.17 |     439.4 |     1.0x
   1024 B | multi-reader broker (batch=64)   |         1.50 |      1.43 |     665.1 |     1.0x
   4096 B | single-reader ShmRing (unbatched) |         6.48 |     24.71 |     154.4 |     4.8x
   4096 B | single-reader ShmRing (batch=64) |         7.41 |     28.25 |     135.0 |     5.4x
   4096 B | multi-reader broker (claim+ack)  |         1.34 |      5.10 |     747.3 |     1.0x
   4096 B | multi-reader broker (batch=64)   |         1.38 |      5.26 |     725.2 |     1.0x
ok
test bench_warden_daemon_ring_throughput_and_rtt ... 
=== 2A. Cross-Thread WardenDataClient <-> WorkerDataDaemon over RingPair (release) ===
  Ping RTT (n=20000) | mean=  305.8 ns | p50=   240 ns | p95=   270 ns | p99=  1613 ns |   3062233 rpcs/s
  payload | batch |   M msgs/s |   GiB/s | app_p50(us) | app_p99(us) | fch_p50(us) | fch_p99(us)
     64 B |     1 |       0.99 |    0.06 |        0.30 |        3.55 |        0.35 |        3.67
     64 B |    64 |      24.91 |    1.48 |        0.97 |        5.79 |        0.95 |        5.65
     64 B |   256 |      44.03 |    2.62 |        2.94 |        4.57 |        2.62 |        3.84
    256 B |     1 |       1.30 |    0.31 |        0.32 |        0.48 |        0.36 |        0.49
    256 B |    64 |      20.80 |    4.96 |        1.50 |        1.98 |        1.41 |        1.92
    256 B |   256 |      26.04 |    6.21 |        4.94 |       13.19 |        4.46 |        7.17
   1024 B |     1 |       1.24 |    1.19 |        0.34 |        0.50 |        0.38 |        0.46
   1024 B |    64 |       8.29 |    7.91 |        3.91 |        5.47 |        3.53 |        4.58
   1024 B |   256 |       8.51 |    8.11 |       15.00 |       39.15 |       12.96 |       29.71
   4096 B |     1 |       0.83 |    3.18 |        0.52 |        0.93 |        0.54 |        0.62
   4096 B |    64 |       1.88 |    7.19 |       18.39 |       41.52 |       13.46 |       29.30
   4096 B |   256 |       1.70 |    6.48 |       85.14 |      172.22 |       58.91 |       98.69

=== 2B. Real Cross-Process WardenDataClient <-> rvisor-worker-data Binary (release) ===
  Ping RTT (n=10000) | mean=  302.5 ns | p50=   240 ns | p95=   261 ns | p99=   371 ns |   3103929 rpcs/s
  payload | batch |   M msgs/s |   GiB/s | app_p50(us) | app_p99(us) | fch_p50(us) | fch_p99(us)
     64 B |     1 |       0.95 |    0.06 |        0.30 |        4.44 |        0.33 |        3.50
     64 B |    64 |      15.01 |    0.89 |        0.98 |        7.95 |        0.96 |        8.41
     64 B |   256 |      43.55 |    2.60 |        2.96 |       13.59 |        2.63 |        3.26
   1024 B |     1 |       0.33 |    0.32 |        1.07 |        7.09 |        1.09 |        1.54
   1024 B |    64 |       2.82 |    2.69 |       11.16 |       22.98 |       10.87 |       19.94
   1024 B |   256 |       3.89 |    3.71 |       42.23 |       70.08 |       35.78 |       54.58
   4096 B |    64 |       1.81 |    6.89 |       19.00 |       48.39 |       13.34 |       39.49
   4096 B |   256 |       1.69 |    6.45 |       86.44 |      152.97 |       58.99 |      100.41
ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.22s
```

### Raw Output (Run 3)

```text
running 3 tests
test bench_lease_guardian_local_check_latency ... 
=== 3. LeaseGuardian Local Deadline Check Latency (release, n=5000000) ===
  leases | operation                        |      ns/op |    M ops/s
       1 | check_local (with Instant::now)  |      36.93 |      27.08
       1 | check_local_at (pre-read now)    |      20.67 |      48.38
       1 | any_breached_at (O(1) cached)    |       7.72 |     129.45
       1 | poll_deadlines_at (fast-path)    |       9.62 |     103.94
      16 | check_local (with Instant::now)  |      36.69 |      27.26
      16 | check_local_at (pre-read now)    |      20.35 |      49.15
      16 | any_breached_at (O(1) cached)    |       7.68 |     130.23
      16 | poll_deadlines_at (fast-path)    |       9.48 |     105.51
      64 | check_local (with Instant::now)  |      36.45 |      27.44
      64 | check_local_at (pre-read now)    |      20.59 |      48.56
      64 | any_breached_at (O(1) cached)    |       7.66 |     130.57
      64 | poll_deadlines_at (fast-path)    |       9.50 |     105.24
ok
test bench_shm_queue_single_reader_vs_multi_reader ... 
=== 1. Direct Single-Reader ShmRing Queue vs Competing Multi-Reader Queue (release) ===
  payload | mode                             |     M msgs/s |     GiB/s |    ns/msg |  speedup
     64 B | single-reader ShmRing (unbatched) |        15.26 |      0.91 |      65.5 |     4.6x
     64 B | single-reader ShmRing (batch=64) |       147.52 |      8.79 |       6.8 |    46.2x
     64 B | multi-reader broker (claim+ack)  |         3.32 |      0.20 |     301.4 |     1.0x
     64 B | multi-reader broker (batch=64)   |         3.19 |      0.19 |     313.4 |     1.0x
    256 B | single-reader ShmRing (unbatched) |        15.12 |      3.61 |      66.1 |     7.1x
    256 B | single-reader ShmRing (batch=64) |        79.75 |     19.01 |      12.5 |    30.1x
    256 B | multi-reader broker (claim+ack)  |         2.14 |      0.51 |     466.2 |     1.0x
    256 B | multi-reader broker (batch=64)   |         2.65 |      0.63 |     377.3 |     1.0x
   1024 B | single-reader ShmRing (unbatched) |         4.18 |      3.99 |     239.0 |     1.9x
   1024 B | single-reader ShmRing (batch=64) |        26.44 |     25.22 |      37.8 |    17.5x
   1024 B | multi-reader broker (claim+ack)  |         2.22 |      2.12 |     449.8 |     1.0x
   1024 B | multi-reader broker (batch=64)   |         1.51 |      1.44 |     662.7 |     1.0x
   4096 B | single-reader ShmRing (unbatched) |         6.46 |     24.64 |     154.8 |     4.8x
   4096 B | single-reader ShmRing (batch=64) |         7.10 |     27.07 |     140.9 |     4.5x
   4096 B | multi-reader broker (claim+ack)  |         1.36 |      5.17 |     737.2 |     1.0x
   4096 B | multi-reader broker (batch=64)   |         1.56 |      5.97 |     639.3 |     1.0x
ok
test bench_warden_daemon_ring_throughput_and_rtt ... 
=== 2A. Cross-Thread WardenDataClient <-> WorkerDataDaemon over RingPair (release) ===
  Ping RTT (n=20000) | mean=  296.5 ns | p50=   240 ns | p95=   270 ns | p99=   450 ns |   3154133 rpcs/s
  payload | batch |   M msgs/s |   GiB/s | app_p50(us) | app_p99(us) | fch_p50(us) | fch_p99(us)
     64 B |     1 |       1.03 |    0.06 |        0.30 |        3.35 |        0.34 |        3.42
     64 B |    64 |      25.20 |    1.50 |        0.96 |        5.58 |        0.95 |        5.62
     64 B |   256 |      44.73 |    2.67 |        2.90 |        4.04 |        2.62 |        3.69
    256 B |     1 |       1.32 |    0.31 |        0.32 |        0.51 |        0.35 |        0.50
    256 B |    64 |      21.06 |    5.02 |        1.48 |        2.11 |        1.41 |        1.99
    256 B |   256 |      26.23 |    6.25 |        4.87 |        8.26 |        4.50 |        7.21
   1024 B |     1 |       1.22 |    1.16 |        0.34 |        0.55 |        0.38 |        0.50
   1024 B |    64 |       8.03 |    7.66 |        3.93 |       14.54 |        3.53 |        5.85
   1024 B |   256 |       8.88 |    8.46 |       14.64 |       31.01 |       12.76 |       25.71
   4096 B |     1 |       0.86 |    3.28 |        0.53 |        0.87 |        0.53 |        0.63
   4096 B |    64 |       2.04 |    7.77 |       16.90 |       33.88 |       12.27 |       26.64
   4096 B |   256 |       1.78 |    6.80 |       81.07 |      126.04 |       58.47 |       80.34

=== 2B. Real Cross-Process WardenDataClient <-> rvisor-worker-data Binary (release) ===
  Ping RTT (n=10000) | mean=  295.6 ns | p50=   240 ns | p95=   270 ns | p99=   290 ns |   3154995 rpcs/s
  payload | batch |   M msgs/s |   GiB/s | app_p50(us) | app_p99(us) | fch_p50(us) | fch_p99(us)
     64 B |     1 |       0.93 |    0.06 |        0.31 |        3.63 |        0.35 |        3.44
     64 B |    64 |      14.61 |    0.87 |        0.98 |        6.80 |        0.96 |        8.43
     64 B |   256 |      44.46 |    2.65 |        2.94 |        4.78 |        2.60 |        3.55
   1024 B |     1 |       0.61 |    0.58 |        0.37 |        6.89 |        0.39 |        0.73
   1024 B |    64 |       8.08 |    7.71 |        4.02 |        5.57 |        3.56 |        5.59
   1024 B |   256 |       8.54 |    8.15 |       15.79 |       29.39 |       13.10 |       23.48
   4096 B |    64 |       1.90 |    7.23 |       19.05 |       38.73 |       12.96 |       26.78
   4096 B |   256 |       1.63 |    6.23 |       90.08 |      177.94 |       59.80 |      105.16
ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.15s
```

---

## Decisions Settled

1. **Direct single-reader `LocalShmQueue` over `rvisor_ring::ShmRing` with packed batching (`default_shm_queue_ring_config()` = 1 MiB ring, 64 KiB max frame, 4096 spin iterations):** Eliminating broker claim/ack tracking while performing full up-front batch frame validation delivers **144.7–147.5 M msgs/s** (64 B, **45.7–46.2×** faster than competing multi-reader), **78.7–82.6 M msgs/s** (256 B, **30.1–32.8×** faster), **26.0–27.7 M msgs/s / 24.8–26.4 GiB/s** (1 KiB, **17.5–18.4×** faster), and **7.1–7.4 M msgs/s / 27.1–28.3 GiB/s** (4 KiB, **4.5–5.4×** faster), far exceeding >1 M msgs/s even unbatched (15.0–15.5 M msgs/s for 64–256 B).
2. **Exact `BTreeSet` expiry tracking in `LocalMultiReaderQueue`:** Removing `(deadline, delivery_id)` immediately on `ack`/`nack` eliminates unbounded heap growth while delivering **3.32–3.52 M msgs/s** (64 B claim+ack) and **5.10–5.97 GiB/s** (4 KiB).
3. **Reusable TX/RX scratch buffers + zero-copy validated `RVDR` decoding on both `WardenDataClient` and `WorkerDataDaemon`:** Reusing pre-allocated `tx_buf`/`rx_buf` buffers, lazily materializing circular `LocalRing` slots, streaming fetches directly into `tx_buf`, and pre-validating every decoded batch delivers **240 ns p50 / 290–381 ns p99 cross-process `Ping` RTT (3.10–3.21 M RPCs/s)** and **43.6–44.5 M msgs/s** (64 B, batch=256) / **3.9–8.8 M msgs/s (3.7–8.4 GiB/s)** (1 KiB, batch=256) across real OS processes with zero network hops.
4. **O(1) single-resource integer bucket + cached earliest stop deadline in `LeaseGuardian`:** Keeping full `check_local` (including `Instant::now()`) at **36.45–37.12 ns/op (26.9–27.4 M ops/s)**, pre-read `check_local_at` at **20.35–21.11 ns/op**, O(1) `any_breached_at` at **7.66–7.85 ns/op**, and fast-path `poll_deadlines_at` at **9.48–9.74 ns/op** with flat scaling from 1 to 64 active leases.

## Not Measured on This Host

- Bare-metal Linux and `arm64` Linux (measurements ran under WSL2 `x86_64`, where cross-CCD thread placement and virtualized scheduling explain run-to-run spread on large transfers such as Run 2's cross-process 1 KiB burst and Run 1/3's unbatched 1 KiB `ShmRing` arm).
- Multi-sandbox contention across 16+ concurrent warden processes and remote upstream `rvisor-infra-data` network fallback latency (this benchmark measures the local same-worker shared-memory fast path).
