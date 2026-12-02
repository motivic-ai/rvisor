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
- **Spread vs gaps:** Away from boundary cells (`S ≈ spin_duration`), the p50 range across the three repetitions is at most `0.22 µs` in the 23 cells where the consumer spins (a wake on at most 2% of round trips in every repetition). In the 14 cells where it wakes on at least 98% in every repetition, the range is `0.2–1.2 µs` in eight and `7.6–8.5 µs` in six (`iter=0` at `S = 10` and `20 µs`, `time=5us` at `S = 20` and `50 µs`, `iter=1024` and `time=20us` at `S = 50 µs`); in each of those six, repetition 1 was about 8 µs below repetitions 2 and 3. The two groups still do not overlap: at each service time the lowest waking p50 of any repetition is above the highest spinning p50 of any repetition (`8.48` vs `5.97 µs` at `S = 5`, `13.69` vs `10.95` at `S = 10`, `24.80` vs `20.95` at `S = 20`, `54.83` vs `50.98` at `S = 50`), a gap of `2.5–3.9 µs`, and the wake fractions are ~99 percentage points apart.
- **Decided (storage lead, #1770):** The time-bounded spin (`SpinPolicy::Duration`) is added as an option and `DEFAULT_SPIN_ITERS` stays `128`. The ring's other users that inherit `DEFAULT_SPIN_ITERS` (the switch's NIC rings and the Volume transport) were not measured, and a longer default spin costs each of them CPU on every idle wait; the data plane sets its own spin counts (`rvisor-worker-data`: `DEFAULT_DATA_SPIN_ITERS = 1024`, `DEFAULT_SHM_QUEUE_SPIN_ITERS = 4096`; `rvisor-warden-data`: `DEFAULT_WARDEN_SPIN_ITERS = 1024`). The pager client's ring moves to a `20 µs` budget in a follow-up pull request, on the measurement in `crates/rvisor-worker-pager/BENCHMARKS.md`.
- **Not run:** `arm64`, and an idle host: the build host is a shared cloud VM (load average ~40 across 192 vCPUs in this invocation, ~9 in the second one below).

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

### Second Invocation (same benchmark code and host, lower load)

Run by the storage lead to see whether the table above repeats: the same command at `b241ce49` (benchmark code unchanged since `68ec3497`; only the two `BENCHMARKS.md` files differ), same toolchain, `--release`. Host load (`uptime`): before `8.93, 11.34, 20.41`; after `9.18, 11.43, 20.48`.

```text
running 1 test
test bench_spin_policy_vs_service_time ... 
=== Host Spin-Loop & Monotonic Clock Calibration (median of 2000 trials) ===
  calibration_cpu=23 | clock_check_interval=16
  Instant::now() cost    | p50= 21.97 ns/call (amortized 1.37 ns/iter at interval=16)
  raw spin_loop x128     | p50=   1543 ns (  1.54 us,  12.1 ns/iter) | p95=   1583 ns
  raw spin_loop x1024    | p50=  12192 ns ( 12.19 us,  11.9 ns/iter) | p95=  12513 ns
  raw spin_loop x4096    | p50=  48676 ns ( 48.68 us,  11.9 ns/iter) | p95=  53267 ns
  ring spin_pop x128     | p50=   2879 ns (  2.88 us,  22.5 ns/iter) | p95=   2956 ns
  ring spin_pop x1024    | p50=  23101 ns ( 23.10 us,  22.6 ns/iter) | p95=  23729 ns
  ring spin_pop x4096    | p50=  91726 ns ( 91.73 us,  22.4 ns/iter) | p95=  99170 ns

=== rvisor-ring Ping-Pong RTT vs Peer Service Time (release, 64 B payload, 3 reps, n=2000/cell) ===

--- Repetition 1/3 ---
  policy     |  S_us |     n |   p50_us |   p95_us |   p99_us | wake_frac |  cpu(q/r)
  iter=0     |     0 |  2000 |     3.34 |     4.87 |     6.76 |    1.0000 |     23/24
  iter=0     |     1 |  2000 |     4.83 |     5.13 |     8.35 |    1.0000 |    23/158
  iter=0     |     5 |  2000 |     9.41 |    17.93 |    19.91 |    1.0000 |     23/76
  iter=0     |    10 |  2000 |    22.92 |    25.75 |    36.26 |    1.0000 |     23/76
  iter=0     |    20 |  2000 |    32.39 |    34.63 |    41.40 |    1.0000 |     23/35
  iter=0     |    50 |  2000 |    62.16 |    64.18 |    68.04 |    1.0000 |     23/24
  iter=128   |     0 |  2000 |     0.59 |     0.70 |     1.43 |    0.0010 |     23/26
  iter=128   |     1 |  2000 |     1.72 |     1.77 |     5.32 |    0.0100 |     23/28
  iter=128   |     5 |  2000 |     8.34 |     8.66 |    12.80 |    0.9990 |     23/29
  iter=128   |    10 |  2000 |    14.72 |    23.13 |    32.50 |    0.8880 |     30/33
  iter=128   |    20 |  2000 |    32.67 |    35.31 |    41.89 |    0.9995 |     30/33
  iter=128   |    50 |  2000 |    62.27 |    64.52 |    69.33 |    1.0000 |     30/22
  iter=1024  |     0 |  2000 |     0.91 |     1.00 |     1.57 |    0.0000 |    30/166
  iter=1024  |     1 |  2000 |     1.73 |     1.84 |     2.30 |    0.0005 |     30/27
  iter=1024  |     5 |  2000 |     5.70 |     5.77 |     9.05 |    0.0010 |     30/28
  iter=1024  |    10 |  2000 |    10.93 |    11.00 |    14.66 |    0.0000 |     30/59
  iter=1024  |    20 |  2000 |    23.36 |    23.84 |    27.59 |    0.9815 |     30/22
  iter=1024  |    50 |  2000 |    63.13 |    64.78 |    71.67 |    1.0000 |     30/81
  iter=4096  |     0 |  2000 |     0.89 |     1.01 |     1.25 |    0.0000 |     30/79
  iter=4096  |     1 |  2000 |     2.09 |     2.23 |     3.15 |    0.0000 |     30/79
  iter=4096  |     5 |  2000 |     5.77 |     5.87 |     9.19 |    0.0005 |     30/23
  iter=4096  |    10 |  2000 |    10.91 |    10.98 |    14.75 |    0.0000 |     30/38
  iter=4096  |    20 |  2000 |    20.95 |    21.03 |    27.14 |    0.0000 |     30/36
  iter=4096  |    50 |  2000 |    50.79 |    50.95 |    53.44 |    0.0000 |     30/23
  time=5us   |     0 |  2000 |     0.82 |     1.06 |     1.53 |    0.0010 |     30/76
  time=5us   |     1 |  2000 |     1.82 |     1.85 |     2.80 |    0.0010 |     30/27
  time=5us   |     5 |  2000 |     7.07 |     9.68 |    12.23 |    0.6820 |     30/28
  time=5us   |    10 |  2000 |    13.53 |    20.74 |    23.85 |    0.9995 |     30/23
  time=5us   |    20 |  2000 |    32.39 |    34.65 |    42.27 |    1.0000 |     30/27
  time=5us   |    50 |  2000 |    62.37 |    63.96 |    68.22 |    1.0000 |     30/31
  time=20us  |     0 |  2000 |     0.61 |     0.77 |     0.91 |    0.0000 |     30/23
  time=20us  |     1 |  2000 |     1.75 |     1.78 |     2.33 |    0.0000 |     30/28
  time=20us  |     5 |  2000 |     5.76 |     5.84 |     8.62 |    0.0005 |    30/125
  time=20us  |    10 |  2000 |    10.82 |    10.87 |    14.30 |    0.0000 |     30/27
  time=20us  |    20 |  2000 |    23.30 |    25.10 |    29.58 |    0.8005 |     30/31
  time=20us  |    50 |  2000 |    62.35 |    64.11 |    70.19 |    1.0000 |     30/28
  time=50us  |     0 |  2000 |     0.65 |     0.77 |     2.25 |    0.0000 |     30/20
  time=50us  |     1 |  2000 |     1.77 |     1.79 |     2.57 |    0.0000 |     30/22
  time=50us  |     5 |  2000 |     5.72 |     5.82 |     8.63 |    0.0000 |     30/23
  time=50us  |    10 |  2000 |    10.72 |    10.81 |    14.36 |    0.0000 |     30/27
  time=50us  |    20 |  2000 |    20.82 |    20.89 |    24.62 |    0.0005 |     30/20
  time=50us  |    50 |  2000 |    53.26 |    55.32 |    57.78 |    0.7735 |     30/22

--- Repetition 2/3 ---
  policy     |  S_us |     n |   p50_us |   p95_us |   p99_us | wake_frac |  cpu(q/r)
  iter=0     |     0 |  2000 |     3.40 |     5.03 |     7.72 |    1.0000 |     30/20
  iter=0     |     1 |  2000 |     4.29 |     4.58 |     8.10 |    1.0000 |     30/23
  iter=0     |     5 |  2000 |     8.93 |    18.14 |    19.21 |    1.0000 |     30/32
  iter=0     |    10 |  2000 |    21.53 |    24.82 |    34.55 |    0.9995 |     30/22
  iter=0     |    20 |  2000 |    32.65 |    35.00 |    42.79 |    1.0000 |     30/32
  iter=0     |    50 |  2000 |    62.29 |    64.02 |    67.85 |    1.0000 |     30/20
  iter=128   |     0 |  2000 |     0.62 |     0.77 |     1.63 |    0.0005 |     30/22
  iter=128   |     1 |  2000 |     1.73 |     1.79 |     7.37 |    0.0085 |     30/23
  iter=128   |     5 |  2000 |     8.38 |     8.68 |    12.71 |    0.9960 |     30/24
  iter=128   |    10 |  2000 |    14.78 |    23.11 |    32.91 |    0.9050 |     30/27
  iter=128   |    20 |  2000 |    32.55 |    34.93 |    42.98 |    1.0000 |     30/35
  iter=128   |    50 |  2000 |    62.31 |    63.97 |    68.00 |    1.0000 |     30/31
  iter=1024  |     0 |  2000 |     0.63 |     0.76 |     0.91 |    0.0000 |     30/20
  iter=1024  |     1 |  2000 |     1.73 |     1.79 |     2.25 |    0.0000 |     30/22
  iter=1024  |     5 |  2000 |     5.80 |     5.94 |     8.66 |    0.0005 |     30/20
  iter=1024  |    10 |  2000 |    10.77 |    10.82 |    14.88 |    0.0005 |     30/24
  iter=1024  |    20 |  2000 |    23.36 |    23.87 |    30.57 |    0.9820 |     30/22
  iter=1024  |    50 |  2000 |    62.33 |    63.76 |    67.59 |    0.9995 |     30/20
  iter=4096  |     0 |  2000 |     0.59 |     0.65 |     0.79 |    0.0000 |     30/22
  iter=4096  |     1 |  2000 |     2.09 |     2.12 |     4.78 |    0.0000 |     30/87
  iter=4096  |     5 |  2000 |     6.07 |     6.31 |     9.30 |    0.0000 |     30/87
  iter=4096  |    10 |  2000 |    10.90 |    10.98 |    15.19 |    0.0000 |     30/63
  iter=4096  |    20 |  2000 |    20.97 |    21.06 |    24.90 |    0.0000 |     30/63
  iter=4096  |    50 |  2000 |    50.93 |    51.09 |    55.34 |    0.0000 |     30/63
  time=5us   |     0 |  2000 |     0.74 |     0.90 |     1.69 |    0.0005 |     30/32
  time=5us   |     1 |  2000 |     1.79 |     1.82 |     3.45 |    0.0010 |     30/20
  time=5us   |     5 |  2000 |     6.37 |     9.81 |    12.23 |    0.5530 |     30/22
  time=5us   |    10 |  2000 |    13.51 |    20.83 |    23.87 |    0.9945 |     30/27
  time=5us   |    20 |  2000 |    32.41 |    34.76 |    43.28 |    0.9985 |     30/24
  time=5us   |    50 |  2000 |    62.32 |    64.09 |    68.95 |    1.0000 |     30/20
  time=20us  |     0 |  2000 |     0.77 |     0.98 |     1.46 |    0.0000 |     30/36
  time=20us  |     1 |  2000 |     1.91 |     1.95 |     3.39 |    0.0000 |     30/33
  time=20us  |     5 |  2000 |     5.93 |     5.97 |     9.29 |    0.0000 |     30/33
  time=20us  |    10 |  2000 |    10.91 |    10.99 |    14.57 |    0.0010 |     30/33
  time=20us  |    20 |  2000 |    23.74 |    26.27 |    30.13 |    0.8445 |     30/33
  time=20us  |    50 |  2000 |    62.39 |    63.49 |    67.55 |    1.0000 |     30/31
  time=50us  |     0 |  2000 |     0.57 |     0.68 |     0.84 |    0.0000 |     30/20
  time=50us  |     1 |  2000 |     1.75 |     1.80 |     1.94 |    0.0000 |     30/22
  time=50us  |     5 |  2000 |     5.83 |     5.86 |     8.64 |    0.0000 |     30/24
  time=50us  |    10 |  2000 |    10.71 |    10.79 |    13.54 |    0.0000 |     30/27
  time=50us  |    20 |  2000 |    20.71 |    20.91 |    24.49 |    0.0005 |     30/20
  time=50us  |    50 |  2000 |    53.26 |    55.48 |    57.50 |    0.7445 |     30/22

--- Repetition 3/3 ---
  policy     |  S_us |     n |   p50_us |   p95_us |   p99_us | wake_frac |  cpu(q/r)
  iter=0     |     0 |  2000 |     3.42 |     5.00 |     6.90 |    1.0000 |     30/20
  iter=0     |     1 |  2000 |     4.21 |     4.51 |     7.50 |    1.0000 |     30/24
  iter=0     |     5 |  2000 |     8.36 |    18.22 |    19.04 |    1.0000 |     30/22
  iter=0     |    10 |  2000 |    21.48 |    24.87 |    35.81 |    1.0000 |     30/23
  iter=0     |    20 |  2000 |    32.23 |    34.89 |    42.11 |    1.0000 |     30/20
  iter=0     |    50 |  2000 |    62.32 |    64.01 |    66.92 |    1.0000 |     30/22
  iter=128   |     0 |  2000 |     0.60 |     0.66 |     2.04 |    0.0020 |     30/27
  iter=128   |     1 |  2000 |     1.79 |     1.91 |     7.05 |    0.0085 |     30/28
  iter=128   |     5 |  2000 |     8.40 |     8.69 |    12.30 |    0.9975 |     30/27
  iter=128   |    10 |  2000 |    14.52 |    23.13 |    32.76 |    0.8675 |     30/29
  iter=128   |    20 |  2000 |    32.29 |    34.95 |    41.98 |    0.9995 |     30/22
  iter=128   |    50 |  2000 |    62.32 |    64.31 |    67.85 |    1.0000 |     30/28
  iter=1024  |     0 |  2000 |     0.65 |     0.71 |     0.91 |    0.0000 |     30/31
  iter=1024  |     1 |  2000 |     2.10 |     2.29 |     4.93 |    0.0010 |     30/76
  iter=1024  |     5 |  2000 |     5.72 |     5.85 |     9.03 |    0.0000 |     30/22
  iter=1024  |    10 |  2000 |    10.78 |    10.84 |    15.06 |    0.0005 |     30/29
  iter=1024  |    20 |  2000 |    23.46 |    23.95 |    28.79 |    0.9820 |     30/31
  iter=1024  |    50 |  2000 |    62.45 |    63.88 |    67.67 |    1.0000 |     30/22
  iter=4096  |     0 |  2000 |     0.58 |     0.70 |     0.83 |    0.0000 |     30/28
  iter=4096  |     1 |  2000 |     1.74 |     1.77 |     2.12 |    0.0000 |     30/28
  iter=4096  |     5 |  2000 |     5.93 |     5.97 |     8.78 |    0.0000 |     30/35
  iter=4096  |    10 |  2000 |    10.78 |    10.82 |    14.81 |    0.0000 |     30/29
  iter=4096  |    20 |  2000 |    20.77 |    20.84 |    22.80 |    0.0000 |     30/22
  iter=4096  |    50 |  2000 |    50.78 |    50.92 |    54.51 |    0.0000 |     30/28
  time=5us   |     0 |  2000 |     0.86 |     1.02 |     2.50 |    0.0015 |     30/77
  time=5us   |     1 |  2000 |     1.94 |     2.00 |     4.22 |    0.0005 |    30/157
  time=5us   |     5 |  2000 |     9.53 |    11.48 |    22.06 |    0.8215 |     30/77
  time=5us   |    10 |  2000 |    13.56 |    21.09 |    28.30 |    0.9980 |    30/118
  time=5us   |    20 |  2000 |    33.00 |    35.89 |    41.89 |    1.0000 |     30/65
  time=5us   |    50 |  2000 |    63.08 |    65.40 |    71.71 |    1.0000 |     30/65
  time=20us  |     0 |  2000 |     0.75 |     0.81 |     1.17 |    0.0000 |     30/33
  time=20us  |     1 |  2000 |     1.91 |     1.96 |     4.52 |    0.0005 |     30/33
  time=20us  |     5 |  2000 |     5.93 |     5.98 |     8.84 |    0.0005 |     30/33
  time=20us  |    10 |  2000 |    10.94 |    11.01 |    14.84 |    0.0005 |     30/33
  time=20us  |    20 |  2000 |    23.80 |    26.02 |    28.96 |    0.8945 |     30/33
  time=20us  |    50 |  2000 |    62.28 |    64.43 |    68.23 |    1.0000 |     30/23
  time=50us  |     0 |  2000 |     0.85 |     1.02 |     3.75 |    0.0000 |     30/76
  time=50us  |     1 |  2000 |     1.79 |     1.82 |     2.00 |    0.0000 |     30/31
  time=50us  |     5 |  2000 |     6.13 |     6.23 |    12.12 |    0.0030 |     30/76
  time=50us  |    10 |  2000 |    10.92 |    11.00 |    14.89 |    0.0000 |    30/157
  time=50us  |    20 |  2000 |    20.75 |    20.81 |    24.16 |    0.0000 |     30/21
  time=50us  |    50 |  2000 |    53.42 |    55.41 |    57.42 |    0.7675 |     30/31

--- 3-Repetition Summary (median [min..max]) ---
  policy     |  S_us |   p50_us med [min..max] |   p99_us med [min..max] |     wake med [min..max]
  iter=0     |     0 |   3.40 [  3.34..  3.42] |   6.90 [  6.76..  7.72] | 1.0000 [1.0000..1.0000]
  iter=0     |     1 |   4.29 [  4.21..  4.83] |   8.10 [  7.50..  8.35] | 1.0000 [1.0000..1.0000]
  iter=0     |     5 |   8.93 [  8.36..  9.41] |  19.21 [ 19.04.. 19.91] | 1.0000 [1.0000..1.0000]
  iter=0     |    10 |  21.53 [ 21.48.. 22.92] |  35.81 [ 34.55.. 36.26] | 1.0000 [0.9995..1.0000]
  iter=0     |    20 |  32.39 [ 32.23.. 32.65] |  42.11 [ 41.40.. 42.79] | 1.0000 [1.0000..1.0000]
  iter=0     |    50 |  62.29 [ 62.16.. 62.32] |  67.85 [ 66.92.. 68.04] | 1.0000 [1.0000..1.0000]
  iter=128   |     0 |   0.60 [  0.59..  0.62] |   1.63 [  1.43..  2.04] | 0.0010 [0.0005..0.0020]
  iter=128   |     1 |   1.73 [  1.72..  1.79] |   7.05 [  5.32..  7.37] | 0.0085 [0.0085..0.0100]
  iter=128   |     5 |   8.38 [  8.34..  8.40] |  12.71 [ 12.30.. 12.80] | 0.9975 [0.9960..0.9990]
  iter=128   |    10 |  14.72 [ 14.52.. 14.78] |  32.76 [ 32.50.. 32.91] | 0.8880 [0.8675..0.9050]
  iter=128   |    20 |  32.55 [ 32.29.. 32.67] |  41.98 [ 41.89.. 42.98] | 0.9995 [0.9995..1.0000]
  iter=128   |    50 |  62.31 [ 62.27.. 62.32] |  68.00 [ 67.85.. 69.33] | 1.0000 [1.0000..1.0000]
  iter=1024  |     0 |   0.65 [  0.63..  0.91] |   0.91 [  0.91..  1.57] | 0.0000 [0.0000..0.0000]
  iter=1024  |     1 |   1.73 [  1.73..  2.10] |   2.30 [  2.25..  4.93] | 0.0005 [0.0000..0.0010]
  iter=1024  |     5 |   5.72 [  5.70..  5.80] |   9.03 [  8.66..  9.05] | 0.0005 [0.0000..0.0010]
  iter=1024  |    10 |  10.78 [ 10.77.. 10.93] |  14.88 [ 14.66.. 15.06] | 0.0005 [0.0000..0.0005]
  iter=1024  |    20 |  23.36 [ 23.36.. 23.46] |  28.79 [ 27.59.. 30.57] | 0.9820 [0.9815..0.9820]
  iter=1024  |    50 |  62.45 [ 62.33.. 63.13] |  67.67 [ 67.59.. 71.67] | 1.0000 [0.9995..1.0000]
  iter=4096  |     0 |   0.59 [  0.58..  0.89] |   0.83 [  0.79..  1.25] | 0.0000 [0.0000..0.0000]
  iter=4096  |     1 |   2.09 [  1.74..  2.09] |   3.15 [  2.12..  4.78] | 0.0000 [0.0000..0.0000]
  iter=4096  |     5 |   5.93 [  5.77..  6.07] |   9.19 [  8.78..  9.30] | 0.0000 [0.0000..0.0005]
  iter=4096  |    10 |  10.90 [ 10.78.. 10.91] |  14.81 [ 14.75.. 15.19] | 0.0000 [0.0000..0.0000]
  iter=4096  |    20 |  20.95 [ 20.77.. 20.97] |  24.90 [ 22.80.. 27.14] | 0.0000 [0.0000..0.0000]
  iter=4096  |    50 |  50.79 [ 50.78.. 50.93] |  54.51 [ 53.44.. 55.34] | 0.0000 [0.0000..0.0000]
  time=5us   |     0 |   0.82 [  0.74..  0.86] |   1.69 [  1.53..  2.50] | 0.0010 [0.0005..0.0015]
  time=5us   |     1 |   1.82 [  1.79..  1.94] |   3.45 [  2.80..  4.22] | 0.0010 [0.0005..0.0010]
  time=5us   |     5 |   7.07 [  6.37..  9.53] |  12.23 [ 12.23.. 22.06] | 0.6820 [0.5530..0.8215]
  time=5us   |    10 |  13.53 [ 13.51.. 13.56] |  23.87 [ 23.85.. 28.30] | 0.9980 [0.9945..0.9995]
  time=5us   |    20 |  32.41 [ 32.39.. 33.00] |  42.27 [ 41.89.. 43.28] | 1.0000 [0.9985..1.0000]
  time=5us   |    50 |  62.37 [ 62.32.. 63.08] |  68.95 [ 68.22.. 71.71] | 1.0000 [1.0000..1.0000]
  time=20us  |     0 |   0.75 [  0.61..  0.77] |   1.17 [  0.91..  1.46] | 0.0000 [0.0000..0.0000]
  time=20us  |     1 |   1.91 [  1.75..  1.91] |   3.39 [  2.33..  4.52] | 0.0000 [0.0000..0.0005]
  time=20us  |     5 |   5.93 [  5.76..  5.93] |   8.84 [  8.62..  9.29] | 0.0005 [0.0000..0.0005]
  time=20us  |    10 |  10.91 [ 10.82.. 10.94] |  14.57 [ 14.30.. 14.84] | 0.0005 [0.0000..0.0010]
  time=20us  |    20 |  23.74 [ 23.30.. 23.80] |  29.58 [ 28.96.. 30.13] | 0.8445 [0.8005..0.8945]
  time=20us  |    50 |  62.35 [ 62.28.. 62.39] |  68.23 [ 67.55.. 70.19] | 1.0000 [1.0000..1.0000]
  time=50us  |     0 |   0.65 [  0.57..  0.85] |   2.25 [  0.84..  3.75] | 0.0000 [0.0000..0.0000]
  time=50us  |     1 |   1.77 [  1.75..  1.79] |   2.00 [  1.94..  2.57] | 0.0000 [0.0000..0.0000]
  time=50us  |     5 |   5.83 [  5.72..  6.13] |   8.64 [  8.63.. 12.12] | 0.0000 [0.0000..0.0030]
  time=50us  |    10 |  10.72 [ 10.71.. 10.92] |  14.36 [ 13.54.. 14.89] | 0.0000 [0.0000..0.0000]
  time=50us  |    20 |  20.75 [ 20.71.. 20.82] |  24.49 [ 24.16.. 24.62] | 0.0005 [0.0000..0.0005]
  time=50us  |    50 |  53.26 [ 53.26.. 53.42] |  57.50 [ 57.42.. 57.78] | 0.7675 [0.7445..0.7735]
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 5.33s
```

Compared with the first invocation:

- **Calibration:** within 2% (`Instant::now()` `21.97` vs `21.73 ns`; `ring spin_pop` × 128 / 1024: `2.88` / `23.10 µs`), except `ring spin_pop` × 4096 at `91.73 µs` against `106.03 µs`.
- **Wake fractions:** every cell away from a boundary is on the same side: the 23 spinning cells wake on at most `1.0%` of round trips here, the waking ones on at least `99.4%` (`iter=128` at `S = 10 µs`: `86.8–90.5%`, first `89.2%` median). The boundary cells move, as expected of a spin about as long as the service time: `iter=1024` at `S = 20 µs` wakes on `98.2%` in all three repetitions here and on `39.9–97.9%` in the first.
- **p50:** the medians of the two invocations differ by at most `0.20 µs` where the consumer spins and by at most `0.92 µs` where it wakes.
- **Spread:** the ~8 µs ranges of the first invocation do not recur. The p50 range is at most `0.41 µs` where the consumer spins and at most `1.44 µs` where it wakes. The lowest waking p50 is above the highest spinning p50 at each service time (`8.34` vs `6.13 µs` at `S = 5`, `13.51` vs `10.94` at `S = 10`, `23.36` vs `20.97` at `S = 20`, `62.16` vs `50.93` at `S = 50`).

The reading above stands.
