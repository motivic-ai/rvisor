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
