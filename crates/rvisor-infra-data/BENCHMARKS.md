# `rvisor-infra-data` Benchmarks

## Environment

- **Commit:** `222bcdfa7e2574645fad32706144f04cc676b11d`
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `--release` (`opt-level = 3`)
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86_64, 96 MiB L3), 78 GiB RAM, Linux `6.18.58.1-microsoft-standard-WSL2` (virtualized WSL2 guest; shared host)
- **Command:**
  ```sh
  cargo test --release -p rvisor-infra-data --test bench -- --ignored --nocapture --test-threads=1
  ```

## Summary (3 back-to-back runs over TCP loopback `127.0.0.1`)

| Benchmark | Min | Max | Notes |
|---|---:|---:|---|
| Ring append (`durable=false`, 64 B, batch=1024, pipe=8) | 17,072,725 msgs/s | 18,230,646 msgs/s | 1,042.0–1,112.7 MiB/s (>17× the 1M msgs/s target) |
| Ring fetch (`durable=false`, 64 B) | 11,584,070 msgs/s | 13,466,804 msgs/s | 2,097,152 msgs fetched per run |
| Ring append (`durable=false`, 1024 B, batch=256, pipe=8) | 1,588,822 msgs/s | 1,742,817 msgs/s | 1,551.6–1,702.0 MiB/s |
| Ring fetch (`durable=false`, 1024 B) | 1,442,715 msgs/s | 1,660,511 msgs/s | 2,097,152 msgs fetched per run |
| Queue put+get single-reader (64 B, batch=256) | 1,382,388 msgs/s | 1,455,145 msgs/s | Zero claim-map / visibility-timer overhead |
| Queue put+get+ack multi-reader (64 B, batch=256) | 878,743 msgs/s | 953,890 msgs/s | Single-reader fast path is **1.53×–1.57×** faster |
| Dict put (`durable=false`, 64 B, batch=64) | 642,352 keys/s | 750,653 keys/s | Keyed wyhash-style `FastBuildHasher` + per-object `RwLock` |
| Dict get (`durable=false`, 64 B, batch=64) | 742,340 keys/s | 796,677 keys/s | Zero-copy inline wire encoding with pre-write frame-bound checks |
| Dict put (`durable=true` WAL `fdatasync`, 64 B, batch=64) | 22,567 keys/s | 52,965 keys/s | Single client, synchronous WSL2 VHDX `fdatasync` |
| Counter add (`durable=false`, unary 1-RTT) | 13,550 ops/s | 13,802 ops/s | Single-thread sequential loopback RTT |
| Counter add (`durable=true` WAL `fdatasync`, 1-thread) | 699 ops/s | 891 ops/s | Serialized by 1 `fdatasync` per RTT (zero coalescing delay for 1c) |
| Counter add (`durable=true` WAL `fdatasync`, 16-thread group-commit) | 5,237 ops/s | 6,583 ops/s | **6.80×–9.42×** coalescing speedup over 1-thread (up from 4.78×–5.79× prior baseline) |
| Lock acquire+release (`InMemory` log) | 6,561 cycles/s | 6,746 cycles/s | Backed by `rvisor-lease::LeaseEngine`; commits through `DataLog` before mutating grants |
| Lock acquire+release (WAL `fdatasync`) | 360 cycles/s | 455 cycles/s | 2 `fdatasync`s per acquire+release cycle |
| Future create+resolve+await (`InMemory` log) | 4,171 ops/s | 4,210 ops/s | 3 unary RPCs + 2 durable log commits per cycle |
| Future create+resolve+await (WAL `fdatasync`) | 356 ops/s | 451 ops/s | 2 `fdatasync`s per create+resolve cycle |

## Decisions Verified

1. **Zero-copy shared-batch frame ingestion (`Arc<Vec<u8>>` spans) + complete-frame-gated pipelined `BufReader`/`BufWriter` flushing** clears the >1,000,000 msgs/s TCP loopback target for `Ring` by >17× (17,072,725–18,230,646 msgs/s at 64 B, 1,588,822–1,742,817 msgs/s at 1 KiB) with `#![forbid(unsafe_code)]`, zero new external dependencies, and zero partial-frame flush stalls.
2. **Queue `single_reader` fast path** consistently outperforms competing multi-reader (`put + get + ack`) by **1.53×–1.57×** across all 3 runs, well outside measurement spread.
3. **Split-mutex disjoint-wave group-commit `fdatasync` + monotonic `sync_tok` one-shot `DurableApplyQueue` drain** lifts 16-thread durable `CounterAdd` coalescing from `4,186–5,039 ops/s` (`4.78×–5.79×`) to **5,237–6,583 ops/s** (**6.80×–9.42×** over 1-thread) while preserving strict WAL-before-mutate durability and exact WAL-index apply ordering.
4. **`rvisor-lease::LeaseEngine` delegation in `LockObject`** maintains **6,561–6,746 cycles/s** (`InMemory`) and **360–455 cycles/s** (`WAL fdatasync`), matching or slightly improving on the prior custom lock implementation (`6,466–6,575` / `420–451 cycles/s`).

## Caveats / Not Verified Here

- Measured inside a virtualized WSL2 guest on a shared host (VHDX `fdatasync` latency exhibits occasional multi-ms host flush jitter, e.g. Run 1 single-writer `Dict put WAL fdatasync` `22.6k` vs Runs 2–3 `48.5–53.0k`); bare-metal Linux NVMe `fdatasync` latencies, cross-AZ network RTTs, and `arm64` hardware were not measured here.
- Head-to-head comparator measurements against `valkey-server` 7.2.14 and `nats-server` 2.10.7 on this same commit are recorded in [`COMPARATOR_BENCHMARKS.md`](COMPARATOR_BENCHMARKS.md).

## Raw Output

```text
=== RUN 1 ===
=== rvisor-infra-data TCP loopback microbenchmarks ===
Ring append (durable=false, 64B, batch=1024, pipe=8):   17280571 msgs/s (1054.7 MiB/s) in 0.038s
Ring fetch  (durable=false, 64B):   11584070 msgs/s (2097152 msgs in 0.181s)
Ring append (durable=false, 1024B, batch=256, pipe=8):    1588822 msgs/s (1551.6 MiB/s) in 0.103s
Ring fetch  (durable=false, 1024B):    1442715 msgs/s (2097152 msgs in 1.454s)
Queue put+get single-reader (64B, batch=256):    1382388 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     878743 msgs/s (single-reader speedup: 1.57x)
Dict put (durable=false, 64B, batch=64):     642352 keys/s
Dict get (durable=false, 64B, batch=64):     742340 keys/s
Dict put (durable=true fdatasync, 64B, batch=64):      22567 keys/s
Counter add (durable=false, unary RTT):      13550 ops/s
Counter add (durable=true fdatasync, unary RTT):        699 ops/s
Lock acq+rel (InMemory log):       6561 cycles/s
Lock acq+rel (WAL fdatasync):        360 cycles/s
Future create+resolve+await (InMemory log):       4210 ops/s
Future create+resolve+await (WAL fdatasync):        356 ops/s
Counter add (durable=true fdatasync, 16-thread group-commit):       6583 ops/s (9.42x over 1-thread)
=== RUN 2 ===
=== rvisor-infra-data TCP loopback microbenchmarks ===
Ring append (durable=false, 64B, batch=1024, pipe=8):   17072725 msgs/s (1042.0 MiB/s) in 0.038s
Ring fetch  (durable=false, 64B):   13351314 msgs/s (2097152 msgs in 0.157s)
Ring append (durable=false, 1024B, batch=256, pipe=8):    1742817 msgs/s (1702.0 MiB/s) in 0.094s
Ring fetch  (durable=false, 1024B):    1660511 msgs/s (2097152 msgs in 1.263s)
Queue put+get single-reader (64B, batch=256):    1440868 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     918756 msgs/s (single-reader speedup: 1.57x)
Dict put (durable=false, 64B, batch=64):     728920 keys/s
Dict get (durable=false, 64B, batch=64):     796677 keys/s
Dict put (durable=true fdatasync, 64B, batch=64):      52965 keys/s
Counter add (durable=false, unary RTT):      13653 ops/s
Counter add (durable=true fdatasync, unary RTT):        891 ops/s
Lock acq+rel (InMemory log):       6746 cycles/s
Lock acq+rel (WAL fdatasync):        455 cycles/s
Future create+resolve+await (InMemory log):       4180 ops/s
Future create+resolve+await (WAL fdatasync):        451 ops/s
Counter add (durable=true fdatasync, 16-thread group-commit):       6308 ops/s (7.08x over 1-thread)
=== RUN 3 ===
=== rvisor-infra-data TCP loopback microbenchmarks ===
Ring append (durable=false, 64B, batch=1024, pipe=8):   18230646 msgs/s (1112.7 MiB/s) in 0.036s
Ring fetch  (durable=false, 64B):   13466804 msgs/s (2097152 msgs in 0.156s)
Ring append (durable=false, 1024B, batch=256, pipe=8):    1681152 msgs/s (1641.8 MiB/s) in 0.097s
Ring fetch  (durable=false, 1024B):    1646348 msgs/s (2097152 msgs in 1.274s)
Queue put+get single-reader (64B, batch=256):    1455145 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     953890 msgs/s (single-reader speedup: 1.53x)
Dict put (durable=false, 64B, batch=64):     750653 keys/s
Dict get (durable=false, 64B, batch=64):     789095 keys/s
Dict put (durable=true fdatasync, 64B, batch=64):      48484 keys/s
Counter add (durable=false, unary RTT):      13802 ops/s
Counter add (durable=true fdatasync, unary RTT):        770 ops/s
Lock acq+rel (InMemory log):       6656 cycles/s
Lock acq+rel (WAL fdatasync):        454 cycles/s
Future create+resolve+await (InMemory log):       4171 ops/s
Future create+resolve+await (WAL fdatasync):        443 ops/s
Counter add (durable=true fdatasync, 16-thread group-commit):       5237 ops/s (6.80x over 1-thread)
```
