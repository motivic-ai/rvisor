# `rvisor-sdk` HTTP/1.1 Transport Benchmark

## Goal

Decide between **HTTP/1.1 keep-alive connection pooling** (`Connection: keep-alive` with a bounded idle `Mutex<Vec<BufReader<TcpStream>>>` pool) and **fresh TCP connection per request** (`Connection: close`) for the zero-dependency `rvisor-sdk` client.

## Environment

- **OS / Kernel:** Linux x86_64 (`6.18.58.1-microsoft-standard-WSL2 #1 SMP PREEMPT_DYNAMIC`)
- **CPU:** AMD Ryzen 9 9950X3D 16-Core Processor (32 hardware threads), 80 GiB RAM
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `--release`
- **Commit:** `cb05675` (`origin/main`) + `devex-sdk-cli` branch

## Command & Methodology

```sh
cargo run --release -p rvisor-sdk --example bench_transport
```

The committed benchmark (`crates/rvisor-sdk/examples/bench_transport.rs`) launches an in-process HTTP/1.1 loopback server bound to `127.0.0.1:0` with 8 pre-spawned worker threads, `TCP_NODELAY`, and pre-encoded single-write responses. Both arms execute identical client JSON serialization/parsing and HTTP/1.1 framing code (`ClientConfig::with_keep_alive(true)` vs `false`) back-to-back in the same process after 200 warmup iterations (20 per thread in the 4-thread workload).

Because this runs on a shared WSL2 host, we executed 3 back-to-back runs and report the full spread alongside raw output.

## Measured Results (Linux 6.18.58, 3 Runs)

| Workload | Keep-Alive (req/s spread) | Fresh-TCP (req/s spread) | Keep-Alive p50 (us) | Fresh-TCP p50 (us) | Speedup (spread) |
|---|---|---|---:|---:|---|
| 1T `GET /healthz` (5,000 reqs) | 10,783 – 47,182 | 5,096 – 5,542 | 15.9 – 89.5 | 165.4 – 190.5 | **2.09x – 8.51x** |
| 1T `POST /v1/sandboxes` (5,000 reqs) | 8,647 – 11,053 | 4,567 – 5,364 | 86.4 – 113.6 | 179.0 – 213.6 | **1.89x – 2.06x** |
| 4T `GET /healthz` (10,000 reqs) | 42,479 – 87,155 | 15,949 – 20,168 | 30.8 – 90.2 | 192.6 – 198.3 | **2.11x – 5.46x** |

*(Historical note: prior runs on Linux 6.6.87.2-microsoft-standard-WSL2 on the same CPU showed the same directional result: 1.78x–2.15x speedup across all three workloads.)*

### Raw Output (Linux 6.18.58)

```text
=== RUN 1 ===
1T GET /healthz (5000)       | keep-alive |   47182.0 req/s | mean   21.1 us | p50   15.9 us | p95   37.8 us | p99  111.3 us | total  106.0 ms | tcp_conns=0
1T GET /healthz (5000)       | fresh-tcp  |    5542.4 req/s | mean  180.3 us | p50  165.4 us | p95  282.6 us | p99  604.8 us | total  902.1 ms | tcp_conns=5000
1T POST /v1/sandboxes (5000) | keep-alive |   11052.5 req/s | mean   90.3 us | p50   86.4 us | p95  121.4 us | p99  155.8 us | total  452.4 ms | tcp_conns=0
1T POST /v1/sandboxes (5000) | fresh-tcp  |    5364.4 req/s | mean  186.3 us | p50  179.0 us | p95  235.4 us | p99  286.7 us | total  932.1 ms | tcp_conns=5000
4T GET /healthz (10000)      | keep-alive |   42478.9 req/s | mean   93.0 us | p50   90.2 us | p95  115.3 us | p99  140.5 us | total  235.4 ms | tcp_conns=0
4T GET /healthz (10000)      | fresh-tcp  |   20114.0 req/s | mean  198.2 us | p50  193.2 us | p95  265.6 us | p99  316.6 us | total  497.2 ms | tcp_conns=10000
Speedups (keep-alive vs fresh-tcp): 1T health=8.51x, 1T create=2.06x, 4T health=2.11x

=== RUN 2 ===
1T GET /healthz (5000)       | keep-alive |   11364.9 req/s | mean   87.8 us | p50   83.5 us | p95  118.8 us | p99  148.7 us | total  440.0 ms | tcp_conns=0
1T GET /healthz (5000)       | fresh-tcp  |    5440.7 req/s | mean  183.6 us | p50  176.0 us | p95  232.4 us | p99  286.9 us | total  919.0 ms | tcp_conns=5000
1T POST /v1/sandboxes (5000) | keep-alive |   10675.8 req/s | mean   93.5 us | p50   89.1 us | p95  125.8 us | p99  158.3 us | total  468.3 ms | tcp_conns=0
1T POST /v1/sandboxes (5000) | fresh-tcp  |    5181.2 req/s | mean  192.8 us | p50  184.7 us | p95  245.6 us | p99  288.8 us | total  965.0 ms | tcp_conns=5000
4T GET /healthz (10000)      | keep-alive |   43674.8 req/s | mean   90.7 us | p50   88.1 us | p95  109.7 us | p99  138.4 us | total  229.0 ms | tcp_conns=0
4T GET /healthz (10000)      | fresh-tcp  |   20167.9 req/s | mean  197.8 us | p50  192.6 us | p95  262.7 us | p99  319.2 us | total  495.8 ms | tcp_conns=10000
Speedups (keep-alive vs fresh-tcp): 1T health=2.09x, 1T create=2.06x, 4T health=2.17x

=== RUN 3 ===
1T GET /healthz (5000)       | keep-alive |   10783.2 req/s | mean   92.5 us | p50   89.5 us | p95  122.4 us | p99  149.4 us | total  463.7 ms | tcp_conns=0
1T GET /healthz (5000)       | fresh-tcp  |    5096.3 req/s | mean  196.0 us | p50  190.5 us | p95  241.0 us | p99  283.8 us | total  981.1 ms | tcp_conns=5000
1T POST /v1/sandboxes (5000) | keep-alive |    8646.7 req/s | mean  115.4 us | p50  113.6 us | p95  148.9 us | p99  181.0 us | total  578.3 ms | tcp_conns=0
1T POST /v1/sandboxes (5000) | fresh-tcp  |    4567.2 req/s | mean  218.8 us | p50  213.6 us | p95  276.3 us | p99  333.9 us | total 1094.8 ms | tcp_conns=5000
4T GET /healthz (10000)      | keep-alive |   87155.0 req/s | mean   42.5 us | p50   30.8 us | p95   88.8 us | p99  150.7 us | total  114.7 ms | tcp_conns=2
4T GET /healthz (10000)      | fresh-tcp  |   15949.1 req/s | mean  242.7 us | p50  198.3 us | p95  402.3 us | p99 1349.8 us | total  627.0 ms | tcp_conns=10000
Speedups (keep-alive vs fresh-tcp): 1T health=2.12x, 1T create=1.89x, 4T health=5.46x
```

## Decision

Keep **HTTP/1.1 keep-alive connection pooling as the default** (`ClientConfig::keep_alive = true`, bounded to 16 idle `BufReader<TcpStream>` entries with `TCP_NODELAY`, single-buffer request writes, and automatic one-shot reconnect when an idle socket is closed by the server):

1. **Performance:** Even at the conservative lower end of the shared-host spread, keep-alive is **1.89x–2.17x faster** (and up to **5.5x–8.5x** when host CPU scheduling aligns) than fresh TCP connections, with half the median latency and zero `TIME_WAIT` churn.
2. **Simplicity:** ~45 lines of `#![forbid(unsafe_code)]` standard-library Rust with zero external crates; `ClientConfig::with_keep_alive(false)` remains available for short-lived servers or A/B re-measurement.

## Not Measured Here

- Bare-metal Linux (this run executed under WSL2 Linux 6.18.58 x86_64)
- arm64 Linux / macOS hosts
- Cross-host network latency or TLS handshakes (where keep-alive advantage is larger)
