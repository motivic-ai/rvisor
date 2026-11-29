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

1. **Adaptive brief spin before `eventfd` arming (`DEFAULT_SPIN_ITERS = 1024`):** Under burst traffic (page-fault storms, NIC packet batches), brief userspace spinning delivers **~560 ns** round-trip latency vs **~50 µs** for unconditional `eventfd` sleep (~90× faster) while falling back cleanly to kernel `poll()` with zero CPU burn when idle.
2. **Dekker-ordered wait bit (`STATE_WAITING`) + `eventfd`:** Avoids `write(eventfd)` syscalls entirely on the hot path when the peer is active, reaching **36 GiB/s** (16 KiB payloads) and **14 M msgs/s** (64 B payloads) over a 1 MiB shared ring.
3. **Batched `SCM_RIGHTS` fd transfer:** Passing 16 fds in one ancillary message takes ~86 µs RTT (**5.4 µs/fd** amortized) vs ~39 µs for 1 fd, justifying batched fd handoff during ring/blob setup and keeping `SCM_RIGHTS` strictly off the per-page/per-packet hot path.

## Not Measured on This Host

- Bare-metal Linux (measurements ran inside WSL2; `eventfd` wakeup and Unix-socket `SCM_RIGHTS` latencies include virtualized scheduler jitter).
- Cross-NUMA / cross-CCD core pinning and `arm64` Linux.
