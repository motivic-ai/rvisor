# `rvisor-infra-data` Benchmarks

## Environment

- **Commit:** `f387bf01fa62bec4aa64b402ee0b3265f0092384`
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `--release` (`opt-level = 3`)
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86_64), Linux 6.18.58.1-microsoft-standard-WSL2 (virtualized WSL2 guest; shared host)
- **Command:**
  ```sh
  cargo test --release -p rvisor-infra-data --test bench -- --ignored --nocapture --test-threads=1
  ```

## Summary (3 back-to-back runs over TCP loopback `127.0.0.1`)

| Benchmark | Min | Max | Notes |
|---|---:|---:|---|
| Ring append (`durable=false`, 64 B, batch=1024, pipe=8) | 18,987,123 msgs/s | 19,361,048 msgs/s | 1,158.9–1,181.7 MiB/s (>18× the 1M msgs/s target) |
| Ring fetch (`durable=false`, 64 B) | 13,745,700 msgs/s | 13,944,728 msgs/s | 2,097,152 msgs fetched per run |
| Ring append (`durable=false`, 1024 B, batch=256, pipe=8) | 1,724,153 msgs/s | 1,754,866 msgs/s | 1,683.7–1,713.7 MiB/s |
| Ring fetch (`durable=false`, 1024 B) | 1,679,923 msgs/s | 1,725,140 msgs/s | 2,097,152 msgs fetched per run |
| Queue put+get single-reader (64 B, batch=256) | 1,432,881 msgs/s | 1,457,479 msgs/s | Zero claim-map / visibility-timer overhead |
| Queue put+get+ack multi-reader (64 B, batch=256) | 911,080 msgs/s | 933,618 msgs/s | Single-reader fast path is **1.56×–1.60×** faster |
| Dict put (`durable=false`, 64 B, batch=64) | 736,656 keys/s | 746,424 keys/s | Keyed wyhash-style `FastBuildHasher` + per-object `RwLock` |
| Dict get (`durable=false`, 64 B, batch=64) | 783,746 keys/s | 799,562 keys/s | Zero-copy inline wire encoding with pre-write frame-bound checks |
| Dict put (`durable=true` WAL `fdatasync`, 64 B, batch=64) | 44,479 keys/s | 53,591 keys/s | Single client, synchronous WSL2 VHDX `fdatasync` |
| Counter add (`durable=false`, unary 1-RTT) | 13,096 ops/s | 13,396 ops/s | Single-thread sequential loopback RTT |
| Counter add (`durable=true` WAL `fdatasync`, 1-thread) | 843 ops/s | 876 ops/s | Serialized by 1 `fdatasync` per RTT |
| Counter add (`durable=true` WAL `fdatasync`, 16-thread group-commit) | 4,186 ops/s | 5,039 ops/s | **4.78×–5.79×** coalescing speedup over 1-thread (WAL-before-mutate + ordered post-fsync apply) |
| Lock acquire+release (`InMemory` log) | 6,466 cycles/s | 6,575 cycles/s | Always commits through `DataLog` before mutating grants |
| Lock acquire+release (WAL `fdatasync`) | 420 cycles/s | 451 cycles/s | 2 `fdatasync`s per acquire+release cycle |
| Future create+resolve+await (`InMemory` log) | 3,975 ops/s | 4,220 ops/s | 3 unary RPCs + 2 durable log commits per cycle |
| Future create+resolve+await (WAL `fdatasync`) | 412 ops/s | 434 ops/s | 2 `fdatasync`s per create+resolve cycle |

## Decisions Verified

1. **Zero-copy shared-batch frame ingestion (`Arc<Vec<u8>>` spans) + complete-frame-gated pipelined `BufReader`/`BufWriter` flushing** clears the >1,000,000 msgs/s TCP loopback target for `Ring` by >18× (18.99–19.36M msgs/s at 64 B, 1.72–1.75M msgs/s at 1 KiB) with `#![forbid(unsafe_code)]`, zero new external dependencies, and zero partial-frame flush stalls.
2. **Queue `single_reader` fast path** consistently outperforms competing multi-reader (`put + get + ack`) by **1.56×–1.60×** across all 3 runs, well outside measurement spread.
3. **Dedicated group-commit `fdatasync` WAL thread paired with ordered post-fsync apply** coalesces 16 concurrent durable writers on the same object for a **4.78×–5.79×** throughput speedup over serial single-writer `fdatasync` while preserving strict WAL-before-mutate durability and exact WAL-index apply ordering.

## Caveats / Not Verified Here

- Measured inside a virtualized WSL2 guest on a shared host; bare-metal Linux `fdatasync` latencies on dedicated NVMe, cross-AZ network RTTs, and third-party comparator columns (Valkey, Redpanda/NATS JetStream) were not run in this environment.

## Raw Output

```text
=== RUN 1 ===
=== rvisor-infra-data TCP loopback microbenchmarks ===
Ring append (durable=false, 64B, batch=1024, pipe=8):   19114686 msgs/s (1166.7 MiB/s) in 0.034s
Ring fetch  (durable=false, 64B):   13944728 msgs/s (2097152 msgs in 0.150s)
Ring append (durable=false, 1024B, batch=256, pipe=8):    1724153 msgs/s (1683.7 MiB/s) in 0.095s
Ring fetch  (durable=false, 1024B):    1725140 msgs/s (2097152 msgs in 1.216s)
Queue put+get single-reader (64B, batch=256):    1457479 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     933618 msgs/s (single-reader speedup: 1.56x)
Dict put (durable=false, 64B, batch=64):     744145 keys/s
Dict get (durable=false, 64B, batch=64):     783746 keys/s
Dict put (durable=true fdatasync, 64B, batch=64):      48571 keys/s
Counter add (durable=false, unary RTT):      13396 ops/s
Counter add (durable=true fdatasync, unary RTT):        843 ops/s
Lock acq+rel (InMemory log):       6466 cycles/s
Lock acq+rel (WAL fdatasync):        425 cycles/s
Future create+resolve+await (InMemory log):       3975 ops/s
Future create+resolve+await (WAL fdatasync):        412 ops/s
Counter add (durable=true fdatasync, 16-thread group-commit):       4418 ops/s (5.24x over 1-thread)
=== RUN 2 ===
=== rvisor-infra-data TCP loopback microbenchmarks ===
Ring append (durable=false, 64B, batch=1024, pipe=8):   18987123 msgs/s (1158.9 MiB/s) in 0.035s
Ring fetch  (durable=false, 64B):   13745700 msgs/s (2097152 msgs in 0.153s)
Ring append (durable=false, 1024B, batch=256, pipe=8):    1754866 msgs/s (1713.7 MiB/s) in 0.093s
Ring fetch  (durable=false, 1024B):    1679923 msgs/s (2097152 msgs in 1.248s)
Queue put+get single-reader (64B, batch=256):    1432881 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     920223 msgs/s (single-reader speedup: 1.56x)
Dict put (durable=false, 64B, batch=64):     746424 keys/s
Dict get (durable=false, 64B, batch=64):     793222 keys/s
Dict put (durable=true fdatasync, 64B, batch=64):      53591 keys/s
Counter add (durable=false, unary RTT):      13256 ops/s
Counter add (durable=true fdatasync, unary RTT):        870 ops/s
Lock acq+rel (InMemory log):       6504 cycles/s
Lock acq+rel (WAL fdatasync):        420 cycles/s
Future create+resolve+await (InMemory log):       4137 ops/s
Future create+resolve+await (WAL fdatasync):        430 ops/s
Counter add (durable=true fdatasync, 16-thread group-commit):       5039 ops/s (5.79x over 1-thread)
=== RUN 3 ===
=== rvisor-infra-data TCP loopback microbenchmarks ===
Ring append (durable=false, 64B, batch=1024, pipe=8):   19361048 msgs/s (1181.7 MiB/s) in 0.034s
Ring fetch  (durable=false, 64B):   13844085 msgs/s (2097152 msgs in 0.151s)
Ring append (durable=false, 1024B, batch=256, pipe=8):    1747415 msgs/s (1706.5 MiB/s) in 0.094s
Ring fetch  (durable=false, 1024B):    1709125 msgs/s (2097152 msgs in 1.227s)
Queue put+get single-reader (64B, batch=256):    1457188 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     911080 msgs/s (single-reader speedup: 1.60x)
Dict put (durable=false, 64B, batch=64):     736656 keys/s
Dict get (durable=false, 64B, batch=64):     799562 keys/s
Dict put (durable=true fdatasync, 64B, batch=64):      44479 keys/s
Counter add (durable=false, unary RTT):      13096 ops/s
Counter add (durable=true fdatasync, unary RTT):        876 ops/s
Lock acq+rel (InMemory log):       6575 cycles/s
Lock acq+rel (WAL fdatasync):        451 cycles/s
Future create+resolve+await (InMemory log):       4220 ops/s
Future create+resolve+await (WAL fdatasync):        434 ops/s
Counter add (durable=true fdatasync, 16-thread group-commit):       4186 ops/s (4.78x over 1-thread)
```
