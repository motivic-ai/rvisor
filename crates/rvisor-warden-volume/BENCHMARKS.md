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
4. **Ring `spin_iters` tuning:** Across 3 runs on WSL2, `spin=1024`, `spin=4096`, and `spin=8192` show overlapping spreads (`0.93–1.74 µs`), so nothing above `1024` is needed. Correction: `rvisor-ring`'s `DEFAULT_SPIN_ITERS` is `128`, not `1024` as this line said, and `128` was not one of the settings compared here; the Volume transport runs at that default (see the spin policy section of `crates/rvisor-ring/BENCHMARKS.md`).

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


---

## M9 V7 — Guest-VFS `VolumeFs` vs `ExtentFs` Comparator (`ffd02cf4`)

Compares guest POSIX VFS syscalls (`open`, `write`, `pwrite`, `read`, `pread`, `fstat`, `stat`, `mkdir`, `readdir`, `unlink`, `close`) driven through `rvisor_kernel_fs::Vfs` side-by-side in the same invocation across 3 interleaved trials:

- **`ExtentFs (local overlay)`:** Local ephemeral in-memory overlay (`ExtentFs::new_standalone` over an empty `MemoryImageSource`) mounted at `/mnt` inside `rvisor_kernel_fs::Vfs`.
- **`VolumeFs (dir-lease, reval=off)`:** `VolumeFs` (`VolumeFsConfig::default().with_revalidate_dentries(false)`) over `SharedVolumeMount` (`VolumeFsyncMode::RemoteDurable`, root dir-lease) -> `RingVolumeTransport` (`RingPair`) -> `RingVolumePeer` (in-process metadata service) + durable content-addressed `LocalDirStore` (`rvisor-blob`).
- **`VolumeFs (dir-lease, reval=on)`:** Same stack with default `VolumeFsConfig::default()` (`revalidate_dentries = true` for multi-client coherence) and a root dir-lease.
- **`VolumeFs (unbatched, reval=on)`:** Same stack with default `VolumeFsConfig::default()` and no directory lease.

### Command

```sh
cargo test --release -p rvisor-warden-volume --test vfs_workload_bench -- --ignored --nocapture --test-threads=1
```

Benchmark source: [`tests/vfs_workload_bench.rs`](tests/vfs_workload_bench.rs).

### Environment

- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D 16-Core Processor` (16 cores / 32 threads), 78 GiB RAM visible in guest
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`)
- **Toolchain / Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`opt-level = 3`)
- **Commit:** `ffd02cf4` (branch `storage-volumefs-vfs-bench`)

### Spread Summary (3 Interleaved Trials)

#### Workload 1 — SQLite Rollback-Journal Transactions (`n = 100`, `16 × 4 KiB` DB, `DELETE` journal mode)

| Column | Median Elapsed | Min–Max Spread | Median Latency | Median Throughput | RPCs |
|---|---:|---:|---:|---:|---:|
| `ExtentFs (local overlay)` | 0.0009 s | 0.0007–0.0010 s | 9.2 µs/tx | 108,312.4 tx/s | — |
| `VolumeFs (dir-lease, reval=off)` | 0.0425 s | 0.0403–0.0429 s | 425.2 µs/tx | 2,352.0 tx/s | 503 (5.0/tx) |
| `VolumeFs (dir-lease, reval=on)` | 0.0381 s | 0.0365–0.0392 s | 380.9 µs/tx | 2,625.3 tx/s | 503 (5.0/tx) |
| `VolumeFs (unbatched, reval=on)` | 0.0404 s | 0.0382–0.0447 s | 404.2 µs/tx | 2,474.3 tx/s | 1,300 (13.0/tx) |

#### Workload 2a — Small-File Unpack (`500` files × `512 B–4 KiB` across `25` nested subdirs + `sync_mount`)

| Column | Median Elapsed | Min–Max Spread | Median Throughput | RPCs |
|---|---:|---:|---:|---:|
| `ExtentFs (local overlay)` | 3.75 ms | 2.51–5.94 ms | 133,307.1 files/s | — |
| `VolumeFs (dir-lease, reval=off)` | 109.13 ms | 101.60–150.92 ms | 4,581.8 files/s | 2,498 (5.00/file) |
| `VolumeFs (dir-lease, reval=on)` | 92.46 ms | 89.20–97.97 ms | 5,407.6 files/s | 2,498 (5.00/file) |
| `VolumeFs (unbatched, reval=on)` | 121.58 ms | 104.22–152.98 ms | 4,112.6 files/s | 6,643 (13.29/file) |

#### Workload 2b — Recursive `readdir` + `stat` + Full Readback Verify (`500` files, `25` nested subdirs)

| Column | Median Elapsed | Min–Max Spread | Median Throughput | RPCs |
|---|---:|---:|---:|---:|
| `ExtentFs (local overlay)` | 2.17 ms | 1.47–2.19 ms | 230,213.7 files/s | — |
| `VolumeFs (dir-lease, reval=off)` | 4.59 ms | 4.58–4.83 ms | 108,989.9 files/s | 562 (1.12/file) |
| `VolumeFs (dir-lease, reval=on)` | 4.59 ms | 4.27–6.02 ms | 108,882.9 files/s | 562 (1.12/file) |
| `VolumeFs (unbatched, reval=on)` | 13.47 ms | 12.82–13.68 ms | 37,124.7 files/s | 4,733 (9.47/file) |

### Raw Output

```text
running 1 test
test bench_vfs_volumefs_vs_extentfs ... 
==================================================================================================
M9 V7 Guest-VFS Comparator: ExtentFs vs VolumeFs (3 interleaved trials)
VolumeFs stack: Vfs -> VolumeFs -> SharedVolumeMount(RemoteDurable) -> RingVolumeTransport(RingPair) -> RingVolumePeer + LocalDirStore
==================================================================================================

--- Workload 1: SQLite Rollback-Journal Transactions (n=100 txs, 16x4 KiB DB, DELETE journal) ---
  ExtentFs (local overlay)          | med= 0.0009s [0.0007..0.0010s] |      9.2 us/tx |  108312.4 tx/s | rpcs=    -
  VolumeFs (dir-lease, reval=off)   | med= 0.0425s [0.0403..0.0429s] |    425.2 us/tx |    2352.0 tx/s | rpcs=  503 (5.0/tx)
  VolumeFs (dir-lease, reval=on)    | med= 0.0381s [0.0365..0.0392s] |    380.9 us/tx |    2625.3 tx/s | rpcs=  503 (5.0/tx)
  VolumeFs (unbatched, reval=on)    | med= 0.0404s [0.0382..0.0447s] |    404.2 us/tx |    2474.3 tx/s | rpcs= 1300 (13.0/tx)

--- Workload 2a: Small-File Unpack (500 files x 512B..4KiB across 25 nested subdirs + sync_mount) ---
  ExtentFs (local overlay)          | med=    3.75ms [  2.51..  5.94ms] |  133307.1 files/s | rpcs=    -
  VolumeFs (dir-lease, reval=off)   | med=  109.13ms [101.60..150.92ms] |    4581.8 files/s | rpcs= 2498 (5.00/file)
  VolumeFs (dir-lease, reval=on)    | med=   92.46ms [ 89.20.. 97.97ms] |    5407.6 files/s | rpcs= 2498 (5.00/file)
  VolumeFs (unbatched, reval=on)    | med=  121.58ms [104.22..152.98ms] |    4112.6 files/s | rpcs= 6643 (13.29/file)

--- Workload 2b: Recursive readdir + stat + Full Readback Verify (500 files, 25 nested subdirs) ---
  ExtentFs (local overlay)          | med=    2.17ms [  1.47..  2.19ms] |  230213.7 files/s | rpcs=    -
  VolumeFs (dir-lease, reval=off)   | med=    4.59ms [  4.58..  4.83ms] |  108989.9 files/s | rpcs=  562 (1.12/file)
  VolumeFs (dir-lease, reval=on)    | med=    4.59ms [  4.27..  6.02ms] |  108882.9 files/s | rpcs=  562 (1.12/file)
  VolumeFs (unbatched, reval=on)    | med=   13.47ms [ 12.82.. 13.68ms] |   37124.7 files/s | rpcs= 4733 (9.47/file)
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 1.70s
```

### Engineering Takeaways

1. **Dentry revalidation (`revalidate_dentries = true`) is free under an active root dir-lease:** Across all three workloads, `VolumeFs (dir-lease, reval=on)` emits the exact same RPC count as `reval=off` (`503` vs `503` for SQLite, `2,498` vs `2,498` for unpack, `562` vs `562` for verify) because `SharedVolumeMount::lookup` satisfies dir-lease lookups locally without sending an RPC. Without a dir-lease (`unbatched, reval=on`), RPC counts jump **2.58×** on SQLite (`1,300` vs `503`), **2.66×** on unpack (`6,643` vs `2,498`), and **8.42×** on recursive verify (`4,733` vs `562`, slowing verify by **2.93×** from `4.59 ms` to `13.47 ms`).
2. **Warm readback/stat through `VolumeFs` is within `2.1×` of in-memory `ExtentFs`:** Recursive `readdir` + `stat` + full content readback of 500 files across 25 nested subdirectories runs at **108.9k files/s** (`4.59 ms`) on `VolumeFs (dir-lease)` vs **230.2k files/s** (`2.17 ms`) on pure in-memory `ExtentFs`.
3. **Standout bottleneck identified for follow-up (`FileOps::flush` calling `mount.fsync` on every `close(2)`):** In `Workload 2a` (500-file unpack), `VolumeFs (dir-lease)` still issues **2,498 RPCs (`5.00/file`)** — far higher than the direct `SharedVolumeMount` unpack benchmark (`12` RPCs / `0.01/file` in `v7_workload_bench.rs`). The cause is that `VolumeFs`'s `FileOps::flush` currently calls `mount.fsync(open.handle)` unconditionally on every `Vfs::close()` of a writable FD, which triggers `B:F15.2` parent dir-batch flush + `Publish` on every single file close instead of letting `SharedVolumeMount::close` attach small-file extents to the dir-lease batch (up to `max_batch_ops = 256`). Separating explicit `fsync(2)`/`fdatasync(2)` (`FileOps::fsync`) from plain `close(2)` — alongside adopting lock-free fallible `FsBacking` mutation hooks once kernel lands `#719` (eliminating `DentryRow` write-lock-across-RPC overhead) — is the highest-leverage next optimization for `VolumeFs` unpack throughput.
4. **SQLite `DELETE`-journal durability cost:** `ExtentFs` (`9.2 µs/tx`, `108.3k tx/s`) is an ephemeral in-memory overlay with zero persistence, whereas `VolumeFs` (`380.9–425.2 µs/tx`, `2,352–2,625 tx/s`) hashes and writes 3 content-addressed blobs per transaction (`journal` + 2 modified DB pages) to `LocalDirStore` on every `close()`. Over a local loopback ring (`~1 µs` RTT), `LocalDirStore::put_data` dominates wall time; over a remote replicated `VolumeService`, the dir-lease's **2.58×** RPC reduction (`13.0 -> 5.0/tx`) directly saves network RTTs.

### Not Measured in Guest-VFS Run

- **TCP + durable `LocalWalVolumeLog` / Raft quorum / S3 blob upload latency:** This comparator isolates the guest `Vfs -> VolumeFs -> SharedVolumeMount -> RingVolumeTransport` path with an in-process `RingVolumePeer` metadata service and local `LocalDirStore` (TCP + `LocalWalVolumeLog` fsync overhead is measured separately in `rvisor-infra-volume/tests/v7_workload_bench.rs` above).
- **Bare-metal NVMe and `arm64` Linux:** Measured on WSL2 `x86_64` only.

---

## 2026-11-30 Update — `VolumeFs` `FileOps::flush` Dir-Lease Batching & Nested-Dir Local Lookup (`e484a2d6`)

Follow-up optimization to the M9 V7 guest-VFS baseline (`ffd02cf4`, PR `#880`):

1. **`VolumeFs` `FileOps::flush` aligns with `SharedVolumeMount::close` V3 semantics:** Unpublished files created under an active directory lease stay batched inside the directory lease on plain `close(2)` (zero per-file `PublishDirBatch`/`Publish` RPCs) until batch cap/age, explicit `sync_file`/`sync_dir`/`sync_mount`, or dir-lease recall. Published files still call `publish_dirty` on writable `close(2)` for close-to-open visibility WITHOUT forcing `uploader.sync_durable()` (which remains on explicit `sync_file`/`sync_dir`/`sync_mount`).
2. **Authoritative local tracking for nested dirs created under an active dir lease (`DirLeaseManager`):** Nested directories created locally under a held directory lease retain authoritative local lookup/readdir coverage even after an intermediate `PublishDirBatch` flushes `max_batch_ops` entries, eliminating post-flush negative `Lookup` and `Readdir` RPCs while the lease remains active (with full subtree detachment on cross-lease directory rename and `complete_dirs`-aware local `unlink`/`rmdir` validation).
3. **Explicit `fsync` in SQLite rollback-journal benchmark:** `run_sqlite_rollback_journal` now explicitly invokes `VolumeFs::sync_file` on both `app.db-journal` and `app.db` (simulating `fsync(2)` pending `FileOps::fsync` in `rvisor-kernel-sys`), preserving accurate durable transaction measurements.

### Command

```sh
cargo test --release -p rvisor-warden-volume --test vfs_workload_bench -- --ignored --nocapture --test-threads=1
```

### Environment

- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D 16-Core Processor` (16 cores / 32 threads), 78 GiB RAM visible in guest
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`)
- **Toolchain / Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`opt-level = 3`)
- **Commit:** `e484a2d6` (branch `storage-volumefs-flush-opt`)

### Before (`ffd02cf4`, PR `#880`) vs After (`e484a2d6`) Summary

#### Workload 1 — SQLite Rollback-Journal Transactions (`n = 100`, `16 × 4 KiB` DB, `DELETE` journal mode)

| Column | Before (`ffd02cf4`) | After (`e484a2d6`) | Min–Max Spread (`e484a2d6`) | RPCs (Before -> After) |
|---|---:|---:|---:|---:|
| `ExtentFs (local overlay)` | 0.0009 s (9.2 µs/tx) | 0.0006 s (6.3 µs/tx) | 0.0006–0.0007 s | — |
| `VolumeFs (dir-lease, reval=off)` | 0.0425 s (425.2 µs/tx) | 0.0353 s (352.9 µs/tx) | 0.0348–0.0368 s | 503 -> 503 (5.0/tx) |
| `VolumeFs (dir-lease, reval=on)` | 0.0381 s (380.9 µs/tx) | 0.0377 s (376.8 µs/tx) | 0.0352–0.0379 s | 503 -> 503 (5.0/tx) |
| `VolumeFs (unbatched, reval=on)` | 0.0404 s (404.2 µs/tx) | 0.0371 s (371.2 µs/tx) | 0.0359–0.0377 s | 1,300 -> 1,300 (13.0/tx) |

#### Workload 2a — Small-File Unpack (`500` files × `512 B–4 KiB` across `25` nested subdirs + `sync_mount`)

| Column | Before (`ffd02cf4`) | After (`e484a2d6`) | Min–Max Spread (`e484a2d6`) | Median Throughput (`e484a2d6`) | RPCs (Before -> After) |
|---|---:|---:|---:|---:|---:|
| `ExtentFs (local overlay)` | 3.75 ms | 2.18 ms | 2.08–4.01 ms | 229,505.4 files/s | — |
| `VolumeFs (dir-lease, reval=off)` | 109.13 ms | **41.31 ms** | 38.86–41.45 ms | **12,102.2 files/s** | 2,498 (5.00/file) -> **10 (0.02/file)** |
| `VolumeFs (dir-lease, reval=on)` | 92.46 ms | **41.00 ms** | 40.21–41.68 ms | **12,194.9 files/s** | 2,498 (5.00/file) -> **10 (0.02/file)** |
| `VolumeFs (unbatched, reval=on)` | 121.58 ms | 91.81 ms | 91.55–98.63 ms | 5,445.9 files/s | 6,643 -> 6,643 (13.29/file) |

#### Workload 2b — Recursive `readdir` + `stat` + Full Readback Verify (`500` files, `25` nested subdirs)

| Column | Before (`ffd02cf4`) | After (`e484a2d6`) | Min–Max Spread (`e484a2d6`) | Median Throughput (`e484a2d6`) | RPCs (Before -> After) |
|---|---:|---:|---:|---:|---:|
| `ExtentFs (local overlay)` | 2.17 ms | 1.19 ms | 1.17–1.24 ms | 418,452.4 files/s | — |
| `VolumeFs (dir-lease, reval=off)` | 4.59 ms | **2.65 ms** | 2.36–3.22 ms | **188,732.4 files/s** | 562 (1.12/file) -> **500 (1.00/file)** |
| `VolumeFs (dir-lease, reval=on)` | 4.59 ms | **3.65 ms** | 3.63–3.73 ms | **136,859.0 files/s** | 562 (1.12/file) -> **500 (1.00/file)** |
| `VolumeFs (unbatched, reval=on)` | 13.47 ms | 8.23 ms | 7.96–8.79 ms | 60,766.1 files/s | 4,733 -> 4,733 (9.47/file) |

### Raw Output (`e484a2d6`)

```text
running 1 test
test bench_vfs_volumefs_vs_extentfs ... 
==================================================================================================
M9 V7 Guest-VFS Comparator: ExtentFs vs VolumeFs (3 interleaved trials)
VolumeFs stack: Vfs -> VolumeFs -> SharedVolumeMount(RemoteDurable) -> RingVolumeTransport(RingPair) -> RingVolumePeer + LocalDirStore
==================================================================================================

--- Workload 1: SQLite Rollback-Journal Transactions (n=100 txs, 16x4 KiB DB, DELETE journal) ---
  ExtentFs (local overlay)          | med= 0.0006s [0.0006..0.0007s] |      6.3 us/tx |  159345.8 tx/s | rpcs=    -
  VolumeFs (dir-lease, reval=off)   | med= 0.0353s [0.0348..0.0368s] |    352.9 us/tx |    2833.5 tx/s | rpcs=  503 (5.0/tx)
  VolumeFs (dir-lease, reval=on)    | med= 0.0377s [0.0352..0.0379s] |    376.8 us/tx |    2654.1 tx/s | rpcs=  503 (5.0/tx)
  VolumeFs (unbatched, reval=on)    | med= 0.0371s [0.0359..0.0377s] |    371.2 us/tx |    2694.3 tx/s | rpcs= 1300 (13.0/tx)

--- Workload 2a: Small-File Unpack (500 files x 512B..4KiB across 25 nested subdirs + sync_mount) ---
  ExtentFs (local overlay)          | med=    2.18ms [  2.08..  4.01ms] |  229505.4 files/s | rpcs=    -
  VolumeFs (dir-lease, reval=off)   | med=   41.31ms [ 38.86.. 41.45ms] |   12102.2 files/s | rpcs=   10 (0.02/file)
  VolumeFs (dir-lease, reval=on)    | med=   41.00ms [ 40.21.. 41.68ms] |   12194.9 files/s | rpcs=   10 (0.02/file)
  VolumeFs (unbatched, reval=on)    | med=   91.81ms [ 91.55.. 98.63ms] |    5445.9 files/s | rpcs= 6643 (13.29/file)

--- Workload 2b: Recursive readdir + stat + Full Readback Verify (500 files, 25 nested subdirs) ---
  ExtentFs (local overlay)          | med=    1.19ms [  1.17..  1.24ms] |  418452.4 files/s | rpcs=    -
  VolumeFs (dir-lease, reval=off)   | med=    2.65ms [  2.36..  3.22ms] |  188732.4 files/s | rpcs=  500 (1.00/file)
  VolumeFs (dir-lease, reval=on)    | med=    3.65ms [  3.63..  3.73ms] |  136859.0 files/s | rpcs=  500 (1.00/file)
  VolumeFs (unbatched, reval=on)    | med=    8.23ms [  7.96..  8.79ms] |   60766.1 files/s | rpcs= 4733 (9.47/file)
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 1.11s
```

### Decision Settled

- Keeping unpublished directory-lease files batched on `FileOps::flush` and retaining authoritative nested-directory local lookup/readdir coverage under an active directory lease reduced `VolumeFs (dir-lease)` unpack RPCs from **2,498 (`5.00/file`)** to **10 (`0.02/file`)** (**249.8× RPC reduction**) and improved unpack throughput from **4.58–5.41k files/s** (`92.46–109.13 ms`) to **12.10–12.19k files/s** (`41.00–41.31 ms`, **2.26–2.64× faster** on loopback, with even larger gains over remote network RTTs), while also eliminating all 62 directory `Readdir`/`Lookup` RPCs during recursive verification (**562 -> 500 RPCs**).

---

## 2026-11-30 Update — Kernel `#1089` Lock-Free `FsBacking` Mutation Hooks & `FileOps::fsync` (`35b891bfb`)

Follow-up after kernel PR `#1089` (`48d59075`, closing `#719` and `#884`) landed on `main`:

1. **Real `Vfs::fsync` -> `FileOps::fsync` dispatch (`#884`):** `VolumeFsRegistry::fsync` now routes guest `fsync(2)`/`fdatasync(2)` straight through `SharedVolumeMount::fsync_file` (flushing any pending dir-lease batch, publishing dirty extents, and invoking `uploader.sync_durable()`), and `run_sqlite_rollback_journal` in `vfs_workload_bench.rs` now calls `Vfs::fsync` directly instead of bypassing to `VolumeFs::sync_file`.
2. **Lock-free fallible `FsBacking` mutation hooks (`#719`):** `VolumeFsBacking` now enables `has_backing_mutations() == true` and runs `create_entry_in_backing`, `remove_entry_in_backing`, `rename_entry_in_backing`, and `setattr_in_backing` strictly outside all VFS/table locks (`held_lock_count() == 0`), propagating backing errors directly to guest syscalls without phantom dentries and issuing a single volume RPC per `truncate`/`ftruncate`/`open(O_TRUNC)` (with `SharedVolumeMount::truncate` also fixed to preserve local dirty pages/size if the `Truncate` RPC fails).

### Command

```sh
cargo test --release -p rvisor-warden-volume --test vfs_workload_bench -- --ignored --nocapture --test-threads=1
```

### Environment

- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D 16-Core Processor` (16 cores / 32 threads)
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`)
- **Toolchain / Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`opt-level = 3`)
- **Commit:** `35b891bfb` (branch `storage-volumefs-kernel-hooks`)

### Raw Output (`35b891bfb`)

```text
running 1 test
test bench_vfs_volumefs_vs_extentfs ... 
==================================================================================================
M9 V7 Guest-VFS Comparator: ExtentFs vs VolumeFs (3 interleaved trials)
VolumeFs stack: Vfs -> VolumeFs -> SharedVolumeMount(RemoteDurable) -> RingVolumeTransport(RingPair) -> RingVolumePeer + LocalDirStore
==================================================================================================

--- Workload 1: SQLite Rollback-Journal Transactions (n=100 txs, 16x4 KiB DB, DELETE journal) ---
  ExtentFs (local overlay)          | med= 0.0007s [0.0006..0.0007s] |      6.5 us/tx |  153498.8 tx/s | rpcs=    -
  VolumeFs (dir-lease, reval=off)   | med= 0.0300s [0.0299..0.0315s] |    299.9 us/tx |    3334.6 tx/s | rpcs=  502 (5.0/tx)
  VolumeFs (dir-lease, reval=on)    | med= 0.0302s [0.0295..0.0302s] |    301.5 us/tx |    3316.5 tx/s | rpcs=  502 (5.0/tx)
  VolumeFs (unbatched, reval=on)    | med= 0.0306s [0.0305..0.0307s] |    306.0 us/tx |    3268.5 tx/s | rpcs= 1200 (12.0/tx)

--- Workload 2a: Small-File Unpack (500 files x 512B..4KiB across 25 nested subdirs + sync_mount) ---
  ExtentFs (local overlay)          | med=    2.06ms [  2.00..  4.16ms] |  242663.8 files/s | rpcs=    -
  VolumeFs (dir-lease, reval=off)   | med=   31.34ms [ 31.34.. 33.25ms] |   15952.3 files/s | rpcs=    9 (0.02/file)
  VolumeFs (dir-lease, reval=on)    | med=   32.31ms [ 31.73.. 33.07ms] |   15477.1 files/s | rpcs=    9 (0.02/file)
  VolumeFs (unbatched, reval=on)    | med=   77.87ms [ 76.31.. 85.28ms] |    6420.6 files/s | rpcs= 6112 (12.22/file)

--- Workload 2b: Recursive readdir + stat + Full Readback Verify (500 files, 25 nested subdirs) ---
  ExtentFs (local overlay)          | med=    1.07ms [  1.07..  1.21ms] |  465671.2 files/s | rpcs=    -
  VolumeFs (dir-lease, reval=off)   | med=    2.02ms [  1.98..  2.17ms] |  247742.6 files/s | rpcs=  500 (1.00/file)
  VolumeFs (dir-lease, reval=on)    | med=    3.40ms [  3.26..  4.48ms] |  147268.6 files/s | rpcs=  500 (1.00/file)
  VolumeFs (unbatched, reval=on)    | med=    7.67ms [  7.47..  8.20ms] |   65214.4 files/s | rpcs= 4733 (9.47/file)
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.91s
```

### Decision Settled

- Migrating `VolumeFs` to kernel `#1089`'s lock-free `FsBacking` mutation hooks and real `Vfs::fsync` -> `FileOps::fsync` dispatch introduces zero overhead and slightly reduces RPC counts across all workloads (SQLite rollback-journal: `502` dir-lease / `1,200` unbatched RPCs at `299.9–306.0 µs/tx`; 500-file unpack: `9` dir-lease RPCs at `31.34–32.31 ms` [`15.5–16.0k files/s`, **679.1× fewer RPCs** and **2.41–2.48× faster** than unbatched `6,112` RPCs / `77.87 ms`]; recursive verify: `500` dir-lease RPCs at `2.02–3.40 ms`).

---

## Run Set 3 — Concurrent Sub-Page Extent Conflict Policies (`LastPublishWins` vs `FailClosed` vs `RebaseSubPage`, `363c7c902`, 3 back-to-back runs)

### Command

```sh
cargo test --release -p rvisor-warden-volume --test bench bench_concurrent_subpage_extent_conflict_policies -- --ignored --nocapture --test-threads=1
```

Benchmark source: [`tests/bench.rs`](tests/bench.rs).

### Environment

- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D` (16 cores / 32 threads), 78 GiB RAM visible in guest
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`)
- **Toolchain / Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`opt-level = 3`)
- **Commit:** `363c7c902` (branch `storage-concurrent-extent-rebase`)

### Spread Summary (3 back-to-back runs)

#### Arm 1 — Uncontended Single-Writer `SharedWrite` (4 KiB writes, `n = 2,000`, `RingPair`)

| Policy | Run 1 | Run 2 | Run 3 | RPCs |
|---|---:|---:|---:|---:|
| `LastPublishWins` | 6,662.7 ns/tx (150k tx/s) | 6,929.9 ns/tx (144k tx/s) | 6,762.2 ns/tx (148k tx/s) | 6,000 |
| `FailClosed` | 5,515.3 ns/tx (181k tx/s) | 5,619.2 ns/tx (178k tx/s) | 5,633.4 ns/tx (178k tx/s) | 6,000 |
| `RebaseSubPage` | **5,714.0 ns/tx** (175k tx/s) | **5,401.2 ns/tx** (185k tx/s) | **5,301.8 ns/tx** (189k tx/s) | **6,000** |

#### Arm 2 — 2-Sandbox Concurrent Disjoint 256 B Writes Inside Page 0 (`500` rounds, `1,000` writes, disjoint POSIX locks, `RingPair`)

| Policy | Run 1 | Run 2 | Run 3 | RPCs | Succeeded | Conflicts (`EIO`) | Silent Clobbers |
|---|---:|---:|---:|---:|---:|---:|---:|
| `LastPublishWins` | 15.9 µs/round | 9.8 µs/round | 10.0 µs/round | 3,499 | 1,000/1,000 | 0 | **500 (50.0% lost)** |
| `FailClosed` | 10.0 µs/round | 8.9 µs/round | 9.5 µs/round | 2,999 | 500/1,000 | **500 (50.0% fail)** | 0 |
| `RebaseSubPage` | **14.3 µs/round** | **13.7 µs/round** | **13.8 µs/round** | **4,499** | **1,000/1,000** | **0** | **0** |

#### Arm 3 — 4-Sandbox Concurrent Disjoint 256 B Writes Inside Page 0 (`250` rounds, `1,000` writes, disjoint POSIX locks, `RingPair`)

| Policy | Run 1 | Run 2 | Run 3 | RPCs | Succeeded | Conflicts (`EIO`) | Silent Clobbers |
|---|---:|---:|---:|---:|---:|---:|---:|
| `LastPublishWins` | 76.2 µs/round | 27.0 µs/round | 69.7 µs/round | 3,747 | 1,000/1,000 | 0 | **748 (74.8% lost)** |
| `FailClosed` | 54.7 µs/round | 44.2 µs/round | 59.7 µs/round | 2,997 | 250/1,000 | **750 (75.0% fail)** | 0 |
| `RebaseSubPage` | **113.4 µs/round** | **124.9 µs/round** | **384.6 µs/round** | **5,247** | **1,000/1,000** | **0** | **0** |

### Raw Output (Runs 1–3, `363c7c902`)

```text
=== RUN 1 ===
=== rvisor-warden-volume ExtentConflictPolicy: Uncontended Single-Writer SharedWrite (4 KiB, n=2000) ===
  LastPublishWins |  6662.7 ns/tx |    150090 tx/s | rpcs= 6000 | elapsed=0.0133s
  FailClosed      |  5515.3 ns/tx |    181315 tx/s | rpcs= 6000 | elapsed=0.0110s
  RebaseSubPage   |  5714.0 ns/tx |    175010 tx/s | rpcs= 6000 | elapsed=0.0114s

=== rvisor-warden-volume ExtentConflictPolicy: 2-Sandbox Concurrent Sub-Page Writes (256 B slots in page 0, rounds=500, RingPair) ===
  LastPublishWins |    15.9 us/round | rpcs=  3499 | ok=1000/1000 | conflicts=   0 | silent_clobbers= 500 | elapsed=0.0080s
  FailClosed      |    10.0 us/round | rpcs=  2999 | ok= 500/1000 | conflicts= 500 | silent_clobbers=   0 | elapsed=0.0050s
  RebaseSubPage   |    14.3 us/round | rpcs=  4499 | ok=1000/1000 | conflicts=   0 | silent_clobbers=   0 | elapsed=0.0072s

=== rvisor-warden-volume ExtentConflictPolicy: 4-Sandbox Concurrent Sub-Page Writes (256 B slots in page 0, rounds=250, RingPair) ===
  LastPublishWins |    76.2 us/round | rpcs=  3747 | ok=1000/1000 | conflicts=   0 | silent_clobbers= 748 | elapsed=0.0190s
  FailClosed      |    54.7 us/round | rpcs=  2997 | ok= 250/1000 | conflicts= 750 | silent_clobbers=   0 | elapsed=0.0137s
  RebaseSubPage   |   113.4 us/round | rpcs=  5247 | ok=1000/1000 | conflicts=   0 | silent_clobbers=   0 | elapsed=0.0283s

=== RUN 2 ===
=== rvisor-warden-volume ExtentConflictPolicy: Uncontended Single-Writer SharedWrite (4 KiB, n=2000) ===
  LastPublishWins |  6929.9 ns/tx |    144301 tx/s | rpcs= 6000 | elapsed=0.0139s
  FailClosed      |  5619.2 ns/tx |    177960 tx/s | rpcs= 6000 | elapsed=0.0112s
  RebaseSubPage   |  5401.2 ns/tx |    185144 tx/s | rpcs= 6000 | elapsed=0.0108s

=== rvisor-warden-volume ExtentConflictPolicy: 2-Sandbox Concurrent Sub-Page Writes (256 B slots in page 0, rounds=500, RingPair) ===
  LastPublishWins |     9.8 us/round | rpcs=  3499 | ok=1000/1000 | conflicts=   0 | silent_clobbers= 500 | elapsed=0.0049s
  FailClosed      |     8.9 us/round | rpcs=  2999 | ok= 500/1000 | conflicts= 500 | silent_clobbers=   0 | elapsed=0.0044s
  RebaseSubPage   |    13.7 us/round | rpcs=  4499 | ok=1000/1000 | conflicts=   0 | silent_clobbers=   0 | elapsed=0.0068s

=== rvisor-warden-volume ExtentConflictPolicy: 4-Sandbox Concurrent Sub-Page Writes (256 B slots in page 0, rounds=250, RingPair) ===
  LastPublishWins |    27.0 us/round | rpcs=  3747 | ok=1000/1000 | conflicts=   0 | silent_clobbers= 748 | elapsed=0.0067s
  FailClosed      |    44.2 us/round | rpcs=  2997 | ok= 250/1000 | conflicts= 750 | silent_clobbers=   0 | elapsed=0.0110s
  RebaseSubPage   |   124.9 us/round | rpcs=  5247 | ok=1000/1000 | conflicts=   0 | silent_clobbers=   0 | elapsed=0.0312s

=== RUN 3 ===
=== rvisor-warden-volume ExtentConflictPolicy: Uncontended Single-Writer SharedWrite (4 KiB, n=2000) ===
  LastPublishWins |  6762.2 ns/tx |    147880 tx/s | rpcs= 6000 | elapsed=0.0135s
  FailClosed      |  5633.4 ns/tx |    177513 tx/s | rpcs= 6000 | elapsed=0.0113s
  RebaseSubPage   |  5301.8 ns/tx |    188614 tx/s | rpcs= 6000 | elapsed=0.0106s

=== rvisor-warden-volume ExtentConflictPolicy: 2-Sandbox Concurrent Sub-Page Writes (256 B slots in page 0, rounds=500, RingPair) ===
  LastPublishWins |    10.0 us/round | rpcs=  3499 | ok=1000/1000 | conflicts=   0 | silent_clobbers= 500 | elapsed=0.0050s
  FailClosed      |     9.5 us/round | rpcs=  2999 | ok= 500/1000 | conflicts= 500 | silent_clobbers=   0 | elapsed=0.0047s
  RebaseSubPage   |    13.8 us/round | rpcs=  4499 | ok=1000/1000 | conflicts=   0 | silent_clobbers=   0 | elapsed=0.0069s

=== rvisor-warden-volume ExtentConflictPolicy: 4-Sandbox Concurrent Sub-Page Writes (256 B slots in page 0, rounds=250, RingPair) ===
  LastPublishWins |    69.7 us/round | rpcs=  3747 | ok=1000/1000 | conflicts=   0 | silent_clobbers= 748 | elapsed=0.0174s
  FailClosed      |    59.7 us/round | rpcs=  2997 | ok= 250/1000 | conflicts= 750 | silent_clobbers=   0 | elapsed=0.0149s
  RebaseSubPage   |   384.6 us/round | rpcs=  5247 | ok=1000/1000 | conflicts=   0 | silent_clobbers=   0 | elapsed=0.0961s
```

### Decision Settled

- **`ExtentConflictPolicy::RebaseSubPage` is the default for live `SharedWrite` mounts** (with `FailClosed` and `LastPublishWins` still selectable on `MountConfig`, and clone-inherited / post-revocation `strict_version_check == true` pages plus `RVVS v1` resumed pages without exact sub-page ranges always failing closed per `A:F9.4`):
  - **Zero uncontended cost:** on uncontended 4 KiB `SharedWrite` transactions (`n = 2,000`), `RebaseSubPage` issues identical RPCs (`6,000`) and matches `FailClosed` latency (`5.30–5.71 µs/tx` vs `5.52–5.63 µs/tx`).
  - **Eliminates both silent data loss and false `EIO` failures under same-extent contention:** with 2 and 4 concurrent sandboxes writing disjoint 256 B slots inside page 0 under disjoint POSIX byte-range locks, `LastPublishWins` silently clobbered **50.0% (500/1,000)** and **74.8% (748/1,000)** of writes, and `FailClosed` failed **50.0% (500/1,000)** and **75.0% (750/1,000)** of unlocks with `ExtentVersionConflict` (`EIO`), whereas `RebaseSubPage` committed **1,000/1,000** writes with **0 conflicts** and **0 silent clobbers** at an exact deterministic cost of **+2 RPCs (`Getattr` + retry `Publish`) per conflicting writer** (`+3.8–4.4 µs/round` for 2 writers on `RingPair`; note 4-writer wall-time spread reflects 5 spinning `RingPair` relay threads sharing a WSL2 host).
