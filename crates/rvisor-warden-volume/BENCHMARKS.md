# `rvisor-warden-volume` Benchmarks

Reproducible benchmarks for exclusive-lease local writes + local advisory locks vs per-transaction `SharedWrite` RPCs, V3 directory-lease batching (1,010 creates across 10 nested subdirectories) vs unbatched RPCs, and end-to-end `RingVolumeTransport` (`"RVVM"`) framed RPC round-trip latency over `rvisor-ring::RingPair`.

## Command

```sh
cargo test --release -p rvisor-warden-volume --test bench -- --ignored --nocapture --test-threads=1
```

Benchmark source: [`tests/bench.rs`](tests/bench.rs).

---

## Run Set 1 — Reusable `RingVolumeTransport` RX Buffer (`e8427a5`, 3 back-to-back runs)

- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D` (16 cores / 32 threads), 78 GiB RAM visible in guest
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`)
- **Toolchain / Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`opt-level = 3`)
- **Commit:** `e8427a5` (branch `storage-v2-warden-volume`)

### Spread Summary (3 back-to-back runs)

| Benchmark | Run 1 | Run 2 | Run 3 | RPCs |
|---|---:|---:|---:|---:|
| SQLite lock+4 KiB write+unlock (`Exclusive` loop, n=5,000) | 180.6 ns/tx (5.54 M tx/s) | 190.5 ns/tx (5.25 M tx/s) | 197.0 ns/tx (5.07 M tx/s) | 0 |
| SQLite lock+4 KiB write+unlock (`Exclusive` + close, n=5,000) | 234.2 ns/tx (4.27 M tx/s) | 252.4 ns/tx (3.96 M tx/s) | 261.6 ns/tx (3.82 M tx/s) | 2 |
| SQLite lock+4 KiB write+unlock (`SharedWrite` per-tx, n=5,000) | 6,136.7 ns/tx (163 k tx/s) | 8,303.6 ns/tx (120 k tx/s) | 9,107.8 ns/tx (110 k tx/s) | 15,000 |
| Exclusive (+close) speedup vs SharedWrite | 26.2x | 32.9x | 34.8x | 7,500x fewer |
| Dir-lease create tree (1,010 ops, 10 subdirs, cap=256) | 1,593.4 ns/op (628 k ops/s) | 2,011.3 ns/op (497 k ops/s) | 2,201.4 ns/op (454 k ops/s) | 6 |
| Unbatched create tree (1,010 ops, 10 subdirs) | 2,106.6 ns/op (475 k ops/s) | 2,605.5 ns/op (384 k ops/s) | 2,645.3 ns/op (378 k ops/s) | 1,010 |
| `RingVolumeTransport` `Getattr` RTT (`spin=1024`, n=20,000) | 956.7 ns mean / 880 ns p50 | 1,055.3 ns mean / 946 ns p50 | 1,576.9 ns mean / 1,248 ns p50 | 20,000 |
| `RingVolumeTransport` `Getattr` RTT (`spin=4096`, n=20,000) | 931.2 ns mean / 870 ns p50 | 1,567.9 ns mean / 1,449 ns p50 | 1,246.2 ns mean / 1,117 ns p50 | 20,000 |
| `RingVolumeTransport` `Getattr` RTT (`spin=8192`, n=20,000) | 953.6 ns mean / 890 ns p50 | 1,741.2 ns mean / 1,590 ns p50 | 1,614.9 ns mean / 1,439 ns p50 | 20,000 |

### Raw Output (Run 1)

```text
running 3 tests
test bench_dir_lease_1000_creates_batched_vs_unbatched ... 
=== rvisor-warden-volume Directory Create Tree (1010 ops, 10 subdirs, RingPair) ===
  dir-lease batched (cap=256) |  1593.4 ns/op |    627606 ops/s | rpcs=   6 | elapsed=0.0016s
  unbatched per-op RPC        |  2106.6 ns/op |    474705 ops/s | rpcs=1010 | elapsed=0.0021s
  speedup (dir-lease batching vs unbatched): 1.3x (RPC reduction: 1010 -> 6)
ok
test bench_exclusive_lease_local_io_vs_shared_write_rpc ... 
=== rvisor-warden-volume SQLite-Style Lock+Write+Unlock (4 KiB, n=5000, RingPair) ===
  exclusive-lease (loop)  |    180.6 ns/tx |   5537976 tx/s | rpcs=    0 | elapsed=0.0009s
  exclusive-lease (+close)|    234.2 ns/tx |   4269611 tx/s | rpcs=    2 | elapsed=0.0012s
  shared-write (per-tx)   |   6136.7 ns/tx |    162955 tx/s | rpcs=15000 | elapsed=0.0307s
  speedup (exclusive+close vs shared-write): 26.2x
ok
test bench_ring_volume_rpc_rtt ... 
=== rvisor-warden-volume RingVolumeTransport Getattr RTT (n=20000) ===
  RingVolumeTransport (spin=1024) | mean=  956.7 ns | p50=   880 ns | p95=  1030 ns | p99=  3009 ns |   1021249 rpcs/s
  RingVolumeTransport (spin=4096) | mean=  931.2 ns | p50=   870 ns | p95=   960 ns | p99=  2858 ns |   1049448 rpcs/s
  RingVolumeTransport (spin=8192) | mean=  953.6 ns | p50=   890 ns | p95=   950 ns | p99=  2908 ns |   1025131 rpcs/s
ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s
```

### Raw Output (Run 2)

```text
running 3 tests
test bench_dir_lease_1000_creates_batched_vs_unbatched ... 
=== rvisor-warden-volume Directory Create Tree (1010 ops, 10 subdirs, RingPair) ===
  dir-lease batched (cap=256) |  2011.3 ns/op |    497197 ops/s | rpcs=   6 | elapsed=0.0020s
  unbatched per-op RPC        |  2605.5 ns/op |    383810 ops/s | rpcs=1010 | elapsed=0.0026s
  speedup (dir-lease batching vs unbatched): 1.3x (RPC reduction: 1010 -> 6)
ok
test bench_exclusive_lease_local_io_vs_shared_write_rpc ... 
=== rvisor-warden-volume SQLite-Style Lock+Write+Unlock (4 KiB, n=5000, RingPair) ===
  exclusive-lease (loop)  |    190.5 ns/tx |   5248870 tx/s | rpcs=    0 | elapsed=0.0010s
  exclusive-lease (+close)|    252.4 ns/tx |   3962728 tx/s | rpcs=    2 | elapsed=0.0013s
  shared-write (per-tx)   |   8303.6 ns/tx |    120430 tx/s | rpcs=15000 | elapsed=0.0415s
  speedup (exclusive+close vs shared-write): 32.9x
ok
test bench_ring_volume_rpc_rtt ... 
=== rvisor-warden-volume RingVolumeTransport Getattr RTT (n=20000) ===
  RingVolumeTransport (spin=1024) | mean= 1055.3 ns | p50=   946 ns | p95=  1127 ns | p99=  3230 ns |    927376 rpcs/s
  RingVolumeTransport (spin=4096) | mean= 1567.9 ns | p50=  1449 ns | p95=  1881 ns | p99=  3995 ns |    628567 rpcs/s
  RingVolumeTransport (spin=8192) | mean= 1741.2 ns | p50=  1590 ns | p95=  2022 ns | p99=  4488 ns |    566278 rpcs/s
ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.14s
```

### Raw Output (Run 3)

```text
running 3 tests
test bench_dir_lease_1000_creates_batched_vs_unbatched ... 
=== rvisor-warden-volume Directory Create Tree (1010 ops, 10 subdirs, RingPair) ===
  dir-lease batched (cap=256) |  2201.4 ns/op |    454255 ops/s | rpcs=   6 | elapsed=0.0022s
  unbatched per-op RPC        |  2645.3 ns/op |    378033 ops/s | rpcs=1010 | elapsed=0.0027s
  speedup (dir-lease batching vs unbatched): 1.2x (RPC reduction: 1010 -> 6)
ok
test bench_exclusive_lease_local_io_vs_shared_write_rpc ... 
=== rvisor-warden-volume SQLite-Style Lock+Write+Unlock (4 KiB, n=5000, RingPair) ===
  exclusive-lease (loop)  |    197.0 ns/tx |   5074921 tx/s | rpcs=    0 | elapsed=0.0010s
  exclusive-lease (+close)|    261.6 ns/tx |   3822627 tx/s | rpcs=    2 | elapsed=0.0013s
  shared-write (per-tx)   |   9107.8 ns/tx |    109795 tx/s | rpcs=15000 | elapsed=0.0455s
  speedup (exclusive+close vs shared-write): 34.8x
ok
test bench_ring_volume_rpc_rtt ... 
=== rvisor-warden-volume RingVolumeTransport Getattr RTT (n=20000) ===
  RingVolumeTransport (spin=1024) | mean= 1576.9 ns | p50=  1248 ns | p95=  2153 ns | p99=  5576 ns |    624355 rpcs/s
  RingVolumeTransport (spin=4096) | mean= 1246.2 ns | p50=  1117 ns | p95=  1630 ns | p99=  3644 ns |    787378 rpcs/s
  RingVolumeTransport (spin=8192) | mean= 1614.9 ns | p50=  1439 ns | p95=  1972 ns | p99=  4257 ns |    610334 rpcs/s
ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.15s
```

---

## Baseline Run 0 — Prior to Reusable RX Buffer (`83d034c`)

Same machine, OS, kernel, and toolchain, before moving the receive scratch buffer into `RxHalf` inside `RingVolumeTransport`:

```text
=== rvisor-warden-volume Directory Create Tree (1010 ops, 10 subdirs, RingPair) ===
  dir-lease batched (cap=256) |  1744.7 ns/op |    573164 ops/s | rpcs=   6 | elapsed=0.0018s
  unbatched per-op RPC        | 56973.7 ns/op |     17552 ops/s | rpcs=1010 | elapsed=0.0575s
  speedup (dir-lease batching vs unbatched): 32.7x (RPC reduction: 1010 -> 6)
=== rvisor-warden-volume SQLite-Style Lock+Write+Unlock (4 KiB, n=5000, RingPair) ===
  exclusive-lease (loop)  |    179.7 ns/tx |   5563412 tx/s | rpcs=    0 | elapsed=0.0009s
  exclusive-lease (+close)|    265.0 ns/tx |   3773611 tx/s | rpcs=    2 | elapsed=0.0013s
  shared-write (per-tx)   | 232249.4 ns/tx |      4306 tx/s | rpcs=15000 | elapsed=1.1612s
  speedup (exclusive+close vs shared-write): 876.4x
=== rvisor-warden-volume RingVolumeTransport Getattr RTT (n=20000) ===
  RingVolumeTransport (RVVM) | mean=40799.5 ns | p50= 56218 ns | p95= 77302 ns | p99=101575 ns |     24465 rpcs/s
```

---

## Decisions Settled

1. **Reusable RX scratch buffer in `RingVolumeTransport` (`RxHalf::recv_buf`):** Eliminating per-RPC `Vec::new()` allocation kept the ring peer inside its adaptive spin window instead of falling through to `eventfd` wakeup, reducing framed `"RVVM"` `Getattr` RTT from **~40.8 µs** to **0.93–1.58 µs** (~624k–1.05M RPCs/s).
2. **Local advisory byte-range locking + 4 KiB dirty overlay under `Exclusive` lease:** Delivers **180–197 ns/tx** (**5.07–5.54M tx/s**, **0 RPCs**) for uncontended SQLite-style lock+write+unlock loops (**26–35× faster** and **7,500× fewer RPCs** than per-transaction `SharedWrite` RPCs even over a sub-microsecond local loopback ring).
3. **V3 directory lease batching (`max_batch_ops = 256`):** Reduces 1,010 file/subdir creations from **1,010 RPCs to 6 RPCs** (**168× RPC reduction**), delivering **454–628k creates/s** locally and eliminating per-file network RTTs against a remote replicated volume service.
4. **Ring `spin_iters` tuning:** Across 3 runs on WSL2, `spin=1024`, `spin=4096`, and `spin=8192` show overlapping spreads (`0.93–1.74 µs`), so no override above `rvisor-ring`'s `DEFAULT_SPIN_ITERS = 1024` is needed yet.

## Not Measured on This Host

- Bare-metal Linux or `arm64` Linux (measured under WSL2 `x86_64`).
- End-to-end network RTT against a multi-node Raft-replicated `rvisor-infra-volume` cluster and S3 blob upload latency (this benchmark uses an in-memory relay backend over a real `rvisor-ring::RingPair`).
- Multi-process cross-sandbox contention and full SQLite guest workloads (pending `rvisor-worker-pager` relay V8 and kernel VFS integration).
