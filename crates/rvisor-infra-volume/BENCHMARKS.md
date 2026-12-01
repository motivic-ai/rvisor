# `rvisor-infra-volume` Benchmarks — Issue #110 (`rvisor-lease` Evaluation)

Reproducible head-to-head evaluation comparing `rvisor-infra-volume`'s native integer-keyed lease/recall state machine against the data swath's `rvisor-lease` crate (`VolumeLeaseAdapter` and raw `LeaseEngine`, merged in PR #132) to decide Issue #110 by measured performance, simplicity, and semantic parity.

## Command

```sh
cargo test --release -p rvisor-infra-volume --test lease_eval_bench -- --ignored --nocapture --test-threads=1
```

Benchmark source: [`tests/lease_eval_bench.rs`](tests/lease_eval_bench.rs) (`rvisor-lease` kept in `[dev-dependencies]` so anyone can re-run the exact same-binary comparison from a clean checkout).

---

## Authoritative Run (Issue #110 Evaluation)

- **Commit:** `e1a10b3` (`storage-volume-lease-eval`, based on `origin/main` `cf768a4`)
- **Build profile:** `--release` (optimized)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`
- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D` (16 cores / 32 threads), 78 GiB RAM
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (WSL2)

### Verbatim Raw Output

```text
running 4 tests
test bench_w1_uncontended_file_lease_lifecycle ... 
=== W1: UNCONTENDED FILE LEASE LIFECYCLE (acquire -> check -> release; 1000 inodes x 100 rounds = 100000 cycles, 3 trials) ===
  Native isolated BTreeMap                     | med    48.8 ns/cyc (min   48.1, max    50.1) |   20.49 M/s (19.98..20.81) | wall   4.88 ms
  Native BTreeMap + recall-only heap           | med    47.9 ns/cyc (min   47.6, max    48.9) |   20.88 M/s (20.45..21.01) | wall   4.79 ms
  VolumeLeaseAdapter (shipped)                 | med   617.9 ns/cyc (min  601.5, max   619.9) |    1.62 M/s (1.61..1.66) | wall  61.79 ms
  LeaseEngine (pre-formatted &str keys)        | med    96.2 ns/cyc (min   95.7, max    97.1) |   10.39 M/s (10.30..10.45) | wall   9.62 ms
  Native VolumeService e2e RPC (5000 cyc)      | med 101258.4 ns/cyc (min 100987.3, max 102921.4) |    0.01 M/s (0.01..0.01) | wall 506.29 ms
  -> Ratios (median ns/cyc): VolumeLeaseAdapter is 12.66x slower than Native isolated; LeaseEngine(reused) is 1.97x vs Native isolated; e2e RPC=101258.4 ns/cyc (dominated by WAL+dry-run).
ok
test bench_w2_hot_write_path_lease_check ... 
=== W2: HOT WRITE-PATH LEASE CHECK (1000000 validations across 1000 active inodes & 1 hot inode, 3 trials) ===
  [W2a: 1000 active leased inodes, round-robin]
  Native BTreeMap check (1000 inodes)          | med     5.9 ns/op (min    5.8, max     6.0) |  170.92 M/s (166.11..171.01) | wall   5.85 ms
  VolumeLeaseAdapter::check_file_lease         | med   182.3 ns/op (min  182.2, max   182.5) |    5.49 M/s (5.48..5.49) | wall 182.29 ms
  LeaseEngine::check (reused &str keys)        | med    22.7 ns/op (min   22.6, max    22.8) |   44.00 M/s (43.96..44.22) | wall  22.72 ms
  -> W2a ratios: VolumeLeaseAdapter is 31.16x slower than Native; LeaseEngine(reused) is 3.88x vs Native.
  [W2b: 1 hot active inode, repeated]
  Native BTreeMap check (1 hot inode)          | med     2.8 ns/op (min    2.7, max     2.9) |  353.97 M/s (344.47..370.98) | wall   2.83 ms
  VolumeLeaseAdapter::check_file_lease         | med   178.0 ns/op (min  177.9, max   179.9) |    5.62 M/s (5.56..5.62) | wall 178.04 ms
  LeaseEngine::check (reused &str keys)        | med    18.2 ns/op (min   18.2, max    18.3) |   54.96 M/s (54.78..55.02) | wall  18.19 ms
  -> W2b ratios: VolumeLeaseAdapter is 63.02x slower than Native; LeaseEngine(reused) is 6.44x vs Native.
ok
test bench_w3_contended_recall_progress_pause_leader_tick ... 
=== W3: CONTENDED RECALL + PROGRESS + PAUSE + LEADER GRACE + TICK (10000 active, 100 jobs, 2000 recalls, 1000 progress, 20 paused, 100 no-op ticks, 3 trials) ===
  [Total W3 workflow (recall + pause + leader + 100 no-op ticks + progress + 3-wave reap)]
  Native scan (pre-opt baseline)               | med   4.473 ms (min   4.383, max   4.690 ms)
  Native recall-heap (service.rs)              | med   0.444 ms (min   0.439, max   0.456 ms)
  VolumeLeaseAdapter (shipped)                 | med   0.871 ms (min   0.858, max   0.901 ms)
  LeaseEngine (reused &str keys)               | med   0.441 ms (min   0.435, max   0.452 ms)
  [Breakdown — 100 no-op tick() calls with 10000 active leases]
    Native scan no-op ticks                    | med   4.080 ms (min   3.984, max   4.106 ms)
    Native recall-heap no-op ticks             | med   0.000 ms (min   0.000, max   0.000 ms)
    VolumeLeaseAdapter no-op ticks             | med   0.000 ms (min   0.000, max   0.000 ms)
    LeaseEngine no-op ticks                    | med   0.000 ms (min   0.000, max   0.000 ms)
  [Breakdown — 3-wave expiry sweep reaping 2000 recalls]
    Native scan 3-wave reap                    | med   0.292 ms (min   0.285, max   0.299 ms)
    Native recall-heap 3-wave reap             | med   0.350 ms (min   0.348, max   0.350 ms)
    VolumeLeaseAdapter 3-wave reap             | med   0.274 ms (min   0.272, max   0.283 ms)
    LeaseEngine 3-wave reap                    | med   0.258 ms (min   0.258, max   0.259 ms)
  -> Total W3 ratios: Native+recall-heap is 10.07x faster than Native scan, 1.96x faster than VolumeLeaseAdapter, 0.99x vs LeaseEngine(reused).
  [W3b: Real VolumeService::execute read RPC (10000 CheckWritableSharedMmap with 2000 active leases)]
  Real VolumeService read RPC (with tick)      | med   210.0 ns/rpc (min  204.6, max   211.9) |    4.76 M/s (4.72..4.89) | wall   2.10 ms
ok
test bench_w4_dir_lease_quiesce_and_wal_codec ... 
=== W4: DIR LEASE + NESTED DIR CONFLICTS + SNAPSHOT QUIESCE + WAL/SNAPSHOT ROUNDTRIP (3 trials) ===
  [W4a: 100 dir leases x 10 nested dirs + 100000 nested conflict checks + release]
  Native dir acquire+nested+release            | med   0.107 ms (min   0.107, max   0.174 ms)
  Adapter+sidecar dir acquire+nested+release   | med   0.172 ms (min   0.169, max   0.179 ms)
  Native total (incl. nested conflict checks)  | med   1.141 ms (min   1.110, max   1.674 ms)
  Adapter+sidecar total (incl. checks)         | med   1.129 ms (min   1.127, max   1.192 ms)
  -> W4a dir lifecycle ratio: Adapter+sidecar is 1.61x slower on acquire+nested+release (and still requires 100% of sidecar BTreeMaps for nested conflict checks).
  [W4b: Volume SnapshotQuiesce (1000 file leases + 100 dir leases)]
  Native VolumeState::quiesce_all              | med   0.022 ms (min   0.012, max   0.030 ms)
  VolumeLeaseAdapter + sidecar quiesce         | med   0.316 ms (min   0.304, max   0.326 ms)
  -> W4b ratio: VolumeLeaseAdapter + sidecar quiesce is 14.66x slower than Native.
  [W4c: WAL/wire command encode+decode (100000 Acquire+Release pairs)]
  Volume integer frame (47 B/cmd)              | med    96.6 ns/cmd (min   95.3, max    96.7) |   10.36 M/s (10.35..10.49) | wall  19.31 ms
  rvisor-lease RVLC (96 B/cmd)                 | med   275.0 ns/cmd (min  274.7, max   275.3) |    3.64 M/s (3.63..3.64) | wall  54.99 ms
  -> W4c ratio: rvisor-lease RVLC is 2.85x slower and 2.04x larger per command than volume integer framing.
  [W4d: Snapshot encode+decode at 10000 active file leases]
  Native integer snap encode (329.5 KiB)       | med   0.524 ms (min   0.329, max   0.563 ms)
  Native integer snap decode                   | med   3.674 ms (min   3.242, max   7.566 ms)
  rvisor-lease RVLS encode (1424.6 KiB)        | med   0.738 ms (min   0.632, max   0.989 ms)
  rvisor-lease RVLS decode                     | med   2.339 ms (min   2.327, max   2.349 ms)
  -> W4d size: rvisor-lease RVLS snapshot is 4.32x larger (1424.6 KiB vs 329.5 KiB) due to hex string keys + last_holder history.
ok

test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 4.60s
```

### Summary Comparison Table

| Workload | Native `rvisor-infra-volume` | `rvisor-lease::VolumeLeaseAdapter` | `rvisor-lease::LeaseEngine` (reused `&str`) | Gap (Adapter / Engine vs Native) |
|---|---:|---:|---:|---:|
| **W1** Uncontended file lifecycle (100k cyc, 1k inodes) | **47.9 ns/cyc** (20.88 M/s) | 617.9 ns/cyc (1.62 M/s) | 96.2 ns/cyc (10.39 M/s) | **12.90x / 2.01x slower** |
| **W2a** Hot lease check (1M ops, 1k active inodes) | **5.9 ns/op** (170.92 M/s) | 182.3 ns/op (5.49 M/s) | 22.7 ns/op (44.00 M/s) | **31.16x / 3.88x slower** |
| **W2b** Hot lease check (1M ops, 1 hot inode) | **2.8 ns/op** (353.97 M/s) | 178.0 ns/op (5.62 M/s) | 18.2 ns/op (54.96 M/s) | **63.02x / 6.44x slower** |
| **W3** Contended recall + progress + pause + leader + 100 no-op ticks + 3-wave reap (10k active) | **0.444 ms** (with recall-only heap; pre-opt scan: 4.473 ms) | 0.871 ms | 0.441 ms | **1.96x slower / 0.99x parity** |
| **W4a** Dir lease acquire+nested+release (100 dirs x 10 nested) | **0.107 ms** | 0.172 ms (+ full sidecar maps) | n/a (sidecar still required) | **1.61x slower** |
| **W4b** Volume `SnapshotQuiesce` (1,000 files + 100 dirs) | **0.022 ms** | 0.316 ms (+ active-file sidecar) | n/a (no per-volume enum) | **14.66x slower** |
| **W4c** WAL command encode+decode (200k cmds) | **96.6 ns/cmd**, **47 B/cmd** | 275.0 ns/cmd, 96 B/cmd (`RVLC`) | same (`RVLC` string keys) | **2.85x slower, 2.04x larger** |
| **W4d** 10k-lease snapshot size & encode/decode | **329.5 KiB** (`0.524 / 3.674 ms`) | 1,424.6 KiB (`0.738 / 2.339 ms`) | same (`RVLS`) | **4.32x larger** |

*(In an interactive pre-optimization check on the same machine immediately before commit `e1a10b3`, W3b real `VolumeService::execute(CheckWritableSharedMmap)` with 2,000 active leases measured `3,878.6 ns/rpc` (`0.26 M/s`, `38.79 ms` wall) with the old full-volume scan, dropping to `210.0 ns/rpc` (`4.76 M/s`, `2.10 ms` wall) after introducing the native recall-only `BinaryHeap` in `src/service.rs` — an **18.5x** real end-to-end read-RPC speedup, corroborated by the same-binary W3 comparison showing `10.07x` total speedup and `4.080 ms -> 0.000 ms` on 100 no-op ticks.)*

---

## Semantic & Structural Mapping (`rvisor-infra-volume` vs `rvisor-lease`)

| `rvisor-infra-volume` Requirement | Covered by `rvisor-lease` (PR #132)? | Still Owned by `rvisor-infra-volume` / Gap |
|---|---|---|
| Integer-keyed file leases `(InodeId, JobId) -> FileLeaseState` | Partial (string keys `"vol:{:016x}:f:{:016x}"` / `"job:{:04x}:{:016x}"`) | `VolumeLeaseAdapter` allocates 2 heap `String`s per call; even raw `LeaseEngine` allocates `holder.to_owned()` on acquire and hashes 39-byte UTF-8 keys. |
| Same-holder idempotent re-acquire & in-place `SharedWrite <-> Exclusive` transition | **No** | `LeaseEngine::acquire` rejects same-holder `Exclusive` as `Contended` and increments `reentrant_depth` on `Shared` (breaking single-`ReleaseLease` semantics). |
| Holder lookup without knowing token (`CheckWritableSharedMmap`, `StaleLeaseEpoch { expected }`, `Exclusive`-only conflict check on `Truncate`/`Lock`, repeated-recall `holder_job_id`) | **No** | `LeaseEngine::check` requires caller to pass `FencingToken`; no `get_holder(resource, holder)` or mode-filtered conflict inspection exists. |
| Volume-scoped `SnapshotVolume(quiesce=true)` (`has_active_leases`, `active_lease_holders`, `StartQuiesce`) | **No** | `LeaseEngine` has no per-volume active-resource enumeration or `recall_all`; requires duplicating a per-volume active-inode sidecar index. |
| `Unlink` / `Rename` overwrite / `DirBatchOp::Unlink` immediate lease drop & memory reclamation | **No** | `LeaseEngine` has no `force_revoke` or `remove_resource`; `LeaseEngine::resources: Vec<ResourceEntry>` grows monotonically across file churn. |
| Directory lease inode reservations (`ino_start`, `ino_count`, `used_inodes`), nested dirs (`nested_dirs`), `dir_lease_owner_by_inode` O(log N) conflict lookup | **No** | 100% remains in `VolumeState` (`dir_leases` + `dir_lease_owner_by_inode`) even if `VolumeLeaseAdapter` is used. |
| Two-part recall timing (silence + progress + `AnnouncePause` + `on_leader_change` grace) | **Yes** (minor edge diffs) | `VolumeService::ReportRecallProgress` returns `Ok(Unit)` on stalled progress or non-recalled active lease and accepts repeated `bytes_remaining == 0`; `LeaseEngine` collapses all non-progress/invalid-token cases into `false`. |
| Typed `RecallNotice` delivery queues (`ServiceState::recall_queues`) | **No** | `rvisor-lease` emits string-keyed `RecallNotice`s that must be parsed back via `parse_resource_key` / `parse_job_holder_key` and still queued in `ServiceState::recall_queues`. |
| Deterministic clock-free WAL replay (`LogCommand::Revoke*`, `Issue*Recall`, `LeaderChange`) & `validate_mutating_request` single-volume `vol.clone()` dry-run | **Impedance mismatch** | `VolumeService` never lazily expires leases on read/replay without a logged `Revoke*Lease` record, and clones only `VolumeState` on dry-run; a cross-volume `LeaseEngine` with lazy clock expiry does not compose without extra bridging. |
| POSIX advisory byte-range locks (`vol.locks`, split/merge/downgrade, `HandoverLocks`) | **No** (out of scope) | Remains 100% in `VolumeState`. |

### Code Complexity & LOC Accounting

- Native lease/recall state machine in `crates/rvisor-infra-volume/src/service.rs` (excluding directory inode-range/nested-dir logic, POSIX locks, and wire/WAL codecs which stay regardless): **~220 LOC** (plus **+196 net production LOC** for the recall-only `BinaryHeap` expiry index & compaction, with **+288 LOC** of unit tests).
- Bridging `rvisor-lease` into `rvisor-infra-volume` without changing `rvisor-lease`'s public API would require maintaining parallel active-file and dir-sidecar maps (for quiesce enumeration, `CheckWritableSharedMmap`, `StaleLeaseEpoch { expected }`, `Unlink` cleanup, and nested dir tracking) plus string key formatting/parsing glue — adding **~180–250 LOC of adapter/sidecar code** while removing only **~80–100 LOC** of native timer/map code (a **net increase in LOC, double memory footprint, and 12.7x–63.0x slower hot paths**).

---

## Decision for Issue #110

**Decision: Case B — Retain `rvisor-infra-volume`'s native integer-keyed lease state machine** (do **not** adopt `rvisor-lease` in `rvisor-infra-volume`'s `[dependencies]`), and adopt the one algorithmic improvement revealed by the head-to-head benchmark directly in `rvisor-infra-volume`:

1. **Retain native integer-keyed lease tables in `rvisor-infra-volume`:** `rvisor-infra-volume`'s hot paths are `u64` `InodeId` + `Copy` `JobId` lookups (`2.8–5.9 ns/check`, `47.9 ns/cycle`). Using `rvisor-lease::VolumeLeaseAdapter` regresses uncontended file lease cycles by **12.9x**, hot write-path checks by **31.2x–63.0x**, snapshot quiesce by **14.7x**, WAL command framing by **2.85x** (and **2.04x** bytes), and snapshot size by **4.32x** — while even pre-formatted raw `LeaseEngine` regresses W1/W2 by **2.0x–6.4x** and still leaves 6 semantic/API gaps that would *increase* LOC and state duplication in `service.rs`.
2. **Ship the benchmark-motivated native recall-only `BinaryHeap` in `crates/rvisor-infra-volume/src/service.rs`:** W3 exposed that `VolumeService::tick_timeouts_locked()` previously scanned all active leases across all volumes on every `execute()` RPC (`4.080 ms` for 100 no-op ticks at 10,000 active leases; `3,878.6 ns/rpc` on real `VolumeService` reads at 2,000 active leases). Adding a self-contained, zero-allocation `Copy` `RecallExpiryEntry` min-heap (`ServiceState::recall_heap`, pushed only on active recalls, with amortized-O(1) compaction and error-safe rollback on `NotLeader`) eliminates the scan completely (`0.000 ms` no-op ticks, **10.07x** faster W3 total, **210.0 ns/rpc** on real `VolumeService` reads at 2,000 active leases) while keeping `0` overhead on uncontended acquire/check/release (`47.9 ns/cyc`) and preserving 100% wire, WAL, and 3-node Raft failover compatibility.
3. **Keep `rvisor-lease` in `[dev-dependencies]` only:** `tests/lease_eval_bench.rs` remains committed so any future change to `rvisor-lease` (e.g., generic integer keys + holder inspection/enumeration/force-revoke APIs) can be re-evaluated in one command on the same workloads.

## Verification & Scope Notes

- **Verified on this machine (`x86_64` Linux `6.18.58.1-microsoft-standard-WSL2`):**
  - `cargo test --release -p rvisor-infra-volume --test lease_eval_bench -- --ignored --nocapture --test-threads=1` (4 passed, 0 failed)
  - `cargo test -p rvisor-infra-volume` (8 unit + 3 seam/3-node Raft + 15 integration = 26 passed, 0 failed, 4 bench ignored)
  - `cargo xtask test rvisor-infra-volume` (30 passed, 0 failed including debug-scaled bench tests)
  - `cargo xtask check` (all policy, fmt, check, and clippy `-D warnings` checks passed)
- **Not verified on this machine:** Multi-host physical-network Raft clusters, NVMe fsync WAL latency, and bare-metal 64-thread Linux contention scaling (WSL2 single-host environment; all benchmarks ran single-threaded with `--test-threads=1` to isolate state-machine CPU/allocation cost).

---

# `rvisor-infra-volume` Extent Compaction Benchmark (M9 V4/V5)

Reproducible before-vs-after benchmark evaluating [`VolumeCompactor`](src/compactor.rs) (`compact_volume_extents`) on a fragmented random-write workload (`16 files × 64 scattered 4 KiB writes = 1,024 fragmented extents / 1,024 unique data blobs`, `4.0 MiB` total logical data) over `LocalDirStore`.

## Command

```sh
cargo bench -p rvisor-infra-volume --bench extent_compaction
```

Benchmark source: [`benches/extent_compaction.rs`](benches/extent_compaction.rs).

## Authoritative Run

- **Branch / Base commit:** `storage-volume-roots-compactor` (based on `origin/main` `9726fcb3`)
- **Build profile:** `bench` (`--release` / optimized)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`
- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D` (16 cores / 32 threads), 78 GiB RAM
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (WSL2)

### Verbatim Raw Output

```text
=== rvisor-infra-volume EXTENT COMPACTION BENCHMARK (16 files x 64 random 4 KiB writes = 1024 extents, 4.0 MiB, LocalDirStore, 3 trials) ===
  trial 1: extents 1024 -> 16 | blobs 1024 -> 16 | compact  29.034 ms | seq-read before   5.634 ms ( 710.0 MiB/s) -> after   0.527 ms (7590.3 MiB/s) | speedup 10.69x
  trial 2: extents 1024 -> 16 | blobs 1024 -> 16 | compact  30.198 ms | seq-read before   5.756 ms ( 694.9 MiB/s) -> after   0.348 ms (11502.3 MiB/s) | speedup 16.55x
  trial 3: extents 1024 -> 16 | blobs 1024 -> 16 | compact  70.767 ms | seq-read before   7.623 ms ( 524.8 MiB/s) -> after   0.474 ms (8441.9 MiB/s) | speedup 16.09x
  SUMMARY (3 trials): extents 1024 -> 16 (64.0x fewer) | blobs 1024 -> 16 (64.0x fewer)
    Compaction wall time   : med  30.198 ms (min  29.034, max  70.767 ms)
    Seq read BEFORE compact: med   5.756 ms (min   5.634, max   7.623 ms) |  694.9 MiB/s
    Seq read AFTER compact : med   0.474 ms (min   0.348, max   0.527 ms) | 8441.9 MiB/s
    Seq read speedup       : 12.15x
```

### Observations

- **64.0x reduction in extent and blob count:** Compacting 16 fragmented files reduced total extents from `1,024` to `16` and unique backing blobs from `1,024` to `16` (1 contiguous 256 KiB blob per file), with byte-for-byte identical checksums before and after.
- **12.15x sequential read speedup (median):** Full 4.0 MiB sequential read latency dropped from `5.756 ms` (`694.9 MiB/s`, spread `5.634..7.623 ms`) to `0.474 ms` (`8,441.9 MiB/s`, spread `0.348..0.527 ms`) because `LocalDirStore` executes 16 contiguous file reads instead of 1,024 per-page `open+read+close` syscalls.
- **Low compaction overhead:** A full pass over 4.0 MiB (reading 1,024 blobs, writing 16 packed blobs, and committing 16 conditional `CompactInode` WAL entries) completed in `30.198 ms` median (`29.034..70.767 ms` across 3 trials; trial 3 reflects WSL2 fsync jitter).
- **Not verified on this machine:** Cold-cache NVMe/S3 object-store latency and multi-node Raft replication latency during compaction (WSL2 single-host `LocalDirStore` + `LocalWalVolumeLog`).

---

# `rvisor-infra-volume` Local NVMe Durability & 3-Node Raft Failover Benchmarks (Issue `#828` / `#139`)

Reproducible rented-hardware runs measuring real AWS Nitro NVMe durability primitives (`LocalWalVolumeLog::append`, `LocalDirStore::put_data` unsync vs durable `sync_all` + parent dir sync, raw `fsync+rename+dir_sync` floor) and 3-node `RaftVolumeLog` (`Fdatasync`) commit throughput & leader failover vs single-node `LocalWalVolumeLog` on local NVMe.

## Commands

```sh
RVISOR_NVME_BENCH_DIR=/mnt/nvme \
  cargo test --release -p rvisor-infra-volume --test nvme_durability_bench \
  -- --ignored --nocapture --test-threads=1

RVISOR_NVME_BENCH_DIR=/mnt/nvme \
  cargo test --release -p rvisor-infra-volume --test raft_volume_failover \
  bench_raft_3node_volume_commit_and_failover \
  -- --ignored --nocapture --test-threads=1
```

Benchmark sources: [`tests/nvme_durability_bench.rs`](tests/nvme_durability_bench.rs) and [`tests/raft_volume_failover.rs`](tests/raft_volume_failover.rs).

## Authoritative Hardware Run (AWS EC2 `i4i.large` Nitro NVMe)

- **Commit:** `d1fab8803db079cb9582b9eaa87ab93c24058399` (`main`)
- **Build profile:** `--release` (optimized)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Machine:** AWS EC2 `i4i.large` spot (`x86_64`, 2 vCPU `Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz`, 16 GiB RAM), 468 GB AWS Nitro NVMe Instance Storage (`/dev/nvme1n1`, `ext4` formatted with `-E lazy_itable_init=0,lazy_journal_init=0`, mounted `rw,noatime` at `/mnt/nvme`)
- **OS / Kernel:** Ubuntu 24.04.5 LTS, Linux `7.0.0-1018-aws x86_64`
- **Source run:** Issue `#828` (both steps exited `0`)

### Verbatim Raw Output — `nvme_durability_bench`

```text
running 1 test
test nvme_durability_bench ... === rvisor-infra-volume NVMe Durability Microbench ===
CONFIG bench_dir=/mnt/nvme/rvisor-nvme-bench-3678-0 source=RVISOR_NVME_BENCH_DIR trials=3 warmup_ops=10 wal_ops=200 blob_ops=100 raw_ops=200

RAW case=wal_append_512B trial=1 ops=200 bytes=512 p50_us=103.6 p95_us=138.5 p99_us=149.2 mean_us=109.5 min_us=98.3 max_us=156.0 ops_per_sec=9126.0 wall_ms=21.92
RAW case=wal_append_512B trial=2 ops=200 bytes=512 p50_us=103.0 p95_us=145.7 p99_us=149.3 mean_us=109.9 min_us=97.4 max_us=180.0 ops_per_sec=9093.9 wall_ms=21.99
RAW case=wal_append_512B trial=3 ops=200 bytes=512 p50_us=102.4 p95_us=136.8 p99_us=149.2 mean_us=108.8 min_us=98.6 max_us=158.4 ops_per_sec=9188.4 wall_ms=21.77
RAW case=wal_append_4KiB trial=1 ops=200 bytes=4096 p50_us=146.9 p95_us=165.7 p99_us=178.1 mean_us=149.7 min_us=140.4 max_us=184.3 ops_per_sec=6678.6 wall_ms=29.95
RAW case=wal_append_4KiB trial=2 ops=200 bytes=4096 p50_us=153.9 p95_us=174.4 p99_us=185.1 mean_us=155.5 min_us=139.6 max_us=244.8 ops_per_sec=6426.2 wall_ms=31.12
RAW case=wal_append_4KiB trial=3 ops=200 bytes=4096 p50_us=153.7 p95_us=173.5 p99_us=182.3 mean_us=154.8 min_us=139.6 max_us=214.4 ops_per_sec=6457.0 wall_ms=30.97
RAW case=local_dir_store_put_4KiB trial=1 ops=100 bytes=4096 p50_us=30.3 p95_us=44.6 p99_us=52.7 mean_us=30.9 min_us=22.3 max_us=56.0 ops_per_sec=32254.7 mib_per_sec=125.99 wall_ms=3.10
RAW case=durable_put_sync_4KiB trial=1 ops=100 bytes=4096 p50_us=256.4 p95_us=285.4 p99_us=350.8 mean_us=261.8 min_us=244.7 max_us=362.3 ops_per_sec=3818.3 mib_per_sec=14.92 wall_ms=26.19
RAW case=local_dir_store_put_4KiB trial=2 ops=100 bytes=4096 p50_us=31.0 p95_us=50.5 p99_us=67.6 mean_us=32.0 min_us=23.6 max_us=72.5 ops_per_sec=31207.5 mib_per_sec=121.90 wall_ms=3.20
RAW case=durable_put_sync_4KiB trial=2 ops=100 bytes=4096 p50_us=253.7 p95_us=286.0 p99_us=299.4 mean_us=259.2 min_us=247.4 max_us=302.2 ops_per_sec=3856.6 mib_per_sec=15.06 wall_ms=25.93
RAW case=local_dir_store_put_4KiB trial=3 ops=100 bytes=4096 p50_us=30.1 p95_us=35.7 p99_us=55.0 mean_us=30.3 min_us=22.5 max_us=57.7 ops_per_sec=32918.7 mib_per_sec=128.59 wall_ms=3.04
RAW case=durable_put_sync_4KiB trial=3 ops=100 bytes=4096 p50_us=256.0 p95_us=292.2 p99_us=315.7 mean_us=261.6 min_us=245.4 max_us=356.5 ops_per_sec=3821.6 mib_per_sec=14.93 wall_ms=26.17
RAW case=local_dir_store_put_64KiB trial=1 ops=100 bytes=65536 p50_us=89.2 p95_us=114.5 p99_us=124.7 mean_us=91.2 min_us=79.9 max_us=125.4 ops_per_sec=10958.9 mib_per_sec=684.93 wall_ms=9.12
RAW case=durable_put_sync_64KiB trial=1 ops=100 bytes=65536 p50_us=347.8 p95_us=379.7 p99_us=396.3 mean_us=353.8 min_us=331.7 max_us=630.0 ops_per_sec=2825.6 mib_per_sec=176.60 wall_ms=35.39
RAW case=local_dir_store_put_64KiB trial=2 ops=100 bytes=65536 p50_us=88.3 p95_us=116.5 p99_us=125.8 mean_us=91.1 min_us=80.6 max_us=128.6 ops_per_sec=10964.9 mib_per_sec=685.31 wall_ms=9.12
RAW case=durable_put_sync_64KiB trial=2 ops=100 bytes=65536 p50_us=347.1 p95_us=376.2 p99_us=378.4 mean_us=351.4 min_us=332.0 max_us=458.0 ops_per_sec=2845.1 mib_per_sec=177.82 wall_ms=35.15
RAW case=local_dir_store_put_64KiB trial=3 ops=100 bytes=65536 p50_us=89.5 p95_us=113.1 p99_us=128.8 mean_us=92.0 min_us=82.6 max_us=142.1 ops_per_sec=10862.2 mib_per_sec=678.89 wall_ms=9.21
RAW case=durable_put_sync_64KiB trial=3 ops=100 bytes=65536 p50_us=347.6 p95_us=375.4 p99_us=390.2 mean_us=351.0 min_us=332.1 max_us=426.2 ops_per_sec=2848.1 mib_per_sec=178.01 wall_ms=35.11
RAW case=local_dir_store_put_256KiB trial=1 ops=100 bytes=262144 p50_us=292.8 p95_us=320.6 p99_us=331.9 mean_us=299.3 min_us=283.6 max_us=337.4 ops_per_sec=3340.7 mib_per_sec=835.17 wall_ms=29.93
RAW case=durable_put_sync_256KiB trial=1 ops=100 bytes=262144 p50_us=626.3 p95_us=698.1 p99_us=832.2 mean_us=638.6 min_us=599.1 max_us=974.5 ops_per_sec=1565.5 mib_per_sec=391.37 wall_ms=63.88
RAW case=local_dir_store_put_256KiB trial=2 ops=100 bytes=262144 p50_us=292.0 p95_us=323.6 p99_us=328.8 mean_us=298.9 min_us=282.3 max_us=335.2 ops_per_sec=3344.4 mib_per_sec=836.10 wall_ms=29.90
RAW case=durable_put_sync_256KiB trial=2 ops=100 bytes=262144 p50_us=625.5 p95_us=660.8 p99_us=905.7 mean_us=636.0 min_us=596.1 max_us=958.3 ops_per_sec=1571.9 mib_per_sec=392.99 wall_ms=63.62
RAW case=local_dir_store_put_256KiB trial=3 ops=100 bytes=262144 p50_us=294.7 p95_us=327.5 p99_us=355.2 mean_us=301.0 min_us=282.6 max_us=356.4 ops_per_sec=3320.9 mib_per_sec=830.23 wall_ms=30.11
RAW case=durable_put_sync_256KiB trial=3 ops=100 bytes=262144 p50_us=624.6 p95_us=657.1 p99_us=874.4 mean_us=635.2 min_us=596.9 max_us=1013.1 ops_per_sec=1574.1 mib_per_sec=393.52 wall_ms=63.53
RAW case=raw_fsync_rename_dirsync_4KiB trial=1 ops=200 bytes=4096 p50_us=257.9 p95_us=282.0 p99_us=289.7 mean_us=261.6 min_us=248.4 max_us=342.0 ops_per_sec=3822.5 wall_ms=52.32
RAW case=raw_fsync_rename_dirsync_4KiB trial=2 ops=200 bytes=4096 p50_us=255.9 p95_us=281.9 p99_us=288.2 mean_us=259.6 min_us=244.5 max_us=368.6 ops_per_sec=3851.3 wall_ms=51.93
RAW case=raw_fsync_rename_dirsync_4KiB trial=3 ops=200 bytes=4096 p50_us=252.5 p95_us=277.4 p99_us=292.0 mean_us=256.7 min_us=244.1 max_us=304.2 ops_per_sec=3895.5 wall_ms=51.34

=== Summary (3-trial median [min..max] spread) ===
| Benchmark                                  |         p50 (us) |         p95 (us) |         p99 (us) |        ops/sec |        MiB/s |
|--------------------------------------------|------------------|------------------|------------------|----------------|--------------|
| LocalWalVolumeLog::append (512 B)          |  103.0 [102..104] |  138.5 [137..146] |  149.2 [149..149] |         9126.0 |            - |
| LocalWalVolumeLog::append (4096 B)         |  153.7 [147..154] |  173.5 [166..174] |  182.3 [178..185] |         6457.0 |            - |
| LocalDirStore::put_data (4KiB, unsync)     |   30.3 [30..31] |   44.6 [36..50] |   55.0 [53..68] |        32254.7 |       125.99 |
| Durable put_data (4KiB, sync+dir)          |  256.0 [254..256] |  286.0 [285..292] |  315.7 [299..351] |         3821.6 |        14.93 |
| LocalDirStore::put_data (64KiB, unsync)    |   89.2 [88..89] |  114.5 [113..116] |  125.8 [125..129] |        10958.9 |       684.93 |
| Durable put_data (64KiB, sync+dir)         |  347.6 [347..348] |  376.2 [375..380] |  390.2 [378..396] |         2845.1 |       177.82 |
| LocalDirStore::put_data (256KiB, unsync)   |  292.8 [292..295] |  323.6 [321..327] |  331.9 [329..355] |         3340.7 |       835.17 |
| Durable put_data (256KiB, sync+dir)        |  625.5 [625..626] |  660.8 [657..698] |  874.4 [832..906] |         1571.9 |       392.99 |
| Raw fsync+rename+dir_sync (4 KiB floor)    |  255.9 [252..258] |  281.9 [277..282] |  289.7 [288..292] |         3851.3 |            - |
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.92s
```

### Verbatim Raw Output — `raft_volume_failover` (Single-VM Local NVMe Baseline)

```text
running 1 test
test bench_raft_3node_volume_commit_and_failover ... === Local Loopback VolumeLog Benchmark (trials=3, n=200 files/trial x 4 WAL commits/file = 800 commits/trial, 4 KiB extent/file) ===
trial 1 LocalWalVolumeLog (1-node fsync)   : wall=130.2ms files/s=1536.6 commits/s=6146.3 p50=0.638ms p95=0.835ms p99=1.031ms
trial 1 RaftVolumeLog (3-node Fdatasync)   : wall=245.8ms files/s=813.7 commits/s=3254.8 p50=1.209ms p95=1.422ms p99=1.737ms | failover=163.8ms
trial 2 LocalWalVolumeLog (1-node fsync)   : wall=124.9ms files/s=1601.6 commits/s=6406.3 p50=0.619ms p95=0.732ms p99=0.908ms
trial 2 RaftVolumeLog (3-node Fdatasync)   : wall=247.0ms files/s=809.8 commits/s=3239.1 p50=1.225ms p95=1.434ms p99=1.737ms | failover=194.2ms
trial 3 LocalWalVolumeLog (1-node fsync)   : wall=125.4ms files/s=1595.2 commits/s=6380.8 p50=0.624ms p95=0.733ms p99=0.935ms
trial 3 RaftVolumeLog (3-node Fdatasync)   : wall=245.0ms files/s=816.5 commits/s=3265.9 p50=1.205ms p95=1.419ms p99=1.756ms | failover=128.3ms

Backend                      | commits/s med [min..max]      | files/s med [min..max]    | file p50 ms [min..max] | file p95 ms [min..max] | file p99 ms [min..max]
----------------------------------------------------------------------------------------------------------------------------------------------------------------
LocalWalVolumeLog (1-node)   |     6380.8 [ 6146.3.. 6406.3] |   1595.2 [1536.6..1601.6] |  0.624 [0.619..0.638] |  0.733 [0.732..0.835] |  0.935 [0.908..1.031]
RaftVolumeLog (3-node)       |     3254.8 [ 3239.1.. 3265.9] |    813.7 [ 809.8.. 816.5] |  1.209 [1.205..1.225] |  1.422 [1.419..1.434] |  1.737 [1.737..1.756]

3-Node Leader Failover (kill -> elect -> read_index -> VolumeService::open): median=163.8ms [min=128.3ms .. max=194.2ms] (raw=["163.8ms", "194.2ms", "128.3ms"])
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 2.03s
```

### Decisions & Findings Settled

1. **Local NVMe WAL durability is ~103–154 µs p50 (`6.5k–9.1k commits/s`):** `LocalWalVolumeLog::append` achieves `103.0 µs` p50 (`149.2 µs` p99, `9,126 ops/s`) for 512 B metadata commits and `153.7 µs` p50 (`182.3 µs` p99, `6,457 ops/s`) for 4 KiB commits with tight `[102..104 µs]` / `[147..154 µs]` 3-trial spread — orders of magnitude below remote object-store commit RTT (~5–20 ms), confirming the local-WAL / Raft metadata plane architecture.
2. **Zero overhead over the raw OS durability floor on `put_data`:** Durable `4 KiB` blob write (`256.0 µs` p50, `3,821.6 ops/s`) matches the raw `fsync + rename + dir_sync` floor (`255.9 µs` p50, `3,851.3 ops/s`), while unsynced `LocalDirStore::put_data` runs at `30.3 µs` (4 KiB), `89.2 µs` (64 KiB, `684.9 MiB/s`), and `292.8 µs` (256 KiB, `835.2 MiB/s`), confirming why extent writes batch into larger blobs before syncing or uploading.
3. **3-node `RaftVolumeLog` (`Fdatasync`) costs ~1.96× single-node `LocalWalVolumeLog` on local NVMe:** End-to-end 4-WAL-commit file creation runs at `3,254.8 commits/s` (`1.209 ms` file p50, `1.737 ms` p99) vs `6,380.8 commits/s` (`0.624 ms` p50) for single-node WAL, with full leader kill -> election -> `read_index` -> `VolumeService::open` failover in **`163.8 ms` median** (`[128.3..194.2 ms]`).
4. **Not measured in this run:** Cross-AZ / multi-VM VPC network RTT for 3-node `RaftVolumeLog` (this run placed all 3 Raft peers on loopback over one EC2 Nitro NVMe volume).

---

# `rvisor-infra-volume` Shared Volume Saturation Benchmark (Issue `#1380`, Stage 1)

Reproducible multi-peer saturation benchmark measuring sustained shared-volume throughput, time-to-observe, fairness, starvation, resource utilization, and post-run data integrity across six write/contention scenarios using `SharedVolumeMount` (`crates/rvisor-warden-volume`) in separate peer processes against one real `rvisor-infra-volume` process over TCP with extent blobs in a shared `LocalDirStore`.

## Command

```sh
cargo bench -p rvisor-infra-volume --bench volume_saturation
```

Benchmark source: [`benches/volume_saturation.rs`](benches/volume_saturation.rs) (with shared scenario/verification logic in [`benches/volume_saturation/core.rs`](benches/volume_saturation/core.rs), control protocol in [`benches/volume_saturation/control.rs`](benches/volume_saturation/control.rs), and smoke/unit tests in [`tests/volume_saturation_smoke.rs`](tests/volume_saturation_smoke.rs)).

## Authoritative Run (Stage 1 — Single-Host Multi-Peer Baseline)

- **Commit:** `0836f5a8fb871875f21df93bc1129c0df2b79393` (`storage/volume-saturation-bench`)
- **Build profile:** `bench` (`--release` / optimized)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Machine:** Shared cloud VM, `x86_64`, `Intel(R) Xeon(R) 6975P-C` (96 cores / 192 vCPUs), 371 GiB RAM
- **OS / Kernel:** Linux `7.0.0-1017-aws x86_64`

### Verbatim Raw Output

```text
========================================================================================================================
rvisor-infra-volume Shared Volume Saturation Benchmark
========================================================================================================================
Mode:              default (local loopback)
Path (lib-tcp-1host): SharedVolumeMount (crates/rvisor-warden-volume) in separate peer processes, each with its own job id, against one real rvisor-infra-volume process over TCP, with extent data in a blob store all peers share
Service binary:    rvisor-infra-volume (compile-time CARGO_BIN_EXE_rvisor-infra-volume)
Durability mode:   rvisor-infra-volume default (LocalWalVolumeLog fdatasync; LocalDirStore extent blobs)
Log commit stats:  VolumeRequest::GetVolumeInfo.log_index delta (wal_c/s = WAL commits/s)
Clock model:       single host (writers and observers read the same host wall clock)
Window / reps:     1.00 s warmup + 5.00 s measured window, 3 rep(s) per point, max-writers=64
Publication pts:   disjoint_files(small)=fsync, disjoint_files(large)=close, hot_file_disjoint_extents=fsync, hot_extent_subpage=fsync, locked_counter=unlock, lease_handoff=close
========================================================================================================================

=== Scenario: disjoint_files (small) (publication point: fsync) ===
path          size     W   R | ops/s med [min..max]          MiB/s | tto_ms p50/p95/p99[min..max]/max     | fair min..max(rat) starve_ms | svc_cpu w_cpu(s/m)  r_cpu(s/m)   svc_wrM   wal_c/s |   errs status  
------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------
lib-tcp-1host 4KiB     1   2 |    238.6 [  238.4..  245.6]    0.93 | 4.37/29.37/53.79[50.39..63.57]/111.80 | 1193..1193(1.00)       12.15 |    0.08 0.01/0.01   0.04/0.02       6.10     242.8 |      0 OK      
lib-tcp-1host 4KiB     2   2 |    246.6 [  237.4..  247.6]    0.96 | 12.54/47.76/67.41[57.36..97.88]/170.51 | 524..663(0.79)        104.54 |    0.07 0.02/0.01   0.03/0.01       6.33     250.5 |      0 OK      
  [sweep stopped: W=2 median 246.6 ops/s is not >= 5% above W=1 (238.6 ops/s); best W=2]
  --- reader sweep at best W=2 ---
lib-tcp-1host 4KiB     2   1 |    243.0 [  237.8..  282.6]    0.95 | 10.35/64.11/110.18[54.77..118.38]/160.22 | 665..748(0.89)        148.51 |    0.07 0.02/0.01   0.02/0.02       6.04     248.6 |      0 OK      
lib-tcp-1host 4KiB     2   4 |    238.4 [  236.8..  283.0]    0.93 | 17.86/62.78/92.87[89.33..158.67]/238.81 | 430..754(0.57)        166.05 |    0.08 0.02/0.01   0.04/0.01       6.07     241.9 |      0 OK      
lib-tcp-1host 4KiB     2  16 |    232.6 [  221.8..  241.8]    0.91 | 22.69/97.32/143.20[134.96..157.12]/294.87 | 559..650(0.86)        207.44 |    0.16 0.02/0.01   0.15/0.01       5.96     236.2 |      0 OK      

=== Scenario: disjoint_files (large) (publication point: close) ===
path          size     W   R | ops/s med [min..max]          MiB/s | tto_ms p50/p95/p99[min..max]/max     | fair min..max(rat) starve_ms | svc_cpu w_cpu(s/m)  r_cpu(s/m)   svc_wrM   wal_c/s |   errs status  
------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------
lib-tcp-1host 8MiB     1   2 |     13.0 [   12.6..   13.0]  104.00 | 0.00/0.00/0.00[0.00..0.00]/0.00      | 63..63(1.00)          128.34 |    0.77 0.21/0.21   0.18/0.09      19.73      52.5 |      0 OK      
lib-tcp-1host 8MiB     2   2 |     14.8 [   14.4..   15.0]  118.40 | 0.79/87.18/143.90[92.00..181.09]/182.36 | 36..39(0.92)          295.51 |    0.77 0.24/0.13   0.02/0.01      25.35      59.0 |      0 OK      
lib-tcp-1host 8MiB     4   2 |     11.8 [   11.4..   14.2]   94.40 | 2140.62/3440.34/3883.16[3743.19..4036.99]/4036.99 | 14..16(0.88)          625.72 |    0.79 0.21/0.06   0.01/0.00      16.87      46.9 |      0 OK      
  [sweep stopped: W=4 median 11.8 ops/s is not >= 5% above W=2 (14.8 ops/s); best W=2]
  --- reader sweep at best W=2 ---
lib-tcp-1host 8MiB     2   1 |     13.0 [   12.4..   14.4]  104.00 | 0.80/55.38/70.47[62.43..114.51]/122.19 | 32..33(0.97)          256.52 |    0.78 0.22/0.11   0.01/0.01      24.37      53.0 |      0 OK      
lib-tcp-1host 8MiB     2   4 |     11.4 [   10.6..   12.4]   91.20 | 0.00/106.73/162.73[157.00..174.32]/228.45 | 27..30(0.90)          494.46 |    0.75 0.20/0.10   0.03/0.01      16.99      46.3 |      0 OK      
lib-tcp-1host 8MiB     2  16 |     14.0 [   12.6..   14.2]  112.00 | 0.00/65.68/120.93[111.86..133.98]/238.21 | 35..36(0.97)          244.02 |    0.80 0.23/0.12   0.14/0.01      25.02      56.2 |      0 OK      

=== Scenario: hot_file_disjoint_extents (publication point: fsync) ===
path          size     W   R | ops/s med [min..max]          MiB/s | tto_ms p50/p95/p99[min..max]/max     | fair min..max(rat) starve_ms | svc_cpu w_cpu(s/m)  r_cpu(s/m)   svc_wrM   wal_c/s |   errs status  
------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------
lib-tcp-1host 4KiB     1   2 |    179.4 [   41.6..  239.0]    0.70 | 0.53/11.12/16.00[12.86..24.81]/47.77 | 1195..1195(1.00)       55.46 |    0.04 0.01/0.01   0.02/0.01       3.81     182.1 |      0 OK      
lib-tcp-1host 4KiB     2   2 |    249.0 [  210.8..  276.4]    0.97 | 4.07/18.18/28.41[27.54..33.25]/110.15 | 493..561(0.88)        110.07 |    0.05 0.02/0.01   0.02/0.01       5.28     252.7 |      0 OK      
lib-tcp-1host 4KiB     4   2 |    233.4 [  157.6..  247.6]    0.91 | 7.91/33.26/51.87[50.90..75.41]/155.67 | 248..362(0.69)        204.92 |    0.03 0.02/0.01   0.01/0.01       4.95     237.4 |      0 OK      
  [sweep stopped: W=4 median 233.4 ops/s is not >= 5% above W=2 (249.0 ops/s); best W=2]
  --- reader sweep at best W=2 ---
lib-tcp-1host 4KiB     2   1 |    258.0 [  251.8..  263.2]    1.01 | 4.28/19.15/30.08[25.90..32.63]/58.64 | 633..683(0.93)        161.76 |    0.04 0.02/0.01   0.01/0.01       5.48     262.1 |      0 OK      
lib-tcp-1host 4KiB     2   4 |    273.4 [  263.6..  287.2]    1.07 | 5.11/20.98/38.81[35.44..50.37]/201.88 | 578..740(0.78)        273.99 |    0.05 0.02/0.01   0.02/0.01       5.79     277.7 |      0 OK      
lib-tcp-1host 4KiB     2  16 |    225.2 [  214.2..  260.0]    0.88 | 7.79/34.94/60.42[55.40..62.29]/170.12 | 502..569(0.88)        180.80 |    0.09 0.02/0.01   0.06/0.01       4.77     228.7 |      0 OK      

=== Scenario: hot_extent_subpage (publication point: fsync) ===
path          size     W   R | ops/s med [min..max]          MiB/s | tto_ms p50/p95/p99[min..max]/max     | fair min..max(rat) starve_ms | svc_cpu w_cpu(s/m)  r_cpu(s/m)   svc_wrM   wal_c/s |   errs status  
------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------
lib-tcp-1host 64B      1   2 |    225.6 [   86.4..  251.6]    0.01 | 0.30/0.65/2.11[2.08..3.58]/14.79     | 1128..1128(1.00)       57.30 |    0.06 0.01/0.01   0.03/0.02       4.79     229.3 |      0 OK      
lib-tcp-1host 64B      2   2 |    253.4 [   55.4..  268.0]    0.02 | 0.36/2.36/14.20[9.25..21.60]/93.00   | 285..982(0.29)       1470.51 |    0.06 0.02/0.01   0.03/0.01       5.37     257.2 |     16 OK      
  [errors: ExtentVersionConflict=16]
lib-tcp-1host 64B      4   2 |    263.0 [  243.4..  264.2]    0.02 | 0.34/13.82/37.83[25.62..39.98]/162.17 | 142..493(0.29)       1122.86 |    0.05 0.03/0.01   0.02/0.01       5.57     267.2 |     25 OK      
  [errors: ExtentVersionConflict=25]
  [sweep stopped: W=4 median 263.0 ops/s is not >= 5% above W=2 (253.4 ops/s); best W=4]
  --- reader sweep at best W=4 ---
lib-tcp-1host 64B      4   1 |    251.6 [  250.4..  255.2]    0.02 | 0.31/12.19/39.25[36.19..65.66]/89.17 | 80..545(0.15)        1141.79 |    0.05 0.03/0.01   0.01/0.01       5.34     255.0 |     35 OK      
  [errors: ExtentVersionConflict=35]
lib-tcp-1host 64B      4   4 |    249.6 [  245.2..  257.8]    0.02 | 0.33/13.63/92.44[46.07..94.67]/240.17 | 97..570(0.17)        1369.35 |    0.05 0.02/0.01   0.01/0.01       5.30     253.5 |     27 OK      
  [errors: ExtentVersionConflict=27]
lib-tcp-1host 64B      4  16 |    251.6 [  247.6..  253.6]    0.02 | 0.44/23.60/113.59[65.36..114.33]/498.67 | 113..637(0.18)       2744.99 |    0.09 0.02/0.01   0.04/0.00       5.34     256.4 |      4 OK      
  [errors: ExtentVersionConflict=4]

=== Scenario: locked_counter (publication point: unlock) ===
path          size     W   R | ops/s med [min..max]          MiB/s | tto_ms p50/p95/p99[min..max]/max     | fair min..max(rat) starve_ms | svc_cpu w_cpu(s/m)  r_cpu(s/m)   svc_wrM   wal_c/s |   errs status  
------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------
lib-tcp-1host 8B       1   2 |     86.8 [   85.8..   96.4]    0.00 | 0.26/4.50/4.78[4.55..5.04]/6.55      | 429..429(1.00)         17.19 |    0.05 0.01/0.01   0.02/0.01       5.31     262.2 |      0 OK      
lib-tcp-1host 8B       2   2 |     81.0 [   74.0..   85.4]    0.00 | 0.47/7.23/8.43[7.81..8.53]/11.00     | 178..249(0.71)        929.15 |    0.05 0.01/0.01   0.01/0.01       5.89     291.8 |      0 OK      
  [sweep stopped: W=2 median 81.0 ops/s is not >= 5% above W=1 (86.8 ops/s); best W=1]
  --- reader sweep at best W=1 ---
lib-tcp-1host 8B       1   1 |     87.8 [   82.2..   89.0]    0.00 | 0.00/3.97/5.17[4.93..6.40]/9.33      | 439..439(1.00)         23.55 |    0.04 0.01/0.01   0.02/0.02       5.37     264.8 |      0 OK      
lib-tcp-1host 8B       1   4 |     77.8 [   75.4..   86.4]    0.00 | 0.09/5.29/6.40[5.29..7.17]/8.52      | 389..389(1.00)         21.15 |    0.05 0.01/0.01   0.02/0.01       4.75     234.9 |      0 OK      
lib-tcp-1host 8B       1  16 |     80.8 [   72.8..   85.2]    0.00 | 3.50/5.93/7.31[6.59..9.03]/12.22     | 404..404(1.00)         30.52 |    0.12 0.01/0.01   0.06/0.00       4.94     243.6 |      0 OK      

=== Scenario: lease_handoff (publication point: close) ===
path          size     W   R | ops/s med [min..max]          MiB/s | tto_ms p50/p95/p99[min..max]/max     | fair min..max(rat) starve_ms | svc_cpu w_cpu(s/m)  r_cpu(s/m)   svc_wrM   wal_c/s |   errs status  
------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------
lib-tcp-1host 4KiB     1   2 |     71.6 [   13.2..   89.8]    0.28 | 0.06/5.38/6.77[5.76..40.80]/41.30    | 358..358(1.00)        135.65 |    0.05 0.01/0.01   0.02/0.01       4.35     214.4 |      0 OK      
lib-tcp-1host 4KiB     2   2 |     71.8 [   71.6..   75.8]    0.28 | 0.05/8.78/11.14[10.57..16.46]/53.88  | 158..200(0.79)        460.34 |    0.04 0.01/0.01   0.01/0.01       5.27     261.5 |      0 OK      
  [sweep stopped: W=2 median 71.8 ops/s is not >= 5% above W=1 (71.6 ops/s); best W=2]
  --- reader sweep at best W=2 ---
lib-tcp-1host 4KiB     2   1 |     67.4 [   66.6..   68.4]    0.26 | 3.20/8.45/9.76[9.17..12.52]/22.64    | 141..201(0.70)        321.59 |    0.04 0.01/0.01   0.01/0.01       5.06     251.2 |      0 OK      
lib-tcp-1host 4KiB     2   4 |     76.8 [   75.4..   77.0]    0.30 | 3.53/9.56/21.07[12.95..26.92]/84.77  | 171..213(0.80)        678.10 |    0.05 0.01/0.01   0.02/0.01       5.28     261.9 |      0 OK      
lib-tcp-1host 4KiB     2  16 |     78.8 [   78.2..   82.4]    0.31 | 4.27/18.08/76.20[54.94..88.40]/169.10 | 151..240(0.63)        970.00 |    0.08 0.01/0.01   0.04/0.00       5.14     255.1 |      0 OK      

VERIFICATION: ALL POINTS PASSED (0 lost acknowledged writes).
```

### Observed

Every point across all six scenarios verified with `0` lost acknowledged writes. Five of the six scenarios flattened at `214–292` WAL commits/s (`wal_c/s`) while service CPU (`svc_cpu`) stayed `0.03–0.16` CPU s/s and summed peer CPU stayed `<= 0.15` CPU s/s, pointing directly to the serialized per-commit `LocalWalVolumeLog` `fdatasync` rate on this host's filesystem as the active limit: `disjoint_files (small)` stopped rising at `W=2` (`246.6 ops/s`, `250.5 wal_c/s` vs `238.6 ops/s` at `W=1`), `hot_file_disjoint_extents` stopped rising at `W=4` (`233.4 ops/s` vs `249.0 ops/s` at `W=2`, `252.7 wal_c/s`), `hot_extent_subpage` stopped rising at `W=4` (`263.0 ops/s`, `267.2 wal_c/s` vs `253.4 ops/s` at `W=2`, with `4–35` `ExtentVersionConflict` retry exhaustions across 3 reps at `W >= 2`, fairness `0.15–0.29`, and `starve_ms` up to `2,744.99 ms`), `locked_counter` stopped rising at `W=2` (`81.0 ops/s`, `291.8 wal_c/s` vs `86.8 ops/s` at `W=1`, ~3 WAL commits/op), and `lease_handoff` stopped rising at `W=2` (`71.8 ops/s`, `261.5 wal_c/s` vs `71.6 ops/s` at `W=1`, ~3.5 WAL commits/op). The sixth scenario, `disjoint_files (large)` (`8 MiB` per file, published at `close`), stopped rising at `W=4` (`11.8 ops/s` / `94.40 MiB/s` vs `14.8 ops/s` / `118.40 MiB/s` at `W=2`) with `wal_c/s` at only `46.3–59.0 commits/s`, while `svc_cpu` sat flat at `0.75–0.80` CPU s/s and service writes (`svc_wrM`) reached `16.9–25.4 MiB` per 5 s window, pointing to single-service CPU/serialization overhead on large extent commits rather than `fdatasync` frequency. Caveat: this run executed on one shared virtualised cloud host where all peers and the `rvisor-infra-volume` service share host CPUs and storage over loopback TCP and extent blobs are stored in a local directory (`LocalDirStore`); isolated multi-host runs and object-store blob backends are not measured here, and wide single-rep spreads in a few `W=1`/`W=2` points reflect shared-host I/O contention. No architectural decision is recorded from this Stage 1 baseline yet.

