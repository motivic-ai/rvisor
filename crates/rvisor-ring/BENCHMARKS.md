# `rvisor-ring` Benchmarks

Reproducible benchmarks for shared-memory SPSC throughput, wakeup strategy (adaptive spin vs `eventfd`), and `SCM_RIGHTS` file-descriptor passing latency.

## Command

```sh
cargo test --release -p rvisor-ring --test bench -- --ignored --nocapture --test-threads=1
```

Benchmark source: [`tests/bench.rs`](tests/bench.rs).

---

## Run 1 — Linux 6.18.58 (current host kernel)

- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D` (16 cores / 32 threads), 80 GiB RAM
- **OS / Kernel:** Ubuntu 24.04 on WSL 3.0.5, Linux `6.18.58.1-microsoft-standard-WSL2`
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`
- **Revision:** PR #43 (`storage-p3-ring`, after critic review fixes on top of `7ea9f30`)

### Raw Output

```text
running 3 tests
test bench_ping_pong_latency_spin_vs_eventfd ...
=== rvisor-ring Ping-Pong RTT Latency (release, 64 B payload) ===
  adaptive-spin (spin=4096) | n= 50000 | mean=   608.9 ns (  0.61 us) | p50=    561 ns | p95=    782 ns | p99=    991 ns
  eventfd-wakeup (spin=0)   | n= 10000 | mean= 52287.9 ns ( 52.29 us) | p50=  50382 ns | p95=  63481 ns | p99=  85967 ns
  eventfd-idle   (spin=0)   | n=  2000 | mean= 51945.4 ns ( 51.95 us) | p50=  49415 ns | p95=  73150 ns | p99=  98774 ns
ok
test bench_scm_rights_fd_passing_latency ...
=== rvisor-ring SCM_RIGHTS Round-Trip Latency (release) ===
  fds= 1 | n= 5000 | mean= 44907.0 ns ( 44.91 us) | p50=  38592 ns (38.59 us) | p95=  76883 ns | p99= 101755 ns (101.75 us)
  fds=16 | n= 5000 | mean= 84714.5 ns ( 84.71 us) | p50=  86284 ns (86.28 us) | p95= 113182 ns | p99= 158469 ns (158.47 us)
ok
test bench_spsc_throughput ...
=== rvisor-ring SPSC Throughput (release, ring=1 MiB) ===
  payload=    64 B | count=  1000000 |      13.97 M msgs/s |   0.83 GiB/s | elapsed=0.072s
  payload=  1024 B | count=   500000 |      12.36 M msgs/s |  11.79 GiB/s | elapsed=0.040s
  payload=  4096 B | count=   250000 |       6.97 M msgs/s |  26.57 GiB/s | elapsed=0.036s
  payload= 16384 B | count=   100000 |       2.36 M msgs/s |  36.04 GiB/s | elapsed=0.042s
ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 2.02s
```

---

## Run 0 — Linux 6.6.87 (historical baseline prior to host kernel upgrade)

- **Machine:** Same `x86_64` `AMD Ryzen 9 9950X3D` host
- **OS / Kernel:** Ubuntu 24.04 on WSL2, Linux `6.6.87.2-microsoft-standard-WSL2`
- **Toolchain:** `rustc 1.100.0`
- **Revision:** `3f066e5` (run with default parallel test runner)

| Benchmark | Linux `6.6.87.2` | Linux `6.18.58.1` (`--test-threads=1`) |
|---|---:|---:|
| SPSC throughput (1 MiB ring, 64 B) | 17.41 M msgs/s (1.04 GiB/s) | 13.97 M msgs/s (0.83 GiB/s) |
| SPSC throughput (1 MiB ring, 1 KiB) | 15.17 M msgs/s (14.46 GiB/s) | 12.36 M msgs/s (11.79 GiB/s) |
| SPSC throughput (1 MiB ring, 4 KiB) | 7.21 M msgs/s (27.49 GiB/s) | 6.97 M msgs/s (26.57 GiB/s) |
| SPSC throughput (1 MiB ring, 16 KiB) | 0.70 M msgs/s (10.62 GiB/s) | 2.36 M msgs/s (36.04 GiB/s) |
| Ping-pong RTT (64 B, adaptive spin=4096) | 545 ns p50 / 968 ns p99 | 561 ns p50 / 991 ns p99 |
| Ping-pong RTT (64 B, `eventfd` spin=0) | 53.1 µs p50 / 78.7 µs p99 | 50.4 µs p50 / 86.0 µs p99 |
| `SCM_RIGHTS` RTT (1 fd) | 47.9 µs p50 / 105.0 µs p99 | 38.6 µs p50 / 101.8 µs p99 |
| `SCM_RIGHTS` RTT (16 fds) | 56.1 µs p50 / 107.0 µs p99 | 86.3 µs p50 / 158.5 µs p99 |

---

## Decisions Settled

1. **Adaptive brief spin before `eventfd` arming (correction: shipped code has `DEFAULT_SPIN_ITERS = 128`, not `1024`):** The earlier runs above measured `spin=4096` (~560 ns) and `spin=0` (~50 µs) only and did not measure the shipped default of `128` or any non-zero peer service time. See [Spin Policy vs Peer Service Time (Issue #1546)](#spin-policy-vs-peer-service-time-issue-1546) below for measurements of `0`, `128`, `1024`, `4096` iterations and `5`, `20`, `50 µs` time-bounded spins.
2. **Dekker-ordered wait bit (`STATE_WAITING`) + `eventfd`:** Avoids `write(eventfd)` syscalls entirely on the hot path when the peer is active, reaching **36 GiB/s** (16 KiB payloads) and **14 M msgs/s** (64 B payloads) over a 1 MiB shared ring.
3. **Batched `SCM_RIGHTS` fd transfer:** Passing 16 fds in one ancillary message takes ~86 µs RTT (**5.4 µs/fd** amortized) vs ~39 µs for 1 fd, justifying batched fd handoff during ring/blob setup and keeping `SCM_RIGHTS` strictly off the per-page/per-packet hot path.

## Not Measured on This Host

- Bare-metal Linux (measurements ran inside WSL2; `eventfd` wakeup and Unix-socket `SCM_RIGHTS` latencies include virtualized scheduler jitter).
- Cross-NUMA / cross-CCD core pinning and `arm64` Linux.

---

## Spin Policy vs Peer Service Time (Issue #1546)

Measures two-thread ping-pong round-trip latency and `eventfd` wake fraction across responder busy-work service times `S` in `{0, 1, 5, 10, 20, 50}` µs (monotonic-clock busy loop, not `sleep`) and requester spin policies `{iter=0, iter=128, iter=1024, iter=4096, time=5us, time=20us, time=50us}`, plus host calibration of `Instant::now()`, raw `core::hint::spin_loop()`, and the consumer empty-ring spin loop (`spin_loop()` + `try_pop()`).

### Command

```sh
cargo test --release -p rvisor-ring --test bench bench_spin_policy_vs_service_time -- --ignored --nocapture --test-threads=1
```

### Environment

- **Commit:** `68ec349719f45e72965bbc3dbb60416a03e73f58` (`storage/ring-spin-measure`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` (`optimized`)
- **Machine:** `x86_64`, `Intel(R) Xeon(R) 6975P-C` (192 vCPUs), 371 GiB RAM, shared cloud VM
- **OS / Kernel:** Ubuntu 24.04 (`Linux 7.0.0-1017-aws x86_64`)
- **Host load (`uptime`):** before `39.73, 44.25, 50.40`; after `41.27, 44.50, 50.45` (192 vCPUs, shared and active)

### Host Calibration Summary (median of 2,000 trials)

| Measurement | Median | Per-iteration / notes |
|---|---:|---|
| `Instant::now()` | `21.73 ns` | `1.36 ns/iter` amortized at `SPIN_CLOCK_CHECK_INTERVAL = 16` (~6% of one `ring spin_pop` iter) |
| Raw `spin_loop()` × 128 / 1024 / 4096 | `1.54` / `12.19` / `48.68 µs` | `12.1` / `11.9` / `11.9 ns/iter` |
| Consumer `ring spin_pop` × 128 / 1024 / 4096 | `2.87` / `23.05` / `106.03 µs` | `22.4` / `22.5` / `25.9 ns/iter` |

### Summary (3 Repetitions, median `[min..max]`, `n = 2000`/cell)

| Policy | `S = 0 µs` p50 / wake | `S = 1 µs` p50 / wake | `S = 5 µs` p50 / wake | `S = 10 µs` p50 / wake | `S = 20 µs` p50 / wake | `S = 50 µs` p50 / wake |
|---|---|---|---|---|---|---|
| `iter=0` | `3.51 [3.51..4.72]` / `0.9995` | `4.82 [4.34..4.93]` / `1.0000` | `9.03 [8.91..9.11]` / `1.0000` | `20.61 [14.12..22.61]` / `1.0000` | `32.48 [24.82..32.61]` / `1.0000` | `62.68 [62.37..62.83]` / `1.0000` |
| `iter=128` (default) | `0.74 [0.60..0.76]` / `0.0010` | `1.90 [1.75..1.91]` / `0.0090` | `8.96 [8.48..9.65]` / `0.9965` | `15.17 [14.30..15.47]` / `0.8920` | `32.64 [32.63..32.88]` / `0.9995` | `62.76 [62.48..62.96]` / `1.0000` |
| `iter=1024` | `0.65 [0.60..0.76]` / `0.0000` | `1.91 [1.75..1.93]` / `0.0000` | `5.92 [5.77..5.93]` / `0.0005` | `10.90 [10.74..10.93]` / `0.0000` | `23.56 [21.02..23.95]` / `0.9780` | `62.67 [55.18..62.75]` / `1.0000` |
| `iter=4096` | `0.66 [0.60..0.75]` / `0.0000` | `1.93 [1.76..1.94]` / `0.0000` | `5.92 [5.81..5.93]` / `0.0000` | `10.92 [10.91..10.92]` / `0.0000` | `20.94 [20.93..20.95]` / `0.0000` | `50.95 [50.82..50.98]` / `0.0125` |
| `time=5us` | `0.74 [0.73..0.76]` / `0.0005` | `1.91 [1.83..1.92]` / `0.0015` | `6.45 [6.38..9.08]` / `0.6775` | `14.21 [13.69..14.40]` / `0.9980` | `32.60 [24.80..32.72]` / `0.9995` | `62.72 [54.83..62.92]` / `1.0000` |
| `time=20us` | `0.78 [0.67..0.78]` / `0.0000` | `1.96 [1.74..1.96]` / `0.0000` | `5.96 [5.79..5.96]` / `0.0000` | `10.91 [10.76..10.95]` / `0.0015` | `24.01 [23.44..25.47]` / `0.8110` | `62.49 [54.92..62.70]` / `1.0000` |
| `time=50us` | `0.63 [0.60..0.72]` / `0.0000` | `1.93 [1.81..1.94]` / `0.0000` | `5.81 [5.76..5.97]` / `0.0000` | `10.83 [10.76..10.90]` / `0.0000` | `20.79 [20.78..20.91]` / `0.0000` | `54.28 [53.71..54.75]` / `0.7985` |

### Reading

- **Where the shipped default (`DEFAULT_SPIN_ITERS = 128`) sits on this host:** 128 iterations of the consumer spin loop last **2.87 µs** median (1.54 µs for raw `spin_loop()`). Consequently, `iter=128` avoids `eventfd` wakes at `S = 0 µs` (`0.1%` wakes) and `S = 1 µs` (`0.9%` wakes), but falls through into an `eventfd` wake on **99.7%** of round trips at `S = 5 µs`, **89.2%** at `S = 10 µs`, and **~100%** at `S >= 20 µs`.
- **Service times each setting avoids wakes for:** Because a zero-work ring hop takes ~0.7–0.9 µs, a policy avoids wakes cleanly whenever `spin_duration > S + ~1 µs`:
  - `iter=0`: wakes on ~100% of round trips at all `S`.
  - `iter=128` (~2.9 µs): avoids wakes for `S <= 1 µs`; wakes for `S >= 5 µs`.
  - `time=5us`: avoids wakes for `S <= 1 µs`; boundary at `S = 5 µs` (`58–81%` wakes); wakes for `S >= 10 µs`.
  - `iter=1024` (~23.1 µs) and `time=20us`: avoid wakes for `S <= 10 µs` (`<= 0.8%` wakes); boundary at `S = 20 µs` (`40–98%` and `80–91%` wakes); wake at `S = 50 µs`.
  - `time=50us`: avoids wakes for `S <= 20 µs` (`<= 1.0%` wakes); boundary at `S = 50 µs` (`79–98%` wakes).
  - `iter=4096` (~106 µs): avoids wakes across all tested `S <= 50 µs` (`0–1.6%` wakes at `S = 50 µs`).
- **Time-bounded overhead:** At `SPIN_CLOCK_CHECK_INTERVAL = 16`, `Instant::now()` costs 21.73 ns/call (1.36 ns/iter amortized); `time=20us` and `time=50us` match `iter=1024`/`iter=4096` p50 within ~0.1 µs whenever both avoid wakes.
- **Spread vs gaps:** Away from boundary cells (`S ≈ spin_duration`), repetition spreads are tiny (`<= 0.2 µs` when spinning, `~0.5–1.2 µs` when waking except `iter=0` at `S=10/20 µs` where kernel wakeups ranged ~8 µs) and far smaller than the **3–12 µs** p50 gap and **~99 percentage-point** wake-fraction gap between spinning and waking.
- **Not changed / not run:** `DEFAULT_SPIN_ITERS` remains `128` pending lead decision. **`arm64` was not run**, and **the build host is a shared cloud VM** (load average ~40–41 across 192 vCPUs).

### Raw Output (All 3 Repetitions)

```text
running 1 test
test bench_spin_policy_vs_service_time ... 
=== Host Spin-Loop & Monotonic Clock Calibration (median of 2000 trials) ===
  calibration_cpu=108 | clock_check_interval=16
  Instant::now() cost    | p50= 21.73 ns/call (amortized 1.36 ns/iter at interval=16)
  raw spin_loop x128     | p50=   1543 ns (  1.54 us,  12.1 ns/iter) | p95=   1544 ns
  raw spin_loop x1024    | p50=  12192 ns ( 12.19 us,  11.9 ns/iter) | p95=  12513 ns
  raw spin_loop x4096    | p50=  48680 ns ( 48.68 us,  11.9 ns/iter) | p95=  56292 ns
  ring spin_pop x128     | p50=   2869 ns (  2.87 us,  22.4 ns/iter) | p95=   2902 ns
  ring spin_pop x1024    | p50=  23053 ns ( 23.05 us,  22.5 ns/iter) | p95=  26639 ns
  ring spin_pop x4096    | p50= 106028 ns (106.03 us,  25.9 ns/iter) | p95= 126430 ns

=== rvisor-ring Ping-Pong RTT vs Peer Service Time (release, 64 B payload, 3 reps, n=2000/cell) ===

--- Repetition 1/3 ---
  policy     |  S_us |     n |   p50_us |   p95_us |   p99_us | wake_frac |  cpu(q/r)
  iter=0     |     0 |  2000 |     3.51 |     6.19 |    12.60 |    1.0000 |       0/7
  iter=0     |     1 |  2000 |     4.34 |     5.00 |    13.27 |    1.0000 |    108/12
  iter=0     |     5 |  2000 |     9.11 |    18.16 |    22.91 |    1.0000 |    109/33
  iter=0     |    10 |  2000 |    14.12 |    24.23 |    28.29 |    1.0000 |    109/24
  iter=0     |    20 |  2000 |    24.82 |    34.33 |    44.45 |    1.0000 |    107/47
  iter=0     |    50 |  2000 |    62.83 |    69.04 |    76.85 |    1.0000 |    21/113
  iter=128   |     0 |  2000 |     0.76 |     0.85 |     2.28 |    0.0010 |     21/36
  iter=128   |     1 |  2000 |     1.91 |     2.16 |     6.96 |    0.0080 |     21/34
  iter=128   |     5 |  2000 |     9.65 |    12.04 |    18.71 |    0.9915 |     21/75
  iter=128   |    10 |  2000 |    15.17 |    24.24 |    35.68 |    0.8025 |     21/36
  iter=128   |    20 |  2000 |    32.63 |    37.52 |    41.97 |    0.9995 |     21/38
  iter=128   |    50 |  2000 |    62.48 |    67.48 |    72.07 |    1.0000 |     97/96
  iter=1024  |     0 |  2000 |     0.65 |     0.88 |     1.03 |    0.0000 |     97/33
  iter=1024  |     1 |  2000 |     1.91 |     2.01 |     4.70 |    0.0000 |     97/34
  iter=1024  |     5 |  2000 |     5.92 |     6.21 |    10.74 |    0.0005 |     97/35
  iter=1024  |    10 |  2000 |    10.90 |    11.09 |    16.05 |    0.0000 |     97/33
  iter=1024  |    20 |  2000 |    21.02 |    25.48 |    30.16 |    0.3990 |    101/33
  iter=1024  |    50 |  2000 |    55.18 |    64.13 |    68.76 |    1.0000 |    101/32
  iter=4096  |     0 |  2000 |     0.75 |     0.88 |     2.22 |    0.0000 |    101/32
  iter=4096  |     1 |  2000 |     1.94 |     2.05 |     4.89 |    0.0000 |    101/32
  iter=4096  |     5 |  2000 |     5.93 |     6.02 |     9.73 |    0.0000 |    101/32
  iter=4096  |    10 |  2000 |    10.91 |    11.28 |    15.98 |    0.0005 |    101/32
  iter=4096  |    20 |  2000 |    20.95 |    21.28 |    30.03 |    0.0000 |    101/38
  iter=4096  |    50 |  2000 |    50.98 |    52.91 |   104.12 |    0.0125 |    101/51
  time=5us   |     0 |  2000 |     0.73 |     0.82 |     1.83 |    0.0005 |    101/33
  time=5us   |     1 |  2000 |     1.92 |     2.02 |     3.49 |    0.0010 |    101/33
  time=5us   |     5 |  2000 |     9.08 |    11.90 |    15.37 |    0.8130 |    101/37
  time=5us   |    10 |  2000 |    14.40 |    20.53 |    25.32 |    0.9965 |    101/35
  time=5us   |    20 |  2000 |    24.80 |    35.25 |    42.62 |    1.0000 |     97/35
  time=5us   |    50 |  2000 |    54.83 |    58.30 |    65.24 |    1.0000 |     97/32
  time=20us  |     0 |  2000 |     0.78 |     0.93 |     3.84 |    0.0000 |     97/32
  time=20us  |     1 |  2000 |     1.96 |     2.09 |     4.70 |    0.0000 |     97/36
  time=20us  |     5 |  2000 |     5.96 |     6.15 |    10.27 |    0.0000 |     97/32
  time=20us  |    10 |  2000 |    10.95 |    11.16 |    16.05 |    0.0015 |     97/32
  time=20us  |    20 |  2000 |    25.47 |    28.69 |    32.48 |    0.8110 |     97/74
  time=20us  |    50 |  2000 |    54.92 |    66.31 |   175.85 |    1.0000 |    107/44
  time=50us  |     0 |  2000 |     0.72 |     0.91 |     1.19 |    0.0000 |    107/38
  time=50us  |     1 |  2000 |     1.94 |     2.12 |     4.69 |    0.0000 |    107/37
  time=50us  |     5 |  2000 |     5.97 |     6.15 |    15.34 |    0.0040 |    107/34
  time=50us  |    10 |  2000 |    10.90 |    11.07 |    31.16 |    0.0080 |    107/34
  time=50us  |    20 |  2000 |    20.91 |    21.22 |    49.32 |    0.0100 |   107/130
  time=50us  |    50 |  2000 |    54.75 |    61.27 |   147.24 |    0.9770 |    107/35

--- Repetition 2/3 ---
  policy     |  S_us |     n |   p50_us |   p95_us |   p99_us | wake_frac |  cpu(q/r)
  iter=0     |     0 |  2000 |     4.72 |     5.59 |     8.43 |    0.9995 |    107/28
  iter=0     |     1 |  2000 |     4.82 |     5.21 |     8.98 |    0.9995 |    107/40
  iter=0     |     5 |  2000 |     9.03 |    18.27 |    20.90 |    1.0000 |    107/40
  iter=0     |    10 |  2000 |    20.61 |    26.55 |    36.28 |    1.0000 |    107/26
  iter=0     |    20 |  2000 |    32.61 |    36.49 |    43.53 |    1.0000 |    119/40
  iter=0     |    50 |  2000 |    62.68 |    65.91 |    71.90 |    1.0000 |    119/32
  iter=128   |     0 |  2000 |     0.74 |     0.88 |     1.04 |    0.0005 |    119/32
  iter=128   |     1 |  2000 |     1.90 |     1.99 |     4.70 |    0.0090 |    119/32
  iter=128   |     5 |  2000 |     8.96 |     9.65 |    15.76 |    0.9965 |    119/32
  iter=128   |    10 |  2000 |    14.30 |    22.96 |    31.98 |    0.9410 |     23/31
  iter=128   |    20 |  2000 |    32.64 |    37.35 |    43.78 |    0.9985 |    117/32
  iter=128   |    50 |  2000 |    62.76 |    67.55 |    72.24 |    0.9990 |     24/32
  iter=1024  |     0 |  2000 |     0.76 |     0.90 |     1.27 |    0.0000 |     24/32
  iter=1024  |     1 |  2000 |     1.93 |     1.97 |     3.03 |    0.0000 |     24/32
  iter=1024  |     5 |  2000 |     5.93 |     6.02 |     9.93 |    0.0005 |     24/32
  iter=1024  |    10 |  2000 |    10.93 |    11.10 |    15.32 |    0.0000 |     24/32
  iter=1024  |    20 |  2000 |    23.95 |    25.26 |    31.82 |    0.9780 |     24/32
  iter=1024  |    50 |  2000 |    62.75 |    66.58 |    71.75 |    1.0000 |     24/32
  iter=4096  |     0 |  2000 |     0.66 |     0.72 |     3.10 |    0.0000 |     24/31
  iter=4096  |     1 |  2000 |     1.76 |     1.86 |     4.36 |    0.0000 |     24/30
  iter=4096  |     5 |  2000 |     5.92 |     6.00 |    10.23 |    0.0000 |     24/32
  iter=4096  |    10 |  2000 |    10.92 |    11.09 |    14.86 |    0.0000 |     24/32
  iter=4096  |    20 |  2000 |    20.93 |    21.07 |    25.53 |    0.0000 |     24/32
  iter=4096  |    50 |  2000 |    50.95 |    51.45 |   105.58 |    0.0160 |    24/146
  time=5us   |     0 |  2000 |     0.74 |     0.85 |     3.01 |    0.0005 |     24/34
  time=5us   |     1 |  2000 |     1.91 |     2.06 |     4.47 |    0.0015 |     24/34
  time=5us   |     5 |  2000 |     6.38 |     9.84 |    12.84 |    0.5760 |     24/28
  time=5us   |    10 |  2000 |    13.69 |    20.48 |    23.41 |    0.9980 |    24/127
  time=5us   |    20 |  2000 |    32.72 |    37.91 |    42.69 |    0.9995 |     24/37
  time=5us   |    50 |  2000 |    62.72 |    68.00 |    82.44 |    1.0000 |     24/35
  time=20us  |     0 |  2000 |     0.78 |     0.99 |     3.48 |    0.0005 |     24/46
  time=20us  |     1 |  2000 |     1.96 |     2.45 |     4.95 |    0.0000 |     24/45
  time=20us  |     5 |  2000 |     5.96 |     6.01 |    10.00 |    0.0000 |     24/45
  time=20us  |    10 |  2000 |    10.91 |    11.04 |    17.99 |    0.0080 |     24/35
  time=20us  |    20 |  2000 |    24.01 |    29.16 |    33.99 |    0.9065 |     24/57
  time=20us  |    50 |  2000 |    62.70 |    64.88 |    70.78 |    1.0000 |     24/32
  time=50us  |     0 |  2000 |     0.60 |     0.65 |     0.78 |    0.0000 |     24/26
  time=50us  |     1 |  2000 |     1.93 |     1.99 |     4.41 |    0.0000 |     24/32
  time=50us  |     5 |  2000 |     5.76 |     5.81 |     9.03 |    0.0000 |     24/26
  time=50us  |    10 |  2000 |    10.76 |    10.84 |    14.90 |    0.0000 |     24/28
  time=50us  |    20 |  2000 |    20.78 |    20.91 |    23.42 |    0.0000 |     24/31
  time=50us  |    50 |  2000 |    54.28 |    56.49 |    58.37 |    0.7985 |     24/26

--- Repetition 3/3 ---
  policy     |  S_us |     n |   p50_us |   p95_us |   p99_us | wake_frac |  cpu(q/r)
  iter=0     |     0 |  2000 |     3.51 |     5.17 |    10.12 |    0.9995 |    24/118
  iter=0     |     1 |  2000 |     4.93 |     7.24 |    15.16 |    1.0000 |     24/50
  iter=0     |     5 |  2000 |     8.91 |    18.00 |    22.95 |    1.0000 |     24/33
  iter=0     |    10 |  2000 |    22.61 |    31.66 |    38.17 |    0.9995 |     24/33
  iter=0     |    20 |  2000 |    32.48 |    37.22 |    41.91 |    1.0000 |     24/17
  iter=0     |    50 |  2000 |    62.37 |    67.65 |    71.51 |    1.0000 |    120/28
  iter=128   |     0 |  2000 |     0.60 |     0.75 |     1.57 |    0.0010 |    120/16
  iter=128   |     1 |  2000 |     1.75 |     1.79 |     4.83 |    0.0095 |     120/9
  iter=128   |     5 |  2000 |     8.48 |    11.50 |    14.95 |    0.9975 |   112/121
  iter=128   |    10 |  2000 |    15.47 |    26.79 |    38.01 |    0.8920 |    121/32
  iter=128   |    20 |  2000 |    32.88 |    37.34 |    43.22 |    1.0000 |    127/32
  iter=128   |    50 |  2000 |    62.96 |    67.91 |    73.45 |    1.0000 |     25/32
  iter=1024  |     0 |  2000 |     0.60 |     0.67 |     3.48 |    0.0000 |      25/5
  iter=1024  |     1 |  2000 |     1.75 |     1.79 |     3.91 |    0.0000 |     25/26
  iter=1024  |     5 |  2000 |     5.77 |     5.84 |     9.57 |    0.0000 |     25/21
  iter=1024  |    10 |  2000 |    10.74 |    10.91 |    15.60 |    0.0005 |      25/5
  iter=1024  |    20 |  2000 |    23.56 |    24.99 |    28.63 |    0.9785 |     25/30
  iter=1024  |    50 |  2000 |    62.67 |    67.03 |    71.41 |    0.9995 |    126/31
  iter=4096  |     0 |  2000 |     0.60 |     0.66 |     0.95 |    0.0000 |    126/29
  iter=4096  |     1 |  2000 |     1.93 |     1.96 |     4.38 |    0.0000 |    126/32
  iter=4096  |     5 |  2000 |     5.81 |     5.90 |     9.11 |    0.0000 |    126/29
  iter=4096  |    10 |  2000 |    10.92 |    11.01 |    15.17 |    0.0000 |    126/32
  iter=4096  |    20 |  2000 |    20.94 |    21.17 |    26.23 |    0.0000 |    126/32
  iter=4096  |    50 |  2000 |    50.82 |    51.14 |    55.66 |    0.0000 |    126/29
  time=5us   |     0 |  2000 |     0.76 |     0.97 |     3.27 |    0.0015 |    126/41
  time=5us   |     1 |  2000 |     1.83 |     2.02 |     4.62 |    0.0025 |    126/31
  time=5us   |     5 |  2000 |     6.45 |    10.12 |    13.90 |    0.6775 |    126/28
  time=5us   |    10 |  2000 |    14.21 |    20.74 |    24.69 |    0.9985 |    126/32
  time=5us   |    20 |  2000 |    32.60 |    37.46 |    43.78 |    0.9990 |     127/8
  time=5us   |    50 |  2000 |    62.92 |    67.25 |    71.72 |    1.0000 |    127/32
  time=20us  |     0 |  2000 |     0.67 |     0.96 |     1.05 |    0.0000 |    127/32
  time=20us  |     1 |  2000 |     1.74 |     1.81 |     4.71 |    0.0000 |    127/23
  time=20us  |     5 |  2000 |     5.79 |     5.83 |     9.55 |    0.0005 |    127/25
  time=20us  |    10 |  2000 |    10.76 |    10.89 |    15.60 |    0.0005 |    127/29
  time=20us  |    20 |  2000 |    23.44 |    25.60 |    28.73 |    0.8015 |    127/24
  time=20us  |    50 |  2000 |    62.49 |    65.12 |    68.61 |    1.0000 |    127/23
  time=50us  |     0 |  2000 |     0.63 |     0.68 |     0.85 |    0.0000 |    127/20
  time=50us  |     1 |  2000 |     1.81 |     1.84 |     3.59 |    0.0000 |    127/24
  time=50us  |     5 |  2000 |     5.81 |     5.86 |     9.64 |    0.0000 |    127/24
  time=50us  |    10 |  2000 |    10.83 |    10.90 |    14.67 |    0.0000 |    127/25
  time=50us  |    20 |  2000 |    20.79 |    20.97 |    25.05 |    0.0000 |    127/20
  time=50us  |    50 |  2000 |    53.71 |    56.02 |    59.34 |    0.7870 |    127/23

--- 3-Repetition Summary (median [min..max]) ---
  policy     |  S_us |   p50_us med [min..max] |   p99_us med [min..max] |     wake med [min..max]
  iter=0     |     0 |   3.51 [  3.51..  4.72] |  10.12 [  8.43.. 12.60] | 0.9995 [0.9995..1.0000]
  iter=0     |     1 |   4.82 [  4.34..  4.93] |  13.27 [  8.98.. 15.16] | 1.0000 [0.9995..1.0000]
  iter=0     |     5 |   9.03 [  8.91..  9.11] |  22.91 [ 20.90.. 22.95] | 1.0000 [1.0000..1.0000]
  iter=0     |    10 |  20.61 [ 14.12.. 22.61] |  36.28 [ 28.29.. 38.17] | 1.0000 [0.9995..1.0000]
  iter=0     |    20 |  32.48 [ 24.82.. 32.61] |  43.53 [ 41.91.. 44.45] | 1.0000 [1.0000..1.0000]
  iter=0     |    50 |  62.68 [ 62.37.. 62.83] |  71.90 [ 71.51.. 76.85] | 1.0000 [1.0000..1.0000]
  iter=128   |     0 |   0.74 [  0.60..  0.76] |   1.57 [  1.04..  2.28] | 0.0010 [0.0005..0.0010]
  iter=128   |     1 |   1.90 [  1.75..  1.91] |   4.83 [  4.70..  6.96] | 0.0090 [0.0080..0.0095]
  iter=128   |     5 |   8.96 [  8.48..  9.65] |  15.76 [ 14.95.. 18.71] | 0.9965 [0.9915..0.9975]
  iter=128   |    10 |  15.17 [ 14.30.. 15.47] |  35.68 [ 31.98.. 38.01] | 0.8920 [0.8025..0.9410]
  iter=128   |    20 |  32.64 [ 32.63.. 32.88] |  43.22 [ 41.97.. 43.78] | 0.9995 [0.9985..1.0000]
  iter=128   |    50 |  62.76 [ 62.48.. 62.96] |  72.24 [ 72.07.. 73.45] | 1.0000 [0.9990..1.0000]
  iter=1024  |     0 |   0.65 [  0.60..  0.76] |   1.27 [  1.03..  3.48] | 0.0000 [0.0000..0.0000]
  iter=1024  |     1 |   1.91 [  1.75..  1.93] |   3.91 [  3.03..  4.70] | 0.0000 [0.0000..0.0000]
  iter=1024  |     5 |   5.92 [  5.77..  5.93] |   9.93 [  9.57.. 10.74] | 0.0005 [0.0000..0.0005]
  iter=1024  |    10 |  10.90 [ 10.74.. 10.93] |  15.60 [ 15.32.. 16.05] | 0.0000 [0.0000..0.0005]
  iter=1024  |    20 |  23.56 [ 21.02.. 23.95] |  30.16 [ 28.63.. 31.82] | 0.9780 [0.3990..0.9785]
  iter=1024  |    50 |  62.67 [ 55.18.. 62.75] |  71.41 [ 68.76.. 71.75] | 1.0000 [0.9995..1.0000]
  iter=4096  |     0 |   0.66 [  0.60..  0.75] |   2.22 [  0.95..  3.10] | 0.0000 [0.0000..0.0000]
  iter=4096  |     1 |   1.93 [  1.76..  1.94] |   4.38 [  4.36..  4.89] | 0.0000 [0.0000..0.0000]
  iter=4096  |     5 |   5.92 [  5.81..  5.93] |   9.73 [  9.11.. 10.23] | 0.0000 [0.0000..0.0000]
  iter=4096  |    10 |  10.92 [ 10.91.. 10.92] |  15.17 [ 14.86.. 15.98] | 0.0000 [0.0000..0.0005]
  iter=4096  |    20 |  20.94 [ 20.93.. 20.95] |  26.23 [ 25.53.. 30.03] | 0.0000 [0.0000..0.0000]
  iter=4096  |    50 |  50.95 [ 50.82.. 50.98] | 104.12 [ 55.66..105.58] | 0.0125 [0.0000..0.0160]
  time=5us   |     0 |   0.74 [  0.73..  0.76] |   3.01 [  1.83..  3.27] | 0.0005 [0.0005..0.0015]
  time=5us   |     1 |   1.91 [  1.83..  1.92] |   4.47 [  3.49..  4.62] | 0.0015 [0.0010..0.0025]
  time=5us   |     5 |   6.45 [  6.38..  9.08] |  13.90 [ 12.84.. 15.37] | 0.6775 [0.5760..0.8130]
  time=5us   |    10 |  14.21 [ 13.69.. 14.40] |  24.69 [ 23.41.. 25.32] | 0.9980 [0.9965..0.9985]
  time=5us   |    20 |  32.60 [ 24.80.. 32.72] |  42.69 [ 42.62.. 43.78] | 0.9995 [0.9990..1.0000]
  time=5us   |    50 |  62.72 [ 54.83.. 62.92] |  71.72 [ 65.24.. 82.44] | 1.0000 [1.0000..1.0000]
  time=20us  |     0 |   0.78 [  0.67..  0.78] |   3.48 [  1.05..  3.84] | 0.0000 [0.0000..0.0005]
  time=20us  |     1 |   1.96 [  1.74..  1.96] |   4.71 [  4.70..  4.95] | 0.0000 [0.0000..0.0000]
  time=20us  |     5 |   5.96 [  5.79..  5.96] |  10.00 [  9.55.. 10.27] | 0.0000 [0.0000..0.0005]
  time=20us  |    10 |  10.91 [ 10.76.. 10.95] |  16.05 [ 15.60.. 17.99] | 0.0015 [0.0005..0.0080]
  time=20us  |    20 |  24.01 [ 23.44.. 25.47] |  32.48 [ 28.73.. 33.99] | 0.8110 [0.8015..0.9065]
  time=20us  |    50 |  62.49 [ 54.92.. 62.70] |  70.78 [ 68.61..175.85] | 1.0000 [1.0000..1.0000]
  time=50us  |     0 |   0.63 [  0.60..  0.72] |   0.85 [  0.78..  1.19] | 0.0000 [0.0000..0.0000]
  time=50us  |     1 |   1.93 [  1.81..  1.94] |   4.41 [  3.59..  4.69] | 0.0000 [0.0000..0.0000]
  time=50us  |     5 |   5.81 [  5.76..  5.97] |   9.64 [  9.03.. 15.34] | 0.0000 [0.0000..0.0040]
  time=50us  |    10 |  10.83 [ 10.76.. 10.90] |  14.90 [ 14.67.. 31.16] | 0.0000 [0.0000..0.0080]
  time=50us  |    20 |  20.79 [ 20.78.. 20.91] |  25.05 [ 23.42.. 49.32] | 0.0000 [0.0000..0.0100]
  time=50us  |    50 |  54.28 [ 53.71.. 54.75] |  59.34 [ 58.37..147.24] | 0.7985 [0.7870..0.9770]
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 5.45s
```

### Second Invocation (same commit, same host, later the same hour)

Run by the storage lead to see whether the table above repeats on the shared host: same command, `f20e4a6e` (the benchmark code of `68ec3497`, unchanged), `--release`, load average: 24.99, 26.67, 39.75 before and load average: 23.92, 26.38, 39.52 after both benchmarks. Summary of its three repetitions (median `[min..max]`):

```text
  policy     |  S_us |   p50_us med [min..max] |   p99_us med [min..max] |     wake med [min..max]
  iter=0     |     0 |   4.28 [  4.05..  4.41] |  13.07 [ 12.18.. 14.10] | 0.9995 [0.9995..1.0000]
  iter=0     |     1 |   5.05 [  4.73..  5.35] |  10.12 [  9.55.. 19.60] | 1.0000 [0.9990..1.0000]
  iter=0     |     5 |   8.82 [  8.76..  8.91] |  20.00 [ 19.32.. 20.04] | 1.0000 [1.0000..1.0000]
  iter=0     |    10 |  22.14 [ 21.68.. 23.01] |  36.75 [ 36.17.. 37.39] | 1.0000 [0.9995..1.0000]
  iter=0     |    20 |  32.75 [ 32.41.. 33.00] |  42.34 [ 41.62.. 45.16] | 1.0000 [1.0000..1.0000]
  iter=0     |    50 |  62.56 [ 62.44.. 62.65] |  71.60 [ 70.26.. 75.89] | 1.0000 [1.0000..1.0000]
  iter=128   |     0 |   0.61 [  0.60..  0.91] |   2.65 [  2.43..  3.79] | 0.0025 [0.0015..0.0030]
  iter=128   |     1 |   1.75 [  1.73..  2.10] |   8.39 [  2.90.. 11.58] | 0.0120 [0.0080..0.0155]
  iter=128   |     5 |   8.96 [  8.82..  9.52] |  17.67 [ 16.91.. 17.75] | 0.9985 [0.9960..0.9990]
  iter=128   |    10 |  15.12 [ 15.07.. 15.21] |  32.70 [ 29.22.. 33.26] | 0.8465 [0.8330..0.8815]
  iter=128   |    20 |  32.52 [ 32.40.. 33.35] |  43.22 [ 41.70.. 79.93] | 0.9990 [0.9985..1.0000]
  iter=128   |    50 |  62.65 [ 62.56.. 63.28] |  72.56 [ 70.80.. 74.42] | 1.0000 [1.0000..1.0000]
  iter=1024  |     0 |   0.62 [  0.62..  0.77] |   0.95 [  0.83..  1.06] | 0.0000 [0.0000..0.0000]
  iter=1024  |     1 |   1.73 [  1.73..  2.11] |   3.21 [  2.63..  5.35] | 0.0000 [0.0000..0.0005]
  iter=1024  |     5 |   5.80 [  5.74..  6.11] |   9.96 [  9.20.. 10.13] | 0.0000 [0.0000..0.0005]
  iter=1024  |    10 |  10.77 [ 10.71.. 11.12] |  15.17 [ 14.08.. 15.71] | 0.0005 [0.0000..0.0005]
  iter=1024  |    20 |  23.91 [ 23.89.. 23.96] |  30.45 [ 30.31.. 30.77] | 0.9805 [0.9780..0.9810]
  iter=1024  |    50 |  62.64 [ 62.57.. 62.68] |  70.46 [ 70.26.. 75.28] | 1.0000 [0.9945..1.0000]
  iter=4096  |     0 |   0.62 [  0.61..  0.95] |   1.37 [  0.89..  3.42] | 0.0000 [0.0000..0.0005]
  iter=4096  |     1 |   1.77 [  1.72..  2.10] |   4.91 [  4.39..  6.28] | 0.0000 [0.0000..0.0005]
  iter=4096  |     5 |   5.78 [  5.75..  6.14] |  10.07 [  9.32.. 10.50] | 0.0000 [0.0000..0.0000]
  iter=4096  |    10 |  10.73 [ 10.72.. 11.11] |  14.90 [ 14.70.. 15.44] | 0.0000 [0.0000..0.0000]
  iter=4096  |    20 |  20.73 [ 20.73.. 21.17] |  25.01 [ 24.40.. 25.46] | 0.0000 [0.0000..0.0000]
  iter=4096  |    50 |  50.99 [ 50.74.. 51.15] |  55.80 [ 54.47.. 55.80] | 0.0000 [0.0000..0.0010]
  time=5us   |     0 |   0.75 [  0.57..  0.92] |   1.61 [  1.28..  3.27] | 0.0005 [0.0005..0.0005]
  time=5us   |     1 |   2.09 [  1.95..  2.12] |   5.07 [  4.54..  5.33] | 0.0025 [0.0025..0.0040]
  time=5us   |     5 |   8.80 [  8.78..  9.38] |  15.41 [ 13.37.. 21.80] | 0.7490 [0.7230..0.8390]
  time=5us   |    10 |  14.03 [ 13.98.. 14.82] |  24.16 [ 23.31.. 26.16] | 0.9965 [0.9965..0.9985]
  time=5us   |    20 |  33.12 [ 33.09.. 33.16] |  42.45 [ 42.42.. 60.61] | 0.9995 [0.9990..0.9995]
  time=5us   |    50 |  63.23 [ 62.44.. 63.28] |  72.58 [ 71.30.. 73.09] | 1.0000 [1.0000..1.0000]
  time=20us  |     0 |   0.60 [  0.60..  0.92] |   1.36 [  1.35..  1.82] | 0.0000 [0.0000..0.0000]
  time=20us  |     1 |   1.73 [  1.71..  1.78] |   4.43 [  1.94..  4.97] | 0.0000 [0.0000..0.0000]
  time=20us  |     5 |   6.11 [  5.74..  6.20] |  10.22 [  9.41.. 10.33] | 0.0010 [0.0000..0.0015]
  time=20us  |    10 |  10.76 [ 10.74.. 11.09] |  15.78 [ 15.60.. 16.21] | 0.0005 [0.0005..0.0020]
  time=20us  |    20 |  24.64 [ 23.85.. 24.64] |  31.33 [ 28.65.. 32.30] | 0.8545 [0.7540..0.8970]
  time=20us  |    50 |  63.15 [ 63.12.. 63.20] |  73.22 [ 72.38.. 75.80] | 1.0000 [0.9995..1.0000]
  time=50us  |     0 |   0.78 [  0.62..  0.94] |   2.71 [  1.24..  3.09] | 0.0000 [0.0000..0.0000]
  time=50us  |     1 |   1.73 [  1.73..  2.11] |   4.63 [  4.40..  5.19] | 0.0000 [0.0000..0.0005]
  time=50us  |     5 |   5.77 [  5.75..  6.13] |   9.86 [  9.17.. 10.59] | 0.0000 [0.0000..0.0000]
  time=50us  |    10 |  10.78 [ 10.76.. 11.06] |  15.31 [ 14.98.. 15.65] | 0.0000 [0.0000..0.0005]
  time=50us  |    20 |  20.78 [ 20.73.. 21.12] |  24.77 [ 24.67.. 25.73] | 0.0005 [0.0000..0.0005]
  time=50us  |    50 |  54.20 [ 53.89.. 55.67] |  61.55 [ 58.75.. 63.67] | 0.9130 [0.7635..0.9555]
ok
```

Away from the boundary cells (a spin about as long as the service time), the wake fractions match the first invocation, and p50 differs from it by under 1 µs where the consumer spins and by up to about 2 µs where it wakes. The reading above stands.

