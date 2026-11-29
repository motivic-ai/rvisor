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

1. **Performance:** Even at the conservative lower end of the shared-host spread, keep-alive is **1.89x–2.11x faster** (and up to **5.5x–8.5x** when host CPU scheduling aligns) than fresh TCP connections, with half the median latency and zero `TIME_WAIT` churn.
2. **Simplicity:** ~45 lines of `#![forbid(unsafe_code)]` standard-library Rust with zero external crates; `ClientConfig::with_keep_alive(false)` remains available for short-lived servers or A/B re-measurement.

## Not Measured Here

- Bare-metal Linux (this run executed under WSL2 Linux 6.18.58 x86_64)
- arm64 Linux / macOS hosts
- Cross-host network latency or TLS handshakes (where keep-alive advantage is larger)


---

# HTTP/1.1 vs `RVRP` v2 for the sandbox lifecycle calls (Step 4)

## Goal

Pick the default transport for `Client::{create,get,list,terminate}_sandbox` once `rvisor-infra-api --rpc-listen` serves `RVRP` v2, and pick the `RVRP` client shape: a pool of blocking `SyncClientConn` sockets vs one multiplexed `ClientConn` (background `mio` I/O thread).

## Command

```sh
cargo build --release --bin rvisor-infra-api && \
  for i in 1 2 3; do cargo run --release -p rvisor-sdk --example bench_rpc; done
```

`crates/rvisor-sdk/examples/bench_rpc.rs` starts the release `rvisor-infra-api` next to it and runs, back-to-back in one process against that one server, `20,000` `GetSandbox` calls and `800` `CreateSandbox` calls per arm at 1 and 16 threads (after a 50-call warm-up per thread so every pooled connection already exists):

- `http`: `Client` with only the `http://` URL (keep-alive pool).
- `rvrp`: `Client` with the `rvrp://` URL — the SDK default (pool of up to 16 `SyncClientConn`).
- `rvrp-mux`: the generated `EdgeServiceClient` over one raw `ClientConn` (the shape the SDK uses for `rvrps://`, `PING`, `StreamExec`), `GetSandbox` only.

## Environment

- **Machine:** x86-64 Linux `6.18.58.1-microsoft-standard-WSL2` (WSL2 VM), AMD Ryzen 9 9950X3D (16 cores / 32 threads), ~78 GiB RAM. **Shared host:** ~8 other agents were building and testing concurrently (1-minute load average `32`–`61` on 32 threads during these runs, printed in each run header).
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` for the server and the Rust client, CPython `3.12.3`.
- **Commit:** working tree that became `8f5aa2e` (branch `devex-sdk-rvrp` on `origin/main` `1479fa0`); the only later code change in that commit is an import reordering in `crates/rvisor-sdk/src/client.rs`.
- **Server:** one `target/release/rvisor-infra-api --listen 127.0.0.1:0 --rpc-listen 127.0.0.1:0 --state-dir <fresh temp dir> --api-key <key>` per run, shared by every arm. No scheduler or worker: `GetSandbox` is a log lookup, `CreateSandbox` (`wait_ready=false`) is a durable append to the state-dir log.

## Results (3 runs, min–max, req/s; ratio is per run, same server, same process)

| Workload | `http` | `rvrp` (SDK default) | `rvrp-mux` | `rvrp` / `http` per run | p50 `http` / `rvrp` (us) |
|---|---:|---:|---:|---|---|
| 1T `GetSandbox` | 8,170 – 16,949 | 8,451 – 25,259 | 4,737 – 10,372 | 1.49x, 1.66x, 1.03x | 46.3–118.5 / 29.6–117.2 |
| 16T `GetSandbox` | 32,745 – 109,092 | 50,264 – 167,280 | 13,112 – 25,556 | 1.54x, 1.53x, 1.31x | 131.8–338.3 / 72.2–222.2 |
| 1T `CreateSandbox` | 163 – 463 | 253 – 437 | – | 1.06x, 1.55x, 0.94x | 1491–2648 / 1976–2695 |
| 16T `CreateSandbox` | 388 – 512 | 234 – 496 | – | 1.01x, 1.12x, 0.46x | 16798–27025 / 17483–36111 |

### Raw output

```text
=== RUN 1 (load average: 61.41, 59.98, 46.46) ===
iters=20000 threads=16 server=rvisor-infra-api (state-dir backend, api key)
1T GetSandbox          | http      |     16949 req/s | mean    58.9 us | p50    46.3 us | p95    90.8 us | p99   151.8 us
1T GetSandbox          | rvrp      |     25259 req/s | mean    39.4 us | p50    29.6 us | p95    77.3 us | p99   133.6 us
1T GetSandbox          | rvrp-mux  |     10372 req/s | mean    96.3 us | p50    56.0 us | p95   151.6 us | p99   728.0 us
16T GetSandbox         | http      |     32745 req/s | mean   475.4 us | p50   338.3 us | p95  1243.9 us | p99  3101.0 us
16T GetSandbox         | rvrp      |     50264 req/s | mean   300.8 us | p50   222.2 us | p95   523.8 us | p99  3192.9 us
16T GetSandbox         | rvrp-mux  |     25556 req/s | mean   606.8 us | p50   399.8 us | p95  1735.5 us | p99  4015.0 us
1T CreateSandbox       | http      |       268 req/s | mean  3727.1 us | p50  2648.1 us | p95  8230.1 us | p99 11977.2 us
1T CreateSandbox       | rvrp      |       285 req/s | mean  3508.2 us | p50  2694.5 us | p95  7941.9 us | p99 12348.6 us
16T CreateSandbox      | http      |       388 req/s | mean 37883.4 us | p50 27024.8 us | p95 104607.5 us | p99 171730.7 us
16T CreateSandbox      | rvrp      |       391 req/s | mean 36890.8 us | p50 18269.2 us | p95 116968.5 us | p99 322459.3 us
=== RUN 2 (load average: 56.04, 59.00, 46.50) ===
iters=20000 threads=16 server=rvisor-infra-api (state-dir backend, api key)
1T GetSandbox          | http      |     13096 req/s | mean    76.2 us | p50    50.9 us | p95   157.8 us | p99   194.5 us
1T GetSandbox          | rvrp      |     21682 req/s | mean    46.0 us | p50    30.3 us | p95   143.6 us | p99   170.7 us
1T GetSandbox          | rvrp-mux  |      4737 req/s | mean   211.0 us | p50   207.0 us | p95   293.7 us | p99   984.5 us
16T GetSandbox         | http      |    109092 req/s | mean   138.1 us | p50   131.8 us | p95   243.9 us | p99   357.6 us
16T GetSandbox         | rvrp      |    167280 req/s | mean    88.9 us | p50    72.2 us | p95   191.6 us | p99   295.5 us
16T GetSandbox         | rvrp-mux  |     13112 req/s | mean  1185.7 us | p50   695.1 us | p95  3939.3 us | p99  6402.1 us
1T CreateSandbox       | http      |       163 req/s | mean  6127.6 us | p50  2182.2 us | p95 24366.9 us | p99 91467.2 us
1T CreateSandbox       | rvrp      |       253 req/s | mean  3957.3 us | p50  2664.6 us | p95  9597.9 us | p99 15954.3 us
16T CreateSandbox      | http      |       443 req/s | mean 26838.3 us | p50 16798.3 us | p95 31212.8 us | p99 313427.6 us
16T CreateSandbox      | rvrp      |       496 req/s | mean 28045.2 us | p50 17482.9 us | p95 63909.7 us | p99 259828.8 us
=== RUN 3 (load average: 49.56, 57.36, 46.23) ===
iters=20000 threads=16 server=rvisor-infra-api (state-dir backend, api key)
1T GetSandbox          | http      |      8170 req/s | mean   122.3 us | p50   118.5 us | p95   156.6 us | p99   206.3 us
1T GetSandbox          | rvrp      |      8451 req/s | mean   118.2 us | p50   117.2 us | p95   141.8 us | p99   166.6 us
1T GetSandbox          | rvrp-mux  |      5980 req/s | mean   167.1 us | p50   158.5 us | p95   214.8 us | p99   250.4 us
16T GetSandbox         | http      |    106106 req/s | mean   142.9 us | p50   139.8 us | p95   228.4 us | p99   327.9 us
16T GetSandbox         | rvrp      |    138532 req/s | mean   109.4 us | p50   115.3 us | p95   184.3 us | p99   258.6 us
16T GetSandbox         | rvrp-mux  |     13701 req/s | mean  1145.4 us | p50   450.3 us | p95  4108.4 us | p99  6616.0 us
1T CreateSandbox       | http      |       463 req/s | mean  2160.5 us | p50  1491.3 us | p95  3478.7 us | p99 18038.1 us
1T CreateSandbox       | rvrp      |       437 req/s | mean  2287.4 us | p50  1976.3 us | p95  3987.7 us | p99  7448.8 us
16T CreateSandbox      | http      |       512 req/s | mean 26973.2 us | p50 16857.4 us | p95 39110.0 us | p99 256106.3 us
16T CreateSandbox      | rvrp      |       234 req/s | mean 62188.8 us | p50 36111.0 us | p95 191393.8 us | p99 693867.1 us
```

## Decision

1. **`RVRP` is the default for the lifecycle calls whenever an RPC URL is configured.** `GetSandbox` over the pooled `SyncClientConn` beat HTTP/1.1 keep-alive in all 3 paired runs (1T `1.03x`–`1.66x`, 16T `1.31x`–`1.54x`) with a lower p50 every time. The cross-run spread on this loaded host is wider than the gap, so the size of the win is not settled here; the direction was the same in every run, and the binary edge is also the protocol the roadmap already chose. HTTP/1.1 stays for every other endpoint and for servers without `RVRP`.
2. **Plaintext unary calls use a pool of blocking `SyncClientConn`, not one multiplexed `ClientConn`.** `rvrp-mux` was the slowest arm in every run (1T `0.22x`–`0.71x` of `rvrp`, 16T `0.08x`–`0.51x`): the I/O-thread hop costs more than multiplexing saves for small unary calls, matching the `RVRP-mux1` vs `RVRP-sync` gap in `crates/rvisor-rpc/BENCHMARKS.md`. `ClientConn` is kept only where it is needed: TLS (`SyncClientConn` is plaintext-only), `PING`, and `StreamExec`.
3. **`CreateSandbox` decides nothing about the transport.** Its cost is the durable state-dir log append (p50 `1.5`–`2.7` ms at 1T); the spread is far wider than any transport difference, and run 3 at 16T went the other way.

## Not Measured Here

- `rvrps://` (TLS 1.3) latency through the SDK; TLS correctness is covered by `tests/rpc_client.rs`, not benchmarked.
- `ListSandboxes`, `TerminateSandbox` (needs a placed sandbox; the server here has no scheduler or worker).
- Cross-host network, bare-metal Linux, arm64 hosts.
