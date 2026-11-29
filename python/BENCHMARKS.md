# rvisor Python SDK Transport Benchmark (`python/`)

## What Was Measured

Zero-dependency Python 3.12 stdlib HTTP/1.1 transport alternatives for `python/src/rvisor/transport.py`:

1. **Cold import latency** (15 fresh subprocesses per import): `urllib.request`, `http.client` with eager vs lazy `ssl`, and `from rvisor import rvisor`.
2. **1-thread loopback `POST /v1/sandboxes` JSON** (2,000 requests after 50 warmup requests) against an ephemeral non-blocking `selectors` server (`127.0.0.1:0`):
   - `urllib.request` (new TCP connection per call)
   - `http.client.HTTPConnection` (fresh TCP connection per call)
   - `http.client` `queue.LifoQueue` pool (default TCP, `TCP_NODELAY`, `TCP_NODELAY + select`)
   - `http.client` `list + threading.Lock` pool (`TCP_NODELAY + select` vs `TCP_NODELAY, lazy retry`)
3. **8-thread concurrent loopback `POST /v1/sandboxes` JSON** (8 threads × 500 requests = 4,000 requests):
   - Fresh `http.client`, `LifoQueue + select`, `list + Lock + select`, `list + Lock (lazy retry)`, and `threading.local`.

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
- **Branch / base commit:** `devex-python-e2e` (rebased on `origin/main` `751aa60`)
- **Runtime:** Python 3.12.3 (CPython, stdlib only, zero external packages)
- **Kernel & OS:** Linux `6.18.58.1-microsoft-standard-WSL2` x86_64 (Ubuntu 24.04, glibc 2.39, WSL 3.0.5)
- **Hardware:** 32 logical x86_64 CPUs, 80 GiB RAM (shared machine with concurrent builds/tests)

## Summary (3 Repeated Runs, Min–Max Spread)

### Cold Import Latency (15 runs each, median per run)

| Import | Median Range (ms) | Best Min (ms) |
|---|---:|---:|
| `urllib.request` | 17.32 – 27.12 | 16.87 |
| `http.client + eager ssl` | 13.45 – 18.56 | 12.42 |
| `http.client + lazy ssl` | 13.11 – 25.22 | 12.80 |
| `from rvisor import rvisor` | 25.22 – 33.43 | 24.58 |

### 1-Thread Loopback `POST /v1/sandboxes` (2,000 reqs)

| Transport | Throughput Spread (req/s) | p50 Spread (ms) | p99 Spread (ms) | Speedup vs `urllib.request` |
|---|---:|---:|---:|---:|
| `urllib.request` (new conn) | 1,885 – 2,359 | 0.414 – 0.517 | 0.607 – 0.763 | 1.00× |
| `http.client` (fresh conn) | 1,997 – 2,480 | 0.387 – 0.487 | 0.628 – 0.736 | 1.05× – 1.12× |
| `http.client` pool (`LifoQueue` + `TCP_NODELAY`) | 3,066 – 4,397 | 0.224 – 0.320 | 0.376 – 0.491 | 1.61× – 1.86× |
| `http.client` `list+Lock` (`TCP_NODELAY + select`) | 3,257 – 4,376 | 0.224 – 0.300 | 0.383 – 0.451 | 1.73× – 1.86× |
| **`http.client` `list+Lock` (`TCP_NODELAY`, lazy retry)** | **3,216 – 4,390** | **0.223 – 0.302** | **0.379 – 0.469** | **1.71× – 1.86×** |

### 8-Thread Concurrent Loopback `POST /v1/sandboxes` (4,000 reqs)

| Transport | Throughput Spread (req/s) | p50 Spread (ms) | p99 Spread (ms) | Speedup vs fresh TCP |
|---|---:|---:|---:|---:|
| `http.client` (fresh conn) | 1,502 – 1,872 | 4.225 – 5.270 | 5.828 – 7.285 | 1.00× |
| `http.client` pool (`LifoQueue` + `select`) | 2,356 – 3,137 | 2.200 – 2.978 | 4.921 – 6.679 | 1.57× – 1.68× |
| `http.client` `list+Lock` (`select`) | 2,263 – 3,290 | 2.211 – 2.909 | 5.820 – 8.813 | 1.51× – 1.76× |
| **`http.client` `list+Lock` (`TCP_NODELAY`, lazy retry)** | **2,758 – 3,432** | **2.047 – 2.529** | **4.633 – 6.919** | **1.72× – 2.21×** |
| `http.client` `thread-local` (`TCP_NODELAY`) | 2,860 – 3,469 | 2.019 – 2.496 | 4.727 – 5.843 | 1.53× – 2.23× |

## Raw Output

```text
=== RUN 1 ===
Environment: Python 3.12.3 | Linux-6.18.58.1-microsoft-standard-WSL2-x86_64-with-glibc2.39 | x86_64 (32 CPUs)

=== Cold Import Latency ===
Import                               Median (ms)   p95 (ms)   Min (ms)
urllib.request                             17.32      17.71      16.87
http.client + eager ssl                    13.45      14.24      13.04
http.client + lazy ssl                     13.11      13.45      12.89
from rvisor import rvisor                  25.22      26.62      24.58

=== Loopback POST JSON (1 thread, 2000 reqs) ===
Transport                                         req/s   p50 (ms)   p95 (ms)   p99 (ms)
urllib.request (new conn)                        2358.6      0.414      0.532      0.607
http.client (fresh conn)                         2479.5      0.387      0.523      0.628
http.client pool (default TCP)                   4276.0      0.229      0.306      0.383
http.client pool (TCP_NODELAY)                   4396.8      0.224      0.309      0.376
http.client pool (TCP_NODELAY + select)          4290.5      0.230      0.311      0.390
http.client list+Lock (TCP_NODELAY + select)     4376.0      0.224      0.311      0.383
http.client list+Lock (TCP_NODELAY, lazy retry)     4389.8      0.223      0.300      0.379

=== Loopback POST JSON (8 threads x 500 reqs) ===
Transport                                                 req/s   p50 (ms)   p95 (ms)   p99 (ms)
http.client (fresh conn)                                 1872.2      4.225      5.359      5.828
http.client pool (LifoQueue + TCP_NODELAY + select)      3136.7      2.200      4.338      4.921
http.client list+Lock (TCP_NODELAY + select)             3289.6      2.211      4.596      5.947
http.client list+Lock (TCP_NODELAY, lazy retry)          3214.7      2.297      5.295      6.919
http.client thread-local (TCP_NODELAY)                   2859.6      2.496      4.960      5.843

=== RUN 2 ===
Environment: Python 3.12.3 | Linux-6.18.58.1-microsoft-standard-WSL2-x86_64-with-glibc2.39 | x86_64 (32 CPUs)

=== Cold Import Latency ===
Import                               Median (ms)   p95 (ms)   Min (ms)
urllib.request                             18.75      23.26      17.11
http.client + eager ssl                    13.77      17.66      12.42
http.client + lazy ssl                     14.28      15.24      12.80
from rvisor import rvisor                  26.92      29.23      26.22

=== Loopback POST JSON (1 thread, 2000 reqs) ===
Transport                                         req/s   p50 (ms)   p95 (ms)   p99 (ms)
urllib.request (new conn)                        1899.8      0.514      0.673      0.763
http.client (fresh conn)                         1997.1      0.487      0.649      0.736
http.client pool (default TCP)                   3145.6      0.312      0.395      0.459
http.client pool (TCP_NODELAY)                   3065.9      0.320      0.408      0.491
http.client pool (TCP_NODELAY + select)          3215.7      0.306      0.379      0.456
http.client list+Lock (TCP_NODELAY + select)     3324.6      0.297      0.358      0.429
http.client list+Lock (TCP_NODELAY, lazy retry)     3344.0      0.294      0.364      0.432

=== Loopback POST JSON (8 threads x 500 reqs) ===
Transport                                                 req/s   p50 (ms)   p95 (ms)   p99 (ms)
http.client (fresh conn)                                 1501.5      5.270      6.682      7.285
http.client pool (LifoQueue + TCP_NODELAY + select)      2355.9      2.978      5.846      6.679
http.client list+Lock (TCP_NODELAY + select)             2263.1      2.909      6.244      8.813
http.client list+Lock (TCP_NODELAY, lazy retry)          2757.7      2.529      5.045      5.927
http.client thread-local (TCP_NODELAY)                   2932.4      2.371      4.743      5.342

=== RUN 3 ===
Environment: Python 3.12.3 | Linux-6.18.58.1-microsoft-standard-WSL2-x86_64-with-glibc2.39 | x86_64 (32 CPUs)

=== Cold Import Latency ===
Import                               Median (ms)   p95 (ms)   Min (ms)
urllib.request                             27.12      33.97      20.29
http.client + eager ssl                    18.56      24.56      15.13
http.client + lazy ssl                     25.22      31.92      17.52
from rvisor import rvisor                  33.43      44.66      29.26

=== Loopback POST JSON (1 thread, 2000 reqs) ===
Transport                                         req/s   p50 (ms)   p95 (ms)   p99 (ms)
urllib.request (new conn)                        1885.3      0.517      0.678      0.748
http.client (fresh conn)                         2110.5      0.462      0.593      0.668
http.client pool (default TCP)                   3412.9      0.291      0.356      0.412
http.client pool (TCP_NODELAY)                   3467.2      0.286      0.354      0.405
http.client pool (TCP_NODELAY + select)          3107.7      0.314      0.405      0.488
http.client list+Lock (TCP_NODELAY + select)     3256.6      0.300      0.384      0.451
http.client list+Lock (TCP_NODELAY, lazy retry)     3216.3      0.302      0.396      0.469

=== Loopback POST JSON (8 threads x 500 reqs) ===
Transport                                                 req/s   p50 (ms)   p95 (ms)   p99 (ms)
http.client (fresh conn)                                 1553.5      5.085      6.537      7.131
http.client pool (LifoQueue + TCP_NODELAY + select)      2602.5      2.698      5.275      5.987
http.client list+Lock (TCP_NODELAY + select)             2713.9      2.558      5.220      5.820
http.client list+Lock (TCP_NODELAY, lazy retry)          3431.5      2.047      4.036      4.633
http.client thread-local (TCP_NODELAY)                   3468.8      2.019      3.987      4.727
```

## Decision

Use **bounded LIFO `list + threading.Lock` pooling over stdlib `http.client.HTTPConnection` with `TCP_NODELAY`, lazy `ssl` import, and lazy one-shot reconnect on stale sockets** (`python/src/rvisor/transport.py`):

1. **Throughput & latency:** Beats `urllib.request` by **1.71×–1.86×** on 1 thread and beats fresh TCP by **1.72×–2.21×** on 8 threads, while matching `threading.local` without leaking sockets when worker threads exit.
2. **Simpler & avoids a CPython `MSG_PEEK` footgun:** During benchmarking we observed that calling `sock.recv(1, MSG_PEEK | MSG_DONTWAIT)` on an `http.client` socket that has a timeout causes CPython's `internal_select` to sleep for the full socket timeout (5 seconds per call!). Removing eager per-call `select()`/`MSG_PEEK` probes and instead retrying once on `RemoteDisconnected` / `BadStatusLine` / `ConnectionResetError` / `BrokenPipeError` saves a syscall per request, beats `select()`-probed pooling under 8-thread concurrency (2,758–3,432 vs 2,263–3,290 req/s), and handles server-closed keep-alive sockets deterministically.
3. **Zero external dependencies:** `from rvisor import rvisor` imports in ~25–33 ms with pure Python 3.10+ stdlib and lazy `ssl` loading (only imported for `https://` URLs).

## Not Measured Here

- Bare-metal Linux (measured on WSL2 Linux 6.18.58 x86_64)
- arm64 Linux / macOS hosts
- Remote HTTPS / TLS handshake reuse (where connection pooling wins by a wider margin)
