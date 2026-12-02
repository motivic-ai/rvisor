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

## The spin before a data ring sleeps (`ring_spin`, #1533)

Source: [`benches/ring_spin.rs`](benches/ring_spin.rs); [`tests/ring_spin_smoke.rs`](tests/ring_spin_smoke.rs) runs it in its smallest form so it keeps compiling.

```sh
# The sweep: what a spin lasts, and three paths with the bound varied. Five interleaved rounds.
cargo bench -p rvisor-worker-data --bench ring_spin

# Old defaults against new, interleaved by round, with the forwarded request at four delays.
cargo bench -p rvisor-worker-data --bench ring_spin -- --compare-defaults --rounds 100
```

- **Commit** `756f8a38`. `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, bench profile.
- **Machine:** x86-64, Intel Xeon Platinum 8488C cloud VM, 64 logical CPUs, Linux `7.0.0-1014-aws`, shared with other builds and benchmarks. The 1-minute load was 6.9 before the first sweep, 8.6 and 10.1 before the next two, 7.9 before the comparison and 3.6 after it.
- **Runs:** the sweep three times back to back (32 s each, exit 0), then the comparison once with 100 rounds (325 s, exit 0).

### What it measures

- **(a) The spin itself:** how long `RingConsumer::pop_blocking` spins on an empty ring before it sleeps, for iteration counts and for time bounds.
- **(b) A request the relay answers from memory:** `WardenDataClient::ring_append` of 64 bytes to an in-process `WorkerDataDaemon` over a ring pair, with 1 to 32 clients on their own connections. (b1) gives both sides the same bound; (b2) gives them different ones.
- **(c) The same-worker queue:** a blocking `get` on `LocalShmQueueConsumer`, with a producer that puts one message every 10 µs, 100 µs, 1 ms or 10 ms.
- **(d) A request the relay forwards upstream:** `OP_UPSTREAM_RELAY` to a stand-in that sleeps for a fixed time and answers. There is no data service and no network behind it. The relay's own spin is zero in these rows. The delay is what the stand-in asks its sleep for; how long the sleep lasts is the host's, so a row's label is nominal (here a 250 µs row has a median round near 490 µs).
- **The comparison** runs old and new defaults side by side in the same rounds. For (d) it adds two variants over the raw frames, one with no receive spin and one with a 20 µs spin on both halves, to tell the receive spin's effect from `WardenDataClient`'s.

CPU per request is thread CPU time from `/proc/self/task/*/sched`. `wake` is the share of receives that slept. In the comparison's (d) table, `slow` counts the rounds whose median is at least 1.2 times the median round's.

### Decided

1. **The relay daemon and the warden client bound their spin by time, 20 µs, where they counted 1024 iterations.** On this host the two are the same: one iteration lasts 17 to 18 ns, so 1024 last 17.8 to 18.7 µs, and the comparison's (b) rows overlap in every column at every client count. A time bound does not change with what a pause costs on the CPU, which a count does. That is the reason for the change, and this host cannot show it: arm64 was not measured.
   - Both sides have to spin (b2): with either at zero, one client makes 176,000 to 234,000 requests a second against 718,000 to 1,090,000 for the `1024/1024` and `20us/20us` pairs, and the side that still spins burns 4.2 to 5.5 µs of CPU a request against 0.9 to 1.1.
   - A shorter bound costs tail latency under load (b1, 32 clients): the per-run p99 medians are 10.8 to 14.5 µs for 1024 iterations, 4096 iterations, 20 µs and 50 µs, and 18.9 to 21.3 µs for 256 iterations and 5 µs. One round of fifteen at 20 µs reached 36.6 µs.
   - A longer one buys nothing here: 4096 iterations and 50 µs overlap with 1024 and 20 µs in every row of (b1).
2. **The same-worker queue's default count goes from 4096 to 1024.** A message every 10 µs is caught while spinning either way (median 0.40 and 0.41 µs; at most 0.2 % of receives sleep). At 1 ms and 10 ms both sleep on every message, the medians overlap, and the consumer's CPU per message falls from 92 [89 to 103] to 36 [35 to 41] µs and from 97 [94 to 107] to 40 [38 to 45].
   - **The cost is the 100 µs row.** 4096 iterations last 72 µs, most of the gap: p99 is 12.8 µs [9.8 to 181] against 246 µs [10.5 to 316] with 1024, at 77.5 µs of CPU per message against 20.8. A queue fed at about that interval pays for the lower default in its tail.
   - It stays a count because `RingConfig` carries a count and not a policy. In (c), 1024 iterations and a 20 µs bound are not told apart.
3. **The warden does not spin for the reply to a request the relay forwards.** No upstream answers within the spin, so the spin is spent whole on every request: the client's CPU per request is 12.1 µs [5.8 to 16.5] against 29.7 [25.7 to 33.4] at a 100 µs delay, and 24.2 [20.3 to 25.5] against 41.7 [36.9 to 43.1] at 1 ms. The ranges do not overlap at any of the four delays, with or without `WardenDataClient`.
   - **What it may cost, at the shortest delay only.** Every variant has a slow mode at 100 µs, a round whose median is near 285 µs where the usual one is 172 µs. The two variants without a receive spin were there in 8 and 4 rounds of 100, the two with one in 3 and 4. That difference decides nothing. Three earlier sets on this host in the same hour, with the benchmark at earlier commits of the same branch and not recorded here, had 32 of 260 against 12 of 260, 24 of 200 against 10, and 9 of 200 against 3, so the direction was the same each time. If it is real, it is about 6 µs a request on average at a 100 µs upstream. At 250 µs, 500 µs and 1 ms the medians overlap and no round is slow at the two longer delays.
   - `WardenDataClient` is not the cause: the raw-frame variant without a receive spin behaves as it does.

### Not measured

- **arm64.** Part (a) says in seconds what 1024 iterations last there, which is what decides whether the count was ever right on that architecture. The same-worker queue's default stays a count (decision 2), so on arm64 it is the one default of the three whose length the CPU decides.
- **A real upstream.** The stand-in sleeps; a data service over a network was not run, and neither was a quiet or pinned host, which is what the slow mode in (d) needs to be settled.
- Many wardens against one relay beyond 32 connections in one process.
- The queue rows in the first section of this file were measured with 4096 iterations and were not run again.

### Raw output

The summary each invocation prints (median [min..max] over its rounds). The per-round lines are left out; the commands above print them.

**Sweep, run 1**

```
--- (a) 5-Round Summary (median [min..max]) ---
  policy     |     p50_us med [min..max] |     p99_us med [min..max] |    ns/iter med [min..max]
  iter=64    |    1.25 [   1.18..   1.25] |    1.28 [   1.26..   1.45] |    19.55 [ 18.44.. 19.59]
  iter=256   |    4.72 [   4.47..   5.27] |    5.72 [   4.63..   6.03] |    18.45 [ 17.47.. 20.58]
  iter=1024  |   18.46 [  17.75..  18.65] |   26.39 [  25.31..  28.61] |    18.03 [ 17.33.. 18.21]
  iter=4096  |   72.07 [  71.77..  73.91] |   86.55 [  85.47..  89.62] |    17.59 [ 17.52.. 18.04]
  iter=16384 |  290.73 [ 288.57.. 295.89] |  342.22 [ 336.26.. 345.82] |    17.74 [ 17.61.. 18.06]
  time=5us   |    5.23 [   5.13..   5.30] |    5.47 [   5.38..   8.02] |                         -
  time=20us  |   20.25 [  20.21..  20.26] |   23.04 [  21.30..  24.81] |                         -
  time=50us  |   50.27 [  50.26..  50.27] |   50.49 [  50.47..  50.91] |                         -

--- (b1) 5-Round Summary (median [min..max]) ---
  clis | policy     |   p50_us med [min..max] |     p99_us med [min..max] |    p999_us med [min..max] |       req/s med [min..max] |    cli_cpu [min..max] |    rly_cpu [min..max]
     1 | iter=0     |   7.20 [  6.97..  7.40] |   13.09 [  11.64..  15.75] |   23.82 [  17.71..  32.52] |  132646 [ 128636.. 137113] |  3.85 [ 3.59.. 3.96] |  3.85 [ 3.70.. 3.98]
     1 | iter=64    |   6.45 [  6.12..  6.60] |   16.61 [  12.87..  19.45] |   37.88 [  25.03..  40.33] |  159947 [ 151654.. 205617] |  4.09 [ 3.16.. 4.33] |  4.25 [ 3.31.. 4.37]
     1 | iter=256   |   0.89 [  0.79..  1.14] |    3.04 [   2.90..   4.53] |  296.47 [  14.95.. 306.79] |  628761 [ 499247.. 896118] |  1.06 [ 1.00.. 1.36] |  1.05 [ 0.99.. 1.36]
     1 | iter=1024  |   0.84 [  0.79..  0.85] |    2.79 [   2.44..   2.84] |   11.05 [   7.74..  19.74] |  997271 [ 771713..1001812] |  0.98 [ 0.97.. 0.98] |  0.97 [ 0.96.. 0.98]
     1 | iter=4096  |   0.82 [  0.74..  0.83] |    2.75 [   2.57..   2.92] |   11.34 [   9.35.. 331.00] |  994199 [ 653309..1117820] |  0.98 [ 0.87.. 1.11] |  0.98 [ 0.88.. 1.10]
     1 | iter=16384 |   0.81 [  0.77..  1.00] |    2.78 [   2.72..   2.87] |   10.26 [   9.27..  12.70] | 1003509 [ 808809..1073021] |  0.98 [ 0.92.. 1.20] |  1.02 [ 0.97.. 1.20]
     1 | time=5us   |   0.87 [  0.81..  0.98] |    2.76 [   2.31..   2.88] |   13.88 [   7.83..  16.23] |  958858 [ 851110..1030737] |  1.01 [ 0.94.. 1.13] |  1.00 [ 0.93.. 1.13]
     1 | time=20us  |   0.83 [  0.76..  0.89] |    2.70 [   2.61..   2.84] |   11.01 [  10.33..  12.15] | 1026529 [ 929871..1050017] |  0.96 [ 0.90.. 1.03] |  0.95 [ 0.89.. 1.02]
     1 | time=50us  |   0.81 [  0.75..  0.89] |    2.72 [   2.62..   2.87] |   12.60 [   9.02.. 276.24] |  914720 [ 630516.. 974953] |  1.01 [ 0.94.. 1.08] |  1.01 [ 0.93.. 1.07]
     2 | iter=0     |   6.90 [  6.68..  6.98] |   13.14 [  10.37..  15.67] |   21.81 [  17.36..  27.64] |  273810 [ 267376.. 281830] |  3.61 [ 3.54.. 3.71] |  3.68 [ 3.61.. 3.71]
     2 | iter=64    |   6.87 [  6.55..  7.48] |   16.87 [  15.95..  24.66] |   39.02 [  29.98.. 358.68] |  262957 [ 224674.. 326784] |  4.24 [ 3.73.. 4.85] |  4.40 [ 3.83.. 4.86]
     2 | iter=256   |   0.94 [  0.88..  0.98] |    2.91 [   2.73..   3.31] |   16.91 [  11.52..  19.58] | 1640958 [1423431..1837687] |  1.10 [ 1.03.. 1.14] |  1.09 [ 1.02.. 1.11]
     2 | iter=1024  |   0.88 [  0.84..  0.89] |    2.88 [   2.83..   3.24] |   12.63 [  10.53.. 333.04] | 1383215 [ 896958..1759152] |  1.07 [ 1.02.. 1.10] |  1.05 [ 1.00.. 1.09]
     2 | iter=4096  |   0.90 [  0.85..  0.91] |    2.92 [   2.81..   3.12] |   12.93 [  11.92..  19.87] | 1654219 [1066648..1961383] |  1.08 [ 1.02.. 1.14] |  1.09 [ 1.02.. 1.15]
     2 | iter=16384 |   0.96 [  0.93..  0.99] |    2.93 [   2.84..   3.19] |   12.80 [  12.39..  15.37] | 1621255 [1571576..1736983] |  1.10 [ 1.08.. 1.26] |  1.21 [ 1.18.. 1.29]
     2 | time=5us   |   0.92 [  0.86..  0.99] |    2.84 [   2.73..   3.50] |   14.35 [  12.93..  19.37] | 1543757 [1469630..1740519] |  1.07 [ 1.04.. 1.18] |  1.06 [ 1.02.. 1.16]
     2 | time=20us  |   0.93 [  0.84..  1.00] |    2.88 [   2.83..   3.11] |   11.74 [  10.07..  14.53] | 1675604 [1415811..1860040] |  1.09 [ 1.00.. 1.14] |  1.07 [ 0.99.. 1.12]
     2 | time=50us  |   0.88 [  0.83..  0.88] |    2.73 [   2.64..   3.06] |   11.81 [  11.04..  16.07] | 1800001 [1733474..1916265] |  1.03 [ 0.99.. 1.10] |  1.03 [ 0.98.. 1.08]
     8 | iter=0     |   7.33 [  7.21..  7.65] |   16.33 [  14.93..  18.48] |   30.59 [  24.06.. 295.50] |  990141 [ 788790..1027952] |  3.93 [ 3.84.. 4.33] |  4.01 [ 3.91.. 4.11]
     8 | iter=64    |   7.15 [  7.01..  7.21] |   16.70 [  13.53..  17.91] |   32.52 [  28.40..  61.50] | 1033088 [ 989884..1195697] |  4.10 [ 3.91.. 4.33] |  4.15 [ 3.96.. 4.38]
     8 | iter=256   |   1.13 [  1.09..  1.15] |    3.59 [   3.44..   3.94] |   14.89 [  14.18..  23.93] | 5439624 [3236082..5551762] |  1.35 [ 1.34.. 1.38] |  1.32 [ 1.31.. 1.35]
     8 | iter=1024  |   1.12 [  1.02..  1.13] |    3.46 [   3.35..   4.12] |   16.32 [  13.13..  28.95] | 4924578 [2970955..5744796] |  1.33 [ 1.28.. 1.37] |  1.31 [ 1.25.. 1.35]
     8 | iter=4096  |   1.16 [  1.14..  1.18] |    3.47 [   3.31..   3.80] |   13.85 [  12.30..  14.02] | 5534695 [5093943..5824680] |  1.38 [ 1.35.. 1.42] |  1.39 [ 1.37.. 1.43]
     8 | iter=16384 |   1.14 [  1.11..  1.16] |    3.38 [   3.36..   3.51] |   13.46 [  12.34..  16.52] | 5465671 [5096704..5983966] |  1.36 [ 1.32.. 1.38] |  1.53 [ 1.51.. 1.55]
     8 | time=5us   |   1.11 [  1.10..  1.19] |    3.70 [   3.38..   3.91] |   18.09 [  13.55..  20.73] | 5649587 [4998594..5720033] |  1.35 [ 1.33.. 1.42] |  1.31 [ 1.29.. 1.39]
     8 | time=20us  |   1.13 [  1.10..  1.14] |    3.41 [   3.27..   3.51] |   13.77 [  12.95..  14.85] | 5484193 [5010880..5817395] |  1.33 [ 1.32.. 1.36] |  1.32 [ 1.30.. 1.34]
     8 | time=50us  |   1.14 [  1.11..  1.14] |    3.44 [   3.26..   3.58] |   13.45 [  12.59..  14.12] | 5379323 [5332935..5755848] |  1.35 [ 1.32.. 1.37] |  1.35 [ 1.32.. 1.36]
    32 | iter=0     |  10.43 [ 10.36.. 10.93] |   23.57 [  23.24..  29.90] |   38.44 [  35.42..  47.55] | 2795380 [2384401..2818442] |  5.62 [ 5.57.. 6.19] |  5.78 [ 5.64.. 6.42]
    32 | iter=64    |   9.91 [  9.87.. 10.26] |   23.47 [  23.08..  28.11] |   43.29 [  38.97..  53.36] | 2814515 [2583632..2854331] |  6.99 [ 6.97.. 7.21] |  7.13 [ 7.08.. 7.39]
    32 | iter=256   |   2.66 [  2.60..  2.71] |   18.91 [  17.87..  20.25] |   36.92 [  30.83..  56.82] | 7152999 [6910461..7273215] |  3.48 [ 3.39.. 3.57] |  3.60 [ 3.48.. 3.73]
    32 | iter=1024  |   2.68 [  2.13..  2.86] |   10.94 [   8.24..  12.42] |   24.56 [  19.00..  25.29] | 6873475 [6297361..7137197] |  3.30 [ 2.64.. 3.57] |  3.26 [ 2.62.. 3.54]
    32 | iter=4096  |   2.55 [  2.22..  2.72] |   10.80 [   9.29..  12.26] |   23.80 [  20.63.. 105.09] | 7113419 [6805495..7364859] |  3.20 [ 2.80.. 3.46] |  3.21 [ 2.81.. 3.48]
    32 | iter=16384 |   2.37 [  2.33..  2.75] |   10.57 [  10.02..  11.31] |   24.33 [  22.08..  28.08] | 6889738 [6627484..7164531] |  3.09 [ 3.00.. 3.41] |  3.27 [ 3.18.. 3.56]
    32 | time=5us   |   2.51 [  2.34..  2.60] |   20.51 [  18.98..  22.85] |   48.99 [  41.33..  83.82] | 7010222 [6933489..7103476] |  3.34 [ 3.10.. 3.53] |  3.44 [ 3.18.. 3.73]
    32 | time=20us  |   2.61 [  2.22..  2.68] |   12.47 [  10.90..  20.48] |   40.83 [  23.17..  54.13] | 6761735 [5773935..7301370] |  3.30 [ 2.93.. 3.42] |  3.26 [ 2.90.. 3.39]
    32 | time=50us  |   2.61 [  2.33..  2.75] |   11.06 [  10.06..  12.36] |   23.36 [  21.23.. 109.26] | 6484919 [6194972..6773857] |  3.25 [ 2.95.. 3.45] |  3.24 [ 2.94.. 3.43]

--- (b2) 5-Round Summary (median [min..max]) ---
  clis | pair           |   p50_us med [min..max] |     p99_us med [min..max] |       req/s med [min..max] |    cli_cpu [min..max] |    rly_cpu [min..max]
     1 | c=1024/r=1024  |   0.87 [  0.84..  0.95] |    2.93 [   2.82..   3.08] |  989659 [ 901535..1004036] |  1.01 [ 1.00.. 1.11] |  1.01 [ 1.00.. 1.11]
     1 | c=1024/r=0     |   4.63 [  4.50..  4.69] |    7.44 [   7.11..   9.59] |  210828 [ 187527.. 211570] |  4.71 [ 4.71.. 5.30] |  2.62 [ 2.59.. 2.71]
     1 | c=0/r=1024     |   4.34 [  4.00..  4.48] |    8.50 [   6.75..  10.18] |  222435 [ 201549.. 233935] |  2.55 [ 2.50.. 2.79] |  4.46 [ 4.24.. 4.90]
     1 | c=20us/r=20us  |   0.81 [  0.74..  0.84] |    2.69 [   2.64..   2.77] | 1028386 [ 964586..1086236] |  0.94 [ 0.89.. 0.98] |  0.94 [ 0.89.. 0.97]
     1 | c=20us/r=0     |   4.54 [  4.33..  4.83] |    7.33 [   6.81..  11.12] |  213301 [ 175637.. 233427] |  4.65 [ 4.26.. 4.97] |  2.56 [ 2.47.. 2.76]
     1 | c=0/r=20us     |   4.51 [  4.37..  4.63] |    8.65 [   6.92..  11.28] |  207128 [ 196362.. 230882] |  2.57 [ 2.49.. 2.66] |  4.76 [ 4.30.. 4.84]
     1 | c=5us/r=5us    |   0.78 [  0.75..  0.91] |    2.70 [   2.58..   2.92] |  954563 [ 707200..1074891] |  0.97 [ 0.88.. 1.06] |  0.96 [ 0.87.. 1.04]
     1 | c=5us/r=0      |   4.53 [  4.43..  4.74] |    7.89 [   6.71..  13.07] |  206729 [ 200835.. 218359] |  4.65 [ 4.50.. 4.84] |  2.53 [ 2.49.. 2.69]
    32 | c=1024/r=1024  |   2.63 [  2.21..  2.79] |   12.42 [  10.12..  13.21] | 6571194 [6133158..7006354] |  3.29 [ 2.84.. 3.53] |  3.25 [ 2.81.. 3.49]
    32 | c=1024/r=0     |   6.50 [  6.38..  6.64] |   17.60 [  16.94..  18.63] | 3459610 [2875310..3692903] |  6.90 [ 6.71.. 7.33] |  4.08 [ 4.05.. 4.31]
    32 | c=0/r=1024     |   6.52 [  6.47..  6.62] |   17.52 [  14.85..  19.03] | 3515580 [2855496..4025631] |  4.08 [ 4.01.. 4.23] |  6.89 [ 6.73.. 7.24]
    32 | c=20us/r=20us  |   2.72 [  2.50..  2.77] |   13.35 [  11.36..  17.50] | 6818299 [2927772..7001075] |  3.47 [ 3.16.. 3.52] |  3.45 [ 3.12.. 3.50]
    32 | c=20us/r=0     |   6.51 [  6.41..  6.63] |   16.98 [  16.03..  18.12] | 3527374 [3477685..3827377] |  6.95 [ 6.55.. 6.96] |  4.15 [ 3.97.. 4.20]
    32 | c=0/r=20us     |   6.41 [  6.27..  6.62] |   15.53 [  12.92..  18.51] | 3149112 [2964683..3627898] |  4.00 [ 3.81.. 4.20] |  6.69 [ 6.32.. 7.02]
    32 | c=5us/r=5us    |   2.45 [  2.15..  2.59] |   19.58 [  19.08..  23.50] | 7014032 [6635128..7301370] |  3.38 [ 3.03.. 3.51] |  3.55 [ 3.19.. 3.71]
    32 | c=5us/r=0      |   6.59 [  6.47..  6.62] |   23.22 [  22.13..  26.25] | 3774102 [3506373..3909409] |  6.90 [ 6.47.. 7.04] |  4.25 [ 4.10.. 4.36]

--- (c) 5-Round Summary (median [min..max]) ---
   intvl_us | policy     |     p50_us med [min..max] |     p99_us med [min..max] |   cons_cpu med [min..max] |     wake med [min..max]
         10 | iter=0     |    3.19 [   3.11..   3.49] |   24.83 [  20.69..  26.11] |    2.95 [   2.92..   3.11] | 0.9567 [0.9533..0.9673]
         10 | iter=64    |    3.17 [   3.15..   3.48] |   19.80 [  17.63..  22.04] |    4.18 [   4.07..   4.25] | 0.9653 [0.9627..0.9687]
         10 | iter=256   |    2.99 [   2.88..   3.22] |    5.88 [   5.26..   7.92] |    6.49 [   6.37..   6.67] | 0.9893 [0.9740..0.9913]
         10 | iter=1024  |    0.38 [   0.37..   0.46] |    2.25 [   2.12..   2.32] |   10.34 [  10.32..  10.42] | 0.0007 [0.0000..0.0013]
         10 | iter=4096  |    0.38 [   0.37..   0.45] |    2.21 [   1.98..   2.25] |   10.34 [  10.33..  10.44] | 0.0000 [0.0000..0.0000]
         10 | iter=16384 |    0.38 [   0.38..   0.45] |    2.17 [   1.97..   2.21] |   10.35 [  10.32..  10.41] | 0.0000 [0.0000..0.0000]
         10 | time=5us   |    2.94 [   2.87..   3.06] |    5.17 [   5.07..   8.38] |    7.00 [   7.00..   7.18] | 0.9927 [0.9860..0.9973]
         10 | time=20us  |    0.38 [   0.38..   0.44] |    2.07 [   1.95..   2.39] |   10.33 [  10.32..  10.42] | 0.0013 [0.0000..0.0020]
         10 | time=50us  |    0.41 [   0.38..   0.46] |    2.31 [   2.19..   2.34] |   10.40 [  10.33..  10.42] | 0.0000 [0.0000..0.0000]
        100 | iter=0     |    6.85 [   6.78..   7.14] |  242.16 [ 142.47.. 254.32] |    3.94 [   3.36..   4.10] | 0.8850 [0.8550..0.9850]
        100 | iter=64    |    6.94 [   6.76..   7.02] |  249.79 [ 221.24.. 260.10] |    4.86 [   4.70..   5.13] | 0.9175 [0.8600..0.9425]
        100 | iter=256   |    6.95 [   6.70..   7.11] |  257.05 [ 229.97.. 276.61] |    8.04 [   7.92..   8.07] | 0.8425 [0.8275..0.9450]
        100 | iter=1024  |    6.76 [   6.69..   7.16] |  213.30 [ 177.24.. 258.04] |   20.86 [  19.90..  21.97] | 0.9325 [0.8425..0.9625]
        100 | iter=4096  |    6.81 [   6.77..   7.04] |   13.03 [  11.19..  16.97] |   76.95 [  76.53..  77.72] | 0.9950 [0.9875..0.9950]
        100 | iter=16384 |    0.43 [   0.39..   0.47] |    2.79 [   2.35..   3.18] |  100.35 [ 100.32.. 100.40] | 0.0000 [0.0000..0.0000]
        100 | time=5us   |    6.86 [   6.76..   6.94] |  256.54 [ 232.80.. 275.62] |    8.52 [   8.45..   8.74] | 0.8875 [0.8450..0.9375]
        100 | time=20us  |    6.79 [   4.34..   6.94] |  209.94 [  11.02.. 257.94] |   22.87 [  22.20..  23.53] | 0.9475 [0.9000..1.0000]
        100 | time=50us  |    6.78 [   6.70..   7.12] |   12.81 [  11.05.. 207.97] |   53.49 [  51.71..  53.82] | 1.0000 [0.9475..1.0000]
       1000 | iter=0     |  119.32 [  15.31.. 144.67] |  224.64 [ 196.87.. 259.07] |   14.76 [  11.02..  16.03] | 1.0000 [1.0000..1.0000]
       1000 | iter=64    |  122.12 [  15.02.. 150.19] |  261.84 [ 182.79.. 301.39] |   17.49 [  11.90..  18.55] | 1.0000 [1.0000..1.0000]
       1000 | iter=256   |  123.24 [  23.46.. 134.57] |  243.22 [ 174.21.. 275.12] |   20.82 [  16.55..  22.01] | 1.0000 [1.0000..1.0000]
       1000 | iter=1024  |  123.98 [  13.64.. 146.29] |  269.16 [ 220.34.. 294.62] |   33.14 [  29.81..  34.66] | 1.0000 [1.0000..1.0000]
       1000 | iter=4096  |  114.45 [  14.87.. 148.47] |  277.68 [ 171.54.. 323.27] |   90.29 [  87.56..  92.46] | 1.0000 [1.0000..1.0000]
       1000 | iter=16384 |  136.66 [  14.12.. 143.93] |  232.09 [ 200.83.. 266.36] |  308.37 [ 303.49.. 326.04] | 1.0000 [1.0000..1.0000]
       1000 | time=5us   |  126.81 [ 118.01.. 132.93] |  213.09 [ 191.33.. 296.47] |   21.22 [  19.97..  22.57] | 1.0000 [1.0000..1.0000]
       1000 | time=20us  |  112.58 [  26.72.. 124.62] |  218.44 [ 198.65.. 268.32] |   33.63 [  32.31..  36.20] | 1.0000 [1.0000..1.0000]
       1000 | time=50us  |  123.28 [ 117.33.. 137.50] |  210.09 [ 193.94.. 233.57] |   65.15 [  64.14..  66.98] | 1.0000 [1.0000..1.0000]
      10000 | iter=0     |   31.22 [  27.46.. 168.37] |  289.82 [ 175.63.. 306.73] |   17.06 [  16.34..  19.45] | 1.0000 [1.0000..1.0000]
      10000 | iter=64    |   32.28 [  30.48.. 126.55] |  199.28 [ 178.41.. 242.70] |   19.22 [  18.96..  19.54] | 1.0000 [1.0000..1.0000]
      10000 | iter=256   |  138.27 [ 125.82.. 160.56] |  230.53 [ 197.96.. 304.75] |   23.10 [  22.56..  25.77] | 1.0000 [1.0000..1.0000]
      10000 | iter=1024  |  128.44 [  30.93.. 170.62] |  274.12 [ 157.97.. 424.55] |   37.98 [  36.39..  40.04] | 1.0000 [1.0000..1.0000]
      10000 | iter=4096  |  122.45 [  26.29.. 126.26] |  199.38 [ 173.86.. 322.82] |   96.71 [  93.66..  98.71] | 1.0000 [1.0000..1.0000]
      10000 | iter=16384 |   32.07 [  27.55.. 123.11] |  239.96 [ 227.88.. 319.57] |  325.10 [ 310.94.. 346.17] | 1.0000 [1.0000..1.0000]
      10000 | time=5us   |  121.33 [  28.77.. 153.59] |  242.17 [ 172.66.. 277.38] |   23.49 [  22.39..  23.93] | 1.0000 [1.0000..1.0000]
      10000 | time=20us  |   31.72 [  30.13.. 144.32] |  268.19 [ 228.48.. 373.25] |   38.88 [  36.88..  40.91] | 1.0000 [1.0000..1.0000]
      10000 | time=50us  |   39.70 [  27.70.. 132.15] |  305.05 [ 237.88.. 335.26] |   68.81 [  66.57..  72.13] | 1.0000 [1.0000..1.0000]

--- (d) 5-Round Summary (median [min..max]) ---
  delay_us | policy     |       p50_us med [min..max] |       p99_us med [min..max] |    cli_cpu med [min..max] |     wake med [min..max]
       100 | iter=0     |   172.59 [  171.25..  186.24] |   522.15 [  490.00..  652.27] |   11.32 [   9.39..  13.05] | 1.0000 [1.0000..1.0000]
       100 | iter=64    |   172.47 [  171.62..  174.56] |   563.56 [  552.04..  613.67] |   12.10 [  11.31..  13.23] | 1.0000 [1.0000..1.0000]
       100 | iter=256   |   170.29 [  169.17..  171.97] |   469.90 [  184.14..  511.63] |   13.00 [  11.99..  15.70] | 1.0000 [1.0000..1.0000]
       100 | iter=1024  |   171.48 [  168.73..  171.88] |   552.57 [  181.58..  607.08] |   29.52 [  27.83..  30.37] | 1.0000 [1.0000..1.0000]
       100 | iter=4096  |   171.07 [  170.13..  172.04] |   473.63 [  450.40..  595.34] |   84.58 [  81.28..  85.48] | 1.0000 [1.0000..1.0000]
       100 | iter=16384 |   159.54 [  159.18..  160.25] |   168.12 [  165.57..  171.09] |  159.06 [ 158.61.. 159.55] | 0.0000 [0.0000..0.0033]
       100 | time=5us   |   173.18 [  170.60..  176.63] |   543.56 [  421.34..  573.83] |   17.08 [  12.49..  17.40] | 1.0000 [1.0000..1.0000]
       100 | time=20us  |   171.05 [  167.91..  284.17] |   509.25 [  179.37..  604.10] |   29.05 [  26.90..  33.88] | 1.0000 [1.0000..1.0000]
       100 | time=50us  |   171.11 [  169.85..  171.57] |   531.98 [  422.83..  593.06] |   58.86 [  57.21..  60.32] | 1.0000 [1.0000..1.0000]
      1000 | iter=0     |  1331.13 [ 1257.12.. 1381.12] |  1525.00 [ 1518.67.. 1607.84] |   20.85 [  19.71..  22.10] | 1.0000 [1.0000..1.0000]
      1000 | iter=64    |  1311.97 [ 1208.56.. 1384.48] |  1525.94 [ 1430.69.. 1617.47] |   23.25 [  19.51..  24.52] | 1.0000 [1.0000..1.0000]
      1000 | iter=256   |  1329.00 [ 1100.99.. 1381.21] |  1568.67 [ 1525.03.. 1587.35] |   26.68 [  19.09..  27.94] | 1.0000 [1.0000..1.0000]
      1000 | iter=1024  |  1330.63 [ 1096.75.. 1372.43] |  1583.66 [ 1361.75.. 1617.03] |   40.36 [  33.78..  41.43] | 1.0000 [1.0000..1.0000]
      1000 | iter=4096  |  1352.37 [ 1108.22.. 1371.73] |  1535.68 [ 1422.35.. 1586.97] |   98.00 [  91.72..  99.41] | 1.0000 [1.0000..1.0000]
      1000 | iter=16384 |  1349.38 [ 1197.52.. 1371.71] |  1538.66 [ 1504.22.. 1549.48] |  319.83 [ 317.91.. 326.86] | 1.0000 [1.0000..1.0000]
      1000 | time=5us   |  1371.77 [ 1253.09.. 1382.24] |  1557.14 [ 1517.56.. 1629.47] |   26.70 [  25.36..  27.94] | 1.0000 [1.0000..1.0000]
      1000 | time=20us  |  1361.85 [ 1330.18.. 1401.88] |  1597.21 [ 1557.96.. 1658.87] |   42.73 [  41.26..  43.36] | 1.0000 [1.0000..1.0000]
      1000 | time=50us  |  1350.69 [ 1329.07.. 1361.32] |  1588.29 [ 1456.31.. 1637.71] |   72.73 [  72.21..  73.29] | 1.0000 [1.0000..1.0000]

ring_spin (full) finished in 32.12s
```

**Sweep, run 2**

```
--- (a) 5-Round Summary (median [min..max]) ---
  policy     |     p50_us med [min..max] |     p99_us med [min..max] |    ns/iter med [min..max]
  iter=64    |    1.22 [   1.18..   1.40] |    1.26 [   1.22..   1.47] |    19.06 [ 18.45.. 21.91]
  iter=256   |    4.63 [   4.52..   4.76] |    5.76 [   5.47..   7.65] |    18.08 [ 17.67.. 18.60]
  iter=1024  |   17.97 [  17.95..  18.52] |   25.84 [  25.71..  27.60] |    17.54 [ 17.53.. 18.08]
  iter=4096  |   71.96 [  71.24..  72.88] |   86.22 [  83.34..  92.26] |    17.57 [ 17.39.. 17.79]
  iter=16384 |  290.88 [ 287.79.. 291.25] |  339.71 [ 322.93.. 343.75] |    17.75 [ 17.57.. 17.78]
  time=5us   |    5.24 [   5.20..   5.36] |    5.46 [   5.39..   6.20] |                         -
  time=20us  |   20.26 [  20.23..  20.29] |   20.55 [  20.45..  25.02] |                         -
  time=50us  |   50.27 [  50.23..  50.31] |   50.51 [  50.48..  51.17] |                         -

--- (b1) 5-Round Summary (median [min..max]) ---
  clis | policy     |   p50_us med [min..max] |     p99_us med [min..max] |    p999_us med [min..max] |       req/s med [min..max] |    cli_cpu [min..max] |    rly_cpu [min..max]
     1 | iter=0     |   7.02 [  6.70..  7.41] |   13.21 [  11.09..  14.29] |   21.87 [  16.82..  28.13] |  135427 [ 129775.. 142895] |  3.74 [ 3.56.. 3.97] |  3.72 [ 3.54.. 3.93]
     1 | iter=64    |   6.59 [  6.53..  6.66] |   15.91 [  12.74..  17.38] |   36.10 [  23.18..  37.27] |  159345 [ 153315.. 172600] |  4.05 [ 3.85.. 4.42] |  3.89 [ 3.85.. 4.44]
     1 | iter=256   |   0.85 [  0.77..  0.90] |    2.78 [   2.59..   3.95] |   12.18 [   9.67.. 358.21] |  959760 [ 500144..1074524] |  1.00 [ 0.91.. 1.38] |  1.00 [ 0.89.. 1.21]
     1 | iter=1024  |   0.81 [  0.79..  0.90] |    2.75 [   2.62..   2.91] |   10.60 [  10.47..  17.42] |  935095 [ 755863..1001198] |  1.00 [ 0.94.. 1.05] |  0.99 [ 0.93.. 1.04]
     1 | iter=4096  |   0.85 [  0.79..  0.96] |    2.77 [   2.67..   2.86] |   10.86 [   9.82..  11.71] |  888847 [ 838263.. 998009] |  1.01 [ 0.98.. 1.10] |  1.00 [ 0.99.. 1.10]
     1 | iter=16384 |   0.82 [  0.80..  0.85] |    2.72 [   2.56..   2.85] |   11.12 [  10.68..  12.38] |  957235 [ 932900..1024748] |  1.01 [ 0.95.. 1.03] |  1.02 [ 1.00.. 1.06]
     1 | time=5us   |   0.89 [  0.72..  1.02] |    2.78 [   2.38..   3.40] |   14.89 [  10.95..  18.95] |  847713 [ 842930..1063397] |  1.06 [ 0.87.. 1.16] |  1.05 [ 0.86.. 1.16]
     1 | time=20us  |   0.81 [  0.73..  0.82] |    2.72 [   2.36..   2.78] |   11.04 [  10.23..  12.01] |  992790 [ 931568..1102667] |  0.95 [ 0.88.. 0.97] |  0.94 [ 0.88.. 0.96]
     1 | time=50us  |   0.82 [  0.78..  0.84] |    2.63 [   2.56..   2.80] |   10.98 [  10.59..  11.47] | 1004634 [ 947999..1026664] |  0.96 [ 0.93.. 1.02] |  0.95 [ 0.93.. 1.01]
     2 | iter=0     |   6.89 [  6.79..  7.17] |   15.04 [  12.08..  17.17] |   25.33 [  19.21.. 318.03] |  271335 [ 224691.. 278273] |  3.66 [ 3.60.. 3.91] |  3.71 [ 3.63.. 3.90]
     2 | iter=64    |   6.75 [  6.57..  6.83] |   16.94 [  14.63..  18.39] |   37.77 [  36.79..  41.19] |  299468 [ 285108.. 405328] |  4.12 [ 3.26.. 4.19] |  4.17 [ 3.32.. 4.24]
     2 | iter=256   |   0.94 [  0.87..  1.05] |    3.05 [   2.86..   3.38] |   15.67 [  12.79..  22.53] | 1485678 [1112727..1659197] |  1.15 [ 1.04.. 1.21] |  1.12 [ 1.02.. 1.19]
     2 | iter=1024  |   0.87 [  0.84..  0.94] |    2.87 [   2.77..   3.29] |   11.66 [  10.47.. 316.86] | 1664802 [ 942611..1784601] |  1.05 [ 1.03.. 1.11] |  1.04 [ 1.02.. 1.09]
     2 | iter=4096  |   0.90 [  0.85..  0.99] |    2.83 [   2.66..   3.04] |   11.74 [  11.05..  22.60] | 1740334 [1404260..1925586] |  1.06 [ 1.01.. 1.20] |  1.06 [ 1.02.. 1.18]
     2 | iter=16384 |   0.93 [  0.88..  0.93] |    2.94 [   2.77..   3.02] |   13.16 [  12.91..  14.39] | 1644002 [1535104..1726828] |  1.10 [ 1.08.. 1.15] |  1.20 [ 1.15.. 1.21]
     2 | time=5us   |   0.89 [  0.85..  0.98] |    2.83 [   2.65..   3.23] |   14.44 [  13.13..  15.83] | 1701786 [1563440..1802371] |  1.06 [ 0.99.. 1.14] |  1.04 [ 0.98.. 1.13]
     2 | time=20us  |   0.89 [  0.81..  0.98] |    2.87 [   2.72..   2.96] |   12.85 [  11.32..  18.07] | 1706960 [1488521..1781321] |  1.05 [ 0.99.. 1.14] |  1.04 [ 0.98.. 1.13]
     2 | time=50us  |   0.86 [  0.85..  0.97] |    2.75 [   2.73..   2.84] |   12.63 [  12.10..  13.79] | 1861659 [1485837..1930641] |  1.02 [ 1.00.. 1.12] |  1.02 [ 1.00.. 1.11]
     8 | iter=0     |   7.38 [  7.34..  7.47] |   16.63 [  16.11..  18.21] |   28.18 [  23.75..  39.43] |  961432 [ 889687..1009934] |  3.94 [ 3.87.. 4.12] |  4.14 [ 4.03.. 4.17]
     8 | iter=64    |   7.21 [  6.99..  7.78] |   16.48 [  16.20..  18.69] |   36.83 [  33.65.. 326.83] |  979333 [ 846466..1191813] |  4.05 [ 3.97.. 4.86] |  4.14 [ 4.05.. 4.92]
     8 | iter=256   |   1.12 [  1.11..  1.14] |    3.60 [   3.51..   4.24] |   17.41 [  15.70..  21.06] | 5411402 [4782540..5589101] |  1.36 [ 1.33.. 1.38] |  1.33 [ 1.30.. 1.35]
     8 | iter=1024  |   1.12 [  1.06..  1.15] |    3.63 [   3.40..   5.61] |   16.16 [  13.80..  16.75] | 5034026 [4549801..5643516] |  1.35 [ 1.32.. 1.41] |  1.33 [ 1.30.. 1.39]
     8 | iter=4096  |   1.16 [  1.13..  1.18] |    3.46 [   3.31..   4.97] |   13.48 [  12.45..  24.80] | 5487528 [5388035..5874727] |  1.39 [ 1.34.. 1.42] |  1.42 [ 1.36.. 1.43]
     8 | iter=16384 |   1.14 [  1.12..  1.16] |    3.46 [   3.36..   3.81] |   14.01 [  13.18..  14.93] | 5508114 [5038335..5785422] |  1.36 [ 1.35.. 1.38] |  1.55 [ 1.53.. 1.57]
     8 | time=5us   |   1.14 [  1.09..  1.16] |    3.59 [   3.48..   3.98] |   17.09 [  14.66..  23.35] | 5304550 [5146025..5507758] |  1.36 [ 1.31.. 1.38] |  1.33 [ 1.29.. 1.36]
     8 | time=20us  |   1.14 [  1.11..  1.15] |    3.43 [   3.35..   3.54] |   14.39 [  13.96..  25.50] | 5414859 [4648102..5734033] |  1.36 [ 1.32.. 1.37] |  1.33 [ 1.31.. 1.35]
     8 | time=50us  |   1.13 [  1.12..  1.18] |    3.35 [   3.20..   3.81] |   12.84 [  12.68..  15.16] | 5312525 [5160500..5919016] |  1.36 [ 1.31.. 1.39] |  1.35 [ 1.32.. 1.40]
    32 | iter=0     |  10.57 [ 10.41.. 11.06] |   27.46 [  24.28..  31.59] |   43.31 [  38.15..  48.59] | 2535163 [2356400..2723737] |  5.89 [ 5.62.. 6.36] |  6.07 [ 5.86.. 6.51]
    32 | iter=64    |   9.97 [  9.90.. 10.60] |   24.54 [  24.08..  33.51] |   47.15 [  45.19..  56.65] | 2801599 [2460933..2815837] |  7.06 [ 6.94.. 7.32] |  7.21 [ 7.09.. 7.48]
    32 | iter=256   |   2.64 [  2.45..  2.75] |   20.10 [  18.93..  21.72] |   46.93 [  34.85..  60.24] | 6899272 [6808682..7152046] |  3.52 [ 3.28.. 3.62] |  3.69 [ 3.39.. 3.80]
    32 | iter=1024  |   2.50 [  2.37..  2.77] |   11.18 [   9.52..  12.36] |   22.11 [  21.38..  57.20] | 6694141 [6299490..6990423] |  3.12 [ 2.91.. 3.43] |  3.10 [ 2.88.. 3.41]
    32 | iter=4096  |   2.55 [  2.48..  2.70] |   11.81 [   9.84..  13.92] |   24.65 [  21.33.. 218.22] | 6568463 [1940013..6778806] |  3.21 [ 3.11.. 3.64] |  3.20 [ 3.11.. 3.64]
    32 | iter=16384 |   2.68 [  2.46..  2.72] |   11.81 [  10.32..  12.06] |   30.98 [  25.48.. 142.29] | 6533901 [1410412..6932224] |  3.36 [ 3.10.. 3.71] |  3.54 [ 3.33.. 4.16]
    32 | time=5us   |   2.58 [  2.57..  2.72] |   21.25 [  19.49..  22.54] |   54.43 [  37.45..  66.70] | 6900441 [6625978..7034895] |  3.46 [ 3.40.. 3.68] |  3.65 [ 3.57.. 3.90]
    32 | time=20us  |   2.79 [  2.58..  2.82] |   11.75 [  10.82..  12.79] |   26.76 [  24.10..  49.27] | 6859808 [6711937..7059107] |  3.44 [ 3.16.. 3.50] |  3.40 [ 3.13.. 3.47]
    32 | time=50us  |   2.65 [  2.40..  3.10] |   12.57 [  10.75..  13.61] |   24.46 [  22.77..  97.08] | 6286355 [5903533..6822434] |  3.44 [ 3.01.. 3.84] |  3.43 [ 2.99.. 3.83]

--- (b2) 5-Round Summary (median [min..max]) ---
  clis | pair           |   p50_us med [min..max] |     p99_us med [min..max] |       req/s med [min..max] |    cli_cpu [min..max] |    rly_cpu [min..max]
     1 | c=1024/r=1024  |   0.86 [  0.79..  0.87] |    2.90 [   2.75..   2.97] |  994515 [ 961765..1052178] |  1.01 [ 0.95.. 1.05] |  1.01 [ 0.95.. 1.04]
     1 | c=1024/r=0     |   4.58 [  4.54..  4.76] |    7.32 [   7.06..   8.81] |  207931 [ 203218.. 212756] |  4.78 [ 4.68.. 4.89] |  2.64 [ 2.58.. 2.68]
     1 | c=0/r=1024     |   4.46 [  4.42..  4.63] |    7.26 [   6.75..   9.10] |  219485 [ 207350.. 225746] |  2.54 [ 2.50.. 2.65] |  4.54 [ 4.40.. 4.79]
     1 | c=20us/r=20us  |   0.84 [  0.76..  0.86] |    2.59 [   2.53..   2.90] | 1011352 [ 718270..1032730] |  0.97 [ 0.96.. 1.04] |  0.97 [ 0.96.. 1.03]
     1 | c=20us/r=0     |   3.88 [  3.81..  4.87] |    7.59 [   6.85..   9.76] |  217543 [ 202513.. 229652] |  4.32 [ 4.31.. 4.90] |  2.54 [ 2.48.. 2.75]
     1 | c=0/r=20us     |   4.61 [  4.49..  4.76] |    9.12 [   7.65..   9.54] |  206341 [ 195035.. 217000] |  2.59 [ 2.55.. 2.78] |  4.78 [ 4.58.. 4.93]
     1 | c=5us/r=5us    |   0.83 [  0.76..  0.99] |    2.74 [   2.65..   2.91] |  938558 [ 715358..1068526] |  0.97 [ 0.92.. 1.15] |  0.97 [ 0.90.. 1.13]
     1 | c=5us/r=0      |   4.43 [  4.15..  4.54] |   11.33 [   7.31..  11.99] |  221029 [ 217297.. 223152] |  4.47 [ 4.40.. 4.50] |  2.52 [ 2.49.. 2.54]
    32 | c=1024/r=1024  |   2.67 [  2.57..  2.70] |   11.81 [  11.79..  12.28] | 6691412 [5854559..6902993] |  3.33 [ 3.25.. 3.37] |  3.28 [ 3.21.. 3.33]
    32 | c=1024/r=0     |   6.47 [  6.42..  6.52] |   17.35 [  16.10..  18.54] | 3667865 [3363858..3827289] |  6.70 [ 6.61.. 6.80] |  4.10 [ 4.06.. 4.15]
    32 | c=0/r=1024     |   6.40 [  6.36..  6.56] |   17.24 [  13.57..  19.12] | 3441140 [2779905..3493471] |  4.06 [ 3.96.. 4.18] |  6.75 [ 6.57.. 7.11]
    32 | c=20us/r=20us  |   2.52 [  2.37..  2.80] |   11.36 [   9.61..  19.28] | 6657208 [3633375..6760574] |  3.18 [ 2.93.. 3.60] |  3.15 [ 2.90.. 3.58]
    32 | c=20us/r=0     |   6.48 [  6.44..  6.54] |   17.45 [  14.75..  18.61] | 3536271 [2898224..3717697] |  6.63 [ 6.45.. 7.00] |  4.09 [ 3.97.. 4.25]
    32 | c=0/r=20us     |   6.47 [  6.42..  6.55] |   17.51 [  14.71..  18.27] | 3318304 [3082022..3626019] |  4.08 [ 4.00.. 4.12] |  6.85 [ 6.62.. 6.95]
    32 | c=5us/r=5us    |   2.60 [  2.42..  2.66] |   19.54 [  19.23..  22.86] | 6999598 [6602696..7163268] |  3.45 [ 3.27.. 3.52] |  3.64 [ 3.41.. 3.72]
    32 | c=5us/r=0      |   6.55 [  6.53..  6.58] |   23.60 [  21.46..  27.86] | 3924139 [3570829..4120223] |  6.71 [ 6.64.. 6.84] |  4.29 [ 4.21.. 4.30]

--- (c) 5-Round Summary (median [min..max]) ---
   intvl_us | policy     |     p50_us med [min..max] |     p99_us med [min..max] |   cons_cpu med [min..max] |     wake med [min..max]
         10 | iter=0     |    3.31 [   3.25..   3.46] |   25.13 [  19.67..  30.44] |    3.00 [   2.85..   3.17] | 0.9560 [0.9367..0.9640]
         10 | iter=64    |    3.27 [   3.19..   3.40] |   20.77 [  18.36..  22.69] |    4.18 [   4.10..   4.23] | 0.9613 [0.9580..0.9740]
         10 | iter=256   |    3.14 [   3.06..   3.26] |    7.39 [   5.59..   8.39] |    6.52 [   6.47..   6.61] | 0.9827 [0.9753..0.9847]
         10 | iter=1024  |    0.41 [   0.37..   0.48] |    2.28 [   1.96..   2.53] |   10.37 [  10.33..  10.43] | 0.0000 [0.0000..0.0013]
         10 | iter=4096  |    0.41 [   0.38..   0.48] |    2.24 [   2.14..   2.31] |   10.37 [  10.34..  10.43] | 0.0000 [0.0000..0.0000]
         10 | iter=16384 |    0.47 [   0.35..   0.48] |    2.21 [   2.04..   2.31] |   10.42 [  10.32..  10.44] | 0.0000 [0.0000..0.0000]
         10 | time=5us   |    3.06 [   2.92..   3.29] |    5.37 [   4.90..   5.88] |    7.00 [   6.98..   7.17] | 0.9900 [0.9873..0.9980]
         10 | time=20us  |    0.38 [   0.36..   0.44] |    2.18 [   2.00..   2.36] |   10.34 [  10.31..  10.42] | 0.0007 [0.0000..0.0013]
         10 | time=50us  |    0.39 [   0.34..   0.50] |    2.26 [   2.13..   2.40] |   10.35 [  10.32..  10.42] | 0.0000 [0.0000..0.0000]
        100 | iter=0     |    7.08 [   6.85..   7.12] |  252.94 [ 219.52.. 292.91] |    3.88 [   3.66..   4.63] | 0.9100 [0.7775..0.9400]
        100 | iter=64    |    7.01 [   6.82..   7.16] |  266.39 [ 211.99.. 292.61] |    4.91 [   4.82..   5.07] | 0.9200 [0.8975..0.9375]
        100 | iter=256   |    7.05 [   6.91..   7.20] |  233.02 [ 183.40.. 278.74] |    8.17 [   8.13..   8.34] | 0.9450 [0.8250..0.9725]
        100 | iter=1024  |    6.99 [   6.88..   7.07] |  206.00 [  12.21.. 257.94] |   21.62 [  20.08..  22.44] | 0.9625 [0.8375..1.0000]
        100 | iter=4096  |    6.90 [   6.80..   7.20] |   13.81 [  11.88.. 240.54] |   77.76 [  71.41..  78.85] | 0.9950 [0.8800..1.0000]
        100 | iter=16384 |    0.39 [   0.34..   0.49] |    2.81 [   2.76..   3.07] |  100.36 [ 100.31.. 100.42] | 0.0000 [0.0000..0.0000]
        100 | time=5us   |    6.99 [   6.86..   7.95] |  254.84 [ 192.97.. 309.04] |    8.65 [   8.42..   8.76] | 0.8975 [0.7075..0.9675]
        100 | time=20us  |    6.97 [   6.93..  51.55] |  254.44 [  92.42.. 320.72] |   22.12 [  17.28..  23.47] | 0.8900 [0.5675..0.9875]
        100 | time=50us  |    6.99 [   6.88..   7.08] |   12.50 [  11.45..  15.35] |   53.72 [  53.60..  53.73] | 1.0000 [1.0000..1.0000]
       1000 | iter=0     |  135.99 [  29.89.. 149.13] |  303.52 [ 209.13.. 335.85] |   16.47 [  12.10..  17.57] | 1.0000 [1.0000..1.0000]
       1000 | iter=64    |  131.94 [ 117.33.. 147.97] |  246.89 [ 210.55.. 318.68] |   18.18 [  15.07..  19.00] | 1.0000 [1.0000..1.0000]
       1000 | iter=256   |  129.22 [ 121.10.. 149.22] |  238.52 [ 222.98.. 291.30] |   20.77 [  20.14..  22.17] | 1.0000 [1.0000..1.0000]
       1000 | iter=1024  |  146.87 [ 134.79.. 147.99] |  258.10 [ 200.74.. 330.57] |   34.62 [  33.05..  35.64] | 1.0000 [1.0000..1.0000]
       1000 | iter=4096  |  139.87 [  89.41.. 154.10] |  263.13 [ 226.12.. 320.85] |   90.75 [  86.97..  95.16] | 1.0000 [1.0000..1.0000]
       1000 | iter=16384 |  129.95 [ 116.25.. 157.83] |  233.88 [ 193.12.. 286.53] |  313.43 [ 308.46.. 317.56] | 1.0000 [1.0000..1.0000]
       1000 | time=5us   |  141.91 [ 122.32.. 149.84] |  218.22 [ 178.88.. 231.65] |   22.12 [  21.36..  23.19] | 1.0000 [1.0000..1.0000]
       1000 | time=20us  |  140.60 [ 119.19.. 160.45] |  225.79 [ 181.90.. 238.45] |   36.91 [  35.72..  37.31] | 1.0000 [1.0000..1.0000]
       1000 | time=50us  |  126.40 [ 121.29.. 150.50] |  223.75 [ 184.20.. 230.13] |   67.88 [  65.67..  69.57] | 1.0000 [1.0000..1.0000]
      10000 | iter=0     |  138.90 [ 120.19.. 238.81] |  229.43 [ 182.98.. 340.43] |   19.97 [  19.37..  22.21] | 1.0000 [1.0000..1.0000]
      10000 | iter=64    |  128.44 [  84.93.. 164.05] |  301.30 [ 191.91.. 404.82] |   21.22 [  19.89..  23.91] | 1.0000 [1.0000..1.0000]
      10000 | iter=256   |  143.14 [ 129.75.. 168.06] |  238.38 [ 223.51.. 332.32] |   24.12 [  23.84..  24.76] | 1.0000 [1.0000..1.0000]
      10000 | iter=1024  |  140.07 [ 131.98.. 183.81] |  226.66 [ 202.20.. 249.91] |   38.97 [  38.72..  43.08] | 1.0000 [1.0000..1.0000]
      10000 | iter=4096  |  136.17 [ 129.56.. 166.51] |  242.49 [ 212.16.. 317.59] |   96.71 [  90.90..  98.92] | 1.0000 [1.0000..1.0000]
      10000 | iter=16384 |  133.73 [ 122.50.. 168.60] |  245.09 [ 211.35.. 299.94] |  323.21 [ 310.87.. 331.40] | 1.0000 [1.0000..1.0000]
      10000 | time=5us   |  132.55 [ 126.28.. 168.12] |  237.72 [ 227.08.. 288.39] |   25.00 [  24.51..  27.11] | 1.0000 [1.0000..1.0000]
      10000 | time=20us  |  147.05 [ 126.61.. 167.20] |  203.02 [ 170.16.. 311.29] |   39.85 [  39.64..  41.07] | 1.0000 [1.0000..1.0000]
      10000 | time=50us  |  125.64 [  80.60.. 153.41] |  344.15 [ 175.50.. 378.48] |   70.34 [  69.85..  71.56] | 1.0000 [1.0000..1.0000]

--- (d) 5-Round Summary (median [min..max]) ---
  delay_us | policy     |       p50_us med [min..max] |       p99_us med [min..max] |    cli_cpu med [min..max] |     wake med [min..max]
       100 | iter=0     |   171.00 [  170.66..  280.52] |   524.69 [  450.06..  630.08] |    9.23 [   7.72..  14.10] | 1.0000 [1.0000..1.0000]
       100 | iter=64    |   171.10 [  170.23..  191.74] |   581.67 [  410.28..  629.90] |   10.46 [   9.40..  14.68] | 1.0000 [1.0000..1.0000]
       100 | iter=256   |   171.12 [  170.59..  172.28] |   528.53 [  461.32..  564.26] |   13.94 [  13.63..  14.38] | 1.0000 [1.0000..1.0000]
       100 | iter=1024  |   170.96 [  170.53..  172.01] |   516.37 [  466.77..  579.30] |   27.20 [  26.47..  30.18] | 1.0000 [1.0000..1.0000]
       100 | iter=4096  |   170.67 [  170.61..  170.96] |   460.97 [  409.38..  541.19] |   80.41 [  79.90..  81.46] | 1.0000 [1.0000..1.0000]
       100 | iter=16384 |   159.22 [  158.82..  159.64] |   165.24 [  163.70..  166.74] |  158.43 [ 158.10.. 158.69] | 0.0000 [0.0000..0.0033]
       100 | time=5us   |   170.62 [  170.38..  171.27] |   470.46 [  446.03..  562.84] |   14.12 [  12.73..  14.86] | 1.0000 [1.0000..1.0000]
       100 | time=20us  |   170.93 [  170.57..  171.06] |   512.39 [  473.71..  565.91] |   28.96 [  28.76..  29.69] | 1.0000 [1.0000..1.0000]
       100 | time=50us  |   170.65 [  170.41..  171.15] |   461.19 [  399.05..  557.25] |   58.24 [  57.48..  58.74] | 1.0000 [1.0000..1.0000]
      1000 | iter=0     |  1307.51 [ 1205.92.. 1351.23] |  1566.75 [ 1472.15.. 1649.17] |   19.10 [  19.05..  20.92] | 1.0000 [1.0000..1.0000]
      1000 | iter=64    |  1289.66 [ 1228.25.. 1347.85] |  1548.44 [ 1442.81.. 1610.39] |   22.32 [  21.39..  23.71] | 1.0000 [1.0000..1.0000]
      1000 | iter=256   |  1229.67 [ 1204.05.. 1381.06] |  1552.95 [ 1443.45.. 1596.96] |   25.10 [  23.93..  26.53] | 1.0000 [1.0000..1.0000]
      1000 | iter=1024  |  1229.90 [ 1215.22.. 1361.20] |  1543.08 [ 1483.98.. 1617.34] |   39.70 [  38.16..  41.18] | 1.0000 [1.0000..1.0000]
      1000 | iter=4096  |  1215.29 [ 1187.09.. 1341.81] |  1490.79 [ 1423.47.. 1587.38] |   95.08 [  92.56..  96.16] | 1.0000 [1.0000..1.0000]
      1000 | iter=16384 |  1241.76 [ 1208.31.. 1328.47] |  1495.91 [ 1474.57.. 1584.59] |  315.93 [ 313.26.. 320.40] | 1.0000 [1.0000..1.0000]
      1000 | time=5us   |  1247.94 [ 1218.24.. 1363.37] |  1553.10 [ 1491.80.. 1637.35] |   26.13 [  25.59..  27.13] | 1.0000 [1.0000..1.0000]
      1000 | time=20us  |  1212.66 [ 1206.88.. 1330.53] |  1473.17 [ 1464.63.. 1536.18] |   40.48 [  39.66..  42.86] | 1.0000 [1.0000..1.0000]
      1000 | time=50us  |  1243.05 [ 1207.82.. 1341.24] |  1566.38 [ 1494.77.. 1688.98] |   70.93 [  69.44..  72.91] | 1.0000 [1.0000..1.0000]

ring_spin (full) finished in 31.79s
```

**Sweep, run 3**

```
--- (a) 5-Round Summary (median [min..max]) ---
  policy     |     p50_us med [min..max] |     p99_us med [min..max] |    ns/iter med [min..max]
  iter=64    |    1.21 [   1.18..   1.23] |    1.22 [   1.18..   1.26] |    18.94 [ 18.42.. 19.20]
  iter=256   |    4.58 [   4.52..   4.73] |    5.92 [   4.63..   9.10] |    17.90 [ 17.65.. 18.47]
  iter=1024  |   18.14 [  17.90..  18.26] |   25.54 [  25.01..  27.77] |    17.72 [ 17.48.. 17.83]
  iter=4096  |   72.14 [  70.15..  72.30] |   88.19 [  86.71..  91.81] |    17.61 [ 17.13.. 17.65]
  iter=16384 |  289.95 [ 288.59.. 290.43] |  343.21 [ 334.96.. 344.30] |    17.70 [ 17.61.. 17.73]
  time=5us   |    5.21 [   5.18..   5.36] |    5.46 [   5.30..   5.46] |                         -
  time=20us  |   20.27 [  20.21..  20.29] |   21.50 [  20.48..  26.27] |                         -
  time=50us  |   50.25 [  50.24..  50.28] |   50.54 [  50.52..  52.90] |                         -

--- (b1) 5-Round Summary (median [min..max]) ---
  clis | policy     |   p50_us med [min..max] |     p99_us med [min..max] |    p999_us med [min..max] |       req/s med [min..max] |    cli_cpu [min..max] |    rly_cpu [min..max]
     1 | iter=0     |   7.01 [  6.62..  7.14] |   13.89 [  11.75..  15.48] |   21.80 [  21.19..  26.95] |  136878 [ 135285.. 143368] |  3.75 [ 3.52.. 3.80] |  3.74 [ 3.52.. 3.79]
     1 | iter=64    |   6.73 [  6.54..  9.09] |   16.84 [  14.38..  20.02] |   34.78 [  34.30..  52.59] |  151777 [ 125596.. 160838] |  4.31 [ 3.57.. 4.43] |  4.31 [ 3.52.. 4.43]
     1 | iter=256   |   0.88 [  0.80..  0.98] |    2.93 [   2.56..  10.78] |   18.70 [  13.07.. 358.13] |  869488 [ 353326.. 988525] |  1.07 [ 0.96.. 1.33] |  1.06 [ 0.95.. 1.32]
     1 | iter=1024  |   0.84 [  0.78..  0.90] |    2.66 [   2.58..   2.86] |   11.53 [   9.13..  18.68] |  982572 [ 741421..1053035] |  0.97 [ 0.93.. 1.06] |  0.96 [ 0.92.. 1.05]
     1 | iter=4096  |   0.85 [  0.77..  0.95] |    2.68 [   2.48..   2.96] |   10.77 [   9.81..  20.27] |  904650 [ 649409..1061122] |  1.00 [ 0.91.. 1.20] |  1.00 [ 0.91.. 1.20]
     1 | iter=16384 |   0.84 [  0.82..  1.00] |    2.71 [   2.53..   2.79] |   10.56 [   7.97..  12.36] |  949916 [ 865102..1017774] |  1.03 [ 0.95.. 1.13] |  1.03 [ 1.00.. 1.18]
     1 | time=5us   |   0.83 [  0.81..  1.01] |    2.77 [   2.61..   4.21] |   12.77 [  11.46..  25.79] |  930658 [ 676271.. 974308] |  1.00 [ 0.95.. 1.20] |  0.99 [ 0.95.. 1.19]
     1 | time=20us  |   0.82 [  0.74..  0.85] |    2.69 [   2.57..   2.76] |   10.87 [   7.62..  11.76] |  985026 [ 854210..1080279] |  0.97 [ 0.88.. 1.02] |  0.96 [ 0.87.. 1.01]
     1 | time=50us  |   0.81 [  0.80..  0.84] |    2.73 [   2.40..   2.78] |   11.55 [  10.66.. 287.01] |  928474 [ 676008.. 956467] |  0.99 [ 0.96.. 1.06] |  0.98 [ 0.95.. 1.05]
     2 | iter=0     |   6.82 [  6.70..  6.92] |   14.21 [  10.94..  16.25] |   23.97 [  17.29..  27.14] |  277807 [ 270874.. 281796] |  3.60 [ 3.55.. 3.72] |  3.63 [ 3.59.. 3.72]
     2 | iter=64    |   6.67 [  6.54..  6.82] |   16.59 [  13.61..  16.85] |   37.81 [  26.25.. 306.29] |  288175 [ 270708.. 317558] |  4.24 [ 3.57.. 4.50] |  4.16 [ 3.73.. 4.58]
     2 | iter=256   |   0.92 [  0.81..  1.05] |    3.22 [   3.04..   4.18] |  317.44 [  15.29.. 348.12] |  957607 [ 685565..1562951] |  1.14 [ 1.02.. 1.24] |  1.11 [ 0.99.. 1.22]
     2 | iter=1024  |   0.94 [  0.85..  1.00] |    2.91 [   2.77..   2.97] |   14.09 [  11.31.. 317.53] | 1596419 [ 925454..1644404] |  1.09 [ 1.05.. 1.16] |  1.07 [ 1.03.. 1.14]
     2 | iter=4096  |   0.92 [  0.89..  0.96] |    2.97 [   2.89..   3.11] |   13.54 [  12.87..  15.13] | 1657533 [1245240..1673117] |  1.10 [ 1.08.. 1.15] |  1.09 [ 1.09.. 1.15]
     2 | iter=16384 |   0.92 [  0.88..  0.97] |    2.82 [   2.69..   3.01] |   12.89 [  10.46..  15.21] | 1752988 [1540879..1823422] |  1.09 [ 1.03.. 1.16] |  1.17 [ 1.12.. 1.23]
     2 | time=5us   |   0.93 [  0.88..  0.99] |    2.88 [   2.84..   3.55] |   13.01 [  12.28..  18.50] | 1688111 [1438279..1783772] |  1.05 [ 1.04.. 1.14] |  1.03 [ 1.02.. 1.11]
     2 | time=20us  |   0.87 [  0.81..  0.93] |    2.89 [   2.58..   3.08] |   12.88 [  11.71..  28.86] | 1633096 [1145624..1894783] |  1.03 [ 1.00.. 1.12] |  1.00 [ 0.99.. 1.09]
     2 | time=50us  |   0.89 [  0.84..  0.96] |    2.75 [   2.68..   2.83] |   12.90 [  12.34..  14.36] | 1772390 [1508522..1921017] |  1.08 [ 1.00.. 1.11] |  1.06 [ 1.00.. 1.11]
     8 | iter=0     |   7.20 [  7.19..  7.45] |   16.60 [  16.15..  17.89] |   32.38 [  29.57.. 204.68] |  924957 [ 902365..1015502] |  3.86 [ 3.84.. 4.01] |  4.00 [ 3.90.. 4.26]
     8 | iter=64    |   7.09 [  6.99..  7.34] |   16.86 [  16.33..  20.75] |   35.09 [  32.69..  38.45] | 1113274 [1023564..1153446] |  4.16 [ 3.78.. 4.44] |  4.23 [ 3.88.. 4.52]
     8 | iter=256   |   1.13 [  1.12..  1.17] |    3.71 [   3.55..   4.05] |   16.48 [  14.00..  21.13] | 4933667 [4662215..5476021] |  1.37 [ 1.35.. 1.38] |  1.33 [ 1.32.. 1.36]
     8 | iter=1024  |   1.14 [  1.12..  1.18] |    3.50 [   3.46..   3.78] |   14.11 [  11.55..  17.64] | 5109779 [4743548..5648760] |  1.37 [ 1.35.. 1.41] |  1.34 [ 1.32.. 1.39]
     8 | iter=4096  |   1.16 [  1.09..  1.19] |    3.54 [   3.46..   3.72] |   15.64 [  12.86..  17.54] | 5442002 [5040016..5507078] |  1.40 [ 1.36.. 1.42] |  1.42 [ 1.34.. 1.42]
     8 | iter=16384 |   1.16 [  1.11..  1.17] |    3.35 [   3.33..   3.43] |   13.22 [  13.00..  22.61] | 5296914 [4621058..5818715] |  1.39 [ 1.33.. 1.47] |  1.57 [ 1.52.. 1.58]
     8 | time=5us   |   1.15 [  1.11..  1.17] |    3.76 [   3.26..   4.63] |   19.60 [  15.21..  33.43] | 5130080 [4738348..5788938] |  1.38 [ 1.33.. 1.44] |  1.35 [ 1.30.. 1.41]
     8 | time=20us  |   1.15 [  1.11..  1.16] |    3.42 [   3.33..   3.54] |   13.41 [  12.04..  14.17] | 5510221 [4781425..5752490] |  1.36 [ 1.32.. 1.38] |  1.35 [ 1.31.. 1.35]
     8 | time=50us  |   1.13 [  1.11..  1.14] |    3.39 [   3.29..   3.54] |   13.30 [  12.59..  18.64] | 5724161 [4863291..5877069] |  1.35 [ 1.33.. 1.37] |  1.34 [ 1.33.. 1.37]
    32 | iter=0     |  10.41 [ 10.17.. 10.46] |   23.55 [  22.72..  24.44] |   38.53 [  34.38..  41.10] | 2797693 [2705100..2844472] |  5.58 [ 5.40.. 5.70] |  5.80 [ 5.57.. 5.90]
    32 | iter=64    |   9.82 [  9.76.. 10.05] |   23.77 [  23.05..  27.49] |   39.88 [  39.23..  56.26] | 2835158 [2555805..2936782] |  6.91 [ 6.80.. 6.98] |  7.14 [ 7.00.. 7.15]
    32 | iter=256   |   2.86 [  2.63..  2.91] |   21.18 [  20.73..  24.15] |   55.42 [  39.87..  84.40] | 6513033 [6298503..6931037] |  3.79 [ 3.42.. 3.90] |  3.97 [ 3.52.. 4.16]
    32 | iter=1024  |   2.92 [  2.51..  3.05] |   12.01 [  11.35..  13.28] |   26.50 [  21.53..  56.75] | 6557570 [6203460..6688525] |  3.59 [ 3.17.. 3.79] |  3.56 [ 3.14.. 3.75]
    32 | iter=4096  |   2.83 [  2.70..  2.89] |   14.52 [  11.56..  16.00] |  168.82 [  22.20.. 219.57] | 4235626 [1840749..6921620] |  3.68 [ 3.50.. 3.80] |  3.70 [ 3.51.. 3.83]
    32 | iter=16384 |   2.77 [  2.31..  2.98] |   12.51 [   9.85..  14.17] |   26.00 [  21.72..  27.42] | 6231754 [5763736..6525686] |  3.56 [ 2.95.. 3.78] |  3.73 [ 3.12.. 3.92]
    32 | time=5us   |   2.73 [  2.68..  2.78] |   21.11 [  19.68..  23.09] |   46.09 [  40.42..  58.34] | 6536885 [6186726..7180256] |  3.68 [ 3.50.. 3.76] |  3.95 [ 3.70.. 4.04]
    32 | time=20us  |   2.88 [  2.79..  3.06] |   13.55 [  12.96..  36.57] |   53.22 [  27.74..  58.66] | 6717397 [2967273..6982818] |  3.70 [ 3.54.. 3.75] |  3.68 [ 3.51.. 3.73]
    32 | time=50us  |   2.76 [  2.43..  2.91] |   12.64 [  10.03..  12.79] |   23.23 [  21.30..  30.67] | 6576643 [6525292..6690067] |  3.46 [ 3.01.. 3.59] |  3.44 [ 2.99.. 3.58]

--- (b2) 5-Round Summary (median [min..max]) ---
  clis | pair           |   p50_us med [min..max] |     p99_us med [min..max] |       req/s med [min..max] |    cli_cpu [min..max] |    rly_cpu [min..max]
     1 | c=1024/r=1024  |   0.87 [  0.80..  0.97] |    2.90 [   2.84..   3.16] |  968242 [ 894262..1058191] |  1.04 [ 0.95.. 1.12] |  1.03 [ 0.95.. 1.12]
     1 | c=1024/r=0     |   4.64 [  4.51..  5.02] |    8.37 [   6.96..   8.87] |  203923 [ 192303.. 215313] |  4.86 [ 4.62.. 5.18] |  2.66 [ 2.58.. 2.93]
     1 | c=0/r=1024     |   4.47 [  4.36..  4.77] |    7.30 [   6.69..   8.40] |  216828 [ 208284.. 222363] |  2.54 [ 2.52.. 2.73] |  4.59 [ 4.44.. 4.77]
     1 | c=20us/r=20us  |   0.82 [  0.79..  0.91] |    2.79 [   2.60..   2.95] |  974810 [ 853743..1058365] |  0.98 [ 0.92.. 1.07] |  0.97 [ 0.92.. 1.06]
     1 | c=20us/r=0     |   4.53 [  4.46..  4.66] |    7.34 [   6.91..   9.71] |  215089 [ 179965.. 219972] |  4.64 [ 4.52.. 5.50] |  2.55 [ 2.48.. 2.62]
     1 | c=0/r=20us     |   4.55 [  4.41..  4.84] |    8.32 [   6.92..   9.57] |  203998 [ 195939.. 220667] |  2.59 [ 2.53.. 2.85] |  4.86 [ 4.53.. 5.03]
     1 | c=5us/r=5us    |   0.80 [  0.69..  0.86] |    2.72 [   2.65..   4.19] | 1007624 [ 539698..1168891] |  0.95 [ 0.83.. 1.10] |  0.93 [ 0.82.. 1.08]
     1 | c=5us/r=0      |   4.56 [  4.42..  4.93] |    9.31 [   7.42..  12.51] |  208491 [ 196583.. 221238] |  4.74 [ 4.49.. 5.02] |  2.60 [ 2.46.. 2.83]
    32 | c=1024/r=1024  |   2.68 [  2.42..  2.88] |   12.24 [  10.19..  13.06] | 6291571 [6077909..6650751] |  3.37 [ 3.08.. 3.60] |  3.33 [ 3.04.. 3.57]
    32 | c=1024/r=0     |   6.46 [  6.32..  6.52] |   16.51 [  15.13..  18.94] | 3487735 [3225349..3754018] |  6.54 [ 6.32.. 6.79] |  4.08 [ 3.95.. 4.16]
    32 | c=0/r=1024     |   6.40 [  6.37..  6.58] |   16.86 [  14.07..  17.89] | 3456562 [2920241..3640553] |  4.05 [ 3.98.. 4.16] |  6.74 [ 6.61.. 6.94]
    32 | c=20us/r=20us  |   2.83 [  2.66..  2.94] |   12.74 [  10.91..  14.63] | 6717566 [6089187..7238336] |  3.52 [ 3.30.. 3.66] |  3.49 [ 3.26.. 3.64]
    32 | c=20us/r=0     |   6.46 [  6.35..  6.47] |   15.93 [  15.13..  18.03] | 3190451 [2999583..3685101] |  6.53 [ 6.37.. 6.72] |  4.08 [ 3.97.. 4.12]
    32 | c=0/r=20us     |   6.41 [  6.26..  6.51] |   14.50 [  14.04..  18.32] | 3496402 [3157183..3811361] |  4.00 [ 3.87.. 4.16] |  6.66 [ 6.40.. 6.89]
    32 | c=5us/r=5us    |   2.71 [  2.58..  2.83] |   20.76 [  19.07..  22.24] | 6723522 [6635949..6880003] |  3.63 [ 3.51.. 3.79] |  3.85 [ 3.71.. 4.04]
    32 | c=5us/r=0      |   6.50 [  6.47..  6.51] |   22.08 [  20.93..  25.74] | 3980166 [3652517..4226149] |  6.58 [ 6.43.. 6.74] |  4.22 [ 4.13.. 4.28]

--- (c) 5-Round Summary (median [min..max]) ---
   intvl_us | policy     |     p50_us med [min..max] |     p99_us med [min..max] |   cons_cpu med [min..max] |     wake med [min..max]
         10 | iter=0     |    3.17 [   3.11..   3.25] |   22.37 [  21.11..  24.77] |    2.99 [   2.72..   3.37] | 0.9593 [0.9573..0.9653]
         10 | iter=64    |    3.12 [   3.02..   3.12] |   21.21 [  18.16..  23.38] |    4.07 [   3.91..   4.14] | 0.9593 [0.9520..0.9733]
         10 | iter=256   |    2.88 [   2.85..   3.15] |    5.91 [   4.87..   8.17] |    6.41 [   6.34..   6.66] | 0.9853 [0.9793..0.9887]
         10 | iter=1024  |    0.37 [   0.34..   0.41] |    2.19 [   2.18..   2.21] |   10.34 [  10.31..  10.39] | 0.0007 [0.0000..0.0020]
         10 | iter=4096  |    0.41 [   0.36..   0.47] |    2.25 [   2.05..   2.28] |   10.39 [  10.32..  10.43] | 0.0000 [0.0000..0.0000]
         10 | iter=16384 |    0.40 [   0.35..   0.45] |    2.24 [   2.13..   2.30] |   10.39 [  10.32..  10.42] | 0.0000 [0.0000..0.0000]
         10 | time=5us   |    2.92 [   2.84..   3.15] |    4.89 [   4.84..   5.67] |    7.05 [   6.98..   7.19] | 0.9933 [0.9920..0.9980]
         10 | time=20us  |    0.41 [   0.35..   0.45] |    2.18 [   2.09..   2.23] |   10.34 [  10.33..  10.42] | 0.0013 [0.0007..0.0033]
         10 | time=50us  |    0.37 [   0.35..   0.42] |    2.18 [   2.00..   2.32] |   10.36 [  10.33..  10.39] | 0.0000 [0.0000..0.0000]
        100 | iter=0     |    6.98 [   6.81..   7.22] |  268.13 [ 227.79.. 301.28] |    4.02 [   3.73..   4.24] | 0.8575 [0.8025..0.9325]
        100 | iter=64    |    7.04 [   6.79..   7.66] |  278.79 [ 264.25.. 328.91] |    5.16 [   4.74..   5.54] | 0.8300 [0.7200..0.9325]
        100 | iter=256   |    9.38 [   6.75..  20.63] |  284.68 [ 239.24.. 315.43] |    8.21 [   7.96..   8.33] | 0.6975 [0.6450..0.9125]
        100 | iter=1024  |    6.83 [   6.74..   7.09] |  254.08 [ 229.45.. 274.92] |   20.24 [  19.35..  21.27] | 0.8700 [0.8025..0.9525]
        100 | iter=4096  |    6.99 [   6.75..   7.00] |   13.94 [  10.10..  14.61] |   78.15 [  78.01..  78.55] | 0.9975 [0.9950..0.9975]
        100 | iter=16384 |    0.39 [   0.37..   0.44] |    2.81 [   2.64..   2.99] |  100.43 [ 100.33.. 100.45] | 0.0000 [0.0000..0.0000]
        100 | time=5us   |    7.07 [   6.93..   7.19] |  268.68 [ 250.42.. 316.42] |    8.63 [   8.48..   8.83] | 0.8500 [0.8125..0.9050]
        100 | time=20us  |    7.01 [   6.76..   7.23] |  259.08 [ 220.71.. 284.17] |   20.80 [  20.12..  21.97] | 0.8175 [0.7625..0.8800]
        100 | time=50us  |    6.78 [   6.66..   6.98] |   12.75 [  12.03..  13.23] |   53.54 [  53.44..  53.74] | 1.0000 [1.0000..1.0000]
       1000 | iter=0     |  132.62 [ 123.11.. 147.23] |  239.75 [ 178.38.. 294.26] |   16.14 [  15.89..  17.07] | 1.0000 [1.0000..1.0000]
       1000 | iter=64    |  130.94 [ 122.63.. 147.97] |  225.46 [ 192.38.. 254.69] |   17.74 [  17.73..  18.15] | 1.0000 [1.0000..1.0000]
       1000 | iter=256   |  145.29 [ 123.57.. 154.56] |  241.20 [ 218.35.. 248.33] |   21.13 [  20.17..  21.53] | 1.0000 [1.0000..1.0000]
       1000 | iter=1024  |  145.31 [ 133.84.. 155.16] |  231.14 [ 188.56.. 284.98] |   34.26 [  33.51..  36.24] | 1.0000 [1.0000..1.0000]
       1000 | iter=4096  |  149.17 [ 130.65.. 153.26] |  254.05 [ 222.74.. 276.30] |   89.40 [  87.66..  91.78] | 1.0000 [1.0000..1.0000]
       1000 | iter=16384 |  147.81 [ 131.60.. 151.48] |  237.09 [ 184.66.. 246.38] |  306.79 [ 305.18.. 310.22] | 1.0000 [1.0000..1.0000]
       1000 | time=5us   |  150.53 [ 136.73.. 154.04] |  259.47 [ 249.80.. 314.02] |   21.64 [  21.41..  23.67] | 1.0000 [1.0000..1.0000]
       1000 | time=20us  |  147.12 [ 132.32.. 153.01] |  250.85 [ 216.10.. 308.84] |   36.94 [  36.46..  37.60] | 1.0000 [1.0000..1.0000]
       1000 | time=50us  |  149.28 [ 131.34.. 162.56] |  253.37 [ 202.08.. 326.07] |   66.68 [  65.47..  67.52] | 1.0000 [1.0000..1.0000]
      10000 | iter=0     |  162.37 [ 128.10.. 168.84] |  228.22 [ 172.35.. 242.46] |   18.84 [  18.72..  19.30] | 1.0000 [1.0000..1.0000]
      10000 | iter=64    |  158.39 [ 127.05.. 171.33] |  213.66 [ 163.85.. 255.40] |   20.26 [  19.89..  23.10] | 1.0000 [1.0000..1.0000]
      10000 | iter=256   |  162.44 [ 158.23.. 166.65] |  246.19 [ 203.05.. 251.93] |   23.84 [  23.27..  25.74] | 1.0000 [1.0000..1.0000]
      10000 | iter=1024  |  157.70 [ 135.28.. 170.63] |  257.93 [ 210.21.. 350.70] |   39.32 [  38.39..  41.55] | 1.0000 [1.0000..1.0000]
      10000 | iter=4096  |  138.47 [ 126.89.. 169.70] |  218.73 [ 189.52.. 289.74] |   97.71 [  94.73.. 102.82] | 1.0000 [1.0000..1.0000]
      10000 | iter=16384 |  135.37 [ 127.25.. 156.46] |  211.93 [ 181.86.. 371.10] |  325.83 [ 317.49.. 331.85] | 1.0000 [1.0000..1.0000]
      10000 | time=5us   |  161.64 [ 136.27.. 162.86] |  249.58 [ 218.64.. 330.63] |   25.17 [  24.46..  25.99] | 1.0000 [1.0000..1.0000]
      10000 | time=20us  |  166.18 [ 127.36.. 178.74] |  200.08 [ 176.39.. 410.91] |   39.77 [  39.15..  39.95] | 1.0000 [1.0000..1.0000]
      10000 | time=50us  |  161.06 [ 136.29.. 179.45] |  226.56 [ 222.59.. 287.16] |   69.32 [  69.15..  70.77] | 1.0000 [1.0000..1.0000]

--- (d) 5-Round Summary (median [min..max]) ---
  delay_us | policy     |       p50_us med [min..max] |       p99_us med [min..max] |    cli_cpu med [min..max] |     wake med [min..max]
       100 | iter=0     |   174.87 [  171.15..  180.33] |   562.40 [  538.45..  631.64] |   11.85 [  10.57..  12.66] | 1.0000 [1.0000..1.0000]
       100 | iter=64    |   171.40 [  170.38..  285.88] |   571.69 [  531.10..  613.94] |   11.63 [  10.82..  15.29] | 1.0000 [1.0000..1.0000]
       100 | iter=256   |   176.79 [  170.91..  286.20] |   591.70 [  544.84..  604.48] |   16.96 [  15.53..  18.70] | 1.0000 [1.0000..1.0000]
       100 | iter=1024  |   171.22 [  170.42..  285.78] |   532.04 [  460.43..  593.83] |   29.16 [  27.74..  32.37] | 1.0000 [1.0000..1.0000]
       100 | iter=4096  |   172.24 [  170.77..  317.34] |   573.33 [  532.27..  590.45] |   85.54 [  83.17..  88.72] | 1.0000 [1.0000..1.0000]
       100 | iter=16384 |   159.48 [  159.26..  159.57] |   164.66 [  163.74..  167.56] |  158.39 [ 157.95.. 158.47] | 0.0000 [0.0000..0.0000]
       100 | time=5us   |   171.26 [  170.75..  175.97] |   532.33 [  512.03..  632.94] |   15.94 [  15.07..  16.58] | 1.0000 [1.0000..1.0000]
       100 | time=20us  |   171.64 [  170.76..  178.82] |   563.35 [  511.32..  587.06] |   31.35 [  30.03..  32.32] | 1.0000 [1.0000..1.0000]
       100 | time=50us  |   171.51 [  170.94..  179.55] |   591.21 [  581.78..  623.57] |   61.46 [  60.04..  62.57] | 1.0000 [1.0000..1.0000]
      1000 | iter=0     |  1351.70 [ 1269.06.. 1381.48] |  1550.47 [ 1515.78.. 1596.95] |   21.86 [  20.91..  21.93] | 1.0000 [1.0000..1.0000]
      1000 | iter=64    |  1351.70 [ 1309.97.. 1381.55] |  1536.47 [ 1504.96.. 1597.12] |   23.55 [  23.47..  24.29] | 1.0000 [1.0000..1.0000]
      1000 | iter=256   |  1362.20 [ 1319.55.. 1391.74] |  1569.16 [ 1473.79.. 1693.39] |   26.66 [  26.23..  27.27] | 1.0000 [1.0000..1.0000]
      1000 | iter=1024  |  1379.68 [ 1349.14.. 1401.27] |  1577.96 [ 1516.45.. 1627.93] |   41.03 [  40.82..  41.34] | 1.0000 [1.0000..1.0000]
      1000 | iter=4096  |  1352.49 [ 1341.10.. 1382.21] |  1566.47 [ 1545.13.. 1607.20] |   97.57 [  97.02..  99.45] | 1.0000 [1.0000..1.0000]
      1000 | iter=16384 |  1329.94 [ 1277.42.. 1351.78] |  1535.58 [ 1515.16.. 1678.59] |  319.41 [ 315.16.. 325.44] | 1.0000 [1.0000..1.0000]
      1000 | time=5us   |  1360.83 [ 1351.80.. 1381.73] |  1545.81 [ 1515.63.. 1606.98] |   27.03 [  26.94..  27.12] | 1.0000 [1.0000..1.0000]
      1000 | time=20us  |  1352.23 [ 1343.26.. 1379.61] |  1575.47 [ 1558.03.. 1663.08] |   42.64 [  41.88..  42.87] | 1.0000 [1.0000..1.0000]
      1000 | time=50us  |  1348.59 [ 1310.75.. 1381.63] |  1581.32 [ 1519.40.. 1596.92] |   72.50 [  72.11..  73.05] | 1.0000 [1.0000..1.0000]

ring_spin (full) finished in 32.52s
```

**Comparison, 100 rounds**

```
--- Compare (b) 100-Round Summary (median [min..max]) ---
  clis | variant        |   p50_us med [min..max] |     p99_us med [min..max] |    p999_us med [min..max] |       req/s med [min..max] |    cli_cpu [min..max] |    rly_cpu [min..max]
     1 | old(1024/1024) |   0.86 [  0.77..  1.02] |    2.86 [   2.55..   3.64] |   10.90 [   6.09..  16.53] |  976846 [ 814052..1096781] |  1.02 [ 0.91.. 1.17] |  1.02 [ 0.91.. 1.16]
     1 | new(20us/20us) |   0.84 [  0.73..  0.97] |    2.77 [   2.55..   2.98] |   12.18 [   5.46..  14.93] |  993581 [ 865062..1147312] |  0.99 [ 0.88.. 1.12] |  0.98 [ 0.87.. 1.11]
     2 | old(1024/1024) |   0.91 [  0.84..  1.02] |    2.92 [   2.69..   3.67] |   13.83 [   7.82..  16.58] | 1749352 [1469652..2011076] |  1.08 [ 1.01.. 1.18] |  1.07 [ 0.99.. 1.17]
     2 | new(20us/20us) |   0.90 [  0.81..  0.99] |    2.90 [   2.67..   3.48] |   13.13 [   8.57..  15.94] | 1796103 [1525358..1966305] |  1.06 [ 0.97.. 1.16] |  1.05 [ 0.96.. 1.16]
     8 | old(1024/1024) |   1.09 [  0.95..  1.18] |    3.42 [   3.11..   4.19] |   16.86 [  13.77.. 358.21] | 4986153 [2138856..6116195] |  1.33 [ 1.20.. 1.42] |  1.30 [ 1.17.. 1.39]
     8 | new(20us/20us) |   1.08 [  0.97..  1.18] |    3.49 [   3.18..   3.80] |   15.49 [  12.18.. 357.93] | 5048939 [2639770..6116426] |  1.31 [ 1.22.. 1.41] |  1.28 [ 1.19.. 1.38]
    32 | old(1024/1024) |   2.71 [  2.07..  3.05] |   12.47 [   8.91..  21.47] |   29.06 [  21.48.. 129.17] | 6615674 [2245043..7425962] |  3.42 [ 2.60.. 3.80] |  3.39 [ 2.56.. 3.78]
    32 | new(20us/20us) |   2.69 [  2.25..  2.96] |   12.34 [   9.72..  18.93] |   30.80 [  20.81..  96.49] | 6642879 [4018195..7426111] |  3.38 [ 2.97.. 3.73] |  3.34 [ 2.93.. 3.70]

--- Compare (c) 100-Round Summary (median [min..max]) ---
   intvl_us | variant        |     p50_us med [min..max] |     p99_us med [min..max] |   cons_cpu med [min..max] |     wake med [min..max]
         10 | old(iter=4096) |    0.40 [   0.36..   0.49] |    2.42 [   2.17.. 144.24] |   10.36 [  10.18..  10.45] | 0.0000 [0.0000..0.0000]
         10 | new(iter=1024) |    0.41 [   0.37..   0.47] |    2.34 [   2.12.. 167.20] |   10.36 [  10.14..  10.44] | 0.0007 [0.0000..0.0020]
        100 | old(iter=4096) |    6.85 [   6.72..   7.16] |   12.84 [   9.75.. 181.15] |   77.50 [  76.47..  79.41] | 1.0000 [0.9575..1.0000]
        100 | new(iter=1024) |    6.95 [   6.77..   7.81] |  246.09 [  10.48.. 316.35] |   20.76 [  18.06..  22.29] | 0.9075 [0.7075..1.0000]
       1000 | old(iter=4096) |  143.18 [ 124.72.. 163.35] |  240.20 [ 182.44.. 393.16] |   92.34 [  88.60.. 103.48] | 1.0000 [1.0000..1.0000]
       1000 | new(iter=1024) |  143.74 [ 120.96.. 165.38] |  249.17 [ 182.09.. 383.60] |   36.31 [  34.55..  41.02] | 1.0000 [1.0000..1.0000]
      10000 | old(iter=4096) |  158.29 [ 124.09.. 182.75] |  238.27 [ 176.49.. 467.44] |   96.89 [  93.64.. 107.22] | 1.0000 [1.0000..1.0000]
      10000 | new(iter=1024) |  154.01 [ 126.49.. 186.74] |  227.25 [ 174.54.. 438.58] |   39.89 [  38.06..  45.16] | 1.0000 [1.0000..1.0000]

--- Compare (d) 100-Round Summary (median [min..max]) ---
  delay_us | variant        |       p50_us med [min..max] | slow |       p99_us med [min..max] |    cli_cpu med [min..max] |     wake med [min..max]
       100 | old(iter=1024) |   172.01 [  170.27..  296.20] |    3 |   552.11 [  352.36..  634.12] |   29.67 [  25.73..  33.40] | 1.0000 [1.0000..1.0000]
       100 | new(20us,rx=0) |   172.56 [  170.25..  306.73] |    8 |   573.08 [  187.81..  691.32] |   12.13 [   5.84..  16.54] | 1.0000 [1.0000..1.0000]
       100 | raw(20us,rx=0) |   172.44 [  170.76..  285.91] |    4 |   566.83 [  337.67..  643.25] |   11.63 [   6.28..  14.73] | 1.0000 [1.0000..1.0000]
       100 | raw(20us/20us) |   171.59 [  170.46..  316.93] |    4 |   540.01 [  367.99..  648.53] |   30.67 [  27.33..  36.59] | 1.0000 [1.0000..1.0000]
       250 | old(iter=1024) |   490.24 [  320.76..  592.55] |    1 |   779.40 [  493.33..  866.68] |   36.18 [  25.13..  38.30] | 1.0000 [1.0000..1.0000]
       250 | new(20us,rx=0) |   501.90 [  320.82..  603.80] |    2 |   788.38 [  446.30..  872.95] |   19.19 [   5.77..  21.15] | 1.0000 [1.0000..1.0000]
       250 | raw(20us,rx=0) |   501.27 [  320.97..  605.64] |    3 |   789.52 [  529.28..  879.90] |   18.32 [   6.01..  20.84] | 1.0000 [1.0000..1.0000]
       250 | raw(20us/20us) |   489.42 [  318.93..  594.19] |    1 |   780.02 [  665.41..  859.28] |   38.18 [  29.35..  40.96] | 1.0000 [1.0000..1.0000]
       500 | old(iter=1024) |   859.64 [  696.12..  880.10] |    0 |  1054.61 [ 1013.76.. 1117.69] |   39.95 [  35.02..  41.52] | 1.0000 [1.0000..1.0000]
       500 | new(20us,rx=0) |   860.38 [  731.79..  880.18] |    0 |  1056.59 [ 1013.61.. 1115.12] |   22.79 [  17.31..  24.02] | 1.0000 [1.0000..1.0000]
       500 | raw(20us,rx=0) |   859.67 [  701.36..  871.29] |    0 |  1055.77 [ 1014.46.. 1105.27] |   21.70 [  16.15..  22.92] | 1.0000 [1.0000..1.0000]
       500 | raw(20us/20us) |   859.45 [  706.80..  880.39] |    0 |  1053.80 [ 1003.45.. 1123.48] |   41.62 [  36.49..  42.87] | 1.0000 [1.0000..1.0000]
      1000 | old(iter=1024) |  1350.92 [ 1204.42.. 1401.84] |    0 |  1545.68 [ 1468.82.. 1664.35] |   41.66 [  36.86..  43.13] | 1.0000 [1.0000..1.0000]
      1000 | new(20us,rx=0) |  1351.84 [ 1205.71.. 1421.77] |    0 |  1556.24 [ 1448.97.. 1670.28] |   24.18 [  20.32..  25.48] | 1.0000 [1.0000..1.0000]
      1000 | raw(20us,rx=0) |  1355.37 [ 1187.52.. 1412.18] |    0 |  1564.66 [ 1415.43.. 1704.97] |   22.93 [  19.50..  24.61] | 1.0000 [1.0000..1.0000]
      1000 | raw(20us/20us) |  1361.44 [ 1198.22.. 1402.55] |    0 |  1561.13 [ 1421.20.. 1735.31] |   43.19 [  40.07..  44.83] | 1.0000 [1.0000..1.0000]

ring_spin compare-defaults (full) finished in 324.89s
```
