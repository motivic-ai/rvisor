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

---

## M9 V7 — End-to-End Shared Volume Stack Comparator

Compares the full shipping shared-volume stack — `SharedVolumeMount` (`rvisor-warden-volume`) -> `RingVolumeTransport` (`rvisor-ring::RingPair`) -> `SocketVolumeRelayBackend` (`rvisor-worker-pager`) -> real TCP `VolumeServer` (`rvisor-infra-volume`) backed by durable `LocalWalVolumeLog` + `LocalDirStore` (`rvisor-blob`) — in the same invocation (3 interleaved trials) against the local host POSIX filesystem (both with `sync_data` and unfsynced page-cache I/O) and an optional NFS mount (`RVISOR_NFS_BENCH_DIR`).

### Command

```sh
cargo test --release -p rvisor-infra-volume --test v7_workload_bench -- --ignored --nocapture --test-threads=1
```

Benchmark source: [`../rvisor-infra-volume/tests/v7_workload_bench.rs`](../rvisor-infra-volume/tests/v7_workload_bench.rs).

### Environment

- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D` (16 cores / 32 threads), 78 GiB RAM visible in guest
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`)
- **Toolchain / Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`opt-level = 3`)
- **Branch / Base Commit:** `storage-v7-volume-bench` (branched from `a212495c`)

### Spread Summary (3 Interleaved Trials)

#### Workload 1 — SQLite Rollback-Journal Transactions (`n = 200`, 4 KiB page + 4 KiB journal + lock cycle + `fsync` + unlink)

| Column | Median Elapsed | Min–Max Spread | Median Latency | Median Throughput | RPCs |
|---|---:|---:|---:|---:|---:|
| `Local POSIX (sync_data)` | 0.3652 s | 0.3355–0.3746 s | 1.826 ms/tx | 547.7 tx/s | — |
| `Local POSIX (no fsync)` | 0.0069 s | 0.0064–0.0070 s | 0.034 ms/tx | 29,067.2 tx/s | — |
| `SharedVolume (Exclusive + dir-lease)` | 0.6290 s | 0.6093–0.6723 s | 3.145 ms/tx | 318.0 tx/s | 401 (2.0/tx) |
| `SharedVolume (SharedWrite / unbatched)` | 3.3766 s | 3.2786–3.4714 s | 16.883 ms/tx | 59.2 tx/s | 2,601 (13.0/tx) |
| `NFS (RVISOR_NFS_BENCH_DIR)` | skipped | — | — | — | — |

#### Workload 2 — Small-File Tree Unpack (`1,000 × 2 KiB` files across `20` directories)

| Column | Median Elapsed | Min–Max Spread | Median Latency | Median Throughput | RPCs |
|---|---:|---:|---:|---:|---:|
| `Local POSIX (sync_data)` | 1.2984 s | 1.2127–1.6343 s | 1,298.4 µs/file | 770.2 files/s | — |
| `Local POSIX (no fsync)` | 0.0391 s | 0.0360–0.0437 s | 39.1 µs/file | 25,570.2 files/s | — |
| `SharedVolume (Exclusive + dir-lease)` | 0.0985 s | 0.0967–0.1353 s | 98.5 µs/file | 10,154.8 files/s | 12 (0.01/file) |
| `SharedVolume (SharedWrite / unbatched)` | 5.9168 s | 5.8154–9.0492 s | 5,916.8 µs/file | 169.0 files/s | 4,020 (4.02/file) |
| `NFS (RVISOR_NFS_BENCH_DIR)` | skipped | — | — | — | — |

#### Workload 3 — Close-to-Open Cross-Client Handoff Latency (`50` rounds × `4 KiB`)

| Column | Median p50 | p50 Spread | Median p95 | Median Max | Median Mean | RPCs |
|---|---:|---:|---:|---:|---:|---:|
| `Local POSIX (sync_data)` | 1,240.7 µs | 1,221.4–1,265.9 µs | 2,067.4 µs | 4,580.8 µs | 1,464.9 µs | — |
| `Local POSIX (no fsync)` | 192.1 µs | 188.7–196.2 µs | 260.6 µs | 277.5 µs | 189.0 µs | — |
| `SharedVolume (Exclusive c2o)` | 4,196.2 µs | 4,083.8–4,281.0 µs | 4,961.2 µs | 5,435.2 µs | 4,208.8 µs | 200 (4.0/round) |
| `SharedVolume (Active recall+flush)` | 7,767.7 µs | 7,559.8–10,425.0 µs | 9,537.7 µs | 10,761.1 µs | 7,932.1 µs | 401 (8.0/round) |
| `NFS (RVISOR_NFS_BENCH_DIR)` | skipped | — | — | — | — | — |

### Raw Output

```text
running 1 test
test bench_v7_shared_volume_vs_local_posix ... 
==========================================================================================
M9 V7 End-to-End Shared Volume Stack Comparator (3 interleaved trials)
Stack: SharedVolumeMount -> RingVolumeTransport -> SocketVolumeRelayBackend -> TCP VolumeServer(LocalWalVolumeLog + LocalDirStore)
==========================================================================================

--- Workload 1: SQLite Rollback-Journal Transactions (n=200 txs, 4 KiB page + 4 KiB journal + lock cycle + fsync + unlink) ---
  Local POSIX (sync_data)                | med= 0.3652s [0.3355..0.3746s] |   1.826 ms/tx |    547.7 tx/s | rpcs=    -
  Local POSIX (no fsync)                 | med= 0.0069s [0.0064..0.0070s] |   0.034 ms/tx |  29067.2 tx/s | rpcs=    -
  SharedVolume (Exclusive + dir-lease)   | med= 0.6290s [0.6093..0.6723s] |   3.145 ms/tx |    318.0 tx/s | rpcs=  401 (2.0/tx)
  SharedVolume (SharedWrite / unbatched) | med= 3.3766s [3.2786..3.4714s] |  16.883 ms/tx |     59.2 tx/s | rpcs= 2601 (13.0/tx)
  NFS (RVISOR_NFS_BENCH_DIR)             | skipped (RVISOR_NFS_BENCH_DIR unset)

--- Workload 2: Small-File Tree Unpack (1000 x 2048 B files across 20 dirs) ---
  Local POSIX (sync_data)                | med= 1.2984s [1.2127..1.6343s] |  1298.4 us/file |    770.2 files/s | rpcs=    -
  Local POSIX (no fsync)                 | med= 0.0391s [0.0360..0.0437s] |    39.1 us/file |  25570.2 files/s | rpcs=    -
  SharedVolume (Exclusive + dir-lease)   | med= 0.0985s [0.0967..0.1353s] |    98.5 us/file |  10154.8 files/s | rpcs=   12 (0.01/file)
  SharedVolume (SharedWrite / unbatched) | med= 5.9168s [5.8154..9.0492s] |  5916.8 us/file |    169.0 files/s | rpcs= 4020 (4.02/file)
  NFS (RVISOR_NFS_BENCH_DIR)             | skipped (RVISOR_NFS_BENCH_DIR unset)

--- Workload 3: Close-to-Open Cross-Client Handoff Latency (50 rounds x 4 KiB) ---
  Local POSIX (sync_data)                | p50= 1240.7 us [1221.4..1265.9] | p95= 2067.4 us | max= 4580.8 us | mean= 1464.9 us | rpcs=   -
  Local POSIX (no fsync)                 | p50=  192.1 us [188.7..196.2] | p95=  260.6 us | max=  277.5 us | mean=  189.0 us | rpcs=   -
  SharedVolume (Exclusive c2o)           | p50= 4196.2 us [4083.8..4281.0] | p95= 4961.2 us | max= 5435.2 us | mean= 4208.8 us | rpcs= 200 (4.0/round)
  SharedVolume (Active recall+flush)     | p50= 7767.7 us [7559.8..10425.0] | p95= 9537.7 us | max=10761.1 us | mean= 7932.1 us | rpcs= 401 (8.0/round)
  NFS (RVISOR_NFS_BENCH_DIR)             | skipped (RVISOR_NFS_BENCH_DIR unset)
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out; finished in 41.43s
```

### Findings & Decisions

1. **SQLite rollback-journal durability (`Exclusive + dir-lease` vs `SharedWrite` and local POSIX):** Under `Exclusive` lease + directory-lease batching, all 6 POSIX lock/unlock operations per transaction execute locally (`0` lock RPCs) and journal creation/unlink stays batched, reducing total RPCs from **2,601 (13.0/tx)** to **401 (2.0/tx)** and speeding up durable end-to-end transactions by **5.37×** (`318.0 tx/s` vs `59.2 tx/s`). Even with full `RingPair` + `SocketVolumeRelayBackend` + TCP `VolumeServer` + durable `LocalWalVolumeLog` + `LocalDirStore`, `Exclusive + dir-lease` is within **1.72×** of local POSIX `sync_data` (`547.7 tx/s`).
2. **Small-file tree unpack (`1,000 × 2 KiB` files across `20` dirs):** V3 directory-lease batching (`max_batch_ops = 256`) collapses **4,020 RPCs** down to **12 RPCs** (**335× RPC reduction**), delivering **10,154.8 files/s** (**60.1× faster** than unbatched `SharedWrite`, **13.2× faster** than per-file `sync_data` local POSIX, and within **2.52×** of unfsynced local page-cache POSIX).
3. **Close-to-open & active-recall cross-client handoff:** Clean close-to-open handoff (`Exclusive c2o`, 4 RPCs/round including durable WAL append + content-addressed blob write) completes in **4.20 ms p50** (`4.96 ms p95`), while active-lease recall + flush + takeover (`Active recall+flush`, 8 RPCs/round) completes in **7.77 ms p50** (`9.54 ms p95`).

### Not Measured in V7 Run

- **Bare-metal NVMe:** Measured on WSL2 virtualized storage (`6.18.58.1-microsoft-standard-WSL2`), where per-`sync_data` latency reflects the virtualized host disk path rather than bare-metal NVMe.
- **Real NFS mount:** `RVISOR_NFS_BENCH_DIR` was unset on this host; the NFS column was skipped rather than fabricated.
- **`arm64` Linux:** Measured on `x86_64` only.
- **Multi-host network RTT & Raft consensus replication:** `VolumeServer` ran over loopback TCP (`127.0.0.1`) backed by single-node `LocalWalVolumeLog` and `LocalDirStore`, without cross-AZ network RTT, multi-node Raft quorum latency, or remote object-store (S3) upload latency.
