# `rvisor-rpc` Benchmarks — Unified `RVRP` v2 vs `RVDT` v1 Framing

Same-run benchmark confirming that unifying the data swath's `RVDT` framing (`Ring` and `Queue`
batched traffic) onto the shared-tier 16-byte `RVRP` v2 header preserves data-plane throughput and
low latency while reducing per-RPC framing overhead by 16 bytes (33%) and enabling full stream
multiplexing, flow control, deadlines, cancellation, `GOAWAY` drain, and TLS 1.3.

## Environment & Reproduction

- **Command:**
  ```sh
  cargo bench -p rvisor-rpc --bench rvrp_vs_rvdt
  ```
- **Commit:** `0ef4e821c9973b843d2442dc9afd0f262cb9fdcf`
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, Cargo `bench` profile (optimised `--release`)
- **Machine:** AMD Ryzen 9 9950X3D 16-Core Processor (32 logical CPUs), 78 GiB RAM, `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64` (shared WSL2 host; 3 consecutive trials reported with full spread)
- **Workload:** Identical in-memory `BenchDataEngine` and identical binary `RVDT` v1 request/response payloads (`64 items × 256 B = 16 KiB` payload/batch; `warmup = 100`, `measured = 1500` batches/trial, `trials = 3`) over loopback TCP (`TCP_NODELAY`):
  - **`RVDT-24B`:** Baseline 24-byte LE header (`<4sHHHHQI`, `magic = "RVDT"`, 48 B framing/round-trip) on a raw blocking TCP server + client (zero multiplexing, flow control, deadlines, `GOAWAY`, or TLS).
  - **`RVRP-sync`:** Production `RvrpServer` (`mio` event loop, strict `FrameHeader::validate`, `HELLO` negotiation, deadlines, `GOAWAY`, flow control) + `SyncClientConn` (with socket deadline timeouts) using unified 16-byte `RVRP` v2 framing (`OPEN | FLAG_HALF_CLOSE | FLAG_NO_META` -> `DATA | FLAG_HALF_CLOSE | FLAG_END_STREAM`, **32 B framing/round-trip**).
  - **`RVRP-mux1`:** Production `RvrpServer` + multiplexed `ClientConn` (dedicated `mio` I/O thread) at concurrency = 1.
  - **`RVRP-TLS13`:** Production `RvrpServer` + `ClientConn` over `rustls` TLS 1.3 (`ring` crypto provider, ephemeral ECDSA P-256 CA + leaf chain, TLS 1.3 enforced) at concurrency = 1.
  - **`RVRP-mux16`:** Production `RvrpServer` + 16 concurrent threads multiplexed over **1** TCP connection (`ClientConn`).

## Summary (3-Trial Spread)

| Workload | `RVDT-24B` p50 (us) | `RVRP-sync` p50 (us) | `RVRP-mux1` p50 (us) | `RVRP-TLS13` p50 (us) | `RVDT-24B` items/s | `RVRP-sync` items/s |
|---|---:|---:|---:|---:|---:|---:|
| `RingAppend` (64×256 B) | 74.3 – 76.0 | 78.4 – 79.6 | 135.7 – 140.4 | 147.5 – 154.9 | 810k – 832k | 774k – 779k |
| `RingFetch` (64×256 B) | 73.8 – 75.5 | 77.7 – 79.1 | 134.9 – 139.5 | 146.6 – 153.4 | 822k – 834k | 774k – 788k |
| `QueuePut` (64×256 B) | 74.2 – 74.4 | 78.1 – 81.0 | 135.4 – 138.1 | 150.2 – 156.3 | 824k – 830k | 760k – 786k |
| `QueueGet + QueueAck` (2 RTT) | 148.4 – 148.8 | 156.5 – 162.1 | 271.5 – 276.5 | 294.6 – 306.0 | 414k – 418k | 380k – 391k |

- **16-stream multiplexed `RingAppend` on 1 connection (`RVRP-mux16`):** **42.4k – 43.9k batches/s = 2.72M – 2.81M items/s (~695–719 MB/s / ~663–686 MiB/s payload throughput)** — **3.3×–3.4×** single-stream `RVDT-24B` throughput with zero connection pooling (`RVDT-24B` has no stream multiplexing).
- **Wire framing size:** `RVDT-24B` = `24 + 24 = 48 B/RPC`; unified `RVRP` (`FLAG_NO_META`) = `16 + 16 = 32 B/RPC` (**-16 B / -33% header overhead**).
- **Single-stream sequential latency:** `RVRP-sync` against the full production `mio` `RvrpServer` (including strict header validation, `HELLO` negotiation, per-call socket deadline enforcement, and `GOAWAY` drain support) adds only `2.2–6.6 us/RPC` (`~4–8%` on loopback) over a raw blocking `RVDT-24B` loop that lacks all transport features.
- **TLS 1.3 encryption cost:** `+9.7–18.2 us` over `RVRP-mux1` plaintext on 16 KiB batches (`rustls` + `ring`, TLS 1.3 enforced, zero `unsafe`, zero proc-macros).
- **Client I/O thread hop (`RVRP-mux1` vs `RVRP-sync`):** Multiplexed `ClientConn` adds `~57–61 us` at concurrency = 1 on WSL2 due to the `mio::Waker` + `Condvar` cross-thread wakeup hop; single-request-in-flight callers or connection pools that do not need streaming/multiplexing can use `SyncClientConn` directly against the exact same `RvrpServer` (plaintext loopback/internal hops).

## Decision

1. **Edge framing (decided, Issue #98):** Adopt `rvisor-rpc` (`RVRP` v2, method range `0x0001..=0x00FF`, 16-byte header, `rustls` TLS 1.3) for edge control-plane services (`rvisor-infra-api`, `rvisor-sdk`, `rvisor` CLI, Python SDK).
2. **Data-plane framing (proposal — data lead's decision):** `rvisor-rpc` reserves method range `0x1000 | rvdt_opcode`, `FLAG_NO_META` (32 B round-trip vs `RVDT`'s 48 B), `FLAG_DURABLE` (`0x08`), `FLAG_STALE_OK` (`0x10`), `FLAG_HAS_DETAILS` (`0x20`), unified `StatusCode` (`256..=266`), and additive runtime hooks (`unix://`, `handle_unary_into`, `flush_durable_batch`, `SyncClientConn::call_unary_batch`, non-spawning `LazyResponder` / `UnaryResponder`, `max_connections`, and adaptive read caps) so `rvisor-infra-data` can adopt either the full `RvrpServer` runtime or just the shared wire types. Note that the `RVDT-24B` baseline below is a synthetic blocking loop written for this microbenchmark (`RVRP-sync` was 4–8% slower on single-stream sequential requests, and multiplexed `ClientConn` added ~60 us at 1 request in flight); whether `rvisor-infra-data` moves onto `RvrpServer` and with which client remains the `data` lead's decision against its own service and benchmarks.
3. **Keep `rvisor-rpc` as a dedicated shared-tier crate (not a module inside `rvisor-protocol`).**
   - `rvisor-protocol` stays zero-dependency (`0` external crates) for kernel/warden control records, while `rvisor-rpc` isolates `mio` + `rustls` + `rustls-pki-types` (`ring` already in workspace) with `#![forbid(unsafe_code)]` and `0` procedural macros.
4. **Keep `crates/rvisor-sdk/eval/edge-proto/` (`cand-grpc` + `cand-http-json`) intact** as the permanent historical comparator for Issue #98.

## Not Verified Here

- Bare-metal Linux multi-node network latency and NIC offload behavior (measured on WSL2 loopback).
- `aarch64` Linux benchmark throughput (CI runs the full 11-property conformance, stress, adversarial, and 50k fuzz suite on both `x86_64` and `arm64`, but release benchmarks are not run on CI runners).
- Long-running nightly `cargo +nightly fuzz run decode_frame` campaign (the standalone libFuzzer target is committed under `crates/rvisor-rpc/fuzz/`, and a deterministic 50,000-input fuzz regression runs in default `cargo test -p rvisor-rpc`).

## Raw Output (`0ef4e821c9973b843d2442dc9afd0f262cb9fdcf`)

```text
=== rvisor-rpc same-run Ring/Queue framing benchmark (RVDT v1 vs unified RVRP v2) ===
batch=64 items x 256 B (16 KiB payload/batch), warmup=100, measured=1500/trial, trials=3
wire header round-trip: RVDT = 24+24 = 48 B | unified RVRP (FLAG_NO_META) = 16+16 = 32 B (-16 B/RPC)

--- Trial 1/3 ---
Workload / Transport     |   p50 (us) |   p99 (us) |    batches/s |        items/s
RingAppend  RVDT-24B     |       76.0 |      126.5 |        12652 |         809742
RingAppend  RVRP-sync    |       78.4 |      139.7 |        12159 |         778174
RingAppend  RVRP-mux1    |      137.6 |      217.8 |         7082 |         453278
RingAppend  RVRP-TLS13   |      147.5 |      230.0 |         6543 |         418724
RingFetch   RVDT-24B     |       75.5 |      122.6 |        12837 |         821547
RingFetch   RVRP-sync    |       77.7 |      133.0 |        12319 |         788396
RingFetch   RVRP-mux1    |      136.9 |      217.2 |         7120 |         455692
RingFetch   RVRP-TLS13   |      146.6 |      229.5 |         6578 |         420970
QueuePut    RVDT-24B     |       74.2 |      131.2 |        12897 |         825387
QueuePut    RVRP-sync    |       78.1 |      126.4 |        12280 |         785919
QueuePut    RVRP-mux1    |      135.4 |      217.6 |         7132 |         456453
QueuePut    RVRP-TLS13   |      150.2 |      235.7 |         6413 |         410463
QueueGetAck RVDT-24B     |      148.4 |      232.1 |         6479 |         414627
QueueGetAck RVRP-sync    |      156.5 |      261.9 |         6106 |         390790
QueueGetAck RVRP-mux1    |      271.5 |      390.8 |         3581 |         229172
QueueGetAck RVRP-TLS13   |      294.6 |      416.3 |         3312 |         211971
RingAppend  RVRP-mux16   | (16 concurrent streams on 1 conn):      42480 batches/s |      2718750 items/s

--- Trial 2/3 ---
Workload / Transport     |   p50 (us) |   p99 (us) |    batches/s |        items/s
RingAppend  RVDT-24B     |       74.3 |      126.1 |        12993 |         831553
RingAppend  RVRP-sync    |       79.6 |      132.2 |        12089 |         773688
RingAppend  RVRP-mux1    |      140.4 |      240.4 |         6937 |         443969
RingAppend  RVRP-TLS13   |      154.9 |      251.9 |         6192 |         396258
RingFetch   RVDT-24B     |       73.8 |      126.1 |        13037 |         834396
RingFetch   RVRP-sync    |       79.1 |      131.1 |        12092 |         773911
RingFetch   RVRP-mux1    |      139.5 |      241.7 |         6950 |         444808
RingFetch   RVRP-TLS13   |      153.4 |      249.8 |         6246 |         399771
QueuePut    RVDT-24B     |       74.2 |      121.8 |        12964 |         829722
QueuePut    RVRP-sync    |       80.6 |      151.0 |        11882 |         760476
QueuePut    RVRP-mux1    |      137.7 |      224.9 |         7030 |         449916
QueuePut    RVRP-TLS13   |      154.4 |      248.3 |         6242 |         399508
QueueGetAck RVDT-24B     |      148.4 |      233.7 |         6526 |         417677
QueueGetAck RVRP-sync    |      161.2 |      263.1 |         5961 |         381533
QueueGetAck RVRP-mux1    |      275.5 |      394.1 |         3534 |         226164
QueueGetAck RVRP-TLS13   |      302.8 |      434.2 |         3203 |         204962
RingAppend  RVRP-mux16   | (16 concurrent streams on 1 conn):      42427 batches/s |      2715306 items/s

--- Trial 3/3 ---
Workload / Transport     |   p50 (us) |   p99 (us) |    batches/s |        items/s
RingAppend  RVDT-24B     |       74.8 |      128.8 |        12822 |         820600
RingAppend  RVRP-sync    |       78.5 |      134.6 |        12178 |         779389
RingAppend  RVRP-mux1    |      135.7 |      219.2 |         7111 |         455095
RingAppend  RVRP-TLS13   |      152.7 |      254.3 |         6368 |         407523
RingFetch   RVDT-24B     |       74.2 |      138.9 |        12881 |         824362
RingFetch   RVRP-sync    |       77.9 |      135.3 |        12262 |         784739
RingFetch   RVRP-mux1    |      134.9 |      216.2 |         7145 |         457281
RingFetch   RVRP-TLS13   |      151.6 |      235.0 |         6443 |         412329
QueuePut    RVDT-24B     |       74.4 |      128.3 |        12880 |         824316
QueuePut    RVRP-sync    |       81.0 |      136.5 |        11872 |         759788
QueuePut    RVRP-mux1    |      138.1 |      222.4 |         7032 |         450078
QueuePut    RVRP-TLS13   |      156.3 |      241.1 |         6187 |         395938
QueueGetAck RVDT-24B     |      148.8 |      238.3 |         6475 |         414376
QueueGetAck RVRP-sync    |      162.1 |      272.6 |         5939 |         380094
QueueGetAck RVRP-mux1    |      276.5 |      398.0 |         3517 |         225106
QueueGetAck RVRP-TLS13   |      306.0 |      431.4 |         3160 |         202269
RingAppend  RVRP-mux16   | (16 concurrent streams on 1 conn):      43881 batches/s |      2808389 items/s
```
