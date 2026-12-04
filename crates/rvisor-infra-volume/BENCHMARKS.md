# `rvisor-infra-volume` Benchmarks — Issue #110 (`rvisor-lease` Evaluation)

Reproducible head-to-head evaluation comparing `rvisor-infra-volume`'s native integer-keyed lease/recall state machine against the data swath's `rvisor-lease` crate (`VolumeLeaseAdapter` and raw `LeaseEngine`, merged in PR #132) to decide Issue #110 by measured performance, simplicity, and semantic parity.

## Command

```sh
cargo test --release -p rvisor-infra-volume --test lease_eval_bench -- --ignored --nocapture --test-threads=1
```

Benchmark source (archived): `tests/lease_eval_bench.rs` at commit `e1a10b3` (removed in Wave 2A along with the `rvisor-lease` dev-dependency after Issue #110 was settled and `VolumeLeaseAdapter` was retired under #2910/#2914).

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
- **Host load average:** not recorded at the time of this run
- **Service-log storage device:** not recorded at the time of this run
- **Measurement notes for commit `0836f5a8`:** At this commit, negative time-to-observe values (which occur on `close` and `unlock` publication points because extents are published before the lease or lock is released in a second RPC) were clamped to `0.00 ms` (visible as `0.00` in `disjoint_files (large)` and `locked_counter`), and observers read records sequentially rather than head-polling. Both were changed in the later cross-worker section below; this raw output is retained unmodified for historical comparison.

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

Every point across all six scenarios verified with `0` lost acknowledged writes. Five of the six scenarios spanned `182.1–291.8` WAL commits/s (`wal_c/s`) and flattened at `237.4–291.8` WAL commits/s at their saturation points while service CPU (`svc_cpu`) stayed `0.03–0.16` CPU s/s and summed peer CPU (`w_cpu(sum) + r_cpu(sum)`) stayed `<= 0.17` CPU s/s (peaking at `0.02 + 0.15 = 0.17` at `disjoint_files (small)` `W=2, R=16`): `disjoint_files (small)` stopped rising at `W=2` (`246.6 ops/s`, `250.5 wal_c/s` vs `238.6 ops/s`, `242.8 wal_c/s` at `W=1`), `hot_file_disjoint_extents` stopped rising at `W=4` (`233.4 ops/s`, `237.4 wal_c/s` vs `249.0 ops/s`, `252.7 wal_c/s` at `W=2`), `hot_extent_subpage` stopped rising at `W=4` (`263.0 ops/s`, `267.2 wal_c/s` vs `253.4 ops/s`, `257.2 wal_c/s` at `W=2`, with `4–35` `ExtentVersionConflict` retry exhaustions across 3 reps at `W >= 2`, fairness `0.15–0.29`, and `starve_ms` up to `2744.99 ms`), `locked_counter` stopped rising at `W=2` (`81.0 ops/s`, `291.8 wal_c/s` — `3.60` WAL commits/op — vs `86.8 ops/s`, `262.2 wal_c/s` — `3.02` WAL commits/op — at `W=1`), and `lease_handoff` stopped rising at `W=2` (`71.8 ops/s`, `261.5 wal_c/s` — `3.64` WAL commits/op — vs `71.6 ops/s`, `214.4 wal_c/s` — `2.99` WAL commits/op — at `W=1`). In the sixth scenario, `disjoint_files (large)` (`8 MiB` per file, published at `close`), throughput stopped rising at `W=4` (`11.8 ops/s` / `94.40 MiB/s` vs `14.8 ops/s` / `118.40 MiB/s` at `W=2`) with `wal_c/s` at `46.3–59.0` commits/s, `svc_cpu` at `0.75–0.80` CPU s/s, `w_cpu(sum)` at `0.20–0.24` CPU s/s, and service writes (`svc_wrM`) at `16.87–25.35 MiB` per 5 s window; because `svc_cpu` was higher and `wal_c/s` was lower than in the five small-write scenarios while per-commit `fdatasync` latency was not separately timed, the sampled columns do not by themselves isolate CPU from WAL write size. Caveat: this run executed on one shared virtualised cloud host where all peers and the `rvisor-infra-volume` service share host CPUs and storage over loopback TCP and extent blobs are stored in a local directory (`LocalDirStore`); isolated multi-host runs and object-store blob backends are not measured here, and several `W=1` and `W=2` points show wide 3-rep spreads (for example, `hot_file_disjoint_extents` `W=1, R=2` `41.6..239.0 ops/s`, `hot_extent_subpage` `W=2, R=2` `55.4..268.0 ops/s`, and `lease_handoff` `W=1, R=2` `13.2..89.8 ops/s`). No architectural decision is recorded from this Stage 1 baseline yet.

---

# `rvisor-infra-volume` Shared Volume Saturation Benchmark (Issue `#1380`, Cross-Worker S3 Runs)

Two back-to-back two-host (`lib-tcp-2host`) runs comparing `rvisor-infra-volume` service WAL placement (local NVMe RAID-0 vs network block storage) with all peer extent blobs stored in a real S3 bucket (`s3`). Writers are placed round-robin starting on `hostA`, readers round-robin starting on `hostB`, and the post-run verifier runs on `hostB` (a different host from the first writer). These runs replace the earlier cross-worker runs recorded at `338b46e3` (executed at `eb47c518`) because that harness measured visibility latency inaccurately (unmeasured inter-host clock offsets, pooled same-host and cross-host observer samples, sequential observer reads that fell behind writers, understated waits across failed retries, and partial-record verification).

## Commands

Build at the same commit on both hosts:

```sh
cargo bench -p rvisor-infra-volume --bench volume_saturation --no-run
cargo build --release -p rvisor-infra-volume --bin rvisor-infra-volume # hostA
```

Start a fresh peer agent per run on each host under a credentials wrapper that sets `RVISOR_VOLUME_S3_ENDPOINT`, `RVISOR_VOLUME_S3_BUCKET`, `RVISOR_VOLUME_S3_PREFIX`, `RVISOR_VOLUME_S3_REGION`, `RVISOR_VOLUME_S3_ACCESS_KEY`, `RVISOR_VOLUME_S3_SECRET_KEY`, and `RVISOR_VOLUME_S3_SESSION_TOKEN` in each process's own environment:

```sh
# On hostA (fresh wrapper per run):
<s3-wrapper> <volume_saturation-bin> peer --listen <hostA-ip>:0

# On hostB (fresh wrapper per run):
<s3-wrapper> <volume_saturation-bin> peer --listen <hostB-ip>:0
```

Driver invocation on `hostA` (same commit, fresh wrapper per run; `--max-writers 16` used for both runs, keeping the 1.00 s warmup, 5.00 s measured window, and 3 repetitions per point):

```sh
# Run 1 (S3 blobs + local NVMe service log):
RVISOR_VOLSAT_SERVICE_LISTEN=<hostA-ip>:0 \
RVISOR_VOLSAT_PEERS=<peer-host-A>:<portA>,<peer-host-B>:<portB> \
env "CARGO_BIN_EXE_rvisor-infra-volume=<rvisor-infra-volume-bin>" \
  <s3-wrapper> <volume_saturation-bin> --sweep-all --max-writers 16 --state-dir <nvme-state-dir>

# Run 2 (S3 blobs + network block storage service log):
RVISOR_VOLSAT_SERVICE_LISTEN=<hostA-ip>:0 \
RVISOR_VOLSAT_PEERS=<peer-host-A>:<portA>,<peer-host-B>:<portB> \
env "CARGO_BIN_EXE_rvisor-infra-volume=<rvisor-infra-volume-bin>" \
  <s3-wrapper> <volume_saturation-bin> --sweep-all --max-writers 16 --state-dir <netblock-state-dir>
```

## Environment

- **Commit:** `1ebaa3704c988d3b98ed8a44d0d4b66db875266c` (`storage/volume-saturation-bench`, identical checkout built on both hosts)
- **Build profile:** `bench` (`--release` / optimized)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)` on both hosts
- **hostA (driver, `rvisor-infra-volume` service, peer agent A):** Shared cloud VM, `x86_64`, `Intel(R) Xeon(R) 6975P-C` (96 cores / 96 online vCPUs of 192 configured), 743 GiB RAM, Linux `7.0.0-1017-aws x86_64`
- **hostB (peer agent B, verifier):** Shared cloud VM, `x86_64`, `Intel(R) Xeon(R) 6975P-C` (96 cores / 192 vCPUs), 371 GiB RAM, Linux `7.0.0-1017-aws x86_64`
- **Network round trip (`hostA` <-> `hostB`):** `ping -c 10` (0% loss): `min/avg/max/mdev = 0.168/0.192/0.216/0.014 ms`
- **Object store:** A real S3 bucket in the workers' region, server-side encrypted, temporary credentials (per-run key prefix; all run keys deleted at the end of each run). The volume service receives an empty local `--blob-dir` and never reads extent blobs in these scenarios.
- **Load average (`uptime`) — Run 1:**
  - `hostA` (96 vCPUs): start (`17:45:57Z`) `8.90, 5.41, 3.13`; end (`18:26:04Z`) `8.13, 9.71, 8.54` (also sampled at `17:45:47Z`: `9.78, 5.46, 3.12`)
  - `hostB` (192 vCPUs): sampled at `17:45:47Z` (10 seconds before Run 1 started) `5.98, 6.18, 3.11`; **not sampled at the end of Run 1**
- **Load average (`uptime`) — Run 2:**
  - `hostA` (96 vCPUs): start (`18:26:37Z`) `5.45, 8.90, 8.31`; end (`18:56:03Z`) `12.92, 8.57, 8.14`
  - `hostB` (192 vCPUs): sampled at `18:29:12Z` (about 3 minutes after Run 2 started) `4.58, 3.85, 4.32`; **not sampled at the start or end of Run 2**
- **Clock offsets (peer minus driver, uncorrected wall clocks, `offset ± min_rtt/2`):**
  - Run 1 start: `hostA=+0.7 ± 19.1 us`, `hostB=-8.0 ± 63.6 us`; end: `hostA=-14.7 ± 35.2 us`, `hostB=+4.7 ± 65.3 us`
  - Run 2 start: `hostA=+2.7 ± 20.7 us`, `hostB=+23.8 ± 69.8 us`; end: `hostA=-5.7 ± 24.2 us`, `hostB=-9.2 ± 64.2 us`

## How to Read the Columns

Directly from the benchmark header lines:

- **TTO sampling:** Head-polling per writer. The cheapest metadata/header check skips to the newest published record; only records first seen while polling at the head are timed.
- **TTO scope (`tto_ms` vs `same_p50/p99`):** `tto_ms` and `neg_tto` include cross-host observations only (`writer_host != observer_host`); `same_p50/p99` reports same-host p50 and p99. For `R=1` (`0/1`) with `W>=2`, writers on `hostB` have no cross-host observer (see per-host `W` and `R` counts `hostA/hostB`).
- **`skipped`:** Count of skipped records across all repetitions; skipped records are not timed. The count sums cross-host and same-host observers, while `tto_ms` and `neg_tto` are cross-host only.
- **`neg_tto`:** Count of negative cross-host time-to-observe values. `close` and `unlock` publish extents before releasing the lease or lock in a second RPC, so a `READ_ONLY` observer can read a record before the writer's call returns; `neg_tto` counts negative values from that ordering or cross-host clock offset.
- **Clock model:** `tto_ms` uses uncorrected wall clocks on remote peers, with peer-minus-driver offsets measured at start and finish of each run (`offset ± min_rtt/2`).
- **Log commit stats (`wal_c/s`):** WAL commits/s from `VolumeRequest::GetVolumeInfo.log_index` delta.
- **Verification:** The post-point verifier checks whole-body checksums on every acknowledged record (4 KiB pages: all 4096 B; large files: every 1 MiB chunk with per-chunk index and whole-chunk checksum; subpage slots and counter: all bytes); corrupt writer reads under the lock fail verification.

### Where time-to-observe does not measure visibility

Found by the second independent review of the benchmark code at `1ebaa370`, after these runs. The observers of two scenarios do not sample at the head once there are several writers, so those rows are not visibility latency. The runs were not repeated; the raw output is unchanged and the rows are marked here instead.

- **`hot_file_disjoint_extents`, every row with two or more writers:** `tto_ms` and `same_p50/p99` (`96–122 ms` at p50) are not head-polled visibility. Before polling a writer the observer re-reads that writer's four slots one after another from one `open` of the shared file, which with several writers is four object-store reads; the writer publishes its next record during those reads, so the observer finds it already present on its first check and the sample includes the time spent priming (about 80 ms of it, by the reviewer's reading of the code and of the `svc_cpu` and `r_cpu` drop between the one-writer and two-writer rows). Only the one-writer rows of this scenario measure head-polled visibility.
- **`disjoint_files (large)`, rows with four or more writers:** the observer lists the directory and then visits all writers in turn, with up to two `open` calls and one object-store read per writer, so `tto_ms` includes the observer's own scan of all writers under a busy service, not only the visibility of one file.
- **`disjoint_files (large)` rows printed as `n/a (0 observed)` with `skipped = 0`** (16 writers with one or two readers in Run 1, 16 writers with two readers in Run 2): the observer's priming loop at the start of the window has no deadline check and used the whole window. Files were published in those windows; nothing was sampled.
- **A repetition with no sample is left out of the percentile and of its `[min..max]`.** Run 1 `disjoint_files (large)` at `W=16, R=4` (`472.09/472.09/472.09[472.09..472.09]`, `same_p50/p99 = 400.47/400.47`) is one cross-host sample and one same-host sample from one of the three repetitions, not three repetitions that agree.

Rows that do sample at the head: all of `disjoint_files (small)`, `hot_extent_subpage`, `locked_counter` and `lease_handoff`, the one-writer rows of `hot_file_disjoint_extents`, and `disjoint_files (large)` with one or two writers. Their floor is one metadata request plus one read of a 4 KiB extent from the object store. In `disjoint_files (small)` an observer waits at most 400 ms for a writer's next record before moving on, so a writer stalled longer than that is skipped, not timed.

### Verbatim Raw Output — Run 1 (`s3` Blobs, Local NVMe Service Log)

```text
========================================================================================================================
rvisor-infra-volume Shared Volume Saturation Benchmark
========================================================================================================================
Mode:              remote-peers
Path (lib-tcp-2host): SharedVolumeMount (crates/rvisor-warden-volume) in separate peer processes, each with its own job id, against one real rvisor-infra-volume process over TCP, with extent data in a blob store all peers share
Service binary:    rvisor-infra-volume (compile-time CARGO_BIN_EXE_rvisor-infra-volume)
Blob store:        s3 (peers read/write extent blobs via S3Store under per-run prefix; volume service uses an empty local --blob-dir and never reads extent blobs in these scenarios)
Service log:       xfs on md raid0 of NVMe instance storage
Durability mode:   rvisor-infra-volume default (LocalWalVolumeLog fdatasync)
Log commit stats:  VolumeRequest::GetVolumeInfo.log_index delta (wal_c/s = WAL commits/s)
Clock model:       remote peers (uncorrected wall clocks in tto_ms; start offset peer-driver: hostA=+0.7 ± 19.1 us, hostB=-8.0 ± 63.6 us; end offset measured at finish)
TTO sampling:      head-polling per writer (cheapest metadata/header check skips to the newest published record; only records first seen while polling at the head are timed; skipped records are counted in skipped across all reps, not timed)
TTO scope:         cross-host only (writer_host != observer_host) in tto_ms and neg_tto; same-host p50/p99 in same_p50/p99. For R=1 with W>=2, writers on the observer's host (hostB) have no cross-host observer (see W and R per-host counts)
Negative TTO:      close and unlock publish extents before releasing the lease or lock in a second RPC, so a READ_ONLY observer can read a record before the writer's call returns; neg_tto counts negative values from that ordering or cross-host clock offset
Verification:      post-point verifier checks whole-body checksums on every acknowledged record (4 KiB pages: all 4096 B; large files: every 1 MiB chunk with per-chunk index and whole-chunk checksum; subpage slots and counter: all bytes); corrupt writer reads under the lock fail verification
Window / reps:     1.00 s warmup + 5.00 s measured window, 3 rep(s) per point, max-writers=16, sweep=all
Publication pts:   disjoint_files(small)=fsync, disjoint_files(large)=close, hot_file_disjoint_extents=fsync, hot_extent_subpage=fsync, locked_counter=unlock, lease_handoff=close
========================================================================================================================

=== Scenario: disjoint_files (small) (publication point: fsync) ===
path          blob     size       W     R | ops/s med [min..max]          MiB/s | tto_ms p50/p95/p99[min..max]/max       same_p50/p99    neg_tto  skipped | fair min..max(rat) starve_ms | svc_cpu w_cpu(s/m)  r_cpu(s/m)  svc_wrM/s   wal_c/s |   errs status    
---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------
lib-tcp-2host s3       4KiB     1/0   1/1 |     32.8 [   32.8..   34.8]    0.13 | 24.86/31.90/52.21[47.08..55.74]/69.06  24.17/56.58           0      198 | 164..164(1.00)         85.24 |    0.15 0.01/0.01   0.23/0.17        0.14      33.4 |      0 OK        
lib-tcp-2host s3       4KiB     1/1   1/1 |     66.6 [   61.8..   66.6]    0.26 | 24.08/32.84/52.85[50.98..81.13]/84.03  24.07/60.62           0     1247 | 152..157(0.97)         93.35 |    0.19 0.01/0.01   0.28/0.22        0.30      67.6 |      0 OK        
lib-tcp-2host s3       4KiB     2/2   1/1 |    132.2 [  131.2..  132.4]    0.52 | 23.60/31.52/46.86[44.63..52.41]/64.02  23.82/49.91           0     3184 | 161..172(0.94)         84.03 |    0.19 0.03/0.01   0.27/0.19        0.62     134.2 |      0 OK        
lib-tcp-2host s3       4KiB     4/4   1/1 |    256.6 [  241.0..  258.6]    1.00 | 24.36/33.47/52.44[45.52..55.01]/63.93  23.86/51.17           0     6582 | 139..178(0.78)        264.41 |    0.24 0.05/0.01   0.25/0.19        1.31     260.4 |      0 OK        
lib-tcp-2host s3       4KiB     8/8   1/1 |    514.2 [  505.2..  516.8]    2.01 | 24.62/31.69/49.79[49.06..59.24]/96.10  24.01/45.09           0    13011 | 147..170(0.86)        239.11 |    0.30 0.11/0.01   0.22/0.17        3.13     522.2 |      0 OK        
  --- reader sweep at best W=16 ---
lib-tcp-2host s3       4KiB     8/8   0/1 |    503.0 [  502.6..  530.4]    1.96 | 24.52/31.56/43.81[42.73..50.56]/53.83  24.23/62.46           0     6433 | 154..179(0.86)        245.35 |    0.19 0.11/0.01   0.05/0.05        3.05     510.8 |      0 OK        
lib-tcp-2host s3       4KiB     8/8   2/2 |    515.8 [  477.2..  529.8]    2.01 | 24.35/33.01/76.07[58.61..76.83]/83.19  23.98/52.33           0    25791 | 142..175(0.81)        349.95 |    0.43 0.11/0.01   0.43/0.16        3.14     523.8 |      0 OK        
lib-tcp-2host s3       4KiB     8/8   8/8 |    500.2 [  486.0..  506.6]    1.95 | 24.47/37.83/60.52[54.21..64.97]/189.80 24.10/59.39           0   100462 | 135..164(0.82)        236.80 |    1.34 0.10/0.01   1.77/0.18        3.00     507.8 |      0 OK        

=== Scenario: disjoint_files (large) (publication point: close) ===
path          blob     size       W     R | ops/s med [min..max]          MiB/s | tto_ms p50/p95/p99[min..max]/max       same_p50/p99    neg_tto  skipped | fair min..max(rat) starve_ms | svc_cpu w_cpu(s/m)  r_cpu(s/m)  svc_wrM/s   wal_c/s |   errs status    
---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------
lib-tcp-2host s3       8MiB     1/0   1/1 |      5.6 [    5.4..    5.6]   44.80 | 14.04/49.61/52.77[50.86..78.60]/78.60  13.30/60.54           0        0 | 28..28(1.00)          241.44 |    0.55 0.19/0.19   0.40/0.33        1.20      22.6 |      0 OK        
lib-tcp-2host s3       8MiB     1/1   1/1 |      9.4 [    9.4..    9.4]   75.20 | 12.81/62.11/82.25[71.97..91.65]/91.65  13.61/87.93          10        0 | 23..24(0.96)          320.09 |    0.68 0.32/0.16   0.27/0.22        2.41      38.0 |      0 OK        
lib-tcp-2host s3       8MiB     2/2   1/1 |     12.2 [   12.0..   12.4]   97.60 | 62.37/225.70/258.39[217.03..265.22]/277.09 56.43/240.78         29        1 | 14..17(0.82)          559.25 |    0.82 0.45/0.12   0.08/0.06        3.73      49.2 |      0 OK        
lib-tcp-2host s3       8MiB     4/4   1/1 |     15.0 [   14.4..   15.8]  120.00 | 328.80/823.79/1342.87[1325.16..1588.97]/1588.97 272.94/1116.27        6      149 | 8..11(0.73)           931.91 |    0.93 0.54/0.08   0.02/0.01        5.01      60.8 |      0 OK        
lib-tcp-2host s3       8MiB     8/8   1/1 |     15.8 [   15.8..   16.2]  126.40 | n/a (0 observed)                       n/a                   0        0 | 4..6(0.67)           1567.84 |    0.94 0.60/0.04   0.01/0.01        6.14      60.0 |      0 OK        
  --- reader sweep at best W=16 ---
lib-tcp-2host s3       8MiB     8/8   0/1 |     16.2 [   16.0..   17.4]  129.60 | n/a (0 observed)                       n/a                   0        0 | 5..6(0.83)           1568.99 |    0.95 0.58/0.04   0.01/0.01        6.13      61.3 |      0 OK        
lib-tcp-2host s3       8MiB     8/8   2/2 |     16.6 [   16.2..   16.8]  132.80 | 472.09/472.09/472.09[472.09..472.09]/472.09 400.47/400.47         0       10 | 4..6(0.67)           1514.29 |    0.95 0.57/0.04   0.02/0.00        6.16      61.7 |      0 OK        
lib-tcp-2host s3       8MiB     8/8   8/8 |     16.0 [   16.0..   17.2]  128.00 | 781.74/1988.63/2392.30[1902.86..2487.32]/2487.32 764.80/2536.95        3      186 | 4..6(0.67)           2223.61 |    0.95 0.58/0.04   0.06/0.01        6.25      62.0 |      0 OK        

=== Scenario: hot_file_disjoint_extents (publication point: fsync) ===
path          blob     size       W     R | ops/s med [min..max]          MiB/s | tto_ms p50/p95/p99[min..max]/max       same_p50/p99    neg_tto  skipped | fair min..max(rat) starve_ms | svc_cpu w_cpu(s/m)  r_cpu(s/m)  svc_wrM/s   wal_c/s |   errs status    
---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------
lib-tcp-2host s3       4KiB     1/0   1/1 |     29.8 [   25.4..   30.8]    0.12 | 24.08/41.68/61.26[60.34..64.85]/250.37 25.26/62.55           0      120 | 154..154(1.00)        170.45 |    0.15 0.01/0.01   0.15/0.12        0.13      30.2 |      0 OK        
lib-tcp-2host s3       4KiB     1/1   1/1 |     62.8 [   62.2..   63.0]    0.25 | 102.89/126.51/137.86[136.82..213.16]/213.16 103.22/156.69         0     1637 | 155..156(0.99)         82.74 |    0.02 0.01/0.01   0.02/0.01        0.27      63.8 |      0 OK        
lib-tcp-2host s3       4KiB     2/2   1/1 |    124.0 [  123.8..  124.0]    0.48 | 106.72/131.82/139.29[135.04..167.51]/167.51 102.72/152.92         0     3308 | 148..163(0.91)        241.93 |    0.02 0.03/0.01   0.02/0.01        0.53     126.0 |      0 OK        
lib-tcp-2host s3       4KiB     4/4   1/1 |    249.6 [  246.2..  254.0]    0.97 | 103.47/132.12/150.48[138.74..163.19]/163.19 103.14/138.41         0     6130 | 140..167(0.84)        170.52 |    0.05 0.05/0.01   0.01/0.01        1.06     253.6 |      0 OK        
lib-tcp-2host s3       4KiB     8/8   1/1 |    496.0 [  473.0..  501.4]    1.94 | 107.97/128.96/140.48[135.86..150.25]/150.25 103.24/168.08         0     9302 | 132..161(0.82)        316.77 |    0.09 0.09/0.01   0.02/0.01        2.13     503.4 |      0 OK        
  --- reader sweep at best W=16 ---
lib-tcp-2host s3       4KiB     8/8   0/1 |    506.0 [  496.0..  507.4]    1.98 | 109.01/125.98/139.18[134.80..146.40]/146.40 101.81/138.69         0     4792 | 145..166(0.87)        173.59 |    0.09 0.10/0.01   0.01/0.01        2.18     514.2 |      0 OK        
lib-tcp-2host s3       4KiB     8/8   2/2 |    485.8 [  485.4..  500.0]    1.90 | 106.48/135.69/154.72[144.79..161.02]/165.48 107.35/152.06         0    18289 | 135..173(0.78)        251.96 |    0.10 0.10/0.01   0.03/0.01        2.09     493.4 |      0 OK        
lib-tcp-2host s3       4KiB     8/8   8/8 |    498.2 [  496.2..  504.6]    1.95 | 106.02/132.48/161.83[159.94..163.14]/231.03 105.35/156.98         0    75397 | 127..167(0.76)        252.95 |    0.12 0.10/0.01   0.12/0.02        2.14     505.9 |      0 OK        

=== Scenario: hot_extent_subpage (publication point: fsync) ===
path          blob     size       W     R | ops/s med [min..max]          MiB/s | tto_ms p50/p95/p99[min..max]/max       same_p50/p99    neg_tto  skipped | fair min..max(rat) starve_ms | svc_cpu w_cpu(s/m)  r_cpu(s/m)  svc_wrM/s   wal_c/s |   errs status    
---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------
lib-tcp-2host s3       64B      1/0   1/1 |     39.0 [   36.4..   43.4]    0.00 | 29.82/46.19/62.37[53.63..72.48]/79.98  29.31/66.08           0       78 | 217..217(1.00)         72.25 |    0.04 0.01/0.01   0.04/0.03        0.17      39.6 |      0 OK        
lib-tcp-2host s3       64B      1/1   1/1 |     37.2 [   37.0..   39.4]    0.00 | 27.37/44.89/60.87[49.61..65.67]/71.43  27.51/54.41           0       39 | 77..109(0.71)        5000.00 |    0.06 0.01/0.01   0.06/0.04        0.16      37.8 |     17 plateau   
  [errors: ExtentVersionConflict=17]
lib-tcp-2host s3       64B      2/2   1/1 |     38.2 [   33.4..   40.4]    0.00 | 28.52/48.52/64.60[55.98..65.39]/96.69  29.42/55.86           0       59 | 0..202(0.00)         5000.00 |    0.06 0.03/0.01   0.06/0.05        0.16      38.8 |     52 OK        
  [errors: ExtentVersionConflict=52]
lib-tcp-2host s3       64B      4/4   1/1 |     33.4 [   32.4..   34.4]    0.00 | 26.08/45.21/49.00[47.81..54.46]/69.88  25.34/58.77           0       19 | 0..68(0.00)          5000.00 |    0.11 0.05/0.01   0.11/0.08        0.14      34.0 |    120 OK        
  [errors: ExtentVersionConflict=120]
lib-tcp-2host s3       64B      8/8   1/1 |     32.2 [   32.0..   33.0]    0.00 | 25.75/39.25/51.81[42.59..93.03]/94.57  25.19/58.41           0       31 | 0..89(0.00)          5000.00 |    0.14 0.10/0.01   0.11/0.09        0.14      32.8 |    269 OK        
  [errors: ExtentVersionConflict=269]
  --- reader sweep at best W=1 ---
lib-tcp-2host s3       64B      1/0   0/1 |     37.0 [   35.0..   38.4]    0.00 | 27.17/46.93/55.17[54.67..67.89]/83.21  n/a                   0       18 | 185..185(1.00)        108.42 |    0.02 0.01/0.01   0.01/0.01        0.16      38.0 |      0 OK        
lib-tcp-2host s3       64B      1/0   2/2 |     37.8 [   36.8..   38.2]    0.00 | 28.61/49.32/60.46[56.69..62.54]/132.26 27.61/57.18           0       97 | 189..189(1.00)         78.40 |    0.10 0.01/0.01   0.12/0.05        0.16      38.4 |      0 OK        
lib-tcp-2host s3       64B      1/0   8/8 |     39.2 [   32.0..   41.8]    0.00 | 29.87/46.40/59.07[57.75..62.83]/104.23 29.65/60.63           0      527 | 209..209(1.00)        253.89 |    0.28 0.01/0.01   0.36/0.04        0.17      39.8 |      0 OK        

=== Scenario: locked_counter (publication point: unlock) ===
path          blob     size       W     R | ops/s med [min..max]          MiB/s | tto_ms p50/p95/p99[min..max]/max       same_p50/p99    neg_tto  skipped | fair min..max(rat) starve_ms | svc_cpu w_cpu(s/m)  r_cpu(s/m)  svc_wrM/s   wal_c/s |   errs status    
---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------
lib-tcp-2host s3       8B       1/0   1/1 |     37.4 [   37.0..   40.0]    0.00 | 26.83/44.35/64.14[51.41..65.50]/235.82 28.84/61.14           0       50 | 187..187(1.00)         66.50 |    0.05 0.01/0.01   0.04/0.03        0.46     112.8 |      0 OK        
lib-tcp-2host s3       8B       1/1   1/1 |     32.2 [   31.8..   33.6]    0.00 | 25.31/41.91/46.97[45.50..53.14]/59.39  25.98/49.08           0       16 | 39..122(0.32)         761.01 |    0.15 0.03/0.02   0.10/0.08        1.81     454.1 |      0 plateau   
lib-tcp-2host s3       8B       2/2   1/1 |     27.0 [   24.0..   27.6]    0.00 | 25.57/44.60/71.87[50.79..72.76]/88.03  24.69/48.49           0        4 | 23..41(0.56)         1384.19 |    0.26 0.06/0.02   0.10/0.08        4.52    1131.7 |      0 OK        
lib-tcp-2host s3       8B       4/4   1/1 |     19.8 [   17.4..   19.8]    0.00 | 24.77/32.64/45.07[39.81..45.70]/71.96  23.97/45.84           0        0 | 8..17(0.47)          2090.26 |    0.35 0.12/0.02   0.08/0.06        8.64    2165.8 |      0 OK        
lib-tcp-2host s3       8B       8/8   1/1 |     14.8 [   14.4..   15.6]    0.00 | 22.01/37.81/41.18[39.25..44.44]/47.30  24.25/57.57           0        2 | 0..14(0.00)          5000.00 |    0.31 0.16/0.01   0.02/0.01        7.69    1926.5 |      0 OK        
  --- reader sweep at best W=1 ---
lib-tcp-2host s3       8B       1/0   0/1 |     37.2 [   37.0..   38.4]    0.00 | 26.22/44.00/62.51[50.10..72.50]/80.20  n/a                   0       24 | 192..192(1.00)         73.17 |    0.03 0.01/0.01   0.01/0.01        0.46     112.2 |      0 OK        
lib-tcp-2host s3       8B       1/0   2/2 |     37.0 [   36.6..   40.4]    0.00 | 29.33/46.99/54.39[54.34..59.68]/89.04  27.54/57.35           0      102 | 202..202(1.00)         91.32 |    0.12 0.01/0.01   0.12/0.05        0.45     111.6 |      0 OK        
lib-tcp-2host s3       8B       1/0   8/8 |     37.0 [   35.8..   39.6]    0.00 | 27.09/45.77/58.63[58.59..61.40]/93.46  27.24/60.11           0      298 | 179..179(1.00)         85.38 |    0.39 0.01/0.01   0.45/0.05        0.45     111.6 |      0 OK        

=== Scenario: lease_handoff (publication point: close) ===
path          blob     size       W     R | ops/s med [min..max]          MiB/s | tto_ms p50/p95/p99[min..max]/max       same_p50/p99    neg_tto  skipped | fair min..max(rat) starve_ms | svc_cpu w_cpu(s/m)  r_cpu(s/m)  svc_wrM/s   wal_c/s |   errs status    
---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------
lib-tcp-2host s3       4KiB     1/0   1/1 |     31.4 [   29.2..   31.8]    0.12 | 24.48/45.11/55.93[44.83..161.25]/243.40 24.69/49.78           0       15 | 159..159(1.00)         95.36 |    0.11 0.01/0.01   0.12/0.09        0.38      94.6 |      0 OK        
lib-tcp-2host s3       4KiB     1/1   1/1 |     30.6 [   28.4..   30.8]    0.12 | 24.29/37.08/54.75[43.93..55.06]/70.51  24.07/60.89           0        3 | 38..104(0.37)        1174.21 |    0.16 0.03/0.02   0.13/0.11        0.49     122.8 |      0 plateau   
lib-tcp-2host s3       4KiB     2/2   1/1 |     30.4 [   29.8..   30.6]    0.12 | 24.46/45.45/62.83[58.63..143.84]/175.79 24.66/47.44           0       11 | 26..49(0.53)         1226.23 |    0.19 0.07/0.02   0.13/0.10        0.49     122.0 |      0 OK        
lib-tcp-2host s3       4KiB     4/4   1/1 |     30.4 [   29.6..   31.4]    0.12 | 24.49/38.16/65.33[54.99..68.21]/72.01  23.95/73.72           0        4 | 9..34(0.26)          1749.54 |    0.24 0.14/0.02   0.14/0.11        0.49     121.2 |      0 OK        
lib-tcp-2host s3       4KiB     8/8   1/1 |     29.6 [   26.8..   30.8]    0.12 | 23.74/40.49/59.56[58.09..67.93]/93.57  24.28/56.38           0        2 | 3..16(0.19)          4475.80 |    0.35 0.28/0.02   0.17/0.13        0.48     118.8 |      0 OK        
  --- reader sweep at best W=1 ---
lib-tcp-2host s3       4KiB     1/0   0/1 |     29.6 [   28.4..   32.8]    0.12 | 24.12/40.75/48.75[47.88..55.15]/73.08  n/a                   0        2 | 164..164(1.00)        241.12 |    0.03 0.01/0.01   0.02/0.02        0.36      89.2 |      0 OK        
lib-tcp-2host s3       4KiB     1/0   2/2 |     29.8 [   29.6..   30.8]    0.12 | 24.10/41.68/60.15[51.92..61.99]/236.41 24.46/57.43           0       28 | 148..148(1.00)         91.12 |    0.26 0.01/0.01   0.26/0.11        0.36      89.8 |      0 OK        
lib-tcp-2host s3       4KiB     1/0   8/8 |     31.2 [   29.2..   33.4]    0.12 | 24.91/41.55/57.62[55.45..58.09]/85.72  24.44/59.20           0       81 | 156..156(1.00)         95.47 |    1.02 0.01/0.01   1.03/0.11        0.38      94.0 |      0 OK        

VERIFICATION: ALL POINTS PASSED (0 lost acknowledged writes).
Clock offset start: hostA=+0.7 ± 19.1 us, hostB=-8.0 ± 63.6 us
Clock offset end:   hostA=-14.7 ± 35.2 us, hostB=+4.7 ± 65.3 us
S3 cleanup:        deleted 114061 object(s) under run prefix
```

### Verbatim Raw Output — Run 2 (`s3` Blobs, Network Block Storage Service Log)

```text
========================================================================================================================
rvisor-infra-volume Shared Volume Saturation Benchmark
========================================================================================================================
Mode:              remote-peers
Path (lib-tcp-2host): SharedVolumeMount (crates/rvisor-warden-volume) in separate peer processes, each with its own job id, against one real rvisor-infra-volume process over TCP, with extent data in a blob store all peers share
Service binary:    rvisor-infra-volume (compile-time CARGO_BIN_EXE_rvisor-infra-volume)
Blob store:        s3 (peers read/write extent blobs via S3Store under per-run prefix; volume service uses an empty local --blob-dir and never reads extent blobs in these scenarios)
Service log:       ext4 on network block storage
Durability mode:   rvisor-infra-volume default (LocalWalVolumeLog fdatasync)
Log commit stats:  VolumeRequest::GetVolumeInfo.log_index delta (wal_c/s = WAL commits/s)
Clock model:       remote peers (uncorrected wall clocks in tto_ms; start offset peer-driver: hostA=+2.7 ± 20.7 us, hostB=+23.8 ± 69.8 us; end offset measured at finish)
TTO sampling:      head-polling per writer (cheapest metadata/header check skips to the newest published record; only records first seen while polling at the head are timed; skipped records are counted in skipped across all reps, not timed)
TTO scope:         cross-host only (writer_host != observer_host) in tto_ms and neg_tto; same-host p50/p99 in same_p50/p99. For R=1 with W>=2, writers on the observer's host (hostB) have no cross-host observer (see W and R per-host counts)
Negative TTO:      close and unlock publish extents before releasing the lease or lock in a second RPC, so a READ_ONLY observer can read a record before the writer's call returns; neg_tto counts negative values from that ordering or cross-host clock offset
Verification:      post-point verifier checks whole-body checksums on every acknowledged record (4 KiB pages: all 4096 B; large files: every 1 MiB chunk with per-chunk index and whole-chunk checksum; subpage slots and counter: all bytes); corrupt writer reads under the lock fail verification
Window / reps:     1.00 s warmup + 5.00 s measured window, 3 rep(s) per point, max-writers=16, sweep=all
Publication pts:   disjoint_files(small)=fsync, disjoint_files(large)=close, hot_file_disjoint_extents=fsync, hot_extent_subpage=fsync, locked_counter=unlock, lease_handoff=close
========================================================================================================================

=== Scenario: disjoint_files (small) (publication point: fsync) ===
path          blob     size       W     R | ops/s med [min..max]          MiB/s | tto_ms p50/p95/p99[min..max]/max       same_p50/p99    neg_tto  skipped | fair min..max(rat) starve_ms | svc_cpu w_cpu(s/m)  r_cpu(s/m)  svc_wrM/s   wal_c/s |   errs status    
---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------
lib-tcp-2host s3       4KiB     1/0   1/1 |     27.8 [   27.2..   29.8]    0.11 | 24.85/39.31/52.22[46.81..52.71]/185.44 23.84/46.71           0      111 | 149..149(1.00)         90.10 |    0.13 0.01/0.01   0.20/0.15        0.12      28.2 |      0 OK        
lib-tcp-2host s3       4KiB     1/1   1/1 |     55.0 [   50.8..   58.4]    0.21 | 24.59/31.69/47.65[42.46..51.89]/91.69  24.28/44.57           0     1027 | 142..150(0.95)        257.65 |    0.17 0.01/0.01   0.24/0.18        0.25      56.0 |      0 OK        
lib-tcp-2host s3       4KiB     2/2   1/1 |    111.8 [   98.6..  112.8]    0.44 | 23.91/37.60/47.57[44.32..96.07]/98.70  24.61/39.31           0     2590 | 130..146(0.89)        263.26 |    0.14 0.03/0.01   0.17/0.13        0.52     113.4 |      0 OK        
lib-tcp-2host s3       4KiB     4/4   1/1 |    217.6 [  216.2..  222.4]    0.85 | 24.71/43.82/49.37[47.08..54.24]/58.74  24.73/63.81           0     5624 | 133..139(0.96)        137.41 |    0.10 0.05/0.01   0.07/0.05        1.09     221.1 |      0 OK        
lib-tcp-2host s3       4KiB     8/8   1/1 |    168.2 [   57.4..  275.8]    0.66 | 43.43/257.29/291.45[68.42..511.12]/511.12 36.23/344.83          0     2657 | 48..56(0.86)          890.60 |    0.04 0.05/0.00   0.01/0.00        0.83     170.5 |      0 plateau   
  --- reader sweep at best W=8 ---
lib-tcp-2host s3       4KiB     4/4   0/1 |    214.0 [  204.8..  219.2]    0.84 | 25.96/47.18/75.38[53.34..253.70]/253.70 24.71/43.95           0     2722 | 120..134(0.90)        135.68 |    0.06 0.05/0.01   0.02/0.02        1.08     217.4 |      0 OK        
lib-tcp-2host s3       4KiB     4/4   2/2 |    211.2 [  202.4..  221.0]    0.82 | 25.43/40.42/62.87[56.26..68.88]/151.89 25.59/55.13           0    10844 | 118..135(0.87)        258.38 |    0.16 0.05/0.01   0.16/0.06        1.06     214.6 |      0 OK        
lib-tcp-2host s3       4KiB     4/4   8/8 |    209.0 [  208.2..  212.4]    0.82 | 25.79/41.72/57.87[56.77..60.99]/229.43 25.42/53.93           0    42930 | 123..136(0.90)        223.23 |    0.46 0.05/0.01   0.59/0.05        1.04     211.9 |      0 OK        

=== Scenario: disjoint_files (large) (publication point: close) ===
path          blob     size       W     R | ops/s med [min..max]          MiB/s | tto_ms p50/p95/p99[min..max]/max       same_p50/p99    neg_tto  skipped | fair min..max(rat) starve_ms | svc_cpu w_cpu(s/m)  r_cpu(s/m)  svc_wrM/s   wal_c/s |   errs status    
---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------
lib-tcp-2host s3       8MiB     1/0   1/1 |      5.0 [    5.0..    5.2]   40.00 | 10.80/41.63/51.07[48.29..57.73]/57.73  11.20/55.33           2        0 | 25..25(1.00)          232.37 |    0.53 0.18/0.18   0.40/0.33        1.11      20.2 |      0 OK        
lib-tcp-2host s3       8MiB     1/1   1/1 |      8.4 [    8.4..    9.0]   67.20 | 17.26/69.78/72.81[61.17..145.03]/145.03 17.52/90.53          22        0 | 21..21(1.00)          314.54 |    0.60 0.28/0.14   0.26/0.22        2.25      34.0 |      0 OK        
lib-tcp-2host s3       8MiB     2/2   1/1 |     12.6 [   11.4..   12.6]  100.80 | 60.82/210.64/251.34[205.00..284.57]/405.71 44.45/251.32         28       15 | 15..16(0.94)          502.69 |    0.73 0.42/0.11   0.05/0.04        3.79      50.1 |      0 OK        
lib-tcp-2host s3       8MiB     4/4   1/1 |     13.8 [   13.4..   14.0]  110.40 | 396.25/1161.03/1237.49[1218.50..1313.48]/1313.48 425.61/1254.00        6      134 | 8..9(0.89)            856.83 |    0.77 0.47/0.07   0.01/0.01        4.78      55.0 |      0 OK        
lib-tcp-2host s3       8MiB     8/8   1/1 |     13.6 [   13.4..   14.0]  108.80 | n/a (0 observed)                       n/a                   0        0 | 4..5(0.80)           1675.65 |    0.75 0.51/0.04   0.01/0.00        4.62      54.0 |      0 plateau   
  --- reader sweep at best W=8 ---
lib-tcp-2host s3       8MiB     4/4   0/1 |     13.6 [   13.6..   14.0]  108.80 | 369.43/904.81/1369.59[949.61..1529.83]/1529.83 399.99/1138.15        2       68 | 7..9(0.78)           1053.27 |    0.75 0.47/0.07   0.01/0.01        4.74      53.7 |      0 OK        
lib-tcp-2host s3       8MiB     4/4   2/2 |     14.4 [   12.8..   14.8]  115.20 | 373.79/1098.02/1254.52[1217.82..1411.77]/1447.06 391.28/1273.94       11      260 | 7..9(0.78)           1027.79 |    0.76 0.49/0.07   0.03/0.01        4.92      57.5 |      0 OK        
lib-tcp-2host s3       8MiB     4/4   8/8 |     14.0 [   13.0..   14.8]  112.00 | 398.77/1056.72/1273.96[1179.24..1577.36]/1670.60 390.28/1319.34       60     1169 | 8..10(0.80)          1049.03 |    0.78 0.49/0.07   0.11/0.01        4.66      55.0 |      0 OK        

=== Scenario: hot_file_disjoint_extents (publication point: fsync) ===
path          blob     size       W     R | ops/s med [min..max]          MiB/s | tto_ms p50/p95/p99[min..max]/max       same_p50/p99    neg_tto  skipped | fair min..max(rat) starve_ms | svc_cpu w_cpu(s/m)  r_cpu(s/m)  svc_wrM/s   wal_c/s |   errs status    
---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------
lib-tcp-2host s3       4KiB     1/0   1/1 |     26.2 [   24.8..   27.8]    0.10 | 24.22/32.38/56.03[55.71..66.74]/71.88  23.94/64.58           0      121 | 139..139(1.00)        229.47 |    0.11 0.01/0.01   0.11/0.09        0.11      26.4 |      0 OK        
lib-tcp-2host s3       4KiB     1/1   1/1 |     50.4 [   40.6..   55.6]    0.20 | 96.18/124.68/160.17[141.37..176.18]/176.18 96.31/168.47          0     1228 | 137..141(0.97)        140.73 |    0.01 0.01/0.01   0.01/0.01        0.21      51.0 |      0 OK        
lib-tcp-2host s3       4KiB     2/2   1/1 |    114.6 [  109.2..  116.0]    0.45 | 101.96/127.75/135.54[134.14..151.91]/151.91 102.70/153.71         0     2993 | 130..142(0.92)        225.82 |    0.02 0.02/0.01   0.01/0.01        0.49     116.4 |      0 OK        
lib-tcp-2host s3       4KiB     4/4   1/1 |    214.0 [  213.2..  216.8]    0.84 | 105.17/127.13/132.69[129.11..172.70]/172.70 106.26/158.96         0     5208 | 126..139(0.91)        255.13 |    0.04 0.05/0.01   0.01/0.01        0.91     216.9 |      0 OK        
lib-tcp-2host s3       4KiB     8/8   1/1 |    297.8 [  295.8..  298.8]    1.16 | 112.73/137.74/168.42[141.64..177.68]/177.68 115.70/178.58         0     4703 | 73..110(0.66)         280.53 |    0.06 0.07/0.01   0.01/0.01        1.28     302.5 |      0 OK        
  --- reader sweep at best W=16 ---
lib-tcp-2host s3       4KiB     8/8   0/1 |    274.0 [  272.0..  295.2]    1.07 | 122.37/158.00/174.16[148.83..208.93]/208.93 118.31/162.17         0     2014 | 85..98(0.87)          252.43 |    0.05 0.07/0.01   0.01/0.01        1.17     276.6 |      0 OK        
lib-tcp-2host s3       4KiB     8/8   2/2 |    279.8 [  223.4..  282.0]    1.09 | 113.61/157.23/180.59[175.28..582.73]/582.73 122.31/207.64         0     6998 | 66..73(0.90)          575.82 |    0.05 0.06/0.01   0.02/0.01        1.20     284.0 |      0 OK        
lib-tcp-2host s3       4KiB     8/8   8/8 |    307.2 [  261.8..  307.6]    1.20 | 113.50/149.51/179.45[174.46..188.38]/270.62 114.70/190.20         0    35261 | 87..100(0.87)         272.71 |    0.07 0.06/0.01   0.09/0.01        1.31     312.2 |      0 OK        

=== Scenario: hot_extent_subpage (publication point: fsync) ===
path          blob     size       W     R | ops/s med [min..max]          MiB/s | tto_ms p50/p95/p99[min..max]/max       same_p50/p99    neg_tto  skipped | fair min..max(rat) starve_ms | svc_cpu w_cpu(s/m)  r_cpu(s/m)  svc_wrM/s   wal_c/s |   errs status    
---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------
lib-tcp-2host s3       64B      1/0   1/1 |     35.4 [   34.6..   35.4]    0.00 | 26.31/42.89/57.33[49.92..68.03]/115.02 24.42/53.68           0       41 | 177..177(1.00)         72.25 |    0.05 0.01/0.01   0.05/0.04        0.15      35.8 |      0 OK        
lib-tcp-2host s3       64B      1/1   1/1 |     35.6 [   34.4..   36.4]    0.00 | 25.32/43.34/69.65[59.69..203.82]/247.06 25.10/52.87           0       40 | 8..164(0.05)         5000.00 |    0.05 0.01/0.01   0.05/0.04        0.15      36.2 |     19 plateau   
  [errors: ExtentVersionConflict=19]
lib-tcp-2host s3       64B      2/2   1/1 |     35.2 [   34.8..   36.0]    0.00 | 25.72/42.59/54.41[48.72..57.00]/66.76  26.35/56.41           0       24 | 0..98(0.00)          5000.00 |    0.05 0.03/0.01   0.06/0.04        0.15      35.8 |     54 OK        
  [errors: ExtentVersionConflict=54]
lib-tcp-2host s3       64B      4/4   1/1 |     29.4 [   28.6..   32.2]    0.00 | 24.18/38.49/52.41[40.62..61.26]/78.46  24.32/56.03           0        6 | 0..67(0.00)          5000.00 |    0.12 0.05/0.01   0.11/0.09        0.12      29.8 |    123 OK        
  [errors: ExtentVersionConflict=123]
lib-tcp-2host s3       64B      8/8   1/1 |     29.6 [   28.2..   32.0]    0.00 | 24.54/35.69/46.78[45.61..47.74]/51.62  24.92/58.35           0        3 | 0..32(0.00)          5000.00 |    0.13 0.10/0.01   0.11/0.09        0.12      30.0 |    269 OK        
  [errors: ExtentVersionConflict=269]
  --- reader sweep at best W=2 ---
lib-tcp-2host s3       64B      1/1   0/1 |     36.4 [   36.0..   36.4]    0.00 | 28.84/40.96/43.87[40.96..69.87]/98.42  24.69/49.51           0       12 | 4..178(0.02)         5000.00 |    0.02 0.02/0.01   0.01/0.01        0.15      36.8 |     20 OK        
  [errors: ExtentVersionConflict=20]
lib-tcp-2host s3       64B      1/1   2/2 |     34.0 [   30.0..   34.6]    0.00 | 24.90/36.44/49.61[46.21..55.75]/150.89 25.64/56.84           0       29 | 0..150(0.00)         5000.00 |    0.10 0.01/0.01   0.11/0.05        0.15      34.6 |     20 OK        
  [errors: ExtentVersionConflict=20]
lib-tcp-2host s3       64B      1/1   8/8 |     34.8 [   27.8..   35.4]    0.00 | 25.54/41.66/55.31[50.44..56.79]/164.67 25.39/57.90           0      150 | 0..174(0.00)         5000.00 |    0.35 0.01/0.01   0.40/0.04        0.15      35.4 |     18 OK        
  [errors: ExtentVersionConflict=18]

=== Scenario: locked_counter (publication point: unlock) ===
path          blob     size       W     R | ops/s med [min..max]          MiB/s | tto_ms p50/p95/p99[min..max]/max       same_p50/p99    neg_tto  skipped | fair min..max(rat) starve_ms | svc_cpu w_cpu(s/m)  r_cpu(s/m)  svc_wrM/s   wal_c/s |   errs status    
---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------
lib-tcp-2host s3       8B       1/0   1/1 |     28.4 [   26.6..   28.6]    0.00 | 22.72/35.66/46.05[44.11..47.02]/49.08  21.19/57.50           0        4 | 143..143(1.00)        241.12 |    0.11 0.01/0.01   0.11/0.09        0.35      85.6 |      0 OK        
lib-tcp-2host s3       8B       1/1   1/1 |     15.6 [   15.0..   15.8]    0.00 | 19.41/32.11/35.84[34.81..49.97]/81.07  19.32/37.01           0        0 | 34..45(0.76)          288.16 |    0.12 0.02/0.01   0.09/0.07        0.85     212.3 |      0 plateau   
lib-tcp-2host s3       8B       2/2   1/1 |     13.6 [   12.8..   13.8]    0.00 | 16.79/36.63/38.84[38.62..54.76]/59.66  16.44/43.81           4        1 | 10..33(0.30)         1619.41 |    0.06 0.03/0.01   0.02/0.01        1.15     288.0 |      0 OK        
lib-tcp-2host s3       8B       4/4   1/1 |      7.8 [    7.8..    9.0]    0.00 | 11.87/34.22/49.24[37.77..51.95]/51.95  11.13/41.89          12        0 | 3..7(0.43)           3448.37 |    0.05 0.03/0.00   0.01/0.00        1.20     303.3 |      0 OK        
lib-tcp-2host s3       8B       8/8   1/1 |      4.8 [    4.6..    4.8]    0.00 | -12.30/50.14/62.60[60.46..67.33]/67.33 -0.52/65.66          43        0 | 0..4(0.00)           5000.00 |    0.05 0.03/0.00   0.00/0.00        1.15     287.9 |      0 OK        
  --- reader sweep at best W=1 ---
lib-tcp-2host s3       8B       1/0   0/1 |     28.0 [   27.4..   28.4]    0.00 | 21.72/30.83/43.57[37.19..47.96]/76.82  n/a                   0        2 | 137..137(1.00)        126.67 |    0.03 0.01/0.01   0.02/0.02        0.34      84.7 |      0 OK        
lib-tcp-2host s3       8B       1/0   2/2 |     27.8 [   27.6..   28.8]    0.00 | 23.60/36.37/46.37[42.83..46.97]/222.58 21.99/53.82           0       14 | 144..144(1.00)         93.56 |    0.20 0.01/0.01   0.19/0.09        0.34      84.3 |      0 OK        
lib-tcp-2host s3       8B       1/0   8/8 |     28.2 [   27.0..   28.6]    0.00 | 27.71/38.11/53.97[49.65..57.34]/91.58  26.87/51.47           0       25 | 143..143(1.00)         84.54 |    0.43 0.01/0.01   0.48/0.06        0.34      85.0 |      0 OK        

=== Scenario: lease_handoff (publication point: close) ===
path          blob     size       W     R | ops/s med [min..max]          MiB/s | tto_ms p50/p95/p99[min..max]/max       same_p50/p99    neg_tto  skipped | fair min..max(rat) starve_ms | svc_cpu w_cpu(s/m)  r_cpu(s/m)  svc_wrM/s   wal_c/s |   errs status    
---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------
lib-tcp-2host s3       4KiB     1/0   1/1 |     22.6 [   20.8..   24.0]    0.09 | 21.54/31.07/45.16[45.00..76.56]/77.24  20.64/59.62           2        2 | 104..104(1.00)        110.79 |    0.19 0.01/0.01   0.18/0.15        0.28      68.2 |      0 OK        
lib-tcp-2host s3       4KiB     1/1   1/1 |     24.6 [   19.4..   24.8]    0.10 | 21.45/38.06/56.33[44.35..68.69]/101.13 21.63/59.24           1        0 | 46..51(0.90)          477.30 |    0.16 0.03/0.01   0.15/0.12        0.40      98.4 |      0 OK        
lib-tcp-2host s3       4KiB     2/2   1/1 |     24.0 [   22.2..   24.2]    0.09 | 24.00/44.71/64.80[54.65..80.04]/142.90 22.37/60.89           0        2 | 18..39(0.46)         1049.11 |    0.19 0.06/0.02   0.15/0.13        0.39      97.1 |      0 plateau   
lib-tcp-2host s3       4KiB     4/4   1/1 |     21.2 [   16.4..   23.6]    0.08 | 23.24/91.27/109.66[61.37..594.02]/642.30 22.54/94.18          12       28 | 8..25(0.32)          2960.79 |    0.20 0.10/0.02   0.14/0.11        0.34      85.0 |      0 OK        
lib-tcp-2host s3       4KiB     8/8   1/1 |     21.2 [   20.8..   23.2]    0.08 | 23.70/44.59/84.77[43.43..87.20]/112.52 22.03/53.76           0        0 | 2..12(0.17)          4912.08 |    0.32 0.21/0.02   0.19/0.15        0.34      85.0 |      0 OK        
  --- reader sweep at best W=2 ---
lib-tcp-2host s3       4KiB     1/1   0/1 |     23.0 [   16.4..   23.6]    0.09 | 21.65/41.35/50.36[44.76..66.56]/68.90  19.89/36.90           4        0 | 58..60(0.97)          384.07 |    0.05 0.03/0.01   0.03/0.03        0.37      92.4 |      0 OK        
lib-tcp-2host s3       4KiB     1/1   2/2 |     23.6 [   22.4..   23.8]    0.09 | 23.27/40.38/68.71[63.56..94.98]/159.13 22.47/71.01           4        3 | 42..76(0.55)          666.77 |    0.30 0.03/0.01   0.29/0.12        0.38      95.2 |      0 OK        
lib-tcp-2host s3       4KiB     1/1   8/8 |     23.6 [   23.2..   24.0]    0.09 | 28.00/40.41/57.25[56.85..62.31]/80.92  26.14/60.35           1       14 | 15..103(0.15)        2244.23 |    1.02 0.02/0.01   1.02/0.12        0.38      94.8 |      0 OK        

VERIFICATION: ALL POINTS PASSED (0 lost acknowledged writes).
Clock offset start: hostA=+2.7 ± 20.7 us, hostB=+23.8 ± 69.8 us
Clock offset end:   hostA=-5.7 ± 24.2 us, hostB=-9.2 ± 64.2 us
S3 cleanup:        deleted 72322 object(s) under run prefix
```

### Observed

#### Verification and Cleanup

- Run 1: `VERIFICATION: ALL POINTS PASSED (0 lost acknowledged writes).` S3 cleanup deleted `114061` object(s).
- Run 2: `VERIFICATION: ALL POINTS PASSED (0 lost acknowledged writes).` S3 cleanup deleted `72322` object(s).

#### Throughput, Limits, and Run-to-Run Differences

- **`disjoint_files (small)` (`4 KiB`, publication point `fsync`):**
  - **Run 1 (local NVMe WAL):** Throughput rose through `W=16` (no `plateau`): `32.8 [32.8..34.8] ops/s` (`0.13 MiB/s`, `wal_c/s = 33.4`) at `W=1, R=2` (`1/0, 1/1`) to `514.2 [505.2..516.8] ops/s` (`2.01 MiB/s`, `wal_c/s = 522.2`) at `W=16, R=2` (`8/8, 1/1`), with `503.0 [502.6..530.4]` (`R=1`), `515.8 [477.2..529.8]` (`R=4`), and `500.2 [486.0..506.6] ops/s` (`R=16`) in the `W=16` reader sweep. At `W=16, R=2`, none of the sampled columns shows a limit (`svc_cpu = 0.30`, `w_cpu = 0.11/0.01`, `r_cpu = 0.22/0.17`, `wal_c/s = 522.2`); at `W=16, R=16`, `svc_cpu` is `1.34` and `r_cpu(sum)` is `1.77` at `500.2 [486.0..506.6] ops/s`.
  - **Run 2 (network block storage WAL):** Throughput rose from `27.8 [27.2..29.8] ops/s` (`0.11 MiB/s`, `wal_c/s = 28.2`) at `W=1, R=2` to `217.6 [216.2..222.4] ops/s` (`0.85 MiB/s`, `wal_c/s = 221.1`) at `W=8, R=2` (`4/4, 1/1`; best `W=8`, reader sweep `214.0 [204.8..219.2]` at `R=1`, `211.2 [202.4..221.0]` at `R=4`, `209.0 [208.2..212.4] ops/s` at `R=16`) and hit `plateau` at `W=16, R=2` (`168.2 [57.4..275.8] ops/s`, `0.66 MiB/s`, `wal_c/s = 170.5`). At `W=8, R=2` and `W=16, R=2`, `wal_c/s` stops rising (`221.1` then `170.5`) while `svc_cpu` is `0.10` and `0.04` and peer CPU stays `w_cpu(sum) = 0.05`, `r_cpu(sum) <= 0.07`.
  - **Run 1 vs Run 2:** Run 1 rose through `W=16, R=2` to `514.2 [505.2..516.8] ops/s` (`wal_c/s = 522.2`), whereas Run 2 peaked at `W=8, R=2` (`217.6 [216.2..222.4] ops/s`, `wal_c/s = 221.1`) and hit `plateau` at `W=16, R=2` (`168.2 [57.4..275.8] ops/s`, `wal_c/s = 170.5`).

- **`disjoint_files (large)` (`8 MiB`, publication point `close`):**
  - **Run 1:** Throughput rose through `W=16` (no `plateau`): `5.6 [5.4..5.6] ops/s` (`44.80 MiB/s`, `svc_cpu = 0.55`, `wal_c/s = 22.6`) at `W=1, R=2` to `15.0 [14.4..15.8] ops/s` (`120.00 MiB/s`, `svc_cpu = 0.93`, `wal_c/s = 60.8`) at `W=8, R=2` and `15.8 [15.8..16.2] ops/s` (`126.40 MiB/s`, `svc_cpu = 0.94`, `wal_c/s = 60.0`) at `W=16, R=2`, with `16.2 [16.0..17.4]` (`R=1`), `16.6 [16.2..16.8]` (`R=4`), and `16.0 [16.0..17.2] ops/s` (`R=16`) in the `W=16` reader sweep. `svc_cpu` sits at `0.93` (`W=8, R=2`) and `0.94–0.95` across all `W=16` rows (`R=1..16`), while `w_cpu(sum)` is `0.57–0.60`, `svc_wrM/s` is `6.13–6.25`, and `wal_c/s` is `60.0–62.0`.
  - **Run 2:** Throughput rose from `5.0 [5.0..5.2] ops/s` (`40.00 MiB/s`, `svc_cpu = 0.53`, `wal_c/s = 20.2`) at `W=1, R=2` to `13.8 [13.4..14.0] ops/s` (`110.40 MiB/s`, `svc_cpu = 0.77`, `wal_c/s = 55.0`) at `W=8, R=2` (best `W=8`; reader sweep `13.6 [13.6..14.0]` at `R=1`, `14.4 [12.8..14.8]` at `R=4`, `14.0 [13.0..14.8] ops/s` at `R=16`) and hit `plateau` at `W=16, R=2` (`13.6 [13.4..14.0] ops/s`, `108.80 MiB/s`, `svc_cpu = 0.75`, `wal_c/s = 54.0`). At `W=8..16`, none of the sampled columns shows a limit on its own (`svc_cpu = 0.75–0.78`, `w_cpu(sum) = 0.47–0.51`, `r_cpu(sum) <= 0.11`, `wal_c/s = 53.7–57.5`, `svc_wrM/s = 4.62–4.92`).
  - **Run 1 vs Run 2:** Run 1 reached `15.8 [15.8..16.2] ops/s` (`126.40 MiB/s`, `svc_cpu = 0.94`, `svc_wrM/s = 6.14`) at `W=16, R=2` and `16.6 [16.2..16.8] ops/s` (`132.80 MiB/s`) at `W=16, R=4`, whereas Run 2 stopped rising at `W=16, R=2` (`plateau`, `13.6 [13.4..14.0] ops/s`, `108.80 MiB/s`, `svc_cpu = 0.75`, `svc_wrM/s = 4.62`) after peaking at `13.8 [13.4..14.0] ops/s` at `W=8, R=2` (`14.4 [12.8..14.8] ops/s` at `W=8, R=4`).

- **`hot_file_disjoint_extents` (`4 KiB`, publication point `fsync`):**
  - **Run 1:** Throughput rose through `W=16` (no `plateau`): `29.8 [25.4..30.8] ops/s` (`0.12 MiB/s`, `wal_c/s = 30.2`) at `W=1, R=2` to `496.0 [473.0..501.4] ops/s` (`1.94 MiB/s`, `wal_c/s = 503.4`) at `W=16, R=2`, with `506.0 [496.0..507.4]` (`R=1`), `485.8 [485.4..500.0]` (`R=4`), and `498.2 [496.2..504.6] ops/s` (`R=16`) in the `W=16` reader sweep. None of the sampled columns shows a limit (`svc_cpu <= 0.15`, `w_cpu(sum) <= 0.10`, `r_cpu(sum) <= 0.15`, `wal_c/s <= 514.2`).
  - **Run 2:** Throughput rose through `W=16` (no `plateau`): `26.2 [24.8..27.8] ops/s` (`0.10 MiB/s`, `wal_c/s = 26.4`) at `W=1, R=2` to `214.0 [213.2..216.8] ops/s` (`wal_c/s = 216.9`) at `W=8, R=2` and `297.8 [295.8..298.8] ops/s` (`1.16 MiB/s`, `wal_c/s = 302.5`) at `W=16, R=2`, with `274.0 [272.0..295.2]` (`R=1`), `279.8 [223.4..282.0]` (`R=4`), and `307.2 [261.8..307.6] ops/s` (`R=16`) in the `W=16` reader sweep. At `W=16`, `wal_c/s` is `276.6–312.2` (in the same `287.9–303.3 wal_c/s` band as Run 2 `locked_counter` `W=4..16`), while `svc_cpu` is `0.05–0.07`, `w_cpu(sum)` is `0.06–0.07`, and `r_cpu(sum) <= 0.09`.
  - **Run 1 vs Run 2:** From `W=8, R=2` to `W=16, R=2`, Run 1 increased from `249.6 [246.2..254.0]` to `496.0 [473.0..501.4] ops/s` (`wal_c/s` `253.6` to `503.4`), while Run 2 increased from `214.0 [213.2..216.8]` to `297.8 [295.8..298.8] ops/s` (`wal_c/s` `216.9` to `302.5`).

- **`hot_extent_subpage` (`64 B`, publication point `fsync`):**
  - **Run 1:** Throughput hit `plateau` at `W=2, R=2` (`37.2 [37.0..39.4] ops/s`, `wal_c/s = 37.8`) below best `W=1, R=2` (`39.0 [36.4..43.4] ops/s`, `wal_c/s = 39.6`; `W=1` reader sweep `37.0 [35.0..38.4]` at `R=1`, `37.8 [36.8..38.2]` at `R=4`, `39.2 [32.0..41.8] ops/s` at `R=16`), and fell to `33.4 [32.4..34.4]` (`W=8, R=2`) and `32.2 [32.0..33.0] ops/s` (`W=16, R=2`). None of the sampled resource columns shows a limit (`wal_c/s = 32.8–39.8`, `svc_cpu <= 0.28`, `w_cpu(sum) <= 0.10`, `r_cpu(sum) <= 0.36`).
  - **Run 2:** Throughput hit `plateau` at `W=2, R=2` (`35.6 [34.4..36.4] ops/s`, `wal_c/s = 36.2`, best `W=2`; `W=2` reader sweep `36.4 [36.0..36.4]` at `R=1`, `34.0 [30.0..34.6]` at `R=4`, `34.8 [27.8..35.4] ops/s` at `R=16`) against `35.4 [34.6..35.4] ops/s` at `W=1, R=2`, and fell to `29.4 [28.6..32.2]` (`W=8, R=2`) and `29.6 [28.2..32.0] ops/s` (`W=16, R=2`). None of the sampled resource columns shows a limit (`wal_c/s = 29.8–36.8`, `svc_cpu <= 0.35`, `w_cpu(sum) <= 0.10`, `r_cpu(sum) <= 0.40`).
  - **Run 1 vs Run 2:** Both runs hit `plateau` at `W=2, R=2` with `39.0` to `32.2 ops/s` across `W=1..16, R=2` in Run 1 versus `35.4` to `29.6 ops/s` in Run 2, and `ExtentVersionConflict` counts of `17, 52, 120, 269` (Run 1) versus `19, 54, 123, 269` (Run 2) at `W=2, 4, 8, 16, R=2`.

- **`locked_counter` (`8 B`, publication point `unlock`):**
  - **Run 1:** Throughput peaked at `W=1, R=2` (`37.4 [37.0..40.0] ops/s`, `wal_c/s = 112.8`; `W=1` reader sweep `37.2 [37.0..38.4]` at `R=1`, `37.0 [36.6..40.4]` at `R=4`, `37.0 [35.8..39.6] ops/s` at `R=16`), hit `plateau` at `W=2, R=2` (`32.2 [31.8..33.6] ops/s`, `wal_c/s = 454.1`), and declined to `27.0 [24.0..27.6]` (`W=4, R=2`), `19.8 [17.4..19.8]` (`W=8, R=2`), and `14.8 [14.4..15.6] ops/s` (`W=16, R=2`). At `W=8, R=2` and `W=16, R=2`, `wal_c/s` flattens at `2165.8` (`svc_wrM/s = 8.64`, `svc_cpu = 0.35`) and `1926.5` (`svc_wrM/s = 7.69`, `svc_cpu = 0.31`, `w_cpu(sum) = 0.16`).
  - **Run 2:** Throughput peaked at `W=1, R=2` (`28.4 [26.6..28.6] ops/s`, `wal_c/s = 85.6`; `W=1` reader sweep `28.0 [27.4..28.4]` at `R=1`, `27.8 [27.6..28.8]` at `R=4`, `28.2 [27.0..28.6] ops/s` at `R=16`), hit `plateau` at `W=2, R=2` (`15.6 [15.0..15.8] ops/s`, `wal_c/s = 212.3`), and declined to `13.6 [12.8..13.8]` (`W=4, R=2`), `7.8 [7.8..9.0]` (`W=8, R=2`), and `4.8 [4.6..4.8] ops/s` (`W=16, R=2`). `wal_c/s` flattens at `288.0` (`W=4, R=2`), `303.3` (`W=8, R=2`), and `287.9` (`W=16, R=2`) while `svc_cpu` is `0.05–0.06` and `w_cpu(sum)` is `0.03`.
  - **Run 1 vs Run 2:** Run 1 declined from `37.4` (`W=1, R=2`) to `14.8 ops/s` (`W=16, R=2`) as `wal_c/s` rose to `2165.8` (`W=8`) and `1926.5` (`W=16`), whereas Run 2 declined from `28.4` (`W=1, R=2`) to `4.8 ops/s` (`W=16, R=2`) as `wal_c/s` flattened at `287.9–303.3` across `W=4..16, R=2`.

- **`lease_handoff` (`4 KiB`, publication point `close`):**
  - **Run 1:** Throughput peaked at `W=1, R=2` (`31.4 [29.2..31.8] ops/s`, `0.12 MiB/s`, `wal_c/s = 94.6`; `W=1` reader sweep `29.6 [28.4..32.8]` at `R=1`, `29.8 [29.6..30.8]` at `R=4`, `31.2 [29.2..33.4] ops/s` at `R=16`), hit `plateau` at `W=2, R=2` (`30.6 [28.4..30.8] ops/s`, `wal_c/s = 122.8`), and stayed `30.4 [29.8..30.6]` (`W=4`), `30.4 [29.6..31.4]` (`W=8`), and `29.6 [26.8..30.8] ops/s` (`W=16`). Across `W=1..16, R=2`, none of the sampled columns shows a limit (`wal_c/s = 94.6–122.8`, `svc_cpu <= 0.35`, `w_cpu(sum) <= 0.28`, `r_cpu(sum) <= 0.17`); at `W=1, R=16`, `svc_cpu` is `1.02` and `r_cpu(sum)` is `1.03` at `31.2 [29.2..33.4] ops/s`.
  - **Run 2:** Throughput rose from `22.6 [20.8..24.0] ops/s` (`0.09 MiB/s`, `wal_c/s = 68.2`) at `W=1, R=2` to `24.6 [19.4..24.8] ops/s` (`0.10 MiB/s`, `wal_c/s = 98.4`) at `W=2, R=2` (best `W=2`; `W=2` reader sweep `23.0 [16.4..23.6]` at `R=1`, `23.6 [22.4..23.8]` at `R=4`, `23.6 [23.2..24.0] ops/s` at `R=16`), hit `plateau` at `W=4, R=2` (`24.0 [22.2..24.2] ops/s`, `wal_c/s = 97.1`), and dropped to `21.2 [16.4..23.6]` (`W=8`) and `21.2 [20.8..23.2] ops/s` (`W=16`). Across `W=1..16, R=2`, none of the sampled columns shows a limit (`wal_c/s = 68.2–98.4`, `svc_cpu <= 0.32`, `w_cpu(sum) <= 0.21`, `r_cpu(sum) <= 0.19`); at `W=2, R=16`, `svc_cpu` is `1.02` and `r_cpu(sum)` is `1.02` at `23.6 [23.2..24.0] ops/s`.
  - **Run 1 vs Run 2:** Run 1 held `29.6–31.4 ops/s` (`wal_c/s = 89.2–122.8`) across all rows, whereas Run 2 held `21.2–24.6 ops/s` (`wal_c/s = 68.2–98.4`).

#### Time-to-Observe (Cross-Host vs Same-Host), `skipped`, `neg_tto`, and Clock Offsets

Read this table and the notes under it with "Where time-to-observe does not measure visibility" above: the `hot_file_disjoint_extents` rows at `W=16` and the `disjoint_files (large)` rows at `W=8` and `W=16` are not visibility latency, and the `W=16, R=4` large-file row is a single sample.

Table of cross-host `tto_ms` (p50 and p99 with `[min..max]` across repetitions), same-host `same_p50/p99`, `skipped`, and `neg_tto` at `W=1, R=2` and at the best `W` (`R=2`, plus `W=16, R=4` and `W=16, R=16` for Run 1 `disjoint_files (large)` where `W=16, R=2` recorded `0 observed`):

| Scenario | Run | Row (`W, R`) | Cross-host p50 (ms) | Cross-host p99 `[min..max]` (ms) | Same-host p50/p99 (ms) | `skipped` | `neg_tto` |
|---|---|---|---:|---:|---:|---:|---:|
| `disjoint_files (small)` | Run 1 | `W=1, R=2` (`1/0, 1/1`) | `24.86` | `52.21 [47.08..55.74]` | `24.17/56.58` | `198` | `0` |
| `disjoint_files (small)` | Run 1 | best `W=16, R=2` (`8/8, 1/1`) | `24.62` | `49.79 [49.06..59.24]` | `24.01/45.09` | `13011` | `0` |
| `disjoint_files (small)` | Run 2 | `W=1, R=2` (`1/0, 1/1`) | `24.85` | `52.22 [46.81..52.71]` | `23.84/46.71` | `111` | `0` |
| `disjoint_files (small)` | Run 2 | best `W=8, R=2` (`4/4, 1/1`) | `24.71` | `49.37 [47.08..54.24]` | `24.73/63.81` | `5624` | `0` |
| `disjoint_files (large)` | Run 1 | `W=1, R=2` (`1/0, 1/1`) | `14.04` | `52.77 [50.86..78.60]` | `13.30/60.54` | `0` | `0` |
| `disjoint_files (large)` | Run 1 | best `W=16, R=2` (`8/8, 1/1`) | `n/a (0 observed)` | `n/a (0 observed)` | `n/a` | `0` | `0` |
| `disjoint_files (large)` | Run 1 | `W=16, R=4` (`8/8, 2/2`) | `472.09` | `472.09 [472.09..472.09]` | `400.47/400.47` | `10` | `0` |
| `disjoint_files (large)` | Run 1 | `W=16, R=16` (`8/8, 8/8`) | `781.74` | `2392.30 [1902.86..2487.32]` | `764.80/2536.95` | `186` | `3` |
| `disjoint_files (large)` | Run 2 | `W=1, R=2` (`1/0, 1/1`) | `10.80` | `51.07 [48.29..57.73]` | `11.20/55.33` | `0` | `2` |
| `disjoint_files (large)` | Run 2 | best `W=8, R=2` (`4/4, 1/1`) | `396.25` | `1237.49 [1218.50..1313.48]` | `425.61/1254.00` | `134` | `6` |
| `hot_file_disjoint_extents` | Run 1 | `W=1, R=2` (`1/0, 1/1`) | `24.08` | `61.26 [60.34..64.85]` | `25.26/62.55` | `120` | `0` |
| `hot_file_disjoint_extents` | Run 1 | best `W=16, R=2` (`8/8, 1/1`) | `107.97` | `140.48 [135.86..150.25]` | `103.24/168.08` | `9302` | `0` |
| `hot_file_disjoint_extents` | Run 2 | `W=1, R=2` (`1/0, 1/1`) | `24.22` | `56.03 [55.71..66.74]` | `23.94/64.58` | `121` | `0` |
| `hot_file_disjoint_extents` | Run 2 | best `W=16, R=2` (`8/8, 1/1`) | `112.73` | `168.42 [141.64..177.68]` | `115.70/178.58` | `4703` | `0` |
| `hot_extent_subpage` | Run 1 | `W=1, R=2` (best `W=1`) | `29.82` | `62.37 [53.63..72.48]` | `29.31/66.08` | `78` | `0` |
| `hot_extent_subpage` | Run 2 | `W=1, R=2` (`1/0, 1/1`) | `26.31` | `57.33 [49.92..68.03]` | `24.42/53.68` | `41` | `0` |
| `hot_extent_subpage` | Run 2 | best `W=2, R=2` (`1/1, 1/1`) | `25.32` | `69.65 [59.69..203.82]` | `25.10/52.87` | `40` | `0` |
| `locked_counter` | Run 1 | `W=1, R=2` (best `W=1`) | `26.83` | `64.14 [51.41..65.50]` | `28.84/61.14` | `50` | `0` |
| `locked_counter` | Run 2 | `W=1, R=2` (best `W=1`) | `22.72` | `46.05 [44.11..47.02]` | `21.19/57.50` | `4` | `0` |
| `lease_handoff` | Run 1 | `W=1, R=2` (best `W=1`) | `24.48` | `55.93 [44.83..161.25]` | `24.69/49.78` | `15` | `0` |
| `lease_handoff` | Run 2 | `W=1, R=2` (`1/0, 1/1`) | `21.54` | `45.16 [45.00..76.56]` | `20.64/59.62` | `2` | `2` |
| `lease_handoff` | Run 2 | best `W=2, R=2` (`1/1, 1/1`) | `21.45` | `56.33 [44.35..68.69]` | `21.63/59.24` | `0` | `1` |

- **Other multi-writer TTO rows:** In Run 2 `disjoint_files (small)` at `W=16, R=2` (`plateau`), cross-host `tto_ms` rose to `43.43` p50 / `291.45 [68.42..511.12]` p99 (`same_p50/p99 = 36.23/344.83`, `skipped = 2657`). In Run 1 `disjoint_files (large)` at `W=8, R=2`, cross-host `tto_ms` was `328.80` p50 / `1342.87 [1325.16..1588.97]` p99 (`same_p50/p99 = 272.94/1116.27`, `skipped = 149`, `neg_tto = 6`), and at `W=16, R=1` (`8/8, 0/1`) and Run 2 `W=16, R=2` (`8/8, 1/1`) both cross-host and same-host were `n/a (0 observed)`. In `hot_file_disjoint_extents`, cross-host p50 shifted from `24.08 ms` (Run 1) and `24.22 ms` (Run 2) at `W=1, R=2` to `102.89–107.97 ms` (Run 1) and `96.18–112.73 ms` (Run 2) across `W=2..16, R=2`, with same-host p50 shifting alongside (`25.26` to `102.72–103.24 ms` in Run 1; `23.94` to `96.31–115.70 ms` in Run 2). On `W=1, R=1` (`1/0, 0/1`) rows (`hot_extent_subpage`, `locked_counter`, `lease_handoff` in Run 1; `locked_counter` in Run 2), `same_p50/p99` is `n/a` because the writer is on `hostA` and the observer is on `hostB`.
- **`skipped` and sample coverage:** `skipped` counts records skipped by head-polling across all 3 repetitions and excluded from `tto_ms` and `same_p50/p99`. In `disjoint_files (small)` and `hot_file_disjoint_extents`, `skipped` scales with `W` and `R`: in Run 1 `disjoint_files (small)`, `skipped` rises from `198` (`W=1, R=2`) to `13011` (`W=16, R=2`, where `514.2 ops/s` over 3 × 5 s windows produces ~7,713 writes × 2 observers) and `100462` (`W=16, R=16`), and in Run 1 `hot_file_disjoint_extents`, from `120` (`W=1, R=2`) to `9302` (`W=16, R=2`) and `75397` (`W=16, R=16`); in Run 2, `skipped` reaches `5624` (`W=8, R=2`) and `42930` (`W=8, R=16`) in `disjoint_files (small)`, and `4703` (`W=16, R=2`) and `35261` (`W=16, R=16`) in `hot_file_disjoint_extents`. On those rows, percentiles rest on the non-skipped subset rather than every write. In `disjoint_files (large)` Run 1 `W=16, R=4`, `skipped = 10` and `p50 = p95 = p99 = max = 472.09 ms` (`same_p50/p99 = 400.47/400.47`), a single sample. In `hot_extent_subpage`, `locked_counter`, and `lease_handoff`, `skipped` is `0–59` across all `W >= 2, R=2` rows in both runs (`0–527` in `W=1`/`W=2` reader sweeps).
- **`neg_tto` counts:** All three `fsync` scenarios (`disjoint_files (small)`, `hot_file_disjoint_extents`, `hot_extent_subpage`) recorded `neg_tto = 0` on every row in both runs. In Run 1, only `disjoint_files (large)` recorded `neg_tto > 0`: `10` (`W=2, R=2`), `29` (`W=4, R=2`), `6` (`W=8, R=2`), and `3` (`W=16, R=16`). In Run 2, all three `close`/`unlock` scenarios recorded `neg_tto > 0`: `disjoint_files (large)` on 7 of 8 rows (`2` at `W=1, R=2`; `22` at `W=2, R=2`; `28` at `W=4, R=2`; `6` at `W=8, R=2`; `2` at `W=8, R=1`; `11` at `W=8, R=4`; `60` at `W=8, R=16`), `locked_counter` at `W=4, R=2` (`4`), `W=8, R=2` (`12`), and `W=16, R=2` (`43`, where cross-host p50 is `-12.30 ms`, p99 is `62.60 [60.46..67.33] ms`, and same-host p50/p99 on one clock is `-0.52/65.66 ms`), and `lease_handoff` on 6 rows (`2` at `W=1, R=2`; `1` at `W=2, R=2`; `12` at `W=8, R=2`; `4` at `W=2, R=1`; `4` at `W=2, R=4`; `1` at `W=2, R=16`).
- **Comparison with clock offset bound:** From the printed start and end peer-minus-driver offsets (Run 1 start `hostA=+0.7 ± 19.1 us`, `hostB=-8.0 ± 63.6 us`, end `hostA=-14.7 ± 35.2 us`, `hostB=+4.7 ± 65.3 us`; Run 2 start `hostA=+2.7 ± 20.7 us`, `hostB=+23.8 ± 69.8 us`, end `hostA=-5.7 ± 24.2 us`, `hostB=-9.2 ± 64.2 us`), the peer-to-peer offset bound `|offset_B - offset_A| + unc_A + unc_B` at start and end of both runs is `91.4 us` (Run 1 start), `119.9 us` (Run 1 end), `111.6 us` (Run 2 start), and `91.9 us` (Run 2 end), i.e., `<= 0.12 ms`. That `<= 0.12 ms` bound is two orders of magnitude below every measured cross-host p50 (`10.80–781.74 ms` on positive rows, `-12.30 ms` on Run 2 `locked_counter` `W=16, R=2`) and p99 (`35.84–2392.30 ms`).

#### Fairness, Waits, and Errors

- **`hot_extent_subpage`:**
  - Errors: `ExtentVersionConflict` occurred on every `W >= 2` row and `0` on every `W=1` row. Run 1: `17` (`W=2, R=2`), `52` (`W=4, R=2`), `120` (`W=8, R=2`), `269` (`W=16, R=2`). Run 2: `19` (`W=2, R=2`), `54` (`W=4, R=2`), `123` (`W=8, R=2`), `269` (`W=16, R=2`), plus `20` (`W=2, R=1`), `20` (`W=2, R=4`), and `18` (`W=2, R=16`).
  - Fairness and waits: Run 1 recorded `fair = 77..109(0.71)` at `W=2, R=2`, `0..202(0.00)` at `W=4, R=2`, `0..68(0.00)` at `W=8, R=2`, and `0..89(0.00)` at `W=16, R=2`, with `starve_ms = 5000.00 ms` on all four `W >= 2` rows. Run 2 recorded `8..164(0.05)` at `W=2, R=2`, `4..178(0.02)` at `W=2, R=1`, and `0.00` on `W=4, R=2` (`0..98`), `W=8, R=2` (`0..67`), `W=16, R=2` (`0..32`), `W=2, R=4` (`0..150`), and `W=2, R=16` (`0..174`), with `starve_ms = 5000.00 ms` on all seven `W >= 2` rows.
- **`locked_counter` (`0` errors in both runs):**
  - Run 1: `fair` fell from `1.00` (`W=1`) to `39..122(0.32)` (`W=2, R=2`), `23..41(0.56)` (`W=4, R=2`), `8..17(0.47)` (`W=8, R=2`), and `0..14(0.00)` (`W=16, R=2`), while `starve_ms` rose across those rows: `761.01`, `1384.19`, `2090.26`, and `5000.00 ms`.
  - Run 2: `fair` fell from `1.00` (`W=1`) to `34..45(0.76)` (`W=2, R=2`), `10..33(0.30)` (`W=4, R=2`), `3..7(0.43)` (`W=8, R=2`), and `0..4(0.00)` (`W=16, R=2`), while `starve_ms` rose across those rows: `288.16`, `1619.41`, `3448.37`, and `5000.00 ms`.
- **`lease_handoff` (`0` errors in both runs):**
  - Run 1: `fair` fell from `1.00` (`W=1`) to `38..104(0.37)` (`W=2, R=2`), `26..49(0.53)` (`W=4, R=2`), `9..34(0.26)` (`W=8, R=2`), and `3..16(0.19)` (`W=16, R=2`), while `starve_ms` rose across those rows: `1174.21`, `1226.23`, `1749.54`, and `4475.80 ms`.
  - Run 2: `fair` fell from `46..51(0.90)` (`W=2, R=2`) to `18..39(0.46)` (`W=4, R=2`), `8..25(0.32)` (`W=8, R=2`), and `2..12(0.17)` (`W=16, R=2`), and reached `42..76(0.55)` (`W=2, R=4`) and `15..103(0.15)` (`W=2, R=16`); `starve_ms` reached `1049.11` (`W=4, R=2`), `2960.79` (`W=8, R=2`), `4912.08` (`W=16, R=2`), and `2244.23 ms` (`W=2, R=16`).
- **Remaining scenarios (`0` errors in both runs):**
  - `disjoint_files (large)`: `fair` reached `4..6(0.67)` at `W=16` (`R=2, 4, 16`) in Run 1 with `starve_ms` up to `2223.61 ms` (`W=16, R=16`; `1567.84 ms` at `W=16, R=2`), and `7..9(0.78)` (`W=8, R=1, 4`) and `4..5(0.80)` (`W=16, R=2`) in Run 2 with `starve_ms` up to `1675.65 ms` (`W=16, R=2`).
  - `disjoint_files (small)`: `fair` stayed `0.78–1.00` in Run 1 (`starve_ms` up to `349.95 ms` at `W=16, R=4`) and `0.86–1.00` in Run 2 (`starve_ms` up to `890.60 ms` at `W=16, R=2`).
  - `hot_file_disjoint_extents`: `fair` stayed `0.76–1.00` in Run 1 (`starve_ms` up to `316.77 ms` at `W=16, R=2`) and `0.66–1.00` in Run 2 (`73..110(0.66)` at `W=16, R=2`, `starve_ms` up to `575.82 ms` at `W=16, R=4`).

### Decided

This record decides nothing about the Volume design by itself; it is the baseline for the follow-ups on issue `#1380` (group commit for the volume log, contended lock requests that commit to the log, extent conflicts and fairness, and lease handoff), each of which will be compared against it in the same run on the same machines.

