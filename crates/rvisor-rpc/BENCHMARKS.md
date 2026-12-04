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
4. **Historical comparator (`cand-grpc` + `cand-http-json`):** The `crates/rvisor-sdk/eval/edge-proto/` scratch workspace used for the Issue #98 evaluation was removed in Wave 2A (#2913) after the decision settled; the recorded benchmark tables and numbers below remain intact, and the comparator source remains in git history.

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

# Parked `FLAG_DURABLE` bursts: `flush_durable_batch` for parked calls (issue 321)

A service that must write its log before it mutates (`rvisor-infra-data`) cannot reply to a
durable call inline, so it parks the call. Until this change `flush_durable_batch` never ran for
a read chunk whose durable calls were all parked, so the only way to coalesce a pipelined burst
into one commit was a worker thread per connection: two thread hops per wave. The hook now runs
for parked `FLAG_DURABLE` calls too, so the handler can commit the burst and finish the
responders on the connection thread.

## Environment & Reproduction

- **Command:**
  ```sh
  cargo bench -p rvisor-rpc --bench parked_durable
  ```
  run 3 times back to back.
- **Commit:** `f276560` (branch `contract-rpc-parked-flush`; the code this PR merges).
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, Cargo `bench` profile (optimised).
- **Machine:** x86-64, AMD Ryzen 9 9950X3D 16-core (32 logical CPUs), 78 GiB RAM, Linux 6.18 under
  WSL2, loopback TCP. Shared host: 1-minute load average 93.5, 91.6 and 73.4 at the start of
  runs 1-3, 99.3 at the end (the `uptime` lines in the raw output).
- **Workload:** `SyncClientConn::call_unary_batch`, 16 pipelined `FLAG_DURABLE` calls per wave, 1 or
  16 client connections, 300 ms warm-up and 1500 ms measured per row, 3 trials per run with the
  handler order rotated. Handlers (same run): `worker` parks every durable call and hands it to one
  worker thread per connection, which commits what it has gathered and finishes the responders
  (what a handler had to do before this change); `hook` parks and commits the read chunk in
  `flush_durable_batch` on the connection thread (new); `inline` replies `Ready` and commits in the
  hook (the floor; not available to a log-first service). `mem` commits nothing; `fdatasync`
  appends the burst to a file in a fresh temporary directory and calls `fdatasync` once per commit.
  `wake` is one parked call finished from another thread. The bench asserts every call was
  applied exactly once.

Wave p50 is the statistic used: `calls/s` and p99 swing several-fold between trials from
multi-millisecond host stalls (one `1c fdatasync` row in run 1 measured two waves in 1.5 s).

## Summary (9 trials = 3 runs x 3 trials; wave p50 in us, min-max, median)

| case | `worker` (two hops) | `hook` (this change) | `inline` (floor) |
|---|---:|---:|---:|
| burst 1c mem | 228.3-430.8, 370.6 | 67.1-73.2, 69.0 | 56.4-65.2, 57.9 |
| burst 16c mem | 240.4-375.0, 293.3 | 68.4-138.1, 90.9 | 57.9-105.9, 63.3 |
| burst 1c fdatasync | 2927.6-304571.6, 5896.2 | 4366.3-685693.4, 6239.2 | 2724.7-9476.0, 5757.0 |
| burst 16c fdatasync | 3299.2-11210.6, 7723.5 | 3204.7-11394.9, 6729.1 | 3226.0-13304.2, 6176.5 |
| wake 1 parked call | | 49.6-113.7, 55.6 | |

## Decision

1. **Run the hook for parked durable calls (decided for the in-memory shape).** At 1 and 16
   clients the `hook` and `worker` ranges are disjoint: wave p50 67-73 us against 228-431 us at
   1 client, 68-138 us against 240-375 us at 16. What parking itself costs, `hook` over
   `inline` at 1 client: medians 69.0 against 57.9 us.
2. **`fdatasync` rows: nothing decided.** All three handlers overlap; a wave (one `fdatasync` per
   commit) takes 2.7-13.3 ms at p50 on this host, with stalled 1-client rows up to 686 ms, which
   swamps a hop of a few hundred microseconds. Not
   measured on a quiet host or real NVMe.
3. **Skip the `mio` wake for a reply finished while the connection thread is dispatching: not
   shipped.** Measured with toggles on the experiment branch `contract-rpc-parked-flush-exp`
   (`09111e0`, not on `main`; based on this PR's first commit), `cargo bench -p rvisor-rpc
   --bench parked_durable` there, 12 alternating pairs per case, `hook` handler, `mem`. Three runs
   back to back (load average 15.1 to 109.7). At 1 client skip-wake was lower in 9, 12 and 11 of
   12 pairs (medians 120.6 -> 107.6, 66.2 -> 58.2, 67.9 -> 59.4 us), but the min-max ranges overlap
   in runs A and C; at 16 clients they overlap in every run. Median gap 8.0-8.5 us in runs B
   and C, 13.0 us in run A. Consistent direction, gap inside the spread: not decided, so the
   code stays as it was. Worth a re-run on a quiet host.
4. **A responder finished on another thread writes straight to the socket (issue 321 ask 2): not
   shipped.** Same experiment branch and runs, `wake` row: direct lower in 11, 12 and 12 of 12
   pairs, medians 75.7 -> 52.2, 52.0 -> 44.3, 50.5 -> 44.9 us, ranges overlapping in every run.
   Median gap 5.6-7.7 us in runs B and C, 23.5 us in run A (the widest ranges), against a
   second fd per connection (`try_clone`), no TLS path, and an fd-lifetime hazard: the clone lives in state every outstanding `UnaryResponder` holds, so a
   long-parked responder would keep the socket open after the connection thread drops it and the
   client would not see EOF. Not measured: the data service's `RingFetch` long-poll case with the
   toggle on.

## Not Verified Here

- A quiet host, bare metal, real NVMe `fdatasync` latency, `aarch64`.
- `rvisor-infra-data` behind `RvrpServer` with a handler that uses this hook: a trial patch was
  measured on this host (`CounterAdd 16c P=16 fdatasync`, RVRP/RVDT ratio) and its ranges
  overlapped the unpatched build's; nothing is decided there.

## Raw Output (`f276560`)

```text
##### run 1
 15:25:51 up 17:11,  1 user,  load average: 93.54, 91.11, 76.02
=== rvisor-rpc: parked FLAG_DURABLE bursts and cross-thread wake ===
pipeline=16 calls/wave, warmup=300ms, measured=1500ms per row, wakes=2000, trials=3

--- Trial 1/3 ---
case                   | handler |    calls/s | wave p50 us | wave p99 us | calls/commit
burst 1c mem           | worker  |      35955 |       399.1 |      3636.3 |        15.98
burst 1c mem           | hook    |     151245 |        70.9 |       712.7 |        16.00
burst 1c mem           | inline  |     194913 |        59.9 |       259.6 |        16.00
burst 1c mem           | wave p50: worker/hook = 5.63, hook/inline = 1.18
burst 16c mem          | worker  |     616076 |       285.2 |      3845.3 |        15.92
burst 16c mem          | hook    |    1686136 |        76.0 |      1650.7 |        16.00
burst 16c mem          | inline  |    1730309 |        60.3 |      1678.8 |        16.00
burst 16c mem          | wave p50: worker/hook = 3.75, hook/inline = 1.26
burst 1c fdatasync     | worker  |         53 |    304571.6 |    720460.2 |        16.00
burst 1c fdatasync     | hook    |         21 |    685693.4 |    685693.4 |        16.00
burst 1c fdatasync     | inline  |       1056 |      8818.6 |    122231.5 |        16.00
burst 1c fdatasync     | wave p50: worker/hook = 0.44, hook/inline = 77.76
burst 16c fdatasync    | worker  |      26815 |      7792.6 |     68718.8 |        15.94
burst 16c fdatasync    | hook    |      34142 |      6729.1 |     24940.2 |        16.00
burst 16c fdatasync    | inline  |      31582 |      7340.5 |     34832.8 |        16.00
burst 16c fdatasync    | wave p50: worker/hook = 1.16, hook/inline = 0.92
wake 1 parked call     | p50 = 55.6 us, p99 = 463.2 us

--- Trial 2/3 ---
case                   | handler |    calls/s | wave p50 us | wave p99 us | calls/commit
burst 1c mem           | hook    |     197092 |        69.9 |       214.4 |        16.00
burst 1c mem           | inline  |     212042 |        65.2 |       221.4 |        16.00
burst 1c mem           | worker  |      25587 |       430.8 |      5129.5 |        16.00
burst 1c mem           | wave p50: worker/hook = 6.16, hook/inline = 1.07
burst 16c mem          | hook    |     702047 |        90.9 |      5196.5 |        16.00
burst 16c mem          | inline  |     605229 |       105.9 |      5292.8 |        16.00
burst 16c mem          | worker  |     285416 |       349.8 |      9938.3 |        16.00
burst 16c mem          | wave p50: worker/hook = 3.85, hook/inline = 0.86
burst 1c fdatasync     | hook    |       2001 |      6239.2 |     40417.6 |        16.00
burst 1c fdatasync     | inline  |       2485 |      3927.3 |     46515.0 |        16.00
burst 1c fdatasync     | worker  |       3424 |      4013.0 |     11779.2 |        15.69
burst 1c fdatasync     | wave p50: worker/hook = 0.64, hook/inline = 1.59
burst 16c fdatasync    | hook    |      35304 |      6048.8 |     28444.5 |        16.00
burst 16c fdatasync    | inline  |      20734 |      4572.2 |    441622.1 |        16.00
burst 16c fdatasync    | worker  |      21940 |      8563.3 |     55758.0 |        15.95
burst 16c fdatasync    | wave p50: worker/hook = 1.42, hook/inline = 1.32
wake 1 parked call     | p50 = 50.9 us, p99 = 229.1 us

--- Trial 3/3 ---
case                   | handler |    calls/s | wave p50 us | wave p99 us | calls/commit
burst 1c mem           | inline  |     241764 |        56.4 |       140.4 |        16.00
burst 1c mem           | worker  |      49642 |       229.0 |      2869.0 |        15.83
burst 1c mem           | hook    |     203265 |        67.1 |       205.6 |        16.00
burst 1c mem           | wave p50: worker/hook = 3.41, hook/inline = 1.19
burst 16c mem          | inline  |    1710431 |        61.5 |      2183.8 |        16.00
burst 16c mem          | worker  |     462827 |       289.9 |      6154.5 |        16.00
burst 16c mem          | hook    |     927579 |       138.1 |      4670.5 |        16.00
burst 16c mem          | wave p50: worker/hook = 2.10, hook/inline = 2.25
burst 1c fdatasync     | inline  |       1387 |      8056.6 |     51297.3 |        16.00
burst 1c fdatasync     | worker  |       1269 |      6880.9 |    235376.0 |        16.00
burst 1c fdatasync     | hook    |       2080 |      7944.4 |     20552.5 |        16.00
burst 1c fdatasync     | wave p50: worker/hook = 0.87, hook/inline = 0.99
burst 16c fdatasync    | inline  |      30761 |      6176.5 |     30570.0 |        16.00
burst 16c fdatasync    | worker  |      30651 |      7723.5 |     23705.2 |        15.90
burst 16c fdatasync    | hook    |      31417 |      7511.0 |     30396.8 |        16.00
burst 16c fdatasync    | wave p50: worker/hook = 1.03, hook/inline = 1.22
wake 1 parked call     | p50 = 51.6 us, p99 = 207.6 us
 15:27:01 up 17:13,  1 user,  load average: 91.57, 90.31, 76.79
##### run 2
 15:27:01 up 17:13,  1 user,  load average: 91.57, 90.31, 76.79
=== rvisor-rpc: parked FLAG_DURABLE bursts and cross-thread wake ===
pipeline=16 calls/wave, warmup=300ms, measured=1500ms per row, wakes=2000, trials=3

--- Trial 1/3 ---
case                   | handler |    calls/s | wave p50 us | wave p99 us | calls/commit
burst 1c mem           | worker  |      47091 |       370.6 |       903.7 |        15.93
burst 1c mem           | hook    |     198089 |        68.4 |       189.3 |        16.00
burst 1c mem           | inline  |     234805 |        58.4 |       161.9 |        16.00
burst 1c mem           | wave p50: worker/hook = 5.42, hook/inline = 1.17
burst 16c mem          | worker  |     418560 |       240.4 |      6976.9 |        15.93
burst 16c mem          | hook    |     953263 |        91.9 |      4867.7 |        16.00
burst 16c mem          | inline  |    1427925 |        69.4 |      3193.4 |        16.00
burst 16c mem          | wave p50: worker/hook = 2.62, hook/inline = 1.32
burst 1c fdatasync     | worker  |       2347 |      6499.4 |     18469.7 |        15.94
burst 1c fdatasync     | hook    |       2197 |      5248.0 |     63199.3 |        16.00
burst 1c fdatasync     | inline  |       2496 |      5757.0 |     21996.1 |        16.00
burst 1c fdatasync     | wave p50: worker/hook = 1.24, hook/inline = 0.91
burst 16c fdatasync    | worker  |      38759 |      5769.3 |     19540.5 |        15.86
burst 16c fdatasync    | hook    |      17170 |      3718.0 |    138772.5 |        16.00
burst 16c fdatasync    | inline  |      45171 |      3937.5 |     15377.1 |        16.00
burst 16c fdatasync    | wave p50: worker/hook = 1.55, hook/inline = 0.94
wake 1 parked call     | p50 = 53.7 us, p99 = 1068.6 us

--- Trial 2/3 ---
case                   | handler |    calls/s | wave p50 us | wave p99 us | calls/commit
burst 1c mem           | hook    |     187574 |        67.3 |       232.8 |        16.00
burst 1c mem           | inline  |     231439 |        57.9 |       157.7 |        16.00
burst 1c mem           | worker  |      58791 |       228.3 |       604.4 |        15.93
burst 1c mem           | wave p50: worker/hook = 3.39, hook/inline = 1.16
burst 16c mem          | hook    |    2967404 |        68.4 |       221.2 |        16.00
burst 16c mem          | inline  |    3394004 |        57.9 |       216.0 |        16.00
burst 16c mem          | worker  |     552165 |       348.5 |      4633.2 |        15.98
burst 16c mem          | wave p50: worker/hook = 5.09, hook/inline = 1.18
burst 1c fdatasync     | hook    |       2635 |      5055.4 |     27682.8 |        16.00
burst 1c fdatasync     | inline  |       3392 |      3803.5 |     16122.5 |        16.00
burst 1c fdatasync     | worker  |       3061 |      4307.7 |     14874.1 |        16.00
burst 1c fdatasync     | wave p50: worker/hook = 0.85, hook/inline = 1.33
burst 16c fdatasync    | hook    |      63656 |      3204.7 |     11487.2 |        16.00
burst 16c fdatasync    | inline  |      66236 |      3226.0 |      9916.6 |        16.00
burst 16c fdatasync    | worker  |      60573 |      3299.2 |     13787.6 |        15.86
burst 16c fdatasync    | wave p50: worker/hook = 1.03, hook/inline = 0.99
wake 1 parked call     | p50 = 113.7 us, p99 = 573.9 us

--- Trial 3/3 ---
case                   | handler |    calls/s | wave p50 us | wave p99 us | calls/commit
burst 1c mem           | inline  |     231588 |        56.8 |       196.7 |        16.00
burst 1c mem           | worker  |      47250 |       368.6 |       907.9 |        15.93
burst 1c mem           | hook    |     199233 |        69.0 |       231.7 |        16.00
burst 1c mem           | wave p50: worker/hook = 5.34, hook/inline = 1.22
burst 16c mem          | inline  |    2764245 |        58.9 |       437.5 |        16.00
burst 16c mem          | worker  |     742303 |       290.3 |      1721.1 |        15.98
burst 16c mem          | hook    |    3070769 |        69.0 |       237.1 |        16.00
burst 16c mem          | wave p50: worker/hook = 4.20, hook/inline = 1.17
burst 1c fdatasync     | inline  |       4234 |      2724.7 |     10559.6 |        16.00
burst 1c fdatasync     | worker  |       3306 |      2927.6 |     20086.4 |        15.60
burst 1c fdatasync     | hook    |       2389 |      4366.3 |     23526.0 |        16.00
burst 1c fdatasync     | wave p50: worker/hook = 0.67, hook/inline = 1.60
burst 16c fdatasync    | inline  |      42461 |      4752.9 |     19456.1 |        16.00
burst 16c fdatasync    | worker  |       8597 |      3504.3 |   1391425.2 |        15.76
burst 16c fdatasync    | hook    |      52592 |      3774.3 |     13170.0 |        16.00
burst 16c fdatasync    | wave p50: worker/hook = 0.93, hook/inline = 0.79
wake 1 parked call     | p50 = 73.5 us, p99 = 985.8 us
 15:28:12 up 17:14,  1 user,  load average: 73.44, 86.04, 76.35
##### run 3
 15:28:12 up 17:14,  1 user,  load average: 73.44, 86.04, 76.35
=== rvisor-rpc: parked FLAG_DURABLE bursts and cross-thread wake ===
pipeline=16 calls/wave, warmup=300ms, measured=1500ms per row, wakes=2000, trials=3

--- Trial 1/3 ---
case                   | handler |    calls/s | wave p50 us | wave p99 us | calls/commit
burst 1c mem           | worker  |      44114 |       366.9 |      1406.2 |        15.89
burst 1c mem           | hook    |     197560 |        68.7 |       230.9 |        16.00
burst 1c mem           | inline  |     177473 |        60.9 |       238.9 |        16.00
burst 1c mem           | wave p50: worker/hook = 5.34, hook/inline = 1.13
burst 16c mem          | worker  |     544258 |       307.7 |      4164.8 |        15.90
burst 16c mem          | hook    |    1406304 |        72.3 |      2009.4 |        16.00
burst 16c mem          | inline  |    2025298 |        63.3 |       834.8 |        16.00
burst 16c mem          | wave p50: worker/hook = 4.25, hook/inline = 1.14
burst 1c fdatasync     | worker  |       2090 |      5210.8 |     39945.6 |        15.50
burst 1c fdatasync     | hook    |       1152 |      8195.9 |     95168.8 |        16.00
burst 1c fdatasync     | inline  |       1216 |      9476.0 |     62814.5 |        16.00
burst 1c fdatasync     | wave p50: worker/hook = 0.64, hook/inline = 0.86
burst 16c fdatasync    | worker  |      20052 |     11210.6 |     43455.7 |        15.88
burst 16c fdatasync    | hook    |      17150 |     11394.9 |     61107.6 |        16.00
burst 16c fdatasync    | inline  |      16588 |     13304.2 |     42823.9 |        16.00
burst 16c fdatasync    | wave p50: worker/hook = 0.98, hook/inline = 0.86
wake 1 parked call     | p50 = 73.7 us, p99 = 3362.3 us

--- Trial 2/3 ---
case                   | handler |    calls/s | wave p50 us | wave p99 us | calls/commit
burst 1c mem           | hook    |      80924 |        73.2 |      2276.7 |        16.00
burst 1c mem           | inline  |     143223 |        56.5 |      1598.0 |        16.00
burst 1c mem           | worker  |      13980 |       370.7 |     16151.6 |        15.99
burst 1c mem           | wave p50: worker/hook = 5.06, hook/inline = 1.29
burst 16c mem          | hook    |     637398 |       112.1 |      5936.1 |        16.00
burst 16c mem          | inline  |    1219917 |        69.1 |      3710.6 |        16.00
burst 16c mem          | worker  |      63955 |       293.3 |     52108.3 |        15.99
burst 16c mem          | wave p50: worker/hook = 2.62, hook/inline = 1.62
burst 1c fdatasync     | hook    |       1959 |      6613.3 |     39682.2 |        16.00
burst 1c fdatasync     | inline  |       1359 |      7907.1 |     75615.4 |        16.00
burst 1c fdatasync     | worker  |        565 |     26863.7 |     66530.0 |        16.00
burst 1c fdatasync     | wave p50: worker/hook = 4.06, hook/inline = 0.84
burst 16c fdatasync    | hook    |      29931 |      7328.9 |     32702.9 |        16.00
burst 16c fdatasync    | inline  |      28508 |      7849.3 |     38393.1 |        16.00
burst 16c fdatasync    | worker  |      22676 |      7324.7 |     76653.9 |        15.87
burst 16c fdatasync    | wave p50: worker/hook = 1.00, hook/inline = 0.93
wake 1 parked call     | p50 = 61.0 us, p99 = 5230.7 us

--- Trial 3/3 ---
case                   | handler |    calls/s | wave p50 us | wave p99 us | calls/commit
burst 1c mem           | inline  |     151811 |        57.9 |      1123.8 |        16.00
burst 1c mem           | worker  |       9749 |       415.1 |     20414.3 |        15.99
burst 1c mem           | hook    |     148419 |        71.7 |       320.8 |        16.00
burst 1c mem           | wave p50: worker/hook = 5.79, hook/inline = 1.24
burst 16c mem          | inline  |     825169 |        74.8 |      5103.9 |        16.00
burst 16c mem          | worker  |     298441 |       375.0 |      9765.1 |        15.98
burst 16c mem          | hook    |    1215275 |       122.5 |      1924.4 |        16.00
burst 16c mem          | wave p50: worker/hook = 3.06, hook/inline = 1.64
burst 1c fdatasync     | inline  |       4628 |      2777.2 |      9487.3 |        16.00
burst 1c fdatasync     | worker  |       2581 |      5896.2 |     20128.8 |        16.00
burst 1c fdatasync     | hook    |       2666 |      5494.9 |     23571.1 |        16.00
burst 1c fdatasync     | wave p50: worker/hook = 1.07, hook/inline = 1.98
burst 16c fdatasync    | inline  |      36361 |      6494.0 |     23634.2 |        16.00
burst 16c fdatasync    | worker  |      29417 |      8016.1 |     24069.5 |        15.90
burst 16c fdatasync    | hook    |      36244 |      6900.2 |     26513.3 |        16.00
burst 16c fdatasync    | wave p50: worker/hook = 1.16, hook/inline = 1.06
wake 1 parked call     | p50 = 49.6 us, p99 = 325.2 us
 15:29:33 up 17:15,  1 user,  load average: 99.27, 90.91, 78.83
```

### Experiment branch `09111e0` (skip-wake and direct-write toggles, not on `main`)

Run A kept only the summary lines; runs B and C are complete. `uptime`: 15.12 before A, 51.41 before B, 120.21 after B, 109.71 after C.

```text
##### run A (summary lines)
burst 1c mem hook | skip-wake lower in 9/12; median wake = 120.6, skip-wake = 107.6; range wake = 61.6-147.6, skip-wake = 54.2-133.9
burst 16c mem hook | skip-wake lower in 10/12; median wake = 84.6, skip-wake = 63.0; range wake = 67.3-182.6, skip-wake = 54.6-113.5
wake 1 parked call | direct lower in 11/12; median queued = 75.7, direct = 52.2; range queued = 49.8-151.7, direct = 44.5-107.8
##### run B
=== experiment: skip-wake during parse, direct write from the finishing thread ===
12 alternating pairs per case; p50 in us
burst 1c mem hook | wake = 66.3 | skip-wake = 57.8
burst 1c mem hook | wake = 64.6 | skip-wake = 59.0
burst 1c mem hook | wake = 65.3 | skip-wake = 58.3
burst 1c mem hook | wake = 68.2 | skip-wake = 59.0
burst 1c mem hook | wake = 68.8 | skip-wake = 60.3
burst 1c mem hook | wake = 66.8 | skip-wake = 58.6
burst 1c mem hook | wake = 64.4 | skip-wake = 57.9
burst 1c mem hook | wake = 70.4 | skip-wake = 57.1
burst 1c mem hook | wake = 65.8 | skip-wake = 58.2
burst 1c mem hook | wake = 66.2 | skip-wake = 58.0
burst 1c mem hook | wake = 65.3 | skip-wake = 55.6
burst 1c mem hook | wake = 64.7 | skip-wake = 57.1
burst 1c mem hook | skip-wake lower in 12/12; median wake = 66.2, skip-wake = 58.2; range wake = 64.4-70.4, skip-wake = 55.6-60.3
burst 16c mem hook | wake = 144.7 | skip-wake = 76.2
burst 16c mem hook | wake = 122.9 | skip-wake = 110.8
burst 16c mem hook | wake = 112.7 | skip-wake = 59.7
burst 16c mem hook | wake = 75.0 | skip-wake = 61.9
burst 16c mem hook | wake = 138.5 | skip-wake = 94.5
burst 16c mem hook | wake = 82.7 | skip-wake = 66.8
burst 16c mem hook | wake = 87.5 | skip-wake = 61.5
burst 16c mem hook | wake = 83.9 | skip-wake = 126.0
burst 16c mem hook | wake = 77.3 | skip-wake = 84.9
burst 16c mem hook | wake = 82.6 | skip-wake = 65.7
burst 16c mem hook | wake = 77.9 | skip-wake = 89.7
burst 16c mem hook | wake = 104.5 | skip-wake = 74.1
burst 16c mem hook | skip-wake lower in 9/12; median wake = 87.5, skip-wake = 76.2; range wake = 75.0-144.7, skip-wake = 59.7-126.0
wake 1 parked call | queued = 49.3 | direct = 42.9
wake 1 parked call | queued = 50.3 | direct = 42.1
wake 1 parked call | queued = 50.9 | direct = 43.0
wake 1 parked call | queued = 48.5 | direct = 44.0
wake 1 parked call | queued = 52.0 | direct = 45.9
wake 1 parked call | queued = 52.4 | direct = 45.3
wake 1 parked call | queued = 49.8 | direct = 44.3
wake 1 parked call | queued = 49.6 | direct = 42.5
wake 1 parked call | queued = 52.4 | direct = 43.3
wake 1 parked call | queued = 60.4 | direct = 46.3
wake 1 parked call | queued = 52.5 | direct = 50.7
wake 1 parked call | queued = 54.1 | direct = 50.6
wake 1 parked call | direct lower in 12/12; median queued = 52.0, direct = 44.3; range queued = 48.5-60.4, direct = 42.1-50.7
##### run C
=== experiment: skip-wake during parse, direct write from the finishing thread ===
12 alternating pairs per case; p50 in us
burst 1c mem hook | wake = 140.7 | skip-wake = 58.7
burst 1c mem hook | wake = 66.8 | skip-wake = 119.1
burst 1c mem hook | wake = 72.4 | skip-wake = 58.0
burst 1c mem hook | wake = 67.7 | skip-wake = 58.4
burst 1c mem hook | wake = 67.3 | skip-wake = 57.5
burst 1c mem hook | wake = 67.8 | skip-wake = 59.0
burst 1c mem hook | wake = 66.3 | skip-wake = 57.7
burst 1c mem hook | wake = 66.7 | skip-wake = 59.8
burst 1c mem hook | wake = 69.4 | skip-wake = 61.2
burst 1c mem hook | wake = 67.9 | skip-wake = 59.4
burst 1c mem hook | wake = 70.8 | skip-wake = 62.8
burst 1c mem hook | wake = 71.6 | skip-wake = 62.7
burst 1c mem hook | skip-wake lower in 11/12; median wake = 67.9, skip-wake = 59.4; range wake = 66.3-140.7, skip-wake = 57.5-119.1
burst 16c mem hook | wake = 88.9 | skip-wake = 88.7
burst 16c mem hook | wake = 77.0 | skip-wake = 76.2
burst 16c mem hook | wake = 113.0 | skip-wake = 74.7
burst 16c mem hook | wake = 84.0 | skip-wake = 83.8
burst 16c mem hook | wake = 91.3 | skip-wake = 88.2
burst 16c mem hook | wake = 74.9 | skip-wake = 96.1
burst 16c mem hook | wake = 81.5 | skip-wake = 74.8
burst 16c mem hook | wake = 102.0 | skip-wake = 115.7
burst 16c mem hook | wake = 76.0 | skip-wake = 67.3
burst 16c mem hook | wake = 71.4 | skip-wake = 60.2
burst 16c mem hook | wake = 102.6 | skip-wake = 74.6
burst 16c mem hook | wake = 68.6 | skip-wake = 59.7
burst 16c mem hook | skip-wake lower in 10/12; median wake = 84.0, skip-wake = 76.2; range wake = 68.6-113.0, skip-wake = 59.7-115.7
wake 1 parked call | queued = 48.2 | direct = 44.2
wake 1 parked call | queued = 50.2 | direct = 45.8
wake 1 parked call | queued = 52.2 | direct = 44.3
wake 1 parked call | queued = 48.5 | direct = 42.9
wake 1 parked call | queued = 50.5 | direct = 50.1
wake 1 parked call | queued = 49.7 | direct = 47.5
wake 1 parked call | queued = 50.5 | direct = 42.0
wake 1 parked call | queued = 53.1 | direct = 43.7
wake 1 parked call | queued = 51.6 | direct = 49.0
wake 1 parked call | queued = 49.2 | direct = 47.8
wake 1 parked call | queued = 51.9 | direct = 44.9
wake 1 parked call | queued = 49.4 | direct = 41.7
wake 1 parked call | direct lower in 12/12; median queued = 50.5, direct = 44.9; range queued = 48.2-53.1, direct = 41.7-50.1
```
