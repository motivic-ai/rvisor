# `rvisor-infra-data` Benchmarks

## Environment

- **Commit:** `e0c27776d06db09ee3595942ea1622a9c8a48a24`
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `--release` (`opt-level = 3`)
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86_64), Linux 6.18.58.1-microsoft-standard-WSL2 (virtualized WSL2 guest; shared host)
- **Command:**
  ```sh
  cargo test --release -p rvisor-infra-data --test bench -- --nocapture --test-threads=1
  ```

## Summary (3 back-to-back runs over TCP loopback `127.0.0.1`)

| Benchmark | Min | Max | Notes |
|---|---:|---:|---|
| Ring append (`durable=false`, 64 B, batch=1024, pipe=8) | 13,524,618 msgs/s | 18,528,753 msgs/s | 825.5–1,130.9 MiB/s (>13× the 1M msgs/s target) |
| Ring fetch (`durable=false`, 64 B) | 10,182,968 msgs/s | 12,732,513 msgs/s | 2,097,152 msgs fetched per run |
| Ring append (`durable=false`, 1024 B, batch=256, pipe=8) | 1,213,552 msgs/s | 1,932,248 msgs/s | 1,185.1–1,887.0 MiB/s |
| Ring fetch (`durable=false`, 1024 B) | 1,131,118 msgs/s | 1,573,355 msgs/s | 2,097,152 msgs fetched per run |
| Queue put+get single-reader (64 B, batch=256) | 1,171,405 msgs/s | 1,373,947 msgs/s | Zero claim-map / visibility-timer overhead |
| Queue put+get+ack multi-reader (64 B, batch=256) | 730,754 msgs/s | 890,272 msgs/s | Single-reader fast path is **1.54×–1.62×** faster |
| Dict put (`durable=false`, 64 B, batch=64) | 613,729 keys/s | 694,918 keys/s | Keyed wyhash-style `FastBuildHasher` + per-object `RwLock` |
| Dict get (`durable=false`, 64 B, batch=64) | 620,502 keys/s | 749,887 keys/s | Zero-copy inline wire encoding |
| Dict put (`durable=true` WAL `fdatasync`, 64 B, batch=64) | 18,105 keys/s | 44,546 keys/s | Single client, synchronous WSL2 VHDX `fdatasync` |
| Counter add (`durable=false`, unary 1-RTT) | 11,827 ops/s | 13,091 ops/s | Single-thread sequential loopback RTT |
| Counter add (`durable=true` WAL `fdatasync`, 1-thread) | 422 ops/s | 808 ops/s | Serialized by 1 `fdatasync` per RTT |
| Counter add (`durable=true` WAL `fdatasync`, 16-thread group-commit) | 3,485 ops/s | 4,558 ops/s | **5.32×–8.26×** coalescing speedup over 1-thread |
| Lock acquire+release (`InMemory` log) | 5,885 cycles/s | 20,949 cycles/s | Always commits through `DataLog` |
| Lock acquire+release (WAL `fdatasync`) | 168 cycles/s | 408 cycles/s | 2 `fdatasync`s per acquire+release cycle |
| Future create+resolve+await (`InMemory` log) | 3,294 ops/s | 15,604 ops/s | 3 unary RPCs + 2 durable log commits per cycle |
| Future create+resolve+await (WAL `fdatasync`) | 303 ops/s | 397 ops/s | 2 `fdatasync`s per create+resolve cycle |

## Decisions Verified

1. **Zero-copy shared-batch frame ingestion (`Arc<Vec<u8>>` spans) + smart pipelined `BufReader`/`BufWriter` flushing** cleanly clears the >1,000,000 msgs/s TCP loopback target for `Ring` by >13× (13.5–18.5M msgs/s at 64 B, 1.2–1.9M msgs/s at 1 KiB) with `#![forbid(unsafe_code)]` and zero new external dependencies.
2. **Queue `single_reader` fast path** consistently outperforms competing multi-reader (`put + get + ack`) by **1.54×–1.62×** across all 3 runs, well outside measurement spread.
3. **Dedicated group-commit `fdatasync` WAL thread** coalesces 16 concurrent durable writers for a **5.32×–8.26×** throughput speedup over serial single-writer `fdatasync`.

## Caveats / Not Verified Here

- Measured inside a virtualized WSL2 guest on a shared host; bare-metal Linux `fdatasync` latencies on dedicated NVMe, cross-AZ network RTTs, and third-party comparator columns (Valkey, Redpanda/NATS JetStream) were not run in this environment.

## Raw Output

```text
=== RUN 1 ===
=== rvisor-infra-data TCP loopback microbenchmarks ===
Ring append (durable=false, 64B, batch=1024, pipe=8):   18528753 msgs/s (1130.9 MiB/s) in 0.035s
Ring fetch  (durable=false, 64B):   12732513 msgs/s (2097152 msgs in 0.165s)
Ring append (durable=false, 1024B, batch=256, pipe=8):    1932248 msgs/s (1887.0 MiB/s) in 0.085s
Ring fetch  (durable=false, 1024B):    1573355 msgs/s (2097152 msgs in 1.333s)
Queue put+get single-reader (64B, batch=256):    1373947 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     890272 msgs/s (single-reader speedup: 1.54x)
Dict put (durable=false, 64B, batch=64):     694918 keys/s
Dict get (durable=false, 64B, batch=64):     749887 keys/s
Dict put (durable=true fdatasync, 64B, batch=64):      32294 keys/s
Counter add (durable=false, unary RTT):      13091 ops/s
Counter add (durable=true fdatasync, unary RTT):        671 ops/s
Lock acq+rel (InMemory log):       6210 cycles/s
Lock acq+rel (WAL fdatasync):        336 cycles/s
Future create+resolve+await (InMemory log):       3294 ops/s
Future create+resolve+await (WAL fdatasync):        303 ops/s
Counter add (durable=true fdatasync, 16-thread group-commit):       3573 ops/s (5.32x over 1-thread)
=== RUN 2 ===
=== rvisor-infra-data TCP loopback microbenchmarks ===
Ring append (durable=false, 64B, batch=1024, pipe=8):   16874720 msgs/s (1030.0 MiB/s) in 0.039s
Ring fetch  (durable=false, 64B):   10182968 msgs/s (2097152 msgs in 0.206s)
Ring append (durable=false, 1024B, batch=256, pipe=8):    1797307 msgs/s (1755.2 MiB/s) in 0.091s
Ring fetch  (durable=false, 1024B):    1228417 msgs/s (2097152 msgs in 1.707s)
Queue put+get single-reader (64B, batch=256):    1296959 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     800402 msgs/s (single-reader speedup: 1.62x)
Dict put (durable=false, 64B, batch=64):     649578 keys/s
Dict get (durable=false, 64B, batch=64):     694682 keys/s
Dict put (durable=true fdatasync, 64B, batch=64):      44546 keys/s
Counter add (durable=false, unary RTT):      11832 ops/s
Counter add (durable=true fdatasync, unary RTT):        422 ops/s
Lock acq+rel (InMemory log):      20949 cycles/s
Lock acq+rel (WAL fdatasync):        168 cycles/s
Future create+resolve+await (InMemory log):      15604 ops/s
Future create+resolve+await (WAL fdatasync):        352 ops/s
Counter add (durable=true fdatasync, 16-thread group-commit):       3485 ops/s (8.26x over 1-thread)
=== RUN 3 ===
=== rvisor-infra-data TCP loopback microbenchmarks ===
Ring append (durable=false, 64B, batch=1024, pipe=8):   13524618 msgs/s (825.5 MiB/s) in 0.048s
Ring fetch  (durable=false, 64B):   10673492 msgs/s (2097152 msgs in 0.196s)
Ring append (durable=false, 1024B, batch=256, pipe=8):    1213552 msgs/s (1185.1 MiB/s) in 0.135s
Ring fetch  (durable=false, 1024B):    1131118 msgs/s (2097152 msgs in 1.854s)
Queue put+get single-reader (64B, batch=256):    1171405 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     730754 msgs/s (single-reader speedup: 1.60x)
Dict put (durable=false, 64B, batch=64):     613729 keys/s
Dict get (durable=false, 64B, batch=64):     620502 keys/s
Dict put (durable=true fdatasync, 64B, batch=64):      18105 keys/s
Counter add (durable=false, unary RTT):      11827 ops/s
Counter add (durable=true fdatasync, unary RTT):        808 ops/s
Lock acq+rel (InMemory log):       5885 cycles/s
Lock acq+rel (WAL fdatasync):        408 cycles/s
Future create+resolve+await (InMemory log):       3732 ops/s
Future create+resolve+await (WAL fdatasync):        397 ops/s
Counter add (durable=true fdatasync, 16-thread group-commit):       4558 ops/s (5.64x over 1-thread)
```
