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

- **Machine:** x86-64 Linux `6.18.58.1-microsoft-standard-WSL2` (WSL2 VM), AMD Ryzen 9 9950X3D (16 cores / 32 threads), ~78 GiB RAM. **Heavily shared host:** other agents' builds and tests ran throughout. The 1-minute load average was `90`–`111` on 32 threads (printed in each run header), about three runnable tasks per hardware thread.
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` for the server and the client.
- **Commit:** `28885fa` on branch `devex-sdk-rvrp` (PR #287, squashed when merged): `origin/main` `d4f58dd` plus that pull request. The server is the `rvisor-rpc` runtime after PR #231. A set of numbers taken before #231 stood here earlier and has been replaced, since that server is no longer on `main`.
- **Server:** one `target/release/rvisor-infra-api --listen 127.0.0.1:0 --rpc-listen 127.0.0.1:0 --state-dir <fresh temp dir> --api-key <key>` per run, shared by every arm. No scheduler or worker: `GetSandbox` is a log lookup, `CreateSandbox` (`wait_ready=false`) is a durable append to the state-dir log.

## Results (3 runs back to back, min–max, req/s; ratio is per run, same server, same process)

| Workload | `http` | `rvrp` (SDK default) | `rvrp-mux` | `rvrp` / `http` per run | `rvrp-mux` / `rvrp` per run | p50 `http` / `rvrp` (us) |
|---|---:|---:|---:|---|---|---|
| 1T `GetSandbox` | 6,676 – 12,443 | 5,699 – 20,421 | 6,109 – 9,267 | 0.85x, 1.64x, 1.16x | 1.38x, 0.45x, 0.66x | 44.4–126.9 / 29.1–104.5 |
| 16T `GetSandbox` | 17,058 – 107,985 | 42,433 – 117,522 | 8,566 – 20,525 | 2.49x, 2.33x, 1.09x | 0.20x, 0.28x, 0.11x | 143.9–329.7 / 133.3–165.3 |
| 1T `CreateSandbox` | 83 – 323 | 35 – 264 | – | 0.42x, 1.40x, 0.82x | – | 2238–4942 / 3161–7158 |
| 16T `CreateSandbox` | 100 – 363 | 119 – 432 | – | 1.25x, 1.19x, 0.73x | – | 21119–86918 / 17440–82781 |

### Raw output

```text
=== RUN 1 (load average: 90.22, 36.53, 21.96) ===
iters=20000 threads=16 server=rvisor-infra-api (state-dir backend, api key)
1T GetSandbox          | http      |      6676 req/s | mean   149.6 us | p50    44.4 us | p95   109.6 us | p99  4720.4 us
1T GetSandbox          | rvrp      |      5699 req/s | mean   175.2 us | p50    29.1 us | p95    84.4 us | p99  4396.1 us
1T GetSandbox          | rvrp-mux  |      7861 req/s | mean   127.0 us | p50    42.5 us | p95    96.2 us | p99  3321.0 us
16T GetSandbox         | http      |     17058 req/s | mean   768.4 us | p50   279.7 us | p95  3667.1 us | p99 10575.4 us
16T GetSandbox         | rvrp      |     42433 req/s | mean   349.7 us | p50   165.3 us | p95   767.8 us | p99  4940.7 us
16T GetSandbox         | rvrp-mux  |      8566 req/s | mean  1742.4 us | p50   320.8 us | p95  8219.0 us | p99 19988.6 us
1T CreateSandbox       | http      |        83 req/s | mean 11994.6 us | p50  4941.5 us | p95 35050.6 us | p99 152960.4 us
1T CreateSandbox       | rvrp      |        35 req/s | mean 28658.2 us | p50  7157.6 us | p95 121283.5 us | p99 318352.6 us
16T CreateSandbox      | http      |       100 req/s | mean 151463.5 us | p50 65991.2 us | p95 751026.6 us | p99 2010111.1 us
16T CreateSandbox      | rvrp      |       125 req/s | mean 121222.6 us | p50 69269.1 us | p95 510622.2 us | p99 801295.7 us
=== RUN 2 (load average: 111.04, 57.88, 30.85) ===
iters=20000 threads=16 server=rvisor-infra-api (state-dir backend, api key)
1T GetSandbox          | http      |     12443 req/s | mean    80.2 us | p50    46.9 us | p95   126.0 us | p99   359.0 us
1T GetSandbox          | rvrp      |     20421 req/s | mean    48.8 us | p50    30.2 us | p95    54.0 us | p99   102.5 us
1T GetSandbox          | rvrp-mux  |      9267 req/s | mean   107.8 us | p50    47.5 us | p95   107.2 us | p99  1560.1 us
16T GetSandbox         | http      |     31572 req/s | mean   479.8 us | p50   329.7 us | p95   989.4 us | p99  4715.8 us
16T GetSandbox         | rvrp      |     73707 req/s | mean   190.4 us | p50   136.2 us | p95   356.3 us | p99  1362.7 us
16T GetSandbox         | rvrp-mux  |     20525 req/s | mean   766.8 us | p50   368.8 us | p95  3392.0 us | p99  7114.7 us
1T CreateSandbox       | http      |        95 req/s | mean 10533.4 us | p50  3514.7 us | p95 24042.6 us | p99 61650.6 us
1T CreateSandbox       | rvrp      |       133 req/s | mean  7510.0 us | p50  4142.0 us | p95 14690.7 us | p99 83923.5 us
16T CreateSandbox      | http      |       363 req/s | mean 35133.8 us | p50 21118.8 us | p95 69938.8 us | p99 364016.3 us
16T CreateSandbox      | rvrp      |       432 req/s | mean 28036.0 us | p50 17439.7 us | p95 41008.3 us | p99 381273.4 us
=== RUN 3 (load average: 90.69, 58.80, 32.16) ===
iters=20000 threads=16 server=rvisor-infra-api (state-dir backend, api key)
1T GetSandbox          | http      |      7937 req/s | mean   125.8 us | p50   126.9 us | p95   172.4 us | p99   221.6 us
1T GetSandbox          | rvrp      |      9202 req/s | mean   108.6 us | p50   104.5 us | p95   144.3 us | p99   180.0 us
1T GetSandbox          | rvrp-mux  |      6109 req/s | mean   163.6 us | p50   153.8 us | p95   215.6 us | p99   262.1 us
16T GetSandbox         | http      |    107985 req/s | mean   146.9 us | p50   143.9 us | p95   185.7 us | p99   230.4 us
16T GetSandbox         | rvrp      |    117522 req/s | mean   134.6 us | p50   133.3 us | p95   162.4 us | p99   203.8 us
16T GetSandbox         | rvrp-mux  |     13145 req/s | mean  1191.1 us | p50   272.3 us | p95  4827.5 us | p99  8613.5 us
1T CreateSandbox       | http      |       323 req/s | mean  3095.7 us | p50  2237.6 us | p95  7517.5 us | p99  9684.3 us
1T CreateSandbox       | rvrp      |       264 req/s | mean  3783.3 us | p50  3161.1 us | p95  8130.2 us | p99 11442.1 us
16T CreateSandbox      | http      |       163 req/s | mean 92449.8 us | p50 86918.2 us | p95 188021.0 us | p99 246000.0 us
16T CreateSandbox      | rvrp      |       119 req/s | mean 127506.9 us | p50 82781.0 us | p95 398060.3 us | p99 582471.2 us
```

## Decision

1. **HTTP/1.1 vs `RVRP`: nothing is decided about speed.** At 16 threads `RVRP` won all three paired `GetSandbox` runs (`2.49x`, `2.33x`, `1.09x`), but each arm moved more between runs than the arms differ within a run (`http` `17,058`–`107,985`, `rvrp` `42,433`–`117,522`), and the ranges overlap. At 1 thread run 1 went to HTTP (`0.85x`). `RVRP` stays the default for the lifecycle calls whenever an RPC URL is configured, as an interim choice: it rests on the roadmap's choice of one binary edge protocol for Rust and Python, and these numbers do not show it to be slower. HTTP/1.1 stays for every other endpoint and for servers without `RVRP`. A run on a quiet machine settles the speed question.
2. **At 16 threads, plaintext unary calls are faster over the pool of blocking `SyncClientConn` than over one multiplexed `ClientConn`.** `rvrp-mux` reached `0.11x`–`0.28x` of `rvrp` in the three runs and the ranges do not overlap (`8,566`–`20,525` against `42,433`–`117,522`), so the SDK keeps the pool. At 1 thread nothing is decided (`1.38x`, `0.45x`, `0.66x`). `ClientConn` is used where the sync client cannot serve: TLS (`SyncClientConn` is plaintext-only), `PING`, and `StreamExec`.
3. **`CreateSandbox` decides nothing about the transport.** Its cost is the durable state-dir log append (p50 `2.2`–`7.2` ms at 1T under this load), and the ratio changed sides between runs at both thread counts.

## Not Measured Here

- `rvrps://` (TLS 1.3) latency through the SDK; TLS correctness is covered by `tests/rpc_client.rs`, not benchmarked.
- `ListSandboxes`, `TerminateSandbox` (needs a placed sandbox; the server here has no scheduler or worker).
- A quiet machine, cross-host network, bare-metal Linux, arm64 hosts.
