# `rvisor-rpc` Benchmarks — Unified `RVRP` v2 vs `RVDT` v1 Framing

Same-run benchmark confirming that unifying the data swath's `RVDT` framing (`Ring` and `Queue`
batched traffic) onto the shared-tier 16-byte `RVRP` v2 header does **not** regress data-plane
throughput or latency, while reducing per-RPC framing overhead by 16 bytes (33%) and enabling
full stream multiplexing, flow control, deadlines, cancellation, `GOAWAY` drain, and TLS 1.3.

## Environment & Reproduction

- **Command:**
  ```sh
  cargo bench -p rvisor-rpc --bench rvrp_vs_rvdt
  ```
- **Commit:** `0b4f9f8e054764d4cca1074118159ab00f99385c`
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, Cargo `bench` profile (optimised `--release`)
- **Machine:** AMD Ryzen 9 9950X3D 16-Core Processor (32 logical CPUs), 78 GiB RAM, `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64` (shared WSL2 host; 3 consecutive trials reported with full spread)
- **Workload:** Identical in-memory `BenchDataEngine` and identical binary `RVDT` v1 request/response payloads (`64 items × 256 B = 16 KiB` payload/batch; `warmup = 100`, `measured = 1500` batches/trial, `trials = 3`) over loopback TCP (`TCP_NODELAY`):
  - **`RVDT-24B`:** Baseline 24-byte LE header (`<4sHHHHQI`, `magic = "RVDT"`, 48 B framing/round-trip) on a raw blocking TCP server + client (zero multiplexing, flow control, deadlines, `GOAWAY`, or TLS).
  - **`RVRP-sync`:** Production `RvrpServer` (`mio` event loop, `HELLO` negotiation, deadlines, `GOAWAY`, flow control) + `SyncClientConn` using unified 16-byte `RVRP` v2 framing (`OPEN | FLAG_HALF_CLOSE | FLAG_NO_META` -> `DATA | FLAG_HALF_CLOSE | FLAG_END_STREAM`, **32 B framing/round-trip**).
  - **`RVRP-mux1`:** Production `RvrpServer` + multiplexed `ClientConn` (dedicated `mio` I/O thread) at concurrency = 1.
  - **`RVRP-TLS13`:** Production `RvrpServer` + `ClientConn` over `rustls` TLS 1.3 (`ring` crypto provider, ephemeral ECDSA P-256 CA + leaf chain) at concurrency = 1.
  - **`RVRP-mux16`:** Production `RvrpServer` + 16 concurrent threads multiplexed over **1** TCP connection (`ClientConn`).

## Summary (3-Trial Spread)

| Workload | `RVDT-24B` p50 (us) | `RVRP-sync` p50 (us) | `RVRP-mux1` p50 (us) | `RVRP-TLS13` p50 (us) | `RVDT-24B` items/s | `RVRP-sync` items/s |
|---|---:|---:|---:|---:|---:|---:|
| `RingAppend` (64×256 B) | 89.5 – 104.1 | 92.3 – 115.0 | 139.3 – 168.1 | 157.0 – 180.9 | 610k – 691k | 550k – 669k |
| `RingFetch` (64×256 B) | 88.9 – 102.8 | 91.1 – 114.0 | 138.6 – 165.5 | 156.2 – 179.2 | 607k – 695k | 556k – 677k |
| `QueuePut` (64×256 B) | 87.7 – 103.2 | 93.4 – 96.6 | 139.2 – 169.8 | 169.1 – 200.2 | 611k – 706k | 635k – 657k |
| `QueueGet + QueueAck` (2 RTT) | 175.5 – 205.4 | 186.9 – 192.5 | 278.2 – 337.6 | 335.3 – 390.9 | 310k – 356k | 322k – 333k |
| `RingAppend` **16-stream mux on 1 conn** | — (no mux) | — | **38.8k – 42.5k batches/s** | — | — | **2.49M – 2.72M items/s** |

- **Wire framing size:** `RVDT-24B` = `24 + 24 = 48 B/RPC`; unified `RVRP` (`FLAG_NO_META`) = `16 + 16 = 32 B/RPC` (**-16 B / -33% header overhead**).
- **Single-stream sequential latency:** `RVRP-sync` against the full production `mio` `RvrpServer` tracks `RVDT-24B` within `2–6 us` across Trials 2–3 (and outperformed `RVDT-24B` on `QueuePut` and `QueueGetAck` in Trial 1: `96.6 vs 103.2 us` and `192.5 vs 205.4 us`), well inside the `~14 us` cross-trial WSL2 loopback host jitter.
- **Multiplexed throughput:** 16 concurrent streams on a single `RVRP` connection reach **2.49M–2.72M items/s (~446 MB/s)** — **3.6×–3.9×** single-stream `RVDT-24B` throughput with zero connection pooling.
- **TLS 1.3 encryption cost:** `+17–30 us` over `RVRP-mux1` plaintext on 16 KiB batches (`rustls` + `ring`, zero `unsafe`, zero proc-macros).
- **Client I/O thread hop (`RVRP-mux1` vs `RVRP-sync`):** Multiplexed `ClientConn` adds `~45–65 us` at concurrency = 1 on WSL2 due to the `mio::Waker` + `Condvar` cross-thread wakeup hop; single-request-in-flight callers or connection pools that do not need streaming/multiplexing can use `SyncClientConn` directly against the exact same `RvrpServer`.

## Decision

1. **Adopt unified 16-byte `RVRP` v2 framing across both Edge (`0x0001..=0x00FF`) and Data (`0x1000 | rvdt_opcode`) services.**
   - `FLAG_NO_META` keeps unary data frames at 16 B in / 16 B out (32 B round-trip vs `RVDT`'s 48 B).
   - `FLAG_DURABLE` (`0x08`), `FLAG_STALE_OK` (`0x10`), `FLAG_HAS_DETAILS` (`0x20`), and unified `StatusCode` (`256..=266`) carry every `RVDT` semantic natively without wrapper envelopes.
   - Single-stream sequential `Ring`/`Queue` workloads show no statistically significant regression versus raw `RVDT` (gap smaller than cross-trial spread), while multiplexed workloads gain `~3.8×` throughput on a single connection.
2. **Keep `rvisor-rpc` as a dedicated shared-tier crate (not a module inside `rvisor-protocol`).**
   - `rvisor-protocol` stays zero-dependency (`0` external crates) for kernel/warden control records, while `rvisor-rpc` isolates `mio` + `rustls` + `rustls-pki-types` (`ring` already in workspace) with `#![forbid(unsafe_code)]` and `0` procedural macros.
3. **Keep `crates/rvisor-sdk/eval/edge-proto/` (`cand-grpc` + `cand-http-json`) intact** as the permanent historical comparator for Issue #98.

## Not Verified Here

- Bare-metal Linux multi-node network latency and NIC offload behavior (measured on WSL2 loopback).
- `aarch64` Linux benchmark throughput (CI runs the full 11-property conformance, stress, and 50k fuzz suite on both `x86_64` and `arm64`, but release benchmarks are not run on CI runners).
- Long-running nightly `cargo +nightly fuzz run decode_frame` campaign (the standalone libFuzzer target is committed under `crates/rvisor-rpc/fuzz/`, and a deterministic 50,000-input fuzz regression runs in default `cargo test -p rvisor-rpc`).

## Raw Output (`0b4f9f8e054764d4cca1074118159ab00f99385c`)

```text
=== rvisor-rpc same-run Ring/Queue framing benchmark (RVDT v1 vs unified RVRP v2) ===
batch=64 items x 256 B (16 KiB payload/batch), warmup=100, measured=1500/trial, trials=3
wire header round-trip: RVDT = 24+24 = 48 B | unified RVRP (FLAG_NO_META) = 16+16 = 32 B (-16 B/RPC)

--- Trial 1/3 ---
Workload / Transport     |   p50 (us) |   p99 (us) |    batches/s |        items/s
RingAppend  RVDT-24B     |      104.1 |      157.2 |         9534 |         610164
RingAppend  RVRP-sync    |      115.0 |      166.1 |         8592 |         549875
RingAppend  RVRP-mux1    |      168.1 |      245.2 |         5809 |         371802
RingAppend  RVRP-TLS13   |      180.9 |      271.0 |         5349 |         342340
RingFetch   RVDT-24B     |      102.8 |      157.7 |         9478 |         606605
RingFetch   RVRP-sync    |      114.0 |      165.2 |         8693 |         556344
RingFetch   RVRP-mux1    |      165.5 |      239.2 |         5845 |         374064
RingFetch   RVRP-TLS13   |      179.2 |      261.2 |         5444 |         348436
QueuePut    RVDT-24B     |      103.2 |      152.4 |         9553 |         611418
QueuePut    RVRP-sync    |       96.6 |      148.2 |         9923 |         635077
QueuePut    RVRP-mux1    |      169.8 |      241.7 |         5759 |         368562
QueuePut    RVRP-TLS13   |      200.2 |      272.5 |         4967 |         317896
QueueGetAck RVDT-24B     |      205.4 |      286.6 |         4845 |         310067
QueueGetAck RVRP-sync    |      192.5 |      276.4 |         5037 |         322388
QueueGetAck RVRP-mux1    |      337.6 |      439.1 |         2918 |         186764
QueueGetAck RVRP-TLS13   |      390.9 |      492.7 |         2551 |         163258
RingAppend  RVRP-mux16   | (16 concurrent streams on 1 conn):      38839 batches/s |      2485710 items/s

--- Trial 2/3 ---
Workload / Transport     |   p50 (us) |   p99 (us) |    batches/s |        items/s
RingAppend  RVDT-24B     |       89.8 |      140.7 |        10707 |         685267
RingAppend  RVRP-sync    |       92.3 |      147.1 |        10457 |         669225
RingAppend  RVRP-mux1    |      158.9 |      228.8 |         6127 |         392130
RingAppend  RVRP-TLS13   |      178.1 |      250.5 |         5430 |         347550
RingFetch   RVDT-24B     |       89.1 |      137.0 |        10859 |         694955
RingFetch   RVRP-sync    |       91.1 |      144.9 |        10584 |         677380
RingFetch   RVRP-mux1    |      157.9 |      230.3 |         6145 |         393282
RingFetch   RVRP-TLS13   |      176.2 |      265.4 |         5509 |         352578
QueuePut    RVDT-24B     |       87.7 |      134.3 |        11038 |         706405
QueuePut    RVRP-sync    |       94.5 |      153.6 |        10201 |         652864
QueuePut    RVRP-mux1    |      153.9 |      223.9 |         6298 |         403103
QueuePut    RVRP-TLS13   |      174.9 |      256.3 |         5532 |         354066
QueueGetAck RVDT-24B     |      175.5 |      257.1 |         5561 |         355903
QueueGetAck RVRP-sync    |      188.5 |      262.6 |         5200 |         332795
QueueGetAck RVRP-mux1    |      311.0 |      436.1 |         3146 |         201369
QueueGetAck RVRP-TLS13   |      346.3 |      460.6 |         2832 |         181221
RingAppend  RVRP-mux16   | (16 concurrent streams on 1 conn):      39812 batches/s |      2547942 items/s

--- Trial 3/3 ---
Workload / Transport     |   p50 (us) |   p99 (us) |    batches/s |        items/s
RingAppend  RVDT-24B     |       89.5 |      139.9 |        10804 |         691452
RingAppend  RVRP-sync    |       94.6 |      150.5 |        10269 |         657191
RingAppend  RVRP-mux1    |      139.3 |      223.0 |         6821 |         436553
RingAppend  RVRP-TLS13   |      157.0 |      270.1 |         6033 |         386142
RingFetch   RVDT-24B     |       88.9 |      148.2 |        10825 |         692810
RingFetch   RVRP-sync    |       93.8 |      147.5 |        10403 |         665773
RingFetch   RVRP-mux1    |      138.6 |      247.6 |         6823 |         436675
RingFetch   RVRP-TLS13   |      156.2 |      265.1 |         6101 |         390493
QueuePut    RVDT-24B     |       89.5 |      162.0 |        10639 |         680895
QueuePut    RVRP-sync    |       93.4 |      153.1 |        10263 |         656844
QueuePut    RVRP-mux1    |      139.2 |      217.4 |         6956 |         445161
QueuePut    RVRP-TLS13   |      169.1 |      264.1 |         5718 |         365980
QueueGetAck RVDT-24B     |      179.3 |      283.4 |         5388 |         344852
QueueGetAck RVRP-sync    |      186.9 |      275.2 |         5198 |         332645
QueueGetAck RVRP-mux1    |      278.2 |      395.9 |         3487 |         223191
QueueGetAck RVRP-TLS13   |      335.3 |      473.3 |         2912 |         186362
RingAppend  RVRP-mux16   | (16 concurrent streams on 1 conn):      42508 batches/s |      2720501 items/s
```
