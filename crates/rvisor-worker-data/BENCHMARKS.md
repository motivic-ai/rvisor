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

---

## Ring Pre-Sleep Spin Policy (`ring_spin`, Issue #1533)

Benchmark source: [`benches/ring_spin.rs`](benches/ring_spin.rs) (smoke regression test in [`tests/ring_spin_smoke.rs`](tests/ring_spin_smoke.rs)).

Evaluates the three pre-sleep spin bounds across `rvisor-worker-data` and `rvisor-warden-data` (`DEFAULT_DATA_SPIN_ITERS = 1024`, `DEFAULT_WARDEN_SPIN_ITERS = 1024`, `DEFAULT_SHM_QUEUE_SPIN_ITERS = 4096`) plus the forwarded upstream path (`WardenDataClient::upstream_relay`):
- **(a)** Empty-ring spin duration (`RingConsumer::pop_blocking` with nothing arriving, `wake_count() == 0`) at `64`, `256`, `1024`, `4096`, `16384` iterations and `SpinPolicy::Duration` at `5 µs`, `20 µs`, `50 µs` (5 rounds × 250 trials/round).
- **(b)** Local in-memory `WorkerDataDaemon` (`start_in_process`) vs `WardenDataClient::ring_append` (64 B, dedicated pre-warmed `LocalRing` per client) over `rvisor_ring::RingPair`, symmetric (`client = relay`) across `1`, `2`, `8`, and `32` concurrent clients on separate connections plus asymmetric `(client, relay)` checks at `1` and `32` clients (5 interleaved rounds).
- **(c)** Same-worker `LocalShmQueueProducer` / `LocalShmQueueConsumer` blocking `get` with producer pacing at `10 µs`, `100 µs`, `1 ms`, and `10 ms` intervals across all 9 consumer spin policies (5 interleaved rounds).
- **(d)** Forwarded upstream RPC (`OP_UPSTREAM_RELAY`) against an in-process fixed-delay stand-in (`thread::sleep(100 µs)` and `thread::sleep(1 ms)`; stand-in for network RTT to `rvisor-infra-data`, no data service started) across all 9 client spin policies (5 interleaved rounds).
- **Old vs New defaults comparison (`--compare-defaults`):** Interleaved 5-round run comparing old iteration defaults (`1024/1024`, `4096`, `1024` spinning on upstream) directly beside the wired defaults (`20 µs / 20 µs`, `20 µs`, and `20 µs` with `rx = 0` during `WardenDataClient::upstream_relay`).

Thread CPU time is measured via Linux `/proc/self/task/*/sched` (`se.sum_exec_runtime`, nanosecond precision, flushed with `thread::yield_now()` on the client/consumer thread and by waiting for relay session threads to park in state `'S'` before sampling).

### Commands

```sh
# Full 5-round interleaved sweep (a)–(d)
cargo bench -p rvisor-worker-data --bench ring_spin

# Old defaults vs wired new defaults (b)–(d), 5 interleaved rounds
cargo bench -p rvisor-worker-data --bench ring_spin -- --compare-defaults

# Quick smoke check (also run by default `cargo test -p rvisor-worker-data`)
cargo bench -p rvisor-worker-data --bench ring_spin -- --smoke
```

### Environment & Runs

- **Commit:** `this change`
- **Toolchain / Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile (`--release`, optimized)
- **Machine:** `x86_64`, `Intel(R) Xeon(R) Platinum 8488C` (32 physical cores / 64 logical CPUs, 1 socket, 1 NUMA node), 247 GiB RAM, `Linux 7.0.0-1014-aws x86_64` (shared multi-tenant build host; other builds and benchmarks ran concurrently)
- **Runs & Host Load (`uptime` 1m / 5m / 15m):**
  - **Smoke (`--smoke`):** load before `13.63, 7.88, 7.15`, after `12.93, 7.83, 7.14`; wall `3.94s` (includes incremental rebuild; bench runtime `0.58s`), exit `0`.
  - **Full Run 1:** load before `12.06, 7.73, 7.12`, after `9.36, 7.59, 7.09`; wall `32.51s` (bench `32.42s`), exit `0`.
  - **Full Run 2:** load before `8.85, 7.51, 7.07`, after `8.04, 7.51, 7.09`; wall `32.25s` (bench `32.16s`), exit `0`.
  - **Full Run 3:** load before `8.83, 7.68, 7.14`, after `7.63, 7.51, 7.11`; wall `32.56s` (bench `32.47s`), exit `0`.
  - **Compare Defaults (`--compare-defaults`):** load before `6.76, 7.33, 7.05`, after `6.35, 7.22, 7.02`; wall `6.65s` (bench `6.57s`), exit `0`.

### Summary Across 3 Full Runs (15 Rounds Total)

#### (a) Empty-Ring Spin Duration (`Instant::now()` p50 = `22.30–22.92 ns`, amortized `1.39–1.43 ns/iter` at interval `16`)

| Policy | Run 1 p50 [min..max] (µs) | Run 2 p50 [min..max] (µs) | Run 3 p50 [min..max] (µs) | ns/iter (medians) |
|---|---:|---:|---:|---:|
| `iter=64` | 1.23 [1.21..1.27] | 1.21 [1.21..1.53] | 1.20 [1.18..1.23] | 18.67–19.23 |
| `iter=256` | 4.62 [4.55..4.67] | 4.55 [4.47..5.04] | 4.68 [4.59..5.26] | 17.77–18.30 |
| `iter=1024` | 18.03 [17.94..18.59] | 18.23 [17.75..19.12] | 17.96 [17.54..18.51] | 17.54–17.80 |
| `iter=4096` | 71.77 [71.34..73.16] | 71.69 [69.92..75.19] | 71.40 [71.24..72.03] | 17.43–17.52 |
| `iter=16384` | 292.74 [288.41..294.57] | 287.67 [286.77..288.85] | 286.82 [285.69..294.23] | 17.51–17.87 |
| `time=5us` | 5.22 [5.18..5.33] | 5.33 [5.20..5.36] | 5.34 [5.30..5.38] | — |
| `time=20us` | 20.30 [20.23..20.39] | 20.24 [20.18..20.29] | 20.23 [20.18..20.39] | — |
| `time=50us` | 50.23 [50.23..50.25] | 50.22 [50.20..50.24] | 50.23 [50.18..50.26] | — |

#### (b1) Local In-Memory Relay (`RingAppend`, 64 B, Symmetric `client = relay`, Run 1 / Run 2 / Run 3 5-Round Medians)

| Clients | Policy | p50 (µs) | p99 (µs) | p99.9 (µs) | req/s | cli_cpu (µs/req) | rly_cpu (µs/req) |
|---:|---|---:|---:|---:|---:|---:|---:|
| 1 | `iter=0` | 7.23 / 7.07 / 6.98 | 12.95 / 11.38 / 14.06 | 21.39 / 21.81 / 23.17 | 133k / 136k / 137k | 3.85 / 3.72 / 3.70 | 3.83 / 3.83 / 3.75 |
| 1 | `iter=64` | 6.49 / 6.55 / 6.58 | 17.35 / 17.00 / 16.58 | 36.99 / 37.07 / 37.77 | 168k / 170k / 145k | 3.92 / 3.82 / 4.33 | 3.97 / 3.73 / 4.37 |
| 1 | `iter=256` | 0.88 / 0.84 / 0.82 | 2.81 / 2.70 / 2.71 | 15.24 / 11.87 / 13.06 | 898k / 960k / 967k | 1.05 / 1.02 / 0.98 | 1.04 / 1.01 / 0.97 |
| 1 | `iter=1024` | 0.85 / 0.83 / 0.83 | 2.74 / 2.62 / 2.75 | 12.12 / 10.37 / 10.84 | 917k / 948k / 942k | 1.02 / 0.97 / 0.97 | 1.01 / 0.97 / 0.96 |
| 1 | `iter=4096` | 0.88 / 0.82 / 0.85 | 2.74 / 2.62 / 2.68 | 11.51 / 10.87 / 10.91 | 882k / 1019k / 980k | 1.05 / 0.97 / 1.00 | 1.05 / 0.97 / 1.01 |
| 1 | `iter=16384` | 0.83 / 0.88 / 0.88 | 2.66 / 2.68 / 2.67 | 11.28 / 10.49 / 10.17 | 997k / 951k / 992k | 0.99 / 1.02 / 1.01 | 1.03 / 1.07 / 1.06 |
| 1 | `time=5us` | 0.82 / 0.83 / 0.81 | 2.71 / 2.74 / 2.66 | 16.84 / 11.61 / 12.01 | 965k / 976k / 920k | 1.00 / 1.00 / 0.98 | 0.99 / 0.99 / 0.99 |
| 1 | `time=20us` | 0.86 / 0.84 / 0.87 | 2.65 / 2.75 / 2.75 | 11.37 / 10.40 / 11.35 | 922k / 987k / 923k | 1.02 / 0.99 / 1.02 | 1.01 / 0.98 / 1.01 |
| 1 | `time=50us` | 0.82 / 0.84 / 0.90 | 2.64 / 2.71 / 2.67 | 10.39 / 10.85 / 11.08 | 958k / 929k / 939k | 0.98 / 1.01 / 1.04 | 0.98 / 1.01 / 1.04 |
| 32 | `iter=0` | 10.51 / 10.48 / 10.41 | 24.80 / 25.79 / 23.57 | 40.86 / 44.16 / 38.71 | 2.69M / 2.66M / 2.79M | 5.69 / 5.75 / 5.61 | 5.89 / 5.95 / 5.76 |
| 32 | `iter=64` | 10.04 / 10.01 / 9.83 | 24.96 / 25.20 / 23.48 | 48.07 / 48.95 / 43.33 | 2.74M / 2.78M / 2.84M | 7.04 / 6.97 / 6.95 | 7.22 / 7.14 / 7.08 |
| 32 | `iter=256` | 2.79 / 2.55 / 2.67 | **20.44 / 18.94 / 18.58** | 42.17 / 35.08 / 38.88 | 6.58M / 6.78M / 7.03M | 3.65 / 3.31 / 3.46 | 3.83 / 3.45 / 3.58 |
| 32 | `iter=1024` | 2.59 / 2.46 / 2.64 | **10.72 / 10.58 / 10.79** | 23.06 / 24.50 / 22.35 | 6.52M / 6.61M / 7.01M | 3.16 / 3.05 / 3.22 | 3.13 / 3.01 / 3.19 |
| 32 | `iter=4096` | 2.82 / 2.70 / 2.49 | 12.51 / 11.46 / 10.86 | 26.66 / 31.16 / 23.19 | 6.19M / 6.93M / 6.72M | 3.48 / 3.40 / 3.08 | 3.49 / 3.41 / 3.09 |
| 32 | `iter=16384` | 2.52 / 2.67 / 2.59 | 12.44 / 12.04 / 11.05 | 29.79 / 23.29 / 22.30 | 6.43M / 6.69M / 7.11M | 3.30 / 3.38 / 3.23 | 3.49 / 3.56 / 3.39 |
| 32 | `time=5us` | 2.67 / 2.58 / 2.58 | **21.50 / 21.09 / 19.83** | 53.28 / 54.77 / 40.40 | 6.80M / 6.98M / 7.06M | 3.56 / 3.46 / 3.43 | 3.77 / 3.64 / 3.63 |
| 32 | `time=20us` | 2.65 / 2.60 / 2.54 | **11.35 / 11.41 / 11.01** | 24.11 / 30.87 / 22.62 | 6.40M / 6.89M / 6.88M | 3.27 / 3.24 / 3.19 | 3.23 / 3.21 / 3.16 |
| 32 | `time=50us` | 2.74 / 2.51 / 2.52 | 12.63 / 12.46 / 11.00 | 25.22 / 23.02 / 43.55 | 6.48M / 6.81M / 6.28M | 3.50 / 3.31 / 3.17 | 3.49 / 3.30 / 3.16 |

#### (c) Same-Worker `LocalShmQueue` Blocking `get` vs Producer Interval (Run 1 / Run 2 / Run 3 5-Round Medians)

| Interval | Policy | p50 (µs) | p99 (µs) | cons_cpu (µs/msg) | wake_frac |
|---:|---|---:|---:|---:|---:|
| 10 µs | `iter=0` | 3.29 / 3.37 / 3.35 | 24.08 / 23.57 / 22.66 | 3.09 / 2.96 / 2.92 | 0.952–0.961 |
| 10 µs | `time=5us` | 3.05 / 3.29 / 3.26 | 5.40 / 5.99 / 6.51 | 7.08 / 7.31 / 7.29 | 0.991–0.994 |
| 10 µs | `time=20us` | 0.40 / 0.39 / 0.39 | 2.35 / 2.29 / 2.30 | 10.34 / 10.39 / 10.35 | 0.001 |
| 10 µs | `iter=4096` | 0.38 / 0.38 / 0.39 | 2.29 / 2.25 / 2.23 | 10.34 / 10.36 / 10.36 | 0.000 |
| 100 µs | `iter=0` | 7.00 / 7.20 / 7.19 | 269.84 / 296.60 / 272.42 | 3.96 / 4.20 / 4.27 | 0.848–0.903 |
| 100 µs | `time=20us` | 6.95 / 7.23 / 6.99 | 222.00 / 289.40 / 271.87 | **23.07 / 21.16 / 20.99** | 0.823–0.958 |
| 100 µs | `time=50us` | 6.91 / 6.91 / 6.81 | 13.18 / 12.96 / 12.80 | 53.67 / 53.73 / 53.59 | 1.000 |
| 100 µs | `iter=4096` | 6.87 / 6.96 / 6.93 | 12.43 / 12.31 / 12.19 | **77.35 / 79.44 / 76.49** | 0.995–0.998 |
| 100 µs | `iter=16384` | 0.40 / 0.44 / 0.42 | 2.93 / 3.10 / 2.72 | 100.40 / 100.38 / 100.36 | 0.000 |
| 1 ms | `iter=0` | 84.47 / 136.10 / 150.71 | 253.94 / 294.10 / 240.45 | 15.01 / 15.44 / 17.90 | 1.000 |
| 1 ms | `time=20us` | 124.98 / 14.97 / 150.44 | 211.08 / 241.17 / 232.07 | **36.17 / 31.39 / 37.19** | 1.000 |
| 1 ms | `iter=4096` | 123.60 / 135.87 / 148.58 | 214.49 / 256.63 / 235.50 | **93.67 / 89.82 / 90.69** | 1.000 |
| 10 ms | `iter=0` | 132.43 / 156.69 / 142.47 | 230.31 / 308.80 / 235.08 | 20.56 / 19.27 / 19.96 | 1.000 |
| 10 ms | `time=20us` | 142.08 / 154.71 / 168.83 | 254.13 / 239.59 / 227.64 | **41.42 / 39.71 / 40.34** | 1.000 |
| 10 ms | `iter=4096` | 128.96 / 133.21 / 154.97 | 209.14 / 215.85 / 212.99 | **98.43 / 100.40 / 95.53** | 1.000 |

#### (d) Forwarded Upstream RPC (In-Process Fixed-Delay Stand-In, Run 1 / Run 2 / Run 3 5-Round Medians)

| Delay | Policy | p50 (µs) | p99 (µs) | cli_cpu (µs/req) | cli_wake |
|---:|---|---:|---:|---:|---:|
| 100 µs | `iter=0` | 175.77 / 172.17 / 180.98 | 593.54 / 419.82 / 593.67 | **11.30 / 10.97 / 12.17** | 1.000 |
| 100 µs | `time=5us` | 176.48 / 170.74 / 173.13 | 573.38 / 532.40 / 583.32 | 16.64 / 15.52 / 16.97 | 1.000 |
| 100 µs | `iter=1024` | 174.05 / 171.16 / 173.20 | 569.53 / 542.16 / 572.78 | **30.34 / 29.35 / 30.16** | 1.000 |
| 100 µs | `time=20us` | 171.76 / 170.53 / 171.55 | 563.29 / 511.62 / 578.81 | **31.37 / 28.82 / 30.91** | 1.000 |
| 100 µs | `iter=4096` | 173.93 / 169.15 / 174.59 | 615.41 / 200.85 / 594.17 | 87.38 / 81.98 / 86.09 | 1.000 |
| 100 µs | `iter=16384` | 159.44 / 160.22 / 159.03 | 167.78 / 171.62 / 165.53 | 158.59 / 159.85 / 158.23 | 0.000–0.003 |
| 1 ms | `iter=0` | 1351.47 / 1341.78 / 1350.52 | 1541.00 / 1535.92 / 1584.08 | **21.98 / 22.58 / 22.44** | 1.000 |
| 1 ms | `iter=1024` | 1330.70 / 1329.28 / 1361.72 | 1544.24 / 1484.37 / 1542.89 | **41.78 / 41.18 / 41.16** | 1.000 |
| 1 ms | `time=20us` | 1341.65 / 1340.84 / 1373.38 | 1545.67 / 1516.57 / 1615.94 | **42.92 / 42.84 / 42.63** | 1.000 |
| 1 ms | `iter=4096` | 1352.43 / 1343.12 / 1371.34 | 1554.49 / 1526.21 / 1548.94 | 98.93 / 98.46 / 96.87 | 1.000 |
| 1 ms | `iter=16384` | 1350.80 / 1360.14 / 1351.44 | 1522.56 / 1606.84 / 1577.55 | 320.18 / 320.14 / 319.96 | 1.000 |

### Raw Output — Old Defaults vs Wired New Defaults (`--compare-defaults`, 5 Interleaved Rounds)

```text
ring_spin compare-defaults (full, release, rounds=5, cpu_clock=/proc/self/task/*/sched (se.sum_exec_runtime, ns))

--- Compare (b) 5-Round Summary (median [min..max]) ---
  clis | variant        |   p50_us med [min..max] |     p99_us med [min..max] |    p999_us med [min..max] |       req/s med [min..max] |    cli_cpu [min..max] |    rly_cpu [min..max]
     1 | old(1024/1024) |   0.91 [  0.83..  0.96] |    2.90 [   2.87..   2.97] |   10.98 [   9.21.. 190.47] |  917022 [ 661287.. 995231] |  1.07 [ 1.01.. 1.12] |  1.07 [ 1.00.. 1.12]
     1 | new(20us/20us) |   0.88 [  0.85..  0.93] |    2.73 [   2.72..   2.96] |   12.89 [  10.18..  14.99] |  944975 [ 888604.. 990699] |  1.04 [ 0.99.. 1.11] |  1.04 [ 0.98.. 1.10]
     2 | old(1024/1024) |   0.89 [  0.85..  1.00] |    2.86 [   2.78..   3.01] |   12.89 [   9.14..  13.44] | 1774127 [1680278..1853955] |  1.07 [ 1.03.. 1.18] |  1.05 [ 1.02.. 1.17]
     2 | new(20us/20us) |   0.91 [  0.88..  1.02] |    2.92 [   2.78..   3.07] |   13.61 [  12.12.. 283.50] | 1753627 [ 999502..1777003] |  1.09 [ 1.07.. 1.17] |  1.08 [ 1.06.. 1.16]
     8 | old(1024/1024) |   1.11 [  1.02..  1.15] |    3.40 [   3.10..   3.85] |   16.43 [  14.52..  28.12] | 4744150 [3731568..5263795] |  1.35 [ 1.26.. 1.48] |  1.32 [ 1.23.. 1.42]
     8 | new(20us/20us) |   1.09 [  1.03..  1.21] |    3.37 [   3.06..   3.57] |   17.55 [  14.56.. 338.14] | 4941682 [2033741..5267279] |  1.38 [ 1.26.. 1.42] |  1.35 [ 1.24.. 1.40]
    32 | old(1024/1024) |   2.59 [  2.42..  2.81] |   11.48 [  10.75..  17.44] |   43.20 [  24.97..  63.36] | 6605260 [4803882..6995958] |  3.19 [ 3.05.. 3.67] |  3.15 [ 3.03.. 3.64]
    32 | new(20us/20us) |   2.55 [  2.16..  2.91] |   11.72 [   9.26..  16.84] |   31.91 [  21.75..  51.16] | 5679518 [5362209..6734169] |  3.16 [ 2.74.. 3.68] |  3.14 [ 2.70.. 3.66]

--- Compare (c) 5-Round Summary (median [min..max]) ---
   intvl_us | variant        |     p50_us med [min..max] |     p99_us med [min..max] |   cons_cpu med [min..max] |     wake med [min..max]
         10 | old(iter=4096) |    0.39 [   0.38..   0.41] |    2.37 [   2.15..   2.63] |   10.39 [  10.36..  10.42] | 0.0000 [0.0000..0.0000]
         10 | new(time=20us) |    0.41 [   0.40..   0.48] |    2.36 [   2.29..   2.51] |   10.39 [  10.36..  10.42] | 0.0013 [0.0007..0.0033]
        100 | old(iter=4096) |    6.89 [   6.79..   6.96] |   11.69 [   9.80..  14.22] |   76.82 [  76.33..  78.08] | 0.9975 [0.9975..1.0000]
        100 | new(time=20us) |    6.92 [   6.88..   7.09] |  233.41 [ 141.44.. 244.23] |   22.41 [  21.85..  23.14] | 0.9125 [0.8875..0.9775]
       1000 | old(iter=4096) |  123.53 [  14.69.. 144.12] |  253.90 [ 203.05.. 308.37] |   90.96 [  85.14..  92.84] | 1.0000 [1.0000..1.0000]
       1000 | new(time=20us) |  116.00 [  17.23.. 157.31] |  233.28 [ 174.83.. 282.00] |   34.96 [  32.33..  37.00] | 1.0000 [1.0000..1.0000]
      10000 | old(iter=4096) |  157.66 [ 128.79.. 161.01] |  243.11 [ 236.93.. 307.15] |   94.88 [  89.49..  95.86] | 1.0000 [1.0000..1.0000]
      10000 | new(time=20us) |  141.67 [ 123.01.. 172.02] |  204.34 [ 201.32.. 221.74] |   40.63 [  39.28..  42.34] | 1.0000 [1.0000..1.0000]

--- Compare (d) 5-Round Summary (median [min..max]) ---
  delay_us | variant        |       p50_us med [min..max] |       p99_us med [min..max] |    cli_cpu med [min..max] |     wake med [min..max]
       100 | old(iter=1024) |   174.33 [  171.35..  183.32] |   544.58 [  421.67..  624.32] |   29.84 [  27.91..  31.37] | 1.0000 [1.0000..1.0000]
       100 | new(20us,rx=0) |   171.35 [  171.13..  174.07] |   542.74 [  492.78..  596.69] |   10.72 [   9.39..  12.32] | 1.0000 [1.0000..1.0000]
      1000 | old(iter=1024) |  1351.38 [ 1303.55.. 1364.41] |  1545.75 [ 1483.64.. 1657.27] |   41.00 [  39.17..  42.34] | 1.0000 [1.0000..1.0000]
      1000 | new(20us,rx=0) |  1362.58 [ 1279.10.. 1382.62] |  1546.53 [ 1533.91.. 1579.55] |   23.47 [  23.12..  23.64] | 1.0000 [1.0000..1.0000]
ring_spin compare-defaults (full) finished in 6.57s
```

### Raw Output — Full Run 1 Summaries (5 Interleaved Rounds)

```text
  Instant::now() cost: p50=22.30 ns/call (amortized 1.39 ns/iter at interval=16)
--- (a) 5-Round Summary (median [min..max]) ---
  policy     |     p50_us med [min..max] |     p99_us med [min..max] |    ns/iter med [min..max]
  iter=64    |    1.23 [   1.21..   1.27] |    1.24 [   1.22..   1.27] |    19.23 [ 18.89.. 19.86]
  iter=256   |    4.62 [   4.55..   4.67] |    5.89 [   4.64..   6.01] |    18.07 [ 17.77.. 18.25]
  iter=1024  |   18.03 [  17.94..  18.59] |   26.16 [  25.76..  27.87] |    17.60 [ 17.52.. 18.16]
  iter=4096  |   71.77 [  71.34..  73.16] |   85.48 [  84.17..  88.83] |    17.52 [ 17.42.. 17.86]
  iter=16384 |  292.74 [ 288.41.. 294.57] |  339.52 [ 333.86.. 340.39] |    17.87 [ 17.60.. 17.98]
  time=5us   |    5.22 [   5.18..   5.33] |    5.40 [   5.37..   5.43] |                         -
  time=20us  |   20.30 [  20.23..  20.39] |   21.39 [  20.44..  25.39] |                         -
  time=50us  |   50.23 [  50.23..  50.25] |   50.51 [  50.46..  50.55] |                         -
--- (b1) 5-Round Summary (median [min..max]) ---
  clis | policy     |   p50_us med [min..max] |     p99_us med [min..max] |    p999_us med [min..max] |       req/s med [min..max] |    cli_cpu [min..max] |    rly_cpu [min..max]
     1 | iter=0     |   7.23 [  6.70..  7.75] |   12.95 [  11.05..  15.51] |   21.39 [  17.47..  27.38] |  132843 [ 123452.. 142796] |  3.85 [ 3.54.. 4.05] |  3.83 [ 3.57.. 4.25]
     1 | iter=64    |   6.49 [  6.30..  6.60] |   17.35 [  15.88..  21.35] |   36.99 [  35.18..  39.83] |  167500 [ 151542.. 202549] |  3.92 [ 3.39.. 4.31] |  3.97 [ 3.41.. 4.46]
     1 | iter=256   |   0.88 [  0.79..  0.95] |    2.81 [   2.68..   3.82] |   15.24 [  10.38.. 368.14] |  897878 [ 548971.. 940243] |  1.05 [ 0.98.. 1.13] |  1.04 [ 0.96.. 1.13]
     1 | iter=1024  |   0.85 [  0.82..  0.88] |    2.74 [   2.63..   2.84] |   12.12 [  10.62..  14.55] |  916986 [ 785484.. 978902] |  1.02 [ 0.96.. 1.04] |  1.01 [ 0.97.. 1.03]
     1 | iter=4096  |   0.88 [  0.81..  0.95] |    2.74 [   2.71..   2.88] |   11.51 [   9.67.. 347.94] |  881516 [ 583632.. 980451] |  1.05 [ 0.97.. 1.22] |  1.05 [ 0.97.. 1.22]
     1 | iter=16384 |   0.83 [  0.81..  0.96] |    2.66 [   2.41..   2.75] |   11.28 [   9.62..  12.65] |  996745 [ 898973..1015209] |  0.99 [ 0.96.. 1.09] |  1.03 [ 1.01.. 1.14]
     1 | time=5us   |   0.82 [  0.75..  0.85] |    2.71 [   2.55..   2.93] |   16.84 [  10.10.. 245.56] |  965288 [ 668439..1061254] |  1.00 [ 0.90.. 1.04] |  0.99 [ 0.88.. 1.04]
     1 | time=20us  |   0.86 [  0.79..  0.88] |    2.65 [   2.53..   2.72] |   11.37 [  10.37..  15.70] |  921646 [ 812248..1059856] |  1.02 [ 0.93.. 1.05] |  1.01 [ 0.93.. 1.03]
     1 | time=50us  |   0.82 [  0.79..  0.87] |    2.64 [   2.51..   2.86] |   10.39 [   9.55..  12.64] |  958283 [ 870777..1086678] |  0.98 [ 0.93.. 1.01] |  0.98 [ 0.92.. 1.01]
     2 | iter=0     |   6.97 [  6.87..  7.02] |   11.76 [  10.76..  15.68] |   20.49 [  18.07..  38.92] |  269985 [ 266343.. 274362] |  3.69 [ 3.65.. 3.70] |  3.73 [ 3.66.. 3.81]
     2 | iter=64    |   6.81 [  6.57..  7.20] |   16.40 [  12.39..  17.05] |   29.32 [  22.40..  34.75] |  263700 [ 255392.. 320660] |  4.55 [ 3.69.. 4.83] |  4.52 [ 3.67.. 4.91]
     2 | iter=256   |   0.92 [  0.87..  0.96] |    2.94 [   2.79..   3.15] |   13.54 [  12.44.. 348.97] | 1639002 [ 818069..1752159] |  1.09 [ 1.08.. 1.15] |  1.08 [ 1.06.. 1.12]
     2 | iter=1024  |   0.93 [  0.89..  0.95] |    2.86 [   2.79..   2.94] |   11.83 [  11.66..  17.56] | 1701648 [1399044..1754796] |  1.11 [ 1.07.. 1.15] |  1.09 [ 1.06.. 1.13]
     2 | iter=4096  |   0.92 [  0.90..  0.93] |    2.74 [   2.60..   2.79] |   12.05 [  11.43..  13.80] | 1608320 [1493095..1815963] |  1.08 [ 1.08.. 1.11] |  1.08 [ 1.07.. 1.11]
     2 | iter=16384 |   0.89 [  0.84..  0.92] |    2.78 [   2.60..   2.80] |   12.06 [  11.19..  13.54] | 1721538 [1622410..1837325] |  1.10 [ 1.00.. 1.12] |  1.16 [ 1.09.. 1.21]
     2 | time=5us   |   0.91 [  0.89..  0.93] |    2.69 [   2.56..   2.95] |   13.59 [  11.91..  17.20] | 1715394 [1614249..1755805] |  1.08 [ 1.05.. 1.11] |  1.07 [ 1.03.. 1.11]
     2 | time=20us  |   0.92 [  0.88..  0.94] |    2.71 [   2.63..   2.88] |   12.57 [  11.02..  13.32] | 1681419 [1570370..1762181] |  1.07 [ 1.04.. 1.14] |  1.06 [ 1.02.. 1.13]
     2 | time=50us  |   0.92 [  0.89..  0.96] |    2.75 [   2.64..   2.87] |   12.17 [  11.23..  14.02] | 1751244 [1636157..1869950] |  1.08 [ 1.05.. 1.16] |  1.08 [ 1.05.. 1.15]
     8 | iter=0     |   7.29 [  7.18..  7.45] |   17.01 [  15.11..  17.57] |   31.14 [  23.85..  45.31] |  936179 [ 922256..1032662] |  3.91 [ 3.84.. 3.99] |  3.98 [ 3.89.. 4.11]
     8 | iter=64    |   7.30 [  6.90..  7.33] |   17.98 [  17.06..  19.64] |   36.32 [  32.45.. 278.04] | 1021100 [ 860796..1128180] |  4.41 [ 3.82.. 4.51] |  4.53 [ 3.96.. 4.61]
     8 | iter=256   |   1.15 [  1.12..  1.17] |    3.40 [   3.34..   3.87] |   14.57 [  14.19..  25.43] | 5262389 [4048362..5673477] |  1.35 [ 1.33.. 1.43] |  1.32 [ 1.30.. 1.40]
     8 | iter=1024  |   1.12 [  1.11..  1.17] |    3.42 [   3.28..   3.53] |   15.20 [  13.32..  15.79] | 5091609 [4871785..5603149] |  1.36 [ 1.33.. 1.41] |  1.34 [ 1.32.. 1.38]
     8 | iter=4096  |   1.16 [  1.13..  1.17] |    3.30 [   3.26..   3.37] |   13.97 [  13.60..  15.02] | 5305598 [5194101..5537208] |  1.38 [ 1.34.. 1.38] |  1.39 [ 1.36.. 1.40]
     8 | iter=16384 |   1.13 [  1.08..  1.13] |    3.25 [   3.17..   3.37] |   14.43 [  13.66..  19.43] | 5584897 [4793632..5856753] |  1.36 [ 1.31.. 1.42] |  1.53 [ 1.49.. 1.55]
     8 | time=5us   |   1.13 [  1.11..  1.16] |    3.42 [   3.35..   3.54] |   18.44 [  15.02..  25.82] | 5330907 [4666495..5441518] |  1.36 [ 1.34.. 1.38] |  1.34 [ 1.31.. 1.36]
     8 | time=20us  |   1.13 [  1.09..  1.16] |    3.25 [   3.16..   3.53] |   14.37 [  13.10..  16.66] | 5368618 [4500190..5692186] |  1.35 [ 1.30.. 1.41] |  1.33 [ 1.28.. 1.39]
     8 | time=50us  |   1.12 [  1.12..  1.16] |    3.31 [   3.23..   3.47] |   14.36 [  13.50..  17.31] | 5513535 [4961550..5930785] |  1.36 [ 1.32.. 1.39] |  1.35 [ 1.32.. 1.39]
    32 | iter=0     |  10.51 [ 10.44.. 10.55] |   24.80 [  24.46..  26.17] |   40.86 [  36.41..  50.83] | 2686221 [2607597..2751819] |  5.69 [ 5.66.. 5.77] |  5.89 [ 5.86.. 5.94]
    32 | iter=64    |  10.04 [  9.96.. 10.17] |   24.96 [  24.16..  26.19] |   48.07 [  42.83..  53.25] | 2740902 [2716865..2787321] |  7.04 [ 6.93.. 7.10] |  7.22 [ 7.13.. 7.32]
    32 | iter=256   |   2.79 [  2.71..  2.81] |   20.44 [  17.75..  21.93] |   42.17 [  33.35..  52.88] | 6577538 [6535105..6904743] |  3.65 [ 3.46.. 3.75] |  3.83 [ 3.58.. 3.97]
    32 | iter=1024  |   2.59 [  2.29..  2.65] |   10.72 [  10.02..  11.61] |   23.06 [  20.89..  24.09] | 6520470 [5231693..6878646] |  3.16 [ 2.88.. 3.27] |  3.13 [ 2.85.. 3.24]
    32 | iter=4096  |   2.82 [  2.45..  2.91] |   12.51 [  11.63..  12.95] |   26.66 [  22.53.. 207.54] | 6189753 [5979259..6777480] |  3.48 [ 3.16.. 3.61] |  3.49 [ 3.17.. 3.62]
    32 | iter=16384 |   2.52 [  2.28..  2.80] |   12.44 [  11.30..  12.61] |   29.79 [  24.17.. 692.09] | 6425532 [1458359..6590140] |  3.30 [ 3.25.. 3.59] |  3.49 [ 3.46.. 3.79]
    32 | time=5us   |   2.67 [  2.50..  2.74] |   21.50 [  19.80..  23.50] |   53.28 [  39.26..  83.80] | 6804032 [6392155..6930000] |  3.56 [ 3.42.. 3.65] |  3.77 [ 3.56.. 3.85]
    32 | time=20us  |   2.65 [  2.21..  2.86] |   11.35 [  10.10..  14.09] |   24.11 [  21.14..  55.69] | 6403892 [5901980..6653740] |  3.27 [ 2.82.. 3.59] |  3.23 [ 2.79.. 3.58]
    32 | time=50us  |   2.74 [  2.50..  2.95] |   12.63 [  10.81..  13.72] |   25.22 [  23.85.. 112.04] | 6483337 [6233952..6788004] |  3.50 [ 3.15.. 3.71] |  3.49 [ 3.14.. 3.71]
--- (b2) 5-Round Summary (median [min..max]) ---
  clis | pair           |   p50_us med [min..max] |     p99_us med [min..max] |       req/s med [min..max] |    cli_cpu [min..max] |    rly_cpu [min..max]
     1 | c=1024/r=1024  |   0.88 [  0.80..  0.95] |    2.91 [   2.88..   3.11] |  952828 [ 894336..1050613] |  1.05 [ 0.96.. 1.12] |  1.04 [ 0.95.. 1.12]
     1 | c=1024/r=0     |   4.69 [  4.61..  4.94] |    8.49 [   7.16..  10.03] |  202247 [ 186099.. 207856] |  4.92 [ 4.77.. 5.34] |  2.72 [ 2.70.. 2.93]
     1 | c=0/r=1024     |   4.51 [  4.40..  4.60] |    8.29 [   6.69..   9.62] |  218108 [ 202241.. 223383] |  2.57 [ 2.48.. 2.66] |  4.55 [ 4.45.. 4.92]
     1 | c=20us/r=20us  |   0.83 [  0.77..  0.96] |    2.65 [   2.54..   3.04] |  975486 [ 563957..1121763] |  0.98 [ 0.89.. 1.21] |  0.98 [ 0.89.. 1.19]
     1 | c=20us/r=0     |   4.55 [  4.33..  4.70] |    7.24 [   6.69..   8.95] |  213707 [ 203121.. 215185] |  4.64 [ 4.60.. 4.80] |  2.63 [ 2.56.. 2.69]
     1 | c=0/r=20us     |   4.51 [  4.18..  4.77] |    9.73 [   6.96..  10.32] |  190476 [ 183308.. 215136] |  2.62 [ 2.54.. 2.67] |  4.66 [ 4.60.. 4.95]
     1 | c=5us/r=5us    |   0.83 [  0.82..  0.97] |    2.73 [   2.63..   2.87] |  936177 [ 794805.. 985952] |  0.99 [ 0.98.. 1.13] |  0.98 [ 0.97.. 1.12]
     1 | c=5us/r=0      |   4.54 [  4.00..  4.70] |    9.89 [   7.69..  14.99] |  211048 [ 179852.. 226283] |  4.70 [ 4.38.. 4.82] |  2.65 [ 2.61.. 2.71]
    32 | c=1024/r=1024  |   2.61 [  2.31..  2.80] |   11.84 [   9.54..  14.35] | 6314765 [5451936..6792839] |  3.27 [ 2.89.. 3.57] |  3.23 [ 2.84.. 3.53]
    32 | c=1024/r=0     |   6.52 [  6.47..  6.57] |   16.71 [  15.20..  17.95] | 3529321 [3275777..3731836] |  6.73 [ 6.51.. 6.84] |  4.11 [ 4.02.. 4.17]
    32 | c=0/r=1024     |   6.46 [  6.35..  6.49] |   16.52 [  13.84..  17.82] | 3439318 [2935344..3575523] |  4.04 [ 3.98.. 4.05] |  6.79 [ 6.52.. 6.88]
    32 | c=20us/r=20us  |   2.68 [  2.45..  2.73] |   12.31 [  10.65..  22.36] | 6426050 [3329075..6874967] |  3.36 [ 3.08.. 3.47] |  3.33 [ 3.03.. 3.44]
    32 | c=20us/r=0     |   6.53 [  6.38..  6.75] |   16.77 [  13.54..  19.52] | 3177222 [2869808..3513246] |  6.69 [ 6.25.. 7.16] |  4.10 [ 3.89.. 4.28]
    32 | c=0/r=20us     |   6.48 [  6.35..  6.62] |   17.23 [  14.43..  19.15] | 3159864 [2679083..3353908] |  4.12 [ 3.92.. 4.23] |  6.89 [ 6.56.. 7.08]
    32 | c=5us/r=5us    |   2.61 [  2.40..  2.75] |   21.32 [  19.78..  22.02] | 6658891 [6480646..6850364] |  3.52 [ 3.19.. 3.66] |  3.71 [ 3.31.. 3.89]
    32 | c=5us/r=0      |   6.59 [  6.50..  6.75] |   23.07 [  21.02..  30.61] | 4018470 [3426733..4232158] |  6.80 [ 6.38.. 6.90] |  4.29 [ 4.05.. 4.43]
--- (c) 5-Round Summary (median [min..max]) ---
   intvl_us | policy     |     p50_us med [min..max] |     p99_us med [min..max] |   cons_cpu med [min..max] |     wake med [min..max]
         10 | iter=0     |    3.29 [   3.27..   3.57] |   24.08 [  22.32..  29.91] |    3.09 [   2.92..   3.11] | 0.9520 [0.9487..0.9680]
         10 | iter=64    |    3.12 [   3.11..   3.47] |   19.60 [  17.26..  26.56] |    4.10 [   4.03..   4.14] | 0.9613 [0.9527..0.9727]
         10 | iter=256   |    3.13 [   3.06..   3.26] |    5.66 [   5.23..  12.95] |    6.46 [   6.41..   6.69] | 0.9893 [0.9760..0.9907]
         10 | iter=1024  |    0.39 [   0.38..   0.40] |    2.27 [   2.15..   2.30] |   10.35 [  10.32..  10.40] | 0.0007 [0.0000..0.0007]
         10 | iter=4096  |    0.38 [   0.38..   0.40] |    2.29 [   2.16..   2.33] |   10.34 [  10.33..  10.41] | 0.0000 [0.0000..0.0000]
         10 | iter=16384 |    0.38 [   0.37..   0.40] |    2.23 [   2.11..   2.34] |   10.35 [  10.34..  10.40] | 0.0000 [0.0000..0.0000]
         10 | time=5us   |    3.05 [   2.97..   3.35] |    5.40 [   5.22..   8.70] |    7.08 [   7.01..   7.29] | 0.9940 [0.9833..0.9960]
         10 | time=20us  |    0.40 [   0.38..   0.43] |    2.35 [   2.17..   3.39] |   10.34 [  10.33..  10.41] | 0.0013 [0.0007..0.0020]
         10 | time=50us  |    0.38 [   0.37..   0.44] |    2.23 [   2.20..   2.40] |   10.33 [  10.32..  10.42] | 0.0000 [0.0000..0.0000]
        100 | iter=0     |    7.00 [   6.84..  98.30] |  269.84 [ 135.44.. 333.75] |    3.96 [   3.40..   5.52] | 0.9025 [0.5125..0.9850]
        100 | iter=64    |    6.95 [   6.92..   7.05] |  259.28 [ 229.94.. 284.28] |    5.01 [   4.73..   5.05] | 0.8975 [0.8525..0.9500]
        100 | iter=256   |    6.97 [   6.87..   7.07] |  260.31 [ 194.61.. 284.17] |    8.01 [   7.95..   8.11] | 0.9150 [0.8275..0.9675]
        100 | iter=1024  |    6.91 [   6.88..   7.05] |  177.99 [  12.59.. 274.66] |   21.48 [  19.46..  22.11] | 0.9775 [0.8300..1.0000]
        100 | iter=4096  |    6.87 [   6.83..   7.04] |   12.43 [  10.89..  13.15] |   77.35 [  76.29..  78.38] | 0.9975 [0.9875..1.0000]
        100 | iter=16384 |    0.40 [   0.38..   0.46] |    2.93 [   2.73..   3.57] |  100.40 [ 100.34.. 100.41] | 0.0000 [0.0000..0.0000]
        100 | time=5us   |    6.98 [   6.93..   8.01] |  258.11 [ 252.42.. 282.80] |    8.64 [   8.58..   8.80] | 0.9175 [0.7225..0.9425]
        100 | time=20us  |    6.95 [   6.85..   6.97] |  222.00 [ 113.32.. 233.69] |   23.07 [  22.27..  23.21] | 0.9575 [0.9175..0.9825]
        100 | time=50us  |    6.91 [   6.87..   7.03] |   13.18 [  12.06..  14.91] |   53.67 [  53.61..  53.81] | 1.0000 [1.0000..1.0000]
       1000 | iter=0     |   84.47 [  15.33.. 151.49] |  253.94 [ 216.93.. 305.30] |   15.01 [  10.72..  17.99] | 1.0000 [1.0000..1.0000]
       1000 | iter=64    |  118.95 [  24.18.. 141.29] |  231.44 [ 190.52.. 331.00] |   17.10 [  14.26..  18.88] | 1.0000 [1.0000..1.0000]
       1000 | iter=256   |  125.22 [  24.05.. 166.96] |  217.08 [ 193.99.. 260.84] |   21.23 [  17.65..  22.50] | 1.0000 [1.0000..1.0000]
       1000 | iter=1024  |  131.45 [ 107.23.. 159.28] |  296.72 [ 248.40.. 317.39] |   33.18 [  32.11..  36.69] | 1.0000 [1.0000..1.0000]
       1000 | iter=4096  |  123.60 [ 111.33.. 143.41] |  214.49 [ 206.64.. 298.18] |   93.67 [  88.84..  95.92] | 1.0000 [1.0000..1.0000]
       1000 | iter=16384 |  117.63 [  15.63.. 140.72] |  220.37 [ 181.61.. 276.79] |  310.22 [ 303.90.. 316.05] | 1.0000 [1.0000..1.0000]
       1000 | time=5us   |  121.30 [ 117.52.. 159.17] |  260.50 [ 223.82.. 300.41] |   18.88 [  17.78..  22.89] | 1.0000 [1.0000..1.0000]
       1000 | time=20us  |  124.98 [ 121.48.. 157.97] |  211.08 [ 188.13.. 282.58] |   36.17 [  34.19..  41.12] | 1.0000 [1.0000..1.0000]
       1000 | time=50us  |  124.82 [  17.33.. 127.42] |  232.41 [ 186.24.. 290.90] |   67.28 [  62.26..  67.81] | 1.0000 [1.0000..1.0000]
      10000 | iter=0     |  132.43 [  70.13.. 167.73] |  230.31 [ 207.60.. 341.71] |   20.56 [  19.61..  21.15] | 1.0000 [1.0000..1.0000]
      10000 | iter=64    |  140.68 [  33.59.. 164.06] |  191.27 [ 186.48.. 289.03] |   20.68 [  20.42..  23.86] | 1.0000 [1.0000..1.0000]
      10000 | iter=256   |  167.31 [ 124.95.. 211.00] |  248.58 [ 150.95.. 350.28] |   25.62 [  23.76..  26.76] | 1.0000 [1.0000..1.0000]
      10000 | iter=1024  |  144.03 [  64.67.. 162.94] |  249.30 [ 181.34.. 249.96] |   40.29 [  36.90..  42.99] | 1.0000 [1.0000..1.0000]
      10000 | iter=4096  |  128.96 [ 127.16.. 170.82] |  209.14 [ 191.70.. 334.38] |   98.43 [  92.02.. 103.42] | 1.0000 [1.0000..1.0000]
      10000 | iter=16384 |  131.87 [ 130.75.. 159.17] |  213.16 [ 192.94.. 251.57] |  321.66 [ 318.44.. 335.24] | 1.0000 [1.0000..1.0000]
      10000 | time=5us   |  162.47 [ 134.69.. 189.88] |  296.22 [ 189.70.. 320.92] |   26.13 [  25.13..  27.85] | 1.0000 [1.0000..1.0000]
      10000 | time=20us  |  142.08 [  55.33.. 205.82] |  254.13 [ 175.41.. 390.65] |   41.42 [  39.41..  43.14] | 1.0000 [1.0000..1.0000]
      10000 | time=50us  |  131.78 [ 127.34.. 164.13] |  235.43 [ 189.81.. 282.64] |   71.02 [  69.37..  72.29] | 1.0000 [1.0000..1.0000]
--- (d) 5-Round Summary (median [min..max]) ---
  delay_us | policy     |       p50_us med [min..max] |       p99_us med [min..max] |    cli_cpu med [min..max] |     wake med [min..max]
       100 | iter=0     |   175.77 [  171.10..  296.62] |   593.54 [  572.44..  623.82] |   11.30 [  10.46..  15.81] | 1.0000 [1.0000..1.0000]
       100 | iter=64    |   172.74 [  170.34..  177.35] |   568.84 [  532.25..  599.86] |   13.23 [   9.89..  14.48] | 1.0000 [1.0000..1.0000]
       100 | iter=256   |   173.57 [  171.28..  187.98] |   583.72 [  530.61..  612.06] |   15.82 [  15.19..  18.45] | 1.0000 [1.0000..1.0000]
       100 | iter=1024  |   174.05 [  170.93..  179.65] |   569.53 [  558.81..  593.28] |   30.34 [  29.58..  31.21] | 1.0000 [1.0000..1.0000]
       100 | iter=4096  |   173.93 [  170.78..  304.12] |   615.41 [  593.64..  673.31] |   87.38 [  83.14..  88.54] | 1.0000 [1.0000..1.0000]
       100 | iter=16384 |   159.44 [  158.97..  159.70] |   167.78 [  163.68..  170.51] |  158.59 [ 158.10.. 159.58] | 0.0000 [0.0000..0.0033]
       100 | time=5us   |   176.48 [  170.55..  179.54] |   573.38 [  432.04..  612.07] |   16.64 [  13.70..  17.70] | 1.0000 [1.0000..1.0000]
       100 | time=20us  |   171.76 [  170.49..  175.51] |   563.29 [  511.69..  675.49] |   31.37 [  29.20..  33.00] | 1.0000 [1.0000..1.0000]
       100 | time=50us  |   171.52 [  170.63..  296.17] |   556.18 [  476.92..  572.01] |   60.48 [  59.21..  64.91] | 1.0000 [1.0000..1.0000]
      1000 | iter=0     |  1351.47 [ 1320.15.. 1371.35] |  1541.00 [ 1494.76.. 1555.63] |   21.98 [  21.37..  23.47] | 1.0000 [1.0000..1.0000]
      1000 | iter=64    |  1351.20 [ 1296.76.. 1380.82] |  1574.63 [ 1485.98.. 1593.15] |   23.39 [  22.40..  25.35] | 1.0000 [1.0000..1.0000]
      1000 | iter=256   |  1350.81 [ 1340.82.. 1401.33] |  1576.55 [ 1507.58.. 1583.15] |   27.66 [  27.14..  29.01] | 1.0000 [1.0000..1.0000]
      1000 | iter=1024  |  1330.70 [ 1280.08.. 1382.75] |  1544.24 [ 1535.30.. 1616.76] |   41.78 [  41.01..  43.45] | 1.0000 [1.0000..1.0000]
      1000 | iter=4096  |  1352.43 [ 1309.73.. 1370.90] |  1554.49 [ 1501.35.. 1627.45] |   98.93 [  96.15.. 101.19] | 1.0000 [1.0000..1.0000]
      1000 | iter=16384 |  1350.80 [ 1301.48.. 1361.89] |  1522.56 [ 1454.29.. 1618.27] |  320.18 [ 318.82.. 325.98] | 1.0000 [1.0000..1.0000]
      1000 | time=5us   |  1350.84 [ 1300.40.. 1391.75] |  1563.82 [ 1524.55.. 1566.18] |   27.67 [  25.57..  28.12] | 1.0000 [1.0000..1.0000]
      1000 | time=20us  |  1341.65 [ 1299.52.. 1373.77] |  1545.67 [ 1536.43.. 1608.00] |   42.92 [  41.61..  43.20] | 1.0000 [1.0000..1.0000]
      1000 | time=50us  |  1340.58 [ 1269.67.. 1382.00] |  1536.09 [ 1484.82.. 1577.82] |   72.40 [  71.07..  73.09] | 1.0000 [1.0000..1.0000]
ring_spin (full) finished in 32.42s
```

### What Was Decided (and What Was Not)

1. **Both relay-ring defaults move to a `20 µs` time bound (`DEFAULT_DATA_SPIN_BUDGET = 20 µs`, `DEFAULT_WARDEN_SPIN_BUDGET = 20 µs`, via `SpinPolicy::Duration`):**
   - Part (b2) shows both client and relay must spin on local in-memory RPCs: setting either side to `0` cuts 1-client throughput 4.6× (`~950k` → `~210k req/s`) and 32-client throughput ~2× (`~6.4M` → `~3.3M req/s`) while increasing combined CPU per request (`~2.0` → `~7.3 µs` at 1 client; `~6.6` → `~10.8 µs` at 32 clients).
   - At 32 concurrent clients (64 active threads), `time=5us` / `iter=256` regress `p99` cleanly beyond the spread across all 15 rounds (`18.58–21.50 µs` [min `17.69 µs`] vs `10.58–11.41 µs` [max `14.09 µs`] for `iter=1024` / `time=20us`). Budgets above `20 µs` (`time=50us`, `iter=4096`, `iter=16384`) show no improvement over `20 µs` (all spreads overlap) and `iter=16384` risks throughput collapse under host contention.
   - On this Xeon host, `iter=1024` (`~18 µs`) and `time=20us` (`~20.3 µs`) overlap completely on (b1), (b2), and `--compare-defaults` (nothing is decided on x86_64 speed alone between them). Moving to `SpinPolicy::Duration(20 µs)` keeps the exact same budget on x86_64 with zero measurable overhead (`Instant::now()` amortized `1.4 ns/iter`) while preventing ARM64 (`YIELD` ≈ `1–2 ns/iter`, where `1024` iterations is only `~1–2 µs`) from falling off the `iter=64` (`1.2 µs`) cliff.
2. **Same-worker `LocalShmQueue` moves from `4096` iterations (`~71 µs` on Xeon) to a `20 µs` time bound (`DEFAULT_SHM_QUEUE_SPIN_BUDGET = 20 µs`, fallback `DEFAULT_SHM_QUEUE_SPIN_ITERS = 1024`):**
   - For `4096` (`~71 µs` on Xeon) to catch a message without sleeping, producer inter-arrival must be `< ~71 µs` (`> ~14,000 msgs/s`).
   - At `10 µs` (`100k msgs/s`), `time=20us` matches `iter=4096` identically (`p50 = 0.39–0.41 µs`, `p99 = 2.29–2.36 µs`, `wake = 0.001`), whereas `time=5us` misses (`wake = 0.99`, `p50 = 3.05–3.29 µs`).
   - At `100 µs` (`10k msgs/s`), `iter=4096` misses `99.5–100%` of messages (`p50 = 6.87–6.96 µs`, matching `iter=0`) while burning `76.5–79.4 µs/msg` (77–79% of a core). `time=20us` cuts consumer CPU 3.5–3.8× to `21.0–23.1 µs/msg` (note the Xeon C6 residency trade-off at `100 µs`: `iter=4096`/`time=50us` hold `p99` at `12–13 µs` vs `222–289 µs` for `<= 20 µs`, at the cost of burning 54–79% of a core).
   - At `1 ms` and `10 ms`, all policies sleep `100%` with overlapping latencies, and `time=20us` saves `~54–56 µs` of wasted CPU per message over `iter=4096` (`31–37` vs `90–94 µs/msg` at `1 ms`; `40–41` vs `96–100 µs/msg` at `10 ms`).
   - Nothing is decided between `time=20us` and `iter=0` without knowing a queue's workload mix: `time=20us` catches bursty `<= 20 µs` producers at `0.4 µs` p50 while `iter=0` uses less CPU when idle (`>= 100 µs`). Callers with known low-rate queues can opt into `SpinPolicy::Iters(0)` via `set_spin_policy`.
3. **Forwarded upstream RPCs (`WardenDataClient::upstream_relay`) skip pre-sleep RX spinning (`SpinPolicy::Iters(0)` for the exchange, restored on return):**
   - Part (d) shows that at `100 µs` and `1 ms` stand-in delays, every policy `<= 50 µs` sleeps `100%` of the time with overlapping `p50`/`p99` while burning its entire spin budget in client CPU.
   - Skipping the RX spin in `WardenDataClient::upstream_relay` cuts client CPU 2.7× at `100 µs` (`29.84 [27.91..31.37]` → `10.72 [9.39..12.32] µs/req`) and 1.8× at `1 ms` (`41.00 [39.17..42.34]` → `23.47 [23.12..23.64] µs/req`) with zero latency impact.

### What This Shared Host Cannot Show

- **Tail latency under isolation (`p99`/`p99.9`):** Other builds and benchmarks ran concurrently (`uptime` load `6.35–13.63` on 64 logical CPUs). Single-round `p99.9` spikes (`190–368 µs` on 1–8 clients, `200–692 µs` on 32 clients) reflect host preemption rather than ring spin behavior.
- **ARM64 spin duration:** Measurements ran on `x86_64` Xeon Sapphire Rapids (`~17.5 ns/iter` `PAUSE`); ARM64 `YIELD`/`ISB` timing was not measured here.
- **Bare-metal C-state tuning and real upstream network RTT:** Part (c)'s `100 µs` `p99` jump and `1 ms`/`10 ms` `p50` (`~130–160 µs`) reflect this host's C-state wakeup latency; Part (d) uses an in-process `thread::sleep` stand-in rather than live TCP/mTLS to `rvisor-infra-data`.

