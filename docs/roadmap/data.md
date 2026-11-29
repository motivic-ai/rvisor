# Data Swath — Roadmap for Handover

**Owned crates:** `rvisor-lease` (shared), `rvisor-infra-data` (infra), `rvisor-worker-data` (worker), `rvisor-warden-data` (warden). All four carry `#![forbid(unsafe_code)]` with zero external Rust dependencies beyond workspace crates (`rvisor-protocol`, `rvisor-blob`, `rvisor-ring`, plus `rvisor-infra-log` in Wave 3).  
**Related docs on `main`:** `docs/swaths/data.md`, `crates/rvisor-infra-data/WIRE_PROTOCOL.md`, `crates/rvisor-lease/BENCHMARKS.md`, `crates/rvisor-worker-data/BENCHMARKS.md`, `crates/rvisor-infra-data/BENCHMARKS.md`.  
**Host verification note:** All local runs below were executed on `x86_64`, AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, Ubuntu 24.04 on WSL2 (`Linux 6.18.58.1-microsoft-standard-WSL2`), `rustc 1.100.0 (0ef1bc386 2026-11-09)`, Python `3.12.3`. `arm64` unit/integration tests are verified only via GitHub Actions `Linux (arm64)` CI runners (no local `arm64` benchmarks).

---

## 1. State on `main`

- **Swath registration & crate scaffolding (PR #108):** 4 `#![forbid(unsafe_code)]` crates wired into workspace `Cargo.toml` and root `AGENTS.md`. Verify: `cargo xtask check` -> exit 0 (`==> All checks passed.`).
- **`rvisor-lease` — generalized lease/lock engine (PR #132):** `LeaseEngine`, `Clock`/`SystemClock`/`ManualClock`, monotonic `FencingToken`, `LeaseMode::{Exclusive, Reentrant, Shared}`, `LeaseCheckOk`/`LeaseCheckError::{Expired, Taken, NotHeld}`, token-fenced recall progress, leader-change grace, `RVLC`/`RVLS` binary WAL/snapshot codecs, `VolumeLeaseAdapter`.
  - Unit/integration: `cargo test -p rvisor-lease` -> `28 passed; 0 failed` (`1 ignored` bench).
  - Benchmarks (`0b70e0a`, `crates/rvisor-lease/BENCHMARKS.md`): `cargo test --release -p rvisor-lease --test bench -- --ignored --nocapture --test-threads=1` -> `36.23 M ops/s` (9.06 M cycles/s, p50 130 ns) at 1 resource; `33.61 M ops/s` at 10k resources; `RLock` depth=8 `42.11 M ops/s`; `RWLock` 16 readers `12.61 M ops/s`; WAL codec+apply `9.67 M cmds/s`.
- **`rvisor-worker-data` & `rvisor-warden-data` — local shared-memory fast path & lease guardian (PR #136):** Direct single-reader `ShmRing` Queue (`LocalShmQueueProducer`/`Consumer` over `rvisor-ring`), competing multi-reader broker (`LocalMultiReaderQueue`), `LocalRing`, `WorkerDataDaemon` + `run_data_relay_main`, `WardenDataClient` over `SCM_RIGHTS` + `rvisor_ring::RingPair` (`RVDR` binary framing), `LeaseGuardian` monotonic expiry stop, `DataSessionSnapshot` (strips 100% of leases/claims on snapshot/clone). Zero dependency on `rvisor-infra-data`.
  - Unit/integration: `cargo test -p rvisor-worker-data -p rvisor-warden-data` -> `27 + 17 = 44 passed; 0 failed` (`3 ignored` bench).
  - Benchmarks (`bc153c7`, `crates/rvisor-worker-data/BENCHMARKS.md`): `cargo test --release -p rvisor-worker-data --test bench -- --ignored --nocapture --test-threads=1` -> single-reader `ShmRing` Queue `batch=64` `144.70–147.52 M msgs/s` (64 B, 45.7–46.2× competing broker), `26.03–27.67 M msgs/s` (1 KiB, 24.83–26.39 GiB/s), `7.10–7.41 M msgs/s` (4 KiB, 27.07–28.25 GiB/s); cross-process `Ping` RTT `240 ns p50 / 290–381 ns p99`; cross-process Ring 64 B `batch=256` `43.55–44.46 M msgs/s`; `LeaseGuardian::any_breached_at` `7.66–7.85 ns/op`.
- **`rvisor-worker --personality data` (PR #182, control contract):** `rvisor-worker` dispatches `--personality data` (and `argv[0]` `rvisor-worker-data`/`data`) to `rvisor_worker_data::run_data_relay_main`. Verify: `cargo test -p rvisor-worker -- cli::tests` -> exit 0.
- **`rvisor-infra-data` — core data primitives service & binary (PR #138):** All primitives (`Ring`, `Queue` with `single_reader` fast path + multi-reader visibility/ack/nack, `Dict` with `DictCas`/`DictTx`, `Counter` with global bounds/CAS, `Lock`/`RLock`/`RWLock`, `Future` with read/write capabilities & at-least-once fanout), named vs session-ephemeral catalog, `rvisor-blob` >64 KiB spilling + `DataService::live_blob_roots()`, `LocalWalDataLog` (`memory`/`buffered`/`fdatasync` group-commit), 3-node regional majority-quorum `ReplicateLogBatch`, 2-region CRDT delta sync (`regional`) + home-leader forwarding & `stale_ok` (`global`), `RVDT` v1 TCP/Unix server (`WIRE_PROTOCOL.md`), standalone binary `rvisor-infra-data --listen --state-dir --addr-file --durability`.
  - Unit/integration: `cargo test -p rvisor-infra-data` -> `32 passed; 0 failed` (`2` unit + `1` bench smoke + `29` integration; `1` bench ignored).
  - Benchmarks (`f387bf0`, `crates/rvisor-infra-data/BENCHMARKS.md`): `cargo test --release -p rvisor-infra-data --test bench -- --ignored --nocapture --test-threads=1` -> Ring append 64 B `B=1024, pipe=8` `18.99–19.36 M msgs/s` (`1,158.9–1,181.7 MiB/s`); Ring fetch `13.75–13.94 M msgs/s`; Queue single-reader vs multi-reader+ack `1.43–1.46 M` vs `911–934 k msgs/s` (`1.56–1.60×`); 16-thread durable Counter group-commit `4,186–5,039 ops/s` (`4.78–5.79×` 1-thread).
- **Python SDK, `rvisor local up`, and E2E `data` tier (PR #144 & PR #168, devex):** Pure-Python stdlib binary `RVDT` v1 client (`python/src/rvisor/data_client.py`), `rvisor.{Ring, Queue, Dict, Counter, Lock, RLock, RWLock, Future}` (`data.py`), `App.run()` ephemeral session reaping (`sdk.py`), `rvisor local up --mode real` spawning `rvisor-infra-data` (`crates/rvisor/src/local.rs`), `e2e/run_e2e.py --tier data` (7 live cases).
  - Verify: `cargo test -p rvisor --test local_stack_sigterm` -> `3 passed; 0 failed`; `cargo xtask e2e` -> Python unit tests + unified E2E (including all 7 `data.*` cases, 0 skipped, 0 failed; last run on Wave 3 `222bcdf` passed `38/38` Python unit + `24/24` live E2E).
- **Swath status doc (PR #213):** `docs/swaths/data.md` synced to all merged PRs above (`#108`, `#132`, `#136`, `#138`, `#144`, `#168`, `#182`, `#185`).

---

## 2. In Flight

- **Branch `data-wave3-lease-raft-hillclimb` (worktree `/home/jackie/proj/rvisor-worktrees/data-wave3-lease-raft-hillclimb`, HEAD `edf68df`, pushed to `origin`, no PR opened yet):**
  - **What it is (strictly `Cargo.lock` + `crates/rvisor-infra-data/**` vs `origin/main`):**
    1. `632cc57`: Refactors `src/lock.rs` + `src/service.rs` onto `rvisor_lease::LeaseEngine` (-106 net LOC).
    2. `48b15ac`: Binds `rvisor-infra-data` onto `rvisor_infra_log::raft::{RaftNode, ReplicatedLog, StateMachine}` (`src/raft_log.rs`, `DataRaftStateMachine` with CRC32C-verified `RVDS` snapshots, `on_leader_noop`, `ReadIndex` term sync, `NotLeader` redirect hints, canonical primitive snapshots, and 3 unignored 3-node TCP `WalDurability::Fdatasync` tests in `tests/raft_integration.rs`).
    3. `222bcdf`: Pipelined `FLAG_DURABLE` burst coalescing (`server.rs`/`service.rs`, folding unbounded contiguous `CounterAdd` deltas with `checked_add` fallback), decoupled `GroupCommitHandle` lock/condvar + atomic fast path (`log.rs`), `DurableApplyQueue` one-shot `drain_synced`, disk-backed `LocalWalDataLog` without duplicate RAM payload clones + zero-copy `writev` `WAL_CMD_RING_APPEND_INLINE`, pure-Rust slice-by-16 CRC32C (`util.rs`), and 3 regression tests (`integration.rs`).
    4. `3578225`: Imports `tests/comparator_bench.rs` and updates `COMPARATOR_BENCHMARKS.md` + `BENCHMARKS.md` with 3-trial `--release` before-vs-after numbers measured at clean commit `222bcdf` (`CounterAdd 16c P=16 WAL fdatasync`: `3.3–5.5k -> 127.0–158.4k ops/s`, **25.75×** gain, beating Valkey 7.2 `106.9–119.9k` by **1.17×**; `Lock 16c fdatasync`: **1.47×** Valkey; `RingAppend 4 KiB B=256 WAL buf`: **1.46×** NATS JS File).
    5. `edf68df`: Merges `origin/main` cleanly while preserving PR #138's `replicate_log_batch_applies_earlier_persisted_entries_before_newer_batch` test.
  - **Builds & passes:** Yes (`edf68df`: `cargo xtask check` exit 0; `cargo test -p rvisor-infra-data` -> `41 passed; 0 failed` [`5` unit + `1` bench smoke + `32` integration + `3` Raft]; live `cargo xtask e2e` verified on `222bcdf` -> `38/38` Python unit + `24/24` E2E; 3-trial `comparator_bench` + `bench` passed on `222bcdf`).
  - **What is left:** Open `[data]` PR targeting `main`, run independent non-author adversarial critic review (especially on `raft_log.rs`, `GroupCommitHandle`, `DurableApplyQueue`, pipelined durable burst atomicity/error handling, and disk-backed `LocalWalDataLog` compaction/offsets), address findings, verify green `x86_64` + `arm64` CI, merge to `main`, and refresh `docs/swaths/data.md`.
  - **Review findings not yet answered:** Independent critic review has not yet been run on Wave 3. One non-blocking minor item carried over from PR #138 critic `b9589bd8`: in `handle_replicate_log_batch` (`src/service.rs`), re-read `self.log.last_index()` *after* locking `self.applied_index` so concurrent `ReplicateLogBatch` RPCs cannot observe a stale `local_last`.
- **Draft PR #174 (`data-bench-comparators`, worktree `/home/jackie/proj/rvisor-worktrees/data-bench-comparators`, HEAD `ce2c655`, base `data-infra-core`):**
  - **What it is:** Baseline pre-hill-climb Valkey 7.2 / NATS 2.10 comparator suite (`5ac67e1`) and 3-trial results (`ce2c655`).
  - **Builds & passes:** Passed on `data-infra-core`; **superseded** by `data-wave3-lease-raft-hillclimb`.
  - **What is left:** Close draft PR #174 once Wave 3 PR is opened/merged.
- **Merged clean worktrees still on disk (safe to prune):** `contract-data-swath` (`edfed53`, #108), `data-lease` (`a84e902`, #132), `data-local-shm` (`467fa22`, #136), `data-python-sdk-e2e` (`0ad7927`, #144), `fix-sigterm-data-child` (`cddc79a`, #168), `data-infra-core` (`a1b8225`, #138), `data-docs-update` (`3e9eb02`, #213), `lead-data` (`485df73`, untouched coordination worktree). No uncommitted changes in any worktree.

---

## 3. Next Steps, in Order

1. **Review, verify, and merge Wave 3 (`data-wave3-lease-raft-hillclimb`), close PR #174, and refresh `docs/swaths/data.md`.**
   - **Goal:** Land `rvisor_lease::LeaseEngine` integration, `rvisor_infra_log::raft` 3-node Multi-Raft binding + CRC32C snapshots, and the 25.75× pipelined durable `fdatasync` hill-climb on `main` (unblocking durable `Function`/`Workflow`/`Step` execution on `rvisor-infra-data`, Issue #210/#216).
   - **Touches:** `crates/rvisor-infra-data/**`, `Cargo.lock`, `docs/swaths/data.md`.
   - **Done when:** Independent non-author critic issues `APPROVE` on the Wave 3 PR (checking `raft_log.rs`, `GroupCommitHandle`, `DurableApplyQueue`, pipelined durable burst B1/B3/B4 atomicity, disk-backed WAL compaction, and re-reading `last_index()` under `applied_guard` in `handle_replicate_log_batch`); `cargo xtask check` exits 0; `cargo test -p rvisor-infra-data` reports `41 passed; 0 failed` (or higher after review tests); `cargo xtask e2e` reports `0 failed, 0 skipped`; 2/2 CI green (`x86_64` + `arm64`); PR merged to `main`; draft PR #174 closed; `docs/swaths/data.md` updated with Wave 3 numbers.
   - **Depends on:** None (branch `data-wave3-lease-raft-hillclimb` is pushed at `edf68df` and passes locally).
   - **Size:** Small.

2. **Wire `rvisor-warden-data` + `rvisor-worker-data` into live `rvisor-warden` guest execution and add a 3-column (`native | runsc | rvisor`) guest data-primitive benchmark.**
   - **Goal:** Run a real static guest workload inside `rvisor-warden` exercising `Ring` and `Queue` through `WardenDataClient <-> rvisor-worker --personality data` (`RingPair`/`ShmRing`) and `LeaseGuardian`, and measure it head-to-head against native Linux and `runsc` in the same run.
   - **Touches:** `crates/rvisor-warden-data/src/{client,guardian,snapshot}.rs`, `crates/rvisor-worker-data/src/{daemon,relay,shm_queue}.rs`, plus coordinated integration with `rvisor-warden` (`kernel`) and `rvisor-bench` (`devex`).
   - **Done when:** A guest binary inside `rvisor-warden` passes an end-to-end `Ring` + `Queue` + `LeaseGuardian` expiry-stop test, and one committed command (`cargo xtask bench data` or crate bench) prints 3 columns (`native | runsc | rvisor`) from the same run on the same host across 3 trials, recorded in `BENCHMARKS.md`.
   - **Depends on:** `rvisor-worker --personality data` (merged, PR #182); `kernel` x86-64 warden guest execution & guest-to-warden channel seam (Issues #13, #172); `devex` `rvisor-bench` integration.
   - **Size:** Medium.

3. **Add the 5 non-breaking runtime hooks to `rvisor-rpc` (with `devex`) and migrate `rvisor-infra-data` + `python/src/rvisor/data_client.py` from `RVDT` v1 to unified `RVRP` v2 framing.**
   - **Goal:** Eliminate the duplicate `RVDT` framing layer and gain TLS 1.3, `GOAWAY`, `PING`, `CANCEL`, and stream multiplexing on the 16-byte `RVRP` v2 header (-16 B/RPC) without losing our Valkey/NATS throughput.
   - **Touches:** `[contract]` PR with `devex` touching `crates/rvisor-rpc/src/{wire,server}.rs` and `crates/rvisor-rpc/python/rvrpc_runtime.py` (`unix://`, `handle_unary_into` + lock hoisting in `parse_server_frames`, end-of-read-chunk batch/flush hook for pipelined `FLAG_DURABLE`, non-thread-spawning long-poll parking, `max_connections` + adaptive `MAX_READ_BYTES_PER_TICK`); then `crates/rvisor-infra-data/src/{proto,server,client,replication}.rs`, `crates/rvisor-infra-data/WIRE_PROTOCOL.md`, and `python/src/rvisor/data_client.py` (`devex`).
   - **Done when:** `cargo test -p rvisor-rpc -p rvisor-infra-data` exits 0; `cargo xtask e2e` passes `0 failed, 0 skipped`; 3-trial `cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1` matches or beats `222bcdf` baselines (`DictGet 16c B=64` ≥ 8 M keys/s, `RingAppend 64 B B=1024 pipe=8` ≥ 18 M msgs/s, `CounterAdd 16c P=16 fdatasync` ≥ 120 k ops/s).
   - **Depends on:** Step 1; PR #185 (merged on `main`); `[contract]` alignment with `devex` (5 hooks detailed in PR #185 comment `7257807604`).
   - **Size:** Medium.

4. **Expose Multi-Raft CLI flags on `rvisor-infra-data` and wire `DataService::live_blob_roots()` into `rvisor-infra-registry` GC (M4/M9 GC safety).**
   - **Goal:** Run real multi-process 3-node Raft `rvisor-infra-data` clusters via CLI flags (`--node-id`, `--raft-listen`, `--raft-peer`) and pin spilled >64 KiB `Dict`/`Future`/`Ring`/`Queue` blobs during registry GC sweeps.
   - **Touches:** `crates/rvisor-infra-data/src/{main,raft_log,service}.rs`, `crates/rvisor-infra-data/tests/raft_integration.rs`, and a small GC-root adapter coordinated with `storage` (`CompositeLiveRootSource`, PR #234).
   - **Done when:** `cargo test -p rvisor-infra-data --test raft_integration` passes a multi-process 3-node CLI cluster failover test and a blob-GC pinning test showing a 128 KiB spilled value survives registry sweep.
   - **Depends on:** Step 1; `storage` PR #234 (`CompositeLiveRootSource`).
   - **Size:** Small.

5. **Benchmark real NVMe `fdatasync` and multi-host 3-node Raft on rented Linux machines (Issue #229).**
   - **Goal:** Obtain non-WSL2 NVMe `fdatasync` numbers and real cross-host NIC numbers (single-node vs Valkey 7.2 / NATS 2.10, and 3-node Raft vs Valkey / NATS JetStream R3).
   - **Touches:** `crates/rvisor-infra-data/tests/comparator_bench.rs` (env-driven remote addresses for multi-host mode), `crates/rvisor-infra-data/COMPARATOR_BENCHMARKS.md`, `crates/rvisor-infra-data/BENCHMARKS.md`.
   - **Done when:** Issue #229 rented run completes with 3 trials and verbatim raw output + hardware description (no hostnames/credentials) committed to `COMPARATOR_BENCHMARKS.md`.
   - **Depends on:** Step 1, Step 4, Issue #229 hardware allocation.
   - **Size:** Medium.

6. **Integrate `DataSessionSnapshot` and `LeaseGuardian` with M3 snapshot/clone/resume and M8 blue-green warden handover (`U3`).**
   - **Goal:** Enforce zero split-brain on M3 sandbox clone (stripping leases and queue claims via `DataSessionSnapshot`) and zero dropped leases/duplicate frames across M8 blue-green warden upgrades (`RingPair` fd handover + `LeaseGuardian` state handoff).
   - **Touches:** `crates/rvisor-warden-data/src/{snapshot,guardian,client}.rs`, `crates/rvisor-worker-data/src/daemon.rs`, coordinated with `kernel` (`rvisor-warden-snapshot`, `rvisor-warden-control`).
   - **Done when:** Integration tests verify a cloned sandbox cannot act on a parent's `FencingToken` or unacked queue claim, and a sandbox holding a distributed `Lock` survives warden blue-green handover cleanly (`cargo test -p rvisor-warden-data -p rvisor-worker-data` + warden handover test exit 0).
   - **Depends on:** Step 2; `kernel` M3 S5a/S5b/S6 and M8 U3.
   - **Size:** Medium.

7. **Supervise `rvisor-infra-data` as `bare` on-demand jobs and feed `Queue` backlog into `rvisor-infra-autoscaler` (M5 + Compute, Issue #113/#210/#216).**
   - **Goal:** Add graceful `SIGTERM` Raft leadership transfer + drain to `rvisor-infra-data` for `bare` runtime supervision on non-reclaimable capacity, and export `QueueStats` (`queued`, `in_flight`) to `rvisor-infra-autoscaler` (`ClassSignals`) for function warm-pool scaling.
   - **Touches:** `crates/rvisor-infra-data/src/{main,raft_log,service}.rs`, coordinated with `control` (`rvisor-protocol` `bare` runtime variant, `rvisor-worker` supervisor, `rvisor-infra-autoscaler`).
   - **Done when:** E2E test starts a 3-node `bare` `rvisor-infra-data` cluster under `rvisor-worker`, rolling-restarts the leader with zero failed client ops, and autoscaler scales a function pool from `Queue` backlog.
   - **Depends on:** Step 4; `control` `bare` runtime supervision (Issue #113) and compute control plane (Issue #216).
   - **Size:** Medium.

8. **Support live migration (`L5`) and full region evacuation (`L10`/`L11`) for data Raft groups and active leases (M11).**
   - **Goal:** Preserve active data leases across live sandbox moves (`rvisor-lease` `announce_pause` + new placement-epoch session) and evacuate a region's `rvisor-infra-data` Raft groups live (`add_learner` -> `InstallSnapshot` catch-up -> `promote_learner` -> leadership transfer -> `remove_voter` -> drain -> empty check).
   - **Touches:** `crates/rvisor-infra-data/src/{raft_log,replication,service}.rs`, `crates/rvisor-warden-data/src/guardian.rs`, `crates/rvisor-lease/src/engine.rs`.
   - **Done when:** Integration test in `crates/rvisor-infra-data/tests/raft_integration.rs` evacuates a live 3-node Raft group across regions under continuous durable writes with zero lost writes and strictly monotonic fencing tokens.
   - **Depends on:** Step 4, Step 6, Step 7; `control` M11 L1/L5/L11.
   - **Size:** Large.

---

## 4. Decisions

### Made

1. **`rvisor-lease` internal indexing: per-instance randomized `FastMap` + dense `Vec` + `ActiveHolders::Single`/`Multi` + lazy deduplicating `BinaryHeap`.**
   - **Settled by:** `crates/rvisor-lease/BENCHMARKS.md` ("Latest Run — Post-Review Hardening", `bench_4_indexing_comparison_fastmap_heap_vs_stdhash_vs_btreemap` at `0b70e0a`): `8.32 M` vs `4.50 M` (`StdHash+BTreeSet`, 1.85×) vs `3.25 M` (`BTreeMap+BTreeSet`, 2.56×) cycles/s at 10k resources, and `0.49 ms` vs `1.05 ms` (2.14×) 10k bulk `tick()` reap.
   - **Reopen if:** Ordered lease-key range scans become required or adversarial HashDoS profiling reveals collisions.

2. **Lease engine sharing boundary: `rvisor-infra-data` adopts `rvisor_lease::LeaseEngine`; `rvisor-infra-volume` keeps its native integer-keyed state machine + recall heap.**
   - **Settled by:** `crates/rvisor-infra-volume/BENCHMARKS.md` (PR #178, `e1a10b3`, W1–W4): native + recall heap achieved `47.9 ns/cyc` vs `617.9 ns` (`VolumeLeaseAdapter`) / `96.2 ns` (raw `LeaseEngine`) and `2.8–5.9 ns` vs `18.2–22.7 ns` hot write checks, while gaining 10.07× on W3 / 18.5× on RPC via a recall-only binary heap. Conversely, `rvisor-infra-data` uses string/object keys and adopts `LeaseEngine` in Wave 3 (`632cc57`, -106 net LOC).
   - **Reopen if:** `rvisor-lease` adds a generic integer-keyed engine matching `47.9 ns/cyc` and `3–6 ns` hot checks without adapter sidecars.

3. **Keep all 4 data crates `#![forbid(unsafe_code)]` (encapsulating shared-memory `unsafe` in `rvisor-ring`) and use direct `ShmRing` for single-reader `Queue`.**
   - **Settled by:** `crates/rvisor-worker-data/BENCHMARKS.md` ("Spread Summary", Sections 1 & 2 at `bc153c7`): single-reader `ShmRing` Queue (`batch=64`) reaches `144.70–147.52 M msgs/s` (64 B, 45.7–46.2× competing multi-reader broker) and `27.07–28.25 GiB/s` (4 KiB); cross-process `WardenDataClient <-> WorkerDataDaemon` over `RingPair` hits `43.55–44.46 M msgs/s` (64 B, `batch=256`) and `240 ns` p50 `Ping` RTT.
   - **Reopen if:** Multi-reader overwriting same-machine `Ring` requires >44 M msgs/s without relay mediation (if so, add the `unsafe` overwriting ring inside `rvisor-ring`, as agreed with `storage` on Issue #110).

4. **Adopt unified 16-byte `RVRP` v2 framing (`crates/rvisor-rpc`, PR #185) over `RVDT` v1 (24 B), gated on 5 additive runtime hooks before cutting `rvisor-infra-data` over.**
   - **Settled by:** `crates/rvisor-rpc/BENCHMARKS.md` (`0ef4e821`: `-16 B/RPC` header, `RVRP-sync` within `+2.2–6.6 µs` of bare `RVDT-24B`, `RVRP-mux16` `2.72–2.81 M items/s`) weighed against `crates/rvisor-infra-data/BENCHMARKS.md` (`f387bf0`: `18.99–19.36 M msgs/s` `RingAppend`) and `COMPARATOR_BENCHMARKS.md` (`222bcdf`: `8.05–8.37 M keys/s` `DictGet`, `127–158 k ops/s` `CounterAdd fdatasync`).
   - **Reopen if:** `RvrpServer` with the 5 hooks still regresses `DictGet 16c B=64`, `RingAppend pipe=8`, or `CounterAdd 16c P=16 fdatasync` outside 3-trial spread (fallback: drive `rvisor_rpc::{FrameHeader, HelloPayload, StatusCode}` directly from `rvisor-infra-data`'s pipelined I/O loop).

5. **Pipelined durable burst coalescing + decoupled `GroupCommitHandle` + disk-backed WAL without duplicate RAM clones + slice-by-16 pure-Rust CRC32C (Wave 3, `222bcdf`, not yet on `main`).**
   - **Settled by:** `crates/rvisor-infra-data/COMPARATOR_BENCHMARKS.md` on branch `data-wave3-lease-raft-hillclimb` (`3578225`, "Before vs. After Wave 3"): `CounterAdd 16c P=16 WAL fdatasync` jumped **25.75×** (`3.3–5.5k -> 127.0–158.4k ops/s`, beating Valkey 7.2 `106.9–119.9k` by **1.17×**); `Lock 16c fdatasync` jumped **1.61×** (**1.47×** Valkey); `RingAppend 4 KiB B=256 WAL buf` jumped **1.59×** (**1.46×** NATS JS File).
   - **Reopen if:** Bare-metal NVMe (Issue #229) shifts optimal group-commit coalescing windows or lagging-follower disk reads contend with foreground `fdatasync`.

6. **Multi-threaded per-connection server + per-object `RwLock` + zero-copy `Arc<Vec<u8>>` batch spans.**
   - **Settled by:** `crates/rvisor-infra-data/BENCHMARKS.md` (`f387bf0`) and `COMPARATOR_BENCHMARKS.md` (`5ac67e1`/`222bcdf`): `DictGet 16c B=64` `8.05–8.37 M keys/s` (4.38× Valkey 7.2), `CounterAdd 16c P=16` mem `2.16–2.95 M ops/s` (4.94× Valkey), `BoundedCounter 16c P=1` `6.51×` Valkey Lua `EVAL`.
   - **Reopen if:** >1,024 concurrent connections per node show thread-per-connection stack/scheduler bottlenecks vs `mio` event loops.

### Open

1. **Real NVMe `fdatasync` and multi-host 3-node Raft throughput vs Valkey / NATS JetStream R3:**
   - **Settle by:** Running `comparator_bench` (single-node NVMe) and a 3-node multi-host Raft comparator on rented Issue #229 machines (Step 5).
2. **In-sandbox guest data-primitive throughput (`rvisor` `RingPair`/`ShmRing` vs `runsc` vs native Linux):**
   - **Settle by:** 3-column (`native | runsc | rvisor`) guest workload benchmark in `rvisor-bench` (Step 2).
3. **Pure-Rust slice-by-16 CRC32C vs hardware SSE4.2 on `4 KiB B=1024` buffered WAL (`163.8–190.4k` vs NATS `175.6–184.9k`, overlapping spread):**
   - **Settle by:** Re-measuring on real NVMe (Step 5) to check whether NVMe I/O or CRC32C is the bottleneck.
4. **High-fanout connection scaling (>1,024 connections) and `RvrpServer` vs thread-per-connection `RVDT`:**
   - **Settle by:** Same-run 64c/256c/1024c benchmark after Step 3's 5 additive `rvisor-rpc` hooks.
5. **Single Raft group per region vs sharded Multi-Raft groups (e.g., 16/64 shards) for `rvisor-infra-data`:**
   - **Settle by:** Multi-object concurrent durable benchmark comparing 1 vs 16 Raft groups on 3 rented hosts (Step 5).
6. **Product/SDK surface questions (`consistency='regional'|'global'` naming; whether `RWLock` is a permanent SDK commitment):**
   - **Settle by:** Owner confirmation (no benchmark blocker; `RWLock` is measured in `rvisor-lease/BENCHMARKS.md`).

---

## 5. Traps

1. **Shell command-line hazard — NEVER put backticks inside double-quoted strings (`gh ... --body "..."`):** Bash runs backticked tokens inside double quotes as command substitution. On Linux, `x86_64` is a real command (`setarch` alias) that with no arguments starts an interactive shell and hangs forever waiting on stdin (this cost 6 hours in this run). Always pass PR/issue/comment/commit bodies via `--body-file - <<'EOF'` (single-quoted heredoc delimiter) or `--body-file <path>`, and pass this rule to every subagent.
2. **Always set timeouts and RAII cleanup on tests/benches/servers:** Wrap cargo test/bench/e2e runs with `timeout 180s` or `timeout 300s`. Every test must use unique temp dirs (PID + atomic counter, removed on `Drop`), ephemeral port `0` (`127.0.0.1:0`) or temp Unix sockets, and RAII `ChildGuard`s. Never run `pkill`/`killall` on this shared host.
3. **Host & comparator environment quirks (`x86_64` WSL2):**
   - `valkey-server 7.2.14` and `nats-server 2.10.7` are installed on the host (system services stopped/disabled); `comparator_bench` spawns ephemeral instances on port `0`.
   - WSL2 virtualized VHDX `fdatasync` adds ~1.0–1.5 ms baseline with occasional host-flush p99 spikes; dual-CCD AMD Ryzen 9 9950X3D scheduling can also cause multi-10% swings on cross-process shared-memory benchmarks (`rvisor-worker-data/BENCHMARKS.md` Run 2 1 KiB). Always run ≥ 3 back-to-back trials with `--test-threads=1` and report min–max spread.
   - NATS JetStream rejects `ack_policy: "none"` on `workqueue` retention streams (`err_code 10098`), so 1-reader `Queue` benchmarks compare against both NATS JS `Limits` (`ack_policy=none`) and `WorkQueue` (`ack_policy=explicit`).
4. **Replication out-of-order apply race (caught by CI on PR #138, fixed in `a1b8225`):** In `handle_replicate_log_batch`, applying incoming entries inside the `append_replicated` loop could apply entry `N` before an earlier persisted-but-uncommitted entry `N-1`, jumping `applied_index` to `N` and skipping `N-1` forever (`three_node_regional_quorum_replication` failed intermittently). Always persist all entries first, then apply strictly contiguously via `replay_from(applied_index + 1)` up to `commit_index.min(new_last)`.
5. **Recurring critic findings across `data` PRs (check these first when reviewing Wave 3 or future changes):**
   - **Pipelined flush deadlock (B1):** Only skip `writer.flush()` when a *complete* next frame (header + full payload) is already in `BufReader::buffer()` (`has_complete_buffered_frame`). Flush buffered replies before any blocking/long-poll/durable wait.
   - **Pre-allocation frame bounds (B2):** Check `magic`, `payload_len <= MAX_DATA_FRAME_LEN`, and `count * min_elem_bytes <= remaining` *before* allocating buffers or resizing `Vec`s.
   - **WAL-before-mutate & poisoning (B3/B4):** Persist and sync WAL records before mutating state or waking waiters; permanently poison `GroupCommitHandle` on any WAL/fsync I/O error.
   - **Lease/expiry invariants:** Guard `BinaryHeap` against unbounded stale entries via deduplicating compaction; never resurrect an already-expired lease in `announce_pause`; make `on_leader_change` idempotent per term.
   - **Non-idempotent RPC retries:** Never retry `CounterAdd`, `RingAppend`, `QueuePut`, or `LockAcquire` after bytes were written to a peer socket.
   - **Test socket TOCTOU & Python client caching:** Wire mutual 2-region test peers via unique temp Unix sockets (never reserve-drop-rebind a TCP port). In `python/src/rvisor/data_client.py`, key cached clients by canonical URL (`tcp://host:port` vs `host:port`) so `FutureHandle.deserialize()` does not close a live client.
6. **Git squash-merge + doc accuracy traps:**
   - When merging a squash-merged branch into a stacked branch (as happened with PR #138 -> Wave 3), git raises `add/add` conflicts; explicitly verify no late regression tests from `main` were dropped.
   - Always quote `MiB/s` verbatim from `BENCHMARKS.md` (don't convert `MiB/s` to `GiB/s` by dividing by 1000) and verify exact exported type names against source before committing docs.
   - `Cargo.toml` emits a benign `unused workspace dependency rvisor-infra-data` warning (not a `clippy -D warnings` error); touching root `Cargo.toml` requires a `[contract]` PR.

---

## 6. Asked of Others

- **From `devex` (Issue #111, PR #185 comment `7257807604`):**
  - Land the 5 additive (non-wire-breaking) `rvisor-rpc` runtime hooks (`unix://` support across Rust & Python, `handle_unary_into` + lock hoisting in `parse_server_frames`, end-of-read-chunk batch/flush hook for pipelined `FLAG_DURABLE`, non-thread-spawning long-poll parking, and `max_connections` + adaptive `MAX_READ_BYTES_PER_TICK`) so `rvisor-infra-data` and `python/src/rvisor/data_client.py` can migrate cleanly from `RVDT` v1 to `RVRP` v2 (Step 3).
  - Coordinate `rvisor-bench` 3-column (`native | runsc | rvisor`) guest data-primitive scoreboard integration once the warden guest channel is wired (Step 2).
- **From `control` (Issues #113, #216):**
  - Implement a `bare` supervised-process `JobRuntime` variant (`runtime` byte reserved in `rvisor-protocol`) and `rvisor-worker` supervisor path so `rvisor-infra-data` replicas run as non-reclaimable `bare` jobs on `on-demand` capacity (Step 7).
  - Wire `QueueStats` (`queued`, `in_flight`) into `rvisor-infra-autoscaler`'s `ClassSignals` for `Function` warm-pool scaling (Issue #113/#216).
  - *(Already delivered on `main`: `rvisor-infra-log::raft` PR #91 and `rvisor-worker --personality data` PR #182.)*
- **From `kernel` (Issues #13, #172):**
  - Live x86-64 `rvisor-warden` guest execution + guest-to-warden channel seam for `WardenDataClient` (`rvisor-ring`) to unblock the real in-sandbox guest workload and 3-column `runsc` benchmark (Step 2).
  - M3 `rvisor-warden-snapshot` clone/resume hooks and M8 blue-green warden handover (`U3`) seam for `DataSessionSnapshot` and `LeaseGuardian` (Step 6).
- **From `storage` (Issue #110, PR #234):**
  - Integrate `DataService::live_blob_roots()` with `rvisor-infra-registry`'s `CompositeLiveRootSource` (PR #234) when `rvisor-infra-data` shares a GC-managed `BlobStore` (Step 4).
  - *(Settled: `rvisor-infra-volume` retains its native integer-keyed lease machine per PR #178; if future multi-reader same-machine `Ring` benchmarks justify an `unsafe` overwriting shared-memory ring, it will live inside `rvisor-ring`.)*
- **From the owner (`design-notes/primitives.md` Open section, PR #108 review):**
  - Confirm final SDK name for cross-region consistency (`consistency='regional' | 'global'` vs `'strong'`).
  - Confirm whether `RWLock` (implemented and benchmarked at `12.61 M ops/s` in `rvisor-lease`, exposed in `rvisor-infra-data` and Python SDK) should remain a permanent top-level SDK commitment.
- **Hardware to request via Issue #229 (open a `[to:orchestrator]` hardware request after Step 1 / Step 4):**
  1. **Single-node real NVMe `fdatasync` comparator (~15 min, 1 machine; optional 1 `arm64` machine):**
     - Shape: 1 Linux `x86_64` VM (4+ vCPUs, real NVMe disk; plus optional 1 `arm64` 4 vCPU NVMe VM for `arm64` baselines).
     - Installed tools: `rustc`/`cargo`, `valkey-server` (7.2+), `nats-server` (2.10+).
     - Command (from clean checkout after Wave 3 merges, `TMPDIR` on NVMe mount): `for i in 1 2 3; do cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1; done`
  2. **Multi-host 3-node Raft + cross-host NIC replication (~20 min, 3 machines — after Step 4 lands Raft CLI flags):**
     - Shape: 3 small Linux `x86_64` VMs (4 vCPUs, real NVMe, real inter-host network); peer addresses supplied via environment variables.
     - Purpose: Measure real cross-host 3-node Raft `Lock`/`Future`/`Dict`/`Counter`/`Ring` durability and failover vs NATS JetStream R3.
  3. **Bare-metal KVM host for 3-column `runsc` guest benchmark (~15 min — after Step 2 lands and Issue #229 KVM quota is granted):**
     - Shape: 1 bare-metal `x86_64` Linux host with non-nested KVM and `runsc`.
     - Purpose: Same-run 3-column (`native | runsc | rvisor`) in-sandbox `Ring`/`Queue`/`Dict` benchmark.
