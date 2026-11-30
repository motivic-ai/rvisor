# rvisor Python SDK Transport Benchmark (`python/`)

## What Was Measured

Zero-dependency Python 3.12 stdlib HTTP/1.1 transport alternatives for `python/src/rvisor/transport.py`, including direct measurement of the production `rvisor.transport.HttpTransport` class:

1. **Cold import latency** (15 fresh subprocesses per import): `urllib.request`, `http.client` with eager vs lazy `ssl`, and `from rvisor import rvisor`.
2. **1-thread loopback `POST /v1/sandboxes` JSON** (2,000 requests after 50 warmup requests) against an ephemeral non-blocking `selectors` server (`127.0.0.1:0`).
3. **8-thread concurrent loopback `POST /v1/sandboxes` JSON** (8 threads × 500 requests = 4,000 requests).

## How to Reproduce

```bash
for i in 1 2 3; do
  echo "=== RUN $i ==="
  PYTHONPATH=python/src python3 python/benchmarks/transport_bench.py \
    --include-sdk --count 2000 --threads 8 --per-thread 500 --import-runs 15
done
```

## Environment

- **Benchmark source:** `python/benchmarks/transport_bench.py`
- **Commit measured:** `52e4ecd` (`devex-python-e2e`, based on `origin/main` `1fa5151`)
- **Runtime:** Python 3.12.3 (CPython, stdlib only, zero external packages)
- **Kernel & OS:** Linux `6.18.58.1-microsoft-standard-WSL2` x86_64 (Ubuntu 24.04, glibc 2.39, WSL 3.0.5)
- **Hardware:** 32 logical x86_64 CPUs, 80 GiB RAM (shared machine with concurrent builds/tests)

## Summary (3 Repeated Runs, Min–Max Spread)

### Cold Import Latency (15 runs each, median per run)

| Import | Median Range (ms) | Best Min (ms) |
|---|---:|---:|
| `urllib.request` | 16.82 – 18.07 | 16.51 |
| `http.client + eager ssl` | 12.92 – 13.68 | 12.82 |
| `http.client + lazy ssl` | 13.11 – 13.66 | 12.75 |
| `from rvisor import rvisor` | 25.08 – 26.13 | 24.55 |

### 1-Thread Loopback `POST /v1/sandboxes` (2,000 reqs)

| Transport | Throughput Spread (req/s) | p50 Spread (ms) | p99 Spread (ms) | Per-Run Speedup vs `urllib.request` |
|---|---:|---:|---:|---:|
| `urllib.request` (new conn) | 2,407 – 2,549 | 0.380 – 0.396 | 0.589 – 0.677 | 1.00× |
| `http.client` (fresh conn) | 2,431 – 2,672 | 0.362 – 0.397 | 0.601 – 0.677 | 1.01× – 1.07× |
| `http.client` pool (`LifoQueue` + `TCP_NODELAY`) | 4,518 – 4,804 | 0.208 – 0.216 | 0.359 – 0.388 | 1.81× – 1.98× |
| `http.client` `list+Lock` (`TCP_NODELAY + select`) | 4,252 – 4,791 | 0.203 – 0.230 | 0.367 – 0.389 | 1.77× – 1.97× |
| `http.client` `list+Lock` (`TCP_NODELAY`, no pre-probe) | 4,359 – 4,830 | 0.206 – 0.222 | 0.358 – 0.419 | 1.81× – 1.99× |
| **`rvisor.transport.HttpTransport` (production pooled)** | **3,925 – 4,366** | **0.225 – 0.246** | **0.391 – 0.423** | **1.54× – 1.80×** |

### 8-Thread Concurrent Loopback `POST /v1/sandboxes` (4,000 reqs)

| Transport | Throughput Spread (req/s) | p50 Spread (ms) | p99 Spread (ms) | Per-Run Speedup vs fresh TCP |
|---|---:|---:|---:|---:|
| `http.client` (fresh conn) | 1,734 – 1,955 | 4.044 – 4.520 | 5.711 – 6.750 | 1.00× |
| `http.client` pool (`LifoQueue` + `select`) | 3,125 – 3,216 | 2.144 – 2.211 | 4.793 – 5.057 | 1.61× – 1.85× |
| `http.client` `list+Lock` (`select`) | 3,163 – 3,270 | 2.138 – 2.191 | 4.781 – 4.841 | 1.62× – 1.82× |
| `http.client` `list+Lock` (`TCP_NODELAY`, no pre-probe) | 2,985 – 4,297 | 1.680 – 2.365 | 3.667 – 5.802 | 1.53× – 2.36× |
| **`rvisor.transport.HttpTransport` (production pooled)** | **2,665 – 3,171** | **2.193 – 2.672** | **4.869 – 6.412** | **1.36× – 1.77×** |
| `http.client` `thread-local` (`TCP_NODELAY`) | 3,751 – 4,251 | 1.683 – 1.815 | 3.661 – 4.490 | 1.92× – 2.45× |

## Raw Output (Commit `52e4ecd`)

```text
=== RUN 1 ===
Environment: Python 3.12.3 | Linux-6.18.58.1-microsoft-standard-WSL2-x86_64-with-glibc2.39 | x86_64 (32 CPUs)

=== Cold Import Latency ===
Import                               Median (ms)   p95 (ms)   Min (ms)
urllib.request                             16.82      17.23      16.51
http.client + eager ssl                    12.92      13.41      12.82
http.client + lazy ssl                     13.11      14.07      12.75
from rvisor import rvisor                  25.08      25.77      24.55

=== Loopback POST JSON (1 thread, 2000 reqs) ===
Transport                                         req/s   p50 (ms)   p95 (ms)   p99 (ms)
urllib.request (new conn)                        2549.2      0.380      0.507      0.589
http.client (fresh conn)                         2671.7      0.362      0.494      0.601
http.client pool (default TCP)                   4723.7      0.208      0.300      0.369
http.client pool (TCP_NODELAY)                   4611.2      0.213      0.304      0.386
http.client pool (TCP_NODELAY + select)          4705.7      0.211      0.292      0.352
http.client list+Lock (TCP_NODELAY + select)     4609.3      0.211      0.302      0.382
http.client list+Lock (TCP_NODELAY, lazy retry)     4647.9      0.212      0.292      0.382
rvisor.transport.HttpTransport (pooled)          3924.5      0.246      0.358      0.423

=== Loopback POST JSON (8 threads x 500 reqs) ===
Transport                                                 req/s   p50 (ms)   p95 (ms)   p99 (ms)
http.client (fresh conn)                                 1734.4      4.520      5.987      6.750
http.client pool (LifoQueue + TCP_NODELAY + select)      3215.8      2.144      4.290      4.793
http.client list+Lock (TCP_NODELAY + select)             3162.7      2.191      4.336      4.817
http.client list+Lock (TCP_NODELAY, lazy retry)          4098.8      1.750      3.377      3.797
rvisor.transport.HttpTransport (pooled)                  3062.8      2.275      4.506      5.066
http.client thread-local (TCP_NODELAY)                   4251.2      1.683      3.227      3.661

=== RUN 2 ===
Environment: Python 3.12.3 | Linux-6.18.58.1-microsoft-standard-WSL2-x86_64-with-glibc2.39 | x86_64 (32 CPUs)

=== Cold Import Latency ===
Import                               Median (ms)   p95 (ms)   Min (ms)
urllib.request                             18.07      19.54      17.15
http.client + eager ssl                    13.34      14.76      13.02
http.client + lazy ssl                     13.21      13.89      12.90
from rvisor import rvisor                  25.10      26.08      24.87

=== Loopback POST JSON (1 thread, 2000 reqs) ===
Transport                                         req/s   p50 (ms)   p95 (ms)   p99 (ms)
urllib.request (new conn)                        2407.1      0.396      0.559      0.677
http.client (fresh conn)                         2430.7      0.397      0.555      0.677
http.client pool (default TCP)                   4549.7      0.217      0.292      0.391
http.client pool (TCP_NODELAY)                   4518.0      0.216      0.318      0.388
http.client pool (TCP_NODELAY + select)          4444.3      0.220      0.324      0.416
http.client list+Lock (TCP_NODELAY + select)     4252.0      0.230      0.328      0.389
http.client list+Lock (TCP_NODELAY, lazy retry)     4358.8      0.222      0.321      0.419
rvisor.transport.HttpTransport (pooled)          4134.6      0.235      0.336      0.417

=== Loopback POST JSON (8 threads x 500 reqs) ===
Transport                                                 req/s   p50 (ms)   p95 (ms)   p99 (ms)
http.client (fresh conn)                                 1927.4      4.086      5.289      5.855
http.client pool (LifoQueue + TCP_NODELAY + select)      3124.9      2.211      4.420      4.914
http.client list+Lock (TCP_NODELAY + select)             3270.3      2.138      4.205      4.781
http.client list+Lock (TCP_NODELAY, lazy retry)          4296.7      1.680      3.206      3.667
rvisor.transport.HttpTransport (pooled)                  3171.1      2.193      4.380      4.869
http.client thread-local (TCP_NODELAY)                   4185.1      1.709      3.333      3.774

=== RUN 3 ===
Environment: Python 3.12.3 | Linux-6.18.58.1-microsoft-standard-WSL2-x86_64-with-glibc2.39 | x86_64 (32 CPUs)

=== Cold Import Latency ===
Import                               Median (ms)   p95 (ms)   Min (ms)
urllib.request                             17.68      18.02      17.18
http.client + eager ssl                    13.68      14.84      13.37
http.client + lazy ssl                     13.66      15.25      13.32
from rvisor import rvisor                  26.13      28.24      25.14

=== Loopback POST JSON (1 thread, 2000 reqs) ===
Transport                                         req/s   p50 (ms)   p95 (ms)   p99 (ms)
urllib.request (new conn)                        2426.3      0.396      0.539      0.668
http.client (fresh conn)                         2592.4      0.371      0.514      0.613
http.client pool (default TCP)                   4664.0      0.212      0.285      0.340
http.client pool (TCP_NODELAY)                   4804.4      0.208      0.280      0.359
http.client pool (TCP_NODELAY + select)          4706.6      0.211      0.289      0.387
http.client list+Lock (TCP_NODELAY + select)     4791.4      0.203      0.287      0.367
http.client list+Lock (TCP_NODELAY, lazy retry)     4830.4      0.206      0.269      0.358
rvisor.transport.HttpTransport (pooled)          4365.5      0.225      0.316      0.391

=== Loopback POST JSON (8 threads x 500 reqs) ===
Transport                                                 req/s   p50 (ms)   p95 (ms)   p99 (ms)
http.client (fresh conn)                                 1955.1      4.044      5.144      5.711
http.client pool (LifoQueue + TCP_NODELAY + select)      3146.0      2.195      4.336      5.057
http.client list+Lock (TCP_NODELAY + select)             3167.8      2.186      4.380      4.841
http.client list+Lock (TCP_NODELAY, lazy retry)          2985.2      2.365      4.740      5.802
rvisor.transport.HttpTransport (pooled)                  2665.1      2.672      5.338      6.412
http.client thread-local (TCP_NODELAY)                   3751.0      1.815      3.449      4.490
```

## Decision

Use **bounded LIFO `list + threading.Lock` pooling over stdlib `http.client.HTTPConnection` with `TCP_NODELAY`, lazy `ssl` import, lazy fresh-socket retry on idempotent requests, and `select()` stale-socket pre-check on non-idempotent POSTs** (`python/src/rvisor/transport.py`):

1. **Decided by non-overlapping spreads (keep-alive pooling vs fresh TCP / `urllib.request`):** Production `rvisor.transport.HttpTransport` beats `urllib.request` by **1.54×–1.80×** on 1 thread (`3,925–4,366` vs `2,407–2,549` req/s; p50 `0.225–0.246 ms` vs `0.380–0.396 ms`) and beats fresh TCP by **1.36×–1.77×** on 8 threads (`2,665–3,171` vs `1,734–1,955` req/s; p50 `2.193–2.672 ms` vs `4.044–4.520 ms`), with zero `TIME_WAIT` churn. (The ~10% delta between raw `list+Lock` and production `HttpTransport` is per-call header/method/path validation, response header normalization, and safe retry scaffolding.)
2. **Chosen for simplicity & safety (spreads overlap on shared host — no throughput win claimed):**
   - `list+Lock` vs `LifoQueue` and lazy retry vs `select()` pre-probe fall within overlapping shared-host spreads (`2,985–4,297` vs `3,163–3,270` req/s on 8T), and `lazy ssl` vs `eager ssl` import times overlap (`13.11–13.66 ms` vs `12.92–13.68 ms`). We keep `list+Lock` + lazy `ssl` + zero-syscall lazy fresh-socket retry on idempotent endpoints (and `select()` pre-check without retry on non-idempotent POSTs such as `exec`/`snapshot`) because it is simpler, avoids `threading.local` socket leaks across short-lived worker threads, and avoids an `ssl` dependency when targeting local HTTP endpoints.
   - **CPython `MSG_PEEK` footgun documented:** Calling `sock.recv(1, MSG_PEEK | MSG_DONTWAIT)` on an `http.client` socket with a timeout blocks inside CPython's `internal_select` for the full socket timeout; stale-socket probing must use `select.select(..., 0)`.
3. **Zero external dependencies:** `from rvisor import rvisor` imports in `25.1–26.1 ms` median with pure Python 3.10+ stdlib.

## Not Measured Here

- Bare-metal Linux (measured on WSL2 Linux 6.18.58 x86_64)
- arm64 Linux / macOS hosts
- Remote HTTPS / TLS handshake reuse (where connection pooling wins by a wider margin)


---

# HTTP/1.1 vs `RVRP` v2 for the sandbox lifecycle calls (Step 4)

## What Was Measured

`rvisor.Client` sandbox calls against one real `rvisor-infra-api --rpc-listen` (release build) in the same process and run:

- `http`: `Client(http_url)` — pooled `http.client` keep-alive (`pool_size=16`).
- `rvrp`: `Client(rvrp_url)` — the vendored stdlib `RvrpClientConn` (`rvrpc_runtime.py`): one multiplexed connection with a reader thread, shared by every caller thread.

`4,000` `GetSandbox` and `400` `CreateSandbox` (`wait_ready=False`) calls per arm at 1 and 16 threads, after a 20-call warm-up per thread.

## How to Reproduce

```sh
cargo build --release --bin rvisor-infra-api && \
  for i in 1 2 3; do PYTHONDONTWRITEBYTECODE=1 PYTHONPATH=python/src python3 python/benchmarks/rpc_bench.py; done
```

## Environment

- **Machine:** x86-64 Linux `6.18.58.1-microsoft-standard-WSL2` (WSL2 VM), AMD Ryzen 9 9950X3D (16 cores / 32 threads), ~78 GiB RAM. **Heavily shared host:** other agents' builds and tests ran throughout. The 1-minute load average was `79`–`138` on 32 threads (printed in each run header).
- **Toolchain:** CPython `3.12.3`; `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` for the server.
- **Commit:** `28885fa` on branch `devex-sdk-rvrp` (PR #287, squashed when merged): `origin/main` `d4f58dd` plus that pull request. Server and vendored Python runtime are the `rvisor-rpc` ones after PR #231. A set of numbers taken before #231 stood here earlier and has been replaced.
- **Server:** one `target/release/rvisor-infra-api --listen 127.0.0.1:0 --rpc-listen 127.0.0.1:0 --state-dir <fresh temp dir> --api-key <key>` per run, shared by both arms. No scheduler or worker: `GetSandbox` is a log lookup, `CreateSandbox` (`wait_ready=false`) is a durable append to the state-dir log.

## Summary (3 runs back to back, min–max, req/s; ratio is per run)

| Workload | `http` | `rvrp` | `rvrp` / `http` per run | p50 `http` / `rvrp` (us) | p99 `http` / `rvrp` (ms) |
|---|---:|---:|---|---|---|
| 1T `GetSandbox` | 3,449 – 4,970 | 1,890 – 8,653 | 0.86x, 0.38x, 2.51x | 176.8–195.9 / 98.8–99.7 | 0.43–4.12 / 0.27–11.23 |
| 16T `GetSandbox` | 3,081 – 4,042 | 6,805 – 9,842 | 2.97x, 2.21x, 1.76x | 3225–3668 / 1190–1976 | 15.3–23.5 / 8.2–10.2 |
| 1T `CreateSandbox` | 61 – 137 | 73 – 140 | 1.20x, 1.35x, 1.02x | 7435–8264 / 7279–7959 | 27.9–221.7 / 20.0–100.4 |
| 16T `CreateSandbox` | 54 – 150 | 86 – 134 | 1.59x, 0.89x, 1.40x | 80053–187729 / 109160–149086 | 307–1451 / 212–905 |

## Raw Output

```text
=== RUN 1 (load average: 79.29, 60.33, 34.06) ===
python=3.12.3 iters=4000 create_iters=400 threads=16 server=rvisor-infra-api (release, state-dir backend, api key)
1T GetSandbox        | http |     4889 req/s | mean    203.7 us | p50    184.5 us | p95    295.7 us | p99    496.1 us
1T GetSandbox        | rvrp |     4222 req/s | mean    235.9 us | p50     99.7 us | p95    339.2 us | p99   4271.1 us
16T GetSandbox       | http |     3318 req/s | mean   4672.1 us | p50   3428.8 us | p95  12633.4 us | p99  19841.0 us
16T GetSandbox       | rvrp |     9842 req/s | mean   1576.8 us | p50   1189.9 us | p95   4057.1 us | p99   8408.5 us
1T CreateSandbox     | http |       61 req/s | mean  16433.6 us | p50   7969.7 us | p95  64009.5 us | p99 221712.4 us
1T CreateSandbox     | rvrp |       73 req/s | mean  13731.0 us | p50   7930.9 us | p95  49305.1 us | p99 100421.9 us
16T CreateSandbox    | http |       54 req/s | mean 270017.9 us | p50 187729.4 us | p95 700833.9 us | p99 1110748.2 us
16T CreateSandbox    | rvrp |       86 req/s | mean 185067.6 us | p50 149086.1 us | p95 329328.9 us | p99 905226.4 us
=== RUN 2 (load average: 137.91, 77.34, 40.99) ===
python=3.12.3 iters=4000 create_iters=400 threads=16 server=rvisor-infra-api (release, state-dir backend, api key)
1T GetSandbox        | http |     4970 req/s | mean    200.4 us | p50    176.8 us | p95    270.8 us | p99    427.8 us
1T GetSandbox        | rvrp |     1890 req/s | mean    527.5 us | p50     99.7 us | p95   3003.1 us | p99  11231.7 us
16T GetSandbox       | http |     3081 req/s | mean   5062.9 us | p50   3668.0 us | p95  13930.0 us | p99  23548.6 us
16T GetSandbox       | rvrp |     6805 req/s | mean   2264.5 us | p50   1656.6 us | p95   6028.0 us | p99  10176.9 us
1T CreateSandbox     | http |       83 req/s | mean  12024.1 us | p50   8264.4 us | p95  33880.7 us | p99  81955.2 us
1T CreateSandbox     | rvrp |      112 req/s | mean   8950.9 us | p50   7958.7 us | p95  20131.7 us | p99  44069.6 us
16T CreateSandbox    | http |      150 req/s | mean  98650.6 us | p50  80052.5 us | p95 217065.0 us | p99 307492.9 us
16T CreateSandbox    | rvrp |      134 req/s | mean 118990.8 us | p50 118479.7 us | p95 200857.4 us | p99 212274.3 us
=== RUN 3 (load average: 135.53, 82.88, 44.01) ===
python=3.12.3 iters=4000 create_iters=400 threads=16 server=rvisor-infra-api (release, state-dir backend, api key)
1T GetSandbox        | http |     3449 req/s | mean    289.0 us | p50    195.9 us | p95    340.7 us | p99   4121.8 us
1T GetSandbox        | rvrp |     8653 req/s | mean    114.8 us | p50     98.8 us | p95    181.6 us | p99    270.5 us
16T GetSandbox       | http |     4042 req/s | mean   3898.7 us | p50   3225.2 us | p95   9397.1 us | p99  15297.0 us
16T GetSandbox       | rvrp |     7120 req/s | mean   2207.7 us | p50   1976.4 us | p95   4707.9 us | p99   8151.1 us
1T CreateSandbox     | http |      137 req/s | mean   7285.8 us | p50   7435.0 us | p95  12556.4 us | p99  27944.3 us
1T CreateSandbox     | rvrp |      140 req/s | mean   7156.4 us | p50   7279.0 us | p95  12565.5 us | p99  19952.0 us
16T CreateSandbox    | http |       96 req/s | mean 161113.2 us | p50  95847.5 us | p95 347744.6 us | p99 1451375.5 us
16T CreateSandbox    | rvrp |      134 req/s | mean 118741.8 us | p50 109160.0 us | p95 201259.0 us | p99 281007.3 us
```

## Decision

- **At 16 threads `GetSandbox` is faster over `RVRP` on this host.** It won all three paired runs (`2.97x`, `2.21x`, `1.76x`) and the ranges do not overlap (`6,805`–`9,842` req/s against `3,081`–`4,042`), with a lower p99 every time. How large the gap is on a quiet machine is not known from this.
- **At 1 thread nothing is decided.** The per-run ratio was `0.86x`, `0.38x`, `2.51x`. The `RVRP` median was lower in every run (`98.8`–`99.7` us against `176.8`–`195.9` us), but in runs 1 and 2 its tail (p99 `4.3` ms and `11.2` ms) pulled its throughput below HTTP's. Each `RVRP` call wakes the reader thread and then the caller; whether that makes it more exposed to a loaded host than the single-threaded HTTP path was not separated here.
- **`RVRP` is the default for the lifecycle calls when `RVISOR_RPC_URL` (or an `rvrp://` URL) is set.** It rests on the 16-thread result, on keeping one edge protocol across Rust and Python, and on zero new dependencies (the runtime is pure stdlib). The 1-thread case stays open until it is rerun on a quiet machine.
- **Python stays on the multiplexed `RvrpClientConn`.** A pooled blocking client (the Rust choice) was not measured; settling that needs a same-run pooled-vs-mux comparison, still open in `docs/roadmap/devex.md`.
- **`CreateSandbox` decides nothing:** it is bound by the durable log append, and at 16 threads the ratio changed sides between runs.

## Not Measured Here

- `rvrps://` (TLS 1.3) through the Python SDK (no stdlib way to mint a test certificate; plumbing only).
- A pooled blocking Python `RVRP` client, `asyncio`, free-threaded CPython.
- A quiet machine, cross-host network, bare-metal Linux, arm64 hosts.


---

# Python `RVRP` v2: Pooled Blocking vs Multiplexed Reader Thread vs HTTP/1.1

## What Was Measured

Same-run comparison of three Python 3.12 stdlib transports against one shared `rvisor-infra-api --rpc-listen` (release build, state-dir backend, API key) to settle the open decision from Step 4:

- `http`: `rvisor.Client(http_url)` — pooled `http.client` keep-alive (`pool_size=16`).
- `rvrp-mux`: `rvisor.Client(rpc_url)` — production `RvrpClientConn` (`rvrpc_runtime.py`): one multiplexed TCP connection with a dedicated reader thread shared across all caller threads.
- `rvrp-pool`: `_SyncRvrpPool` (`python/benchmarks/rpc_bench.py`) — bounded LIFO pool (`list + threading.Lock`, `pool_size=16`, `TCP_NODELAY`) of blocking `RVRP` v2 connections with no reader thread, reusing `rvisor.rvisor_edge_rvrpc` request/response codecs and `SandboxInfo` mapping so Python serialization work is identical to `rvrp-mux`.

Before timing each run, `verify_arms` asserts that `http`, `rvrp-mux`, and `rvrp-pool` return identical `job_id` and `state` on `CreateSandbox` (including idempotent `request_id` replay) and `GetSandbox`, and that `NotFoundError` leaves the pooled connection healthy.

Workloads: `4,000` `GetSandbox` and `400` `CreateSandbox` (`wait_ready=False`) calls per arm at `1` and `16` threads, after a 20-call warm-up per thread.

## How to Reproduce

```sh
cargo build --release --bin rvisor-infra-api && \
  for i in 1 2 3; do
    echo "=== RUN $i ==="
    PYTHONDONTWRITEBYTECODE=1 PYTHONPATH=python/src python3 python/benchmarks/rpc_bench.py
  done
```

## Environment

- **Benchmark source:** `python/benchmarks/rpc_bench.py`
- **Commit measured:** `devex-py-rpc-bench` based on `origin/main` `6ff75263` (squashed when merged; exact code in this PR).
- **Toolchain:** CPython `3.12.3` (stdlib only, zero external packages); `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` profile for `rvisor-infra-api`.
- **Machine & OS:** x86-64 Linux `6.18.58.1-microsoft-standard-WSL2` (WSL2 VM), AMD Ryzen 9 9950X3D (16 cores / 32 logical threads), 78 GiB RAM. Shared host; 1-minute / 5-minute / 15-minute load averages were `(3.86, 4.43, 6.50)`, `(4.82, 4.62, 6.53)`, and `(5.68, 4.81, 6.58)` across the 3 runs.
- **Server:** one `target/release/rvisor-infra-api --listen 127.0.0.1:0 --rpc-listen 127.0.0.1:0 --state-dir <fresh temp dir> --api-key <key>` per run, shared by all three arms.

## Summary (3 Back-to-Back Runs, Min–Max Spread, req/s)

| Workload | `http` | `rvrp-mux` | `rvrp-pool` | `rvrp-pool / http` (per run) | `rvrp-pool / rvrp-mux` (per run) | `rvrp-mux / http` (per run) |
|---|---:|---:|---:|---|---|---|
| 1T `GetSandbox` | 4,138 – 4,300 | 4,675 – 7,859 | 6,303 – 10,799 | 1.49x, 2.40x, 2.51x | 1.35x, 1.26x, 2.12x | 1.11x, 1.90x, 1.19x |
| 16T `GetSandbox` | 2,541 – 3,585 | 3,622 – 3,946 | 3,390 – 3,449 | 0.95x, 1.16x, 1.36x | 0.86x, 0.92x, 0.95x | 1.10x, 1.26x, 1.43x |
| 1T `CreateSandbox` | 276 – 500 | 378 – 455 | 272 – 505 | 1.83x, 0.91x, 0.73x | 1.11x, 1.18x, 0.72x | 1.65x, 0.77x, 1.02x |
| 16T `CreateSandbox` | 374 – 517 | 410 – 483 | 404 – 615 | 1.13x, 1.19x, 1.08x | 1.42x, 1.34x, 0.84x | 0.79x, 0.89x, 1.29x |

Latency spreads (p50 / p99):

| Workload | `http` p50 / p99 | `rvrp-mux` p50 / p99 | `rvrp-pool` p50 / p99 |
|---|---|---|---|
| 1T `GetSandbox` | 221.7–227.6 us / 351.9–513.6 us | 99.4–208.3 us / 304.5–460.9 us | 67.1–152.5 us / 236.0–325.2 us |
| 16T `GetSandbox` | 3.76–5.01 ms / 12.3–21.4 ms | 3.80–4.57 ms / 10.3–13.1 ms | 3.78–4.30 ms / 10.4–16.0 ms |
| 1T `CreateSandbox` | 1.94–2.77 ms / 3.1–12.2 ms | 2.06–2.11 ms / 5.8–8.6 ms | 1.92–2.68 ms / 3.2–12.0 ms |
| 16T `CreateSandbox` | 16.4–22.1 ms / 163.2–439.7 ms | 29.7–35.6 ms / 42.5–73.9 ms | 12.1–20.5 ms / 135.9–304.5 ms |

## Raw Output

```text
=== RUN 1 ===
python=3.12.3 iters=4000 create_iters=400 threads=16 pool_size=16 loadavg=(3.86, 4.43, 6.50) server=rvisor-infra-api (release, state-dir backend, api key)
1T GetSandbox        | http      |     4230 req/s | mean    235.4 us | p50    227.6 us | p95    293.6 us | p99    351.9 us
1T GetSandbox        | rvrp-mux  |     4675 req/s | mean    212.9 us | p50    205.6 us | p95    258.8 us | p99    304.5 us
1T GetSandbox        | rvrp-pool |     6303 req/s | mean    157.7 us | p50    152.5 us | p95    194.1 us | p99    236.0 us
16T GetSandbox       | http      |     3585 req/s | mean   4325.8 us | p50   3760.3 us | p95   8821.6 us | p99  12281.0 us
16T GetSandbox       | rvrp-mux  |     3946 req/s | mean   3995.1 us | p50   3803.2 us | p95   7090.4 us | p99  10321.7 us
16T GetSandbox       | rvrp-pool |     3390 req/s | mean   4574.6 us | p50   4111.6 us | p95  10176.9 us | p99  13990.2 us
1T CreateSandbox     | http      |      276 req/s | mean   3621.7 us | p50   2766.9 us | p95   7568.9 us | p99  12168.8 us
1T CreateSandbox     | rvrp-mux  |      455 req/s | mean   2193.8 us | p50   2063.4 us | p95   2641.5 us | p99   5812.9 us
1T CreateSandbox     | rvrp-pool |      505 req/s | mean   1979.1 us | p50   1916.9 us | p95   2201.0 us | p99   3232.9 us
16T CreateSandbox    | http      |      516 req/s | mean  24992.3 us | p50  17378.0 us | p95  42581.3 us | p99 255634.7 us
16T CreateSandbox    | rvrp-mux  |      410 req/s | mean  38616.6 us | p50  35640.6 us | p95  60295.9 us | p99  72136.7 us
16T CreateSandbox    | rvrp-pool |      581 req/s | mean  20871.3 us | p50  15456.2 us | p95  27808.5 us | p99 304537.3 us
=== RUN 2 ===
python=3.12.3 iters=4000 create_iters=400 threads=16 pool_size=16 loadavg=(4.82, 4.62, 6.53) server=rvisor-infra-api (release, state-dir backend, api key)
1T GetSandbox        | http      |     4138 req/s | mean    240.7 us | p50    224.3 us | p95    340.5 us | p99    407.8 us
1T GetSandbox        | rvrp-mux  |     7859 req/s | mean    126.5 us | p50     99.4 us | p95    256.4 us | p99    460.9 us
1T GetSandbox        | rvrp-pool |     9925 req/s | mean    100.0 us | p50     68.7 us | p95    237.3 us | p99    325.2 us
16T GetSandbox       | http      |     2962 req/s | mean   5233.8 us | p50   4211.4 us | p95  12520.9 us | p99  18201.2 us
16T GetSandbox       | rvrp-mux  |     3724 req/s | mean   4146.3 us | p50   4570.1 us | p95   6660.7 us | p99  10655.9 us
16T GetSandbox       | rvrp-pool |     3441 req/s | mean   4574.1 us | p50   4302.3 us | p95   8211.5 us | p99  10364.7 us
1T CreateSandbox     | http      |      500 req/s | mean   1996.7 us | p50   1939.3 us | p95   2335.0 us | p99   3059.5 us
1T CreateSandbox     | rvrp-mux  |      383 req/s | mean   2608.6 us | p50   2109.2 us | p95   6229.8 us | p99   8438.8 us
1T CreateSandbox     | rvrp-pool |      453 req/s | mean   2204.1 us | p50   2109.8 us | p95   2748.7 us | p99   3813.7 us
16T CreateSandbox    | http      |      517 req/s | mean  23217.1 us | p50  16360.7 us | p95  19838.4 us | p99 439731.9 us
16T CreateSandbox    | rvrp-mux  |      460 req/s | mean  34310.6 us | p50  35080.7 us | p95  38145.1 us | p99  42458.4 us
16T CreateSandbox    | rvrp-pool |      615 req/s | mean  21210.5 us | p50  12060.9 us | p95  48287.8 us | p99 220180.5 us
=== RUN 3 ===
python=3.12.3 iters=4000 create_iters=400 threads=16 pool_size=16 loadavg=(5.68, 4.81, 6.58) server=rvisor-infra-api (release, state-dir backend, api key)
1T GetSandbox        | http      |     4300 req/s | mean    231.6 us | p50    221.7 us | p95    402.1 us | p99    513.6 us
1T GetSandbox        | rvrp-mux  |     5099 req/s | mean    193.8 us | p50    208.3 us | p95    337.7 us | p99    443.2 us
1T GetSandbox        | rvrp-pool |    10799 req/s | mean     89.7 us | p50     67.1 us | p95    205.0 us | p99    284.0 us
16T GetSandbox       | http      |     2541 req/s | mean   6108.2 us | p50   5013.0 us | p95  14259.7 us | p99  21398.6 us
16T GetSandbox       | rvrp-mux  |     3622 req/s | mean   4345.0 us | p50   4380.7 us | p95   8245.2 us | p99  13080.3 us
16T GetSandbox       | rvrp-pool |     3449 req/s | mean   4534.5 us | p50   3777.8 us | p95  10635.7 us | p99  16011.4 us
1T CreateSandbox     | http      |      371 req/s | mean   2693.8 us | p50   2209.6 us | p95   5604.0 us | p99   8260.7 us
1T CreateSandbox     | rvrp-mux  |      378 req/s | mean   2639.3 us | p50   2094.6 us | p95   6830.8 us | p99   8600.6 us
1T CreateSandbox     | rvrp-pool |      272 req/s | mean   3671.1 us | p50   2677.2 us | p95   8766.1 us | p99  11973.8 us
16T CreateSandbox    | http      |      374 req/s | mean  37929.9 us | p50  22139.9 us | p95 117034.2 us | p99 163206.5 us
16T CreateSandbox    | rvrp-mux  |      483 req/s | mean  32591.8 us | p50  29674.7 us | p95  63197.0 us | p99  73903.3 us
16T CreateSandbox    | rvrp-pool |      404 req/s | mean  34482.7 us | p50  20462.7 us | p95  97218.1 us | p99 135931.5 us
```

## Decision

- **Keep the multiplexed `RvrpClientConn` (`rvrp-mux`) as the production Python `RVRP` v2 transport (`python/src/rvisor/rpc.py`).**
  - **Decided at 16T `GetSandbox` (non-overlapping ranges):** `rvrp-mux` (`3,622–3,946` req/s) beat both `http` (`2,541–3,585` req/s; `1.10x`, `1.26x`, `1.43x`) and `rvrp-pool` (`3,390–3,449` req/s; `rvrp-pool / rvrp-mux` = `0.86x`, `0.92x`, `0.95x`) in all 3 runs. Unlike Rust (where blocking threads run in parallel across cores without a GIL), under CPython 3.12's GIL 16 threads contending across 16 pooled sockets and a pool lock did not beat one multiplexed connection with a single reader thread.
  - **Decided at 1T `GetSandbox` (`RVRP` v2 vs `HTTP/1.1`, non-overlapping ranges):** both `rvrp-pool` (`6,303–10,799` req/s; `1.49x–2.51x`) and `rvrp-mux` (`4,675–7,859` req/s; `1.11x–1.90x`) beat `http` (`4,138–4,300` req/s) in all 3 runs, closing the 1T `RVRP` vs `HTTP/1.1` question left open under heavy load in Step 4.
  - **Not decided by non-overlapping spread at 1T (`rvrp-pool` vs `rvrp-mux`):** `rvrp-pool` won all 3 paired 1T `GetSandbox` runs (`1.35x`, `1.26x`, `2.12x`) with lower p50 (`67.1–152.5` us vs `99.4–208.3` us) and lower p99 (`236.0–325.2` us vs `304.5–460.9` us) in every run by avoiding the reader-thread wakeup and `queue.Queue` handoff, but the 3-run min–max throughput ranges overlap (`6,303–10,799` vs `4,675–7,859` req/s).
  - **Simplicity:** keeping `RvrpClientConn` avoids maintaining a second `RVRP` wire client in Python alongside the vendored `rvrpc_runtime.py` (which is still required for `StreamExec` bidirectional streaming and `PING`).
  - **Not decided on `CreateSandbox`:** at both 1T (`272–505` req/s across all arms) and 16T (`374–615` req/s across all arms), throughput ranges overlap because the workload is bound by the server's durable log append.
  - **TLS caveat:** `RvrpClientConn` shares one `ssl.SSLSocket` between its reader thread and caller threads, which is not guaranteed thread-safe by OpenSSL/CPython. `rvrps://` was not measured here; if `rvrps://` exhibits concurrent-read/write failures under TLS 1.3, moving unary calls to a pooled blocking client (one socket per in-flight call) remains the clean fallback.

## Not Measured Here

- `rvrps://` (TLS 1.3) concurrent safety and throughput.
- Free-threaded CPython (3.13t/3.14t without the GIL) or `asyncio`.
- Bare-metal Linux, arm64 Linux / macOS hosts, or cross-host networks.
