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

- **Wave 3 (PR #248, merged `1a7dca9`):** `rvisor-infra-data` locks on `rvisor_lease::LeaseEngine`, `rvisor_infra_log::raft` binding (`src/raft_log.rs`; in-process 3-node tests), pipelined durable bursts sharing one `fdatasync`, disk-backed WAL, slice-by-16 CRC32C, Valkey 7.2 / NATS 2.10 comparator suite (`tests/comparator_bench.rs`, `COMPARATOR_BENCHMARKS.md`). A non-author review found 1 blocking + 2 non-blocking bugs, fixed before merge (mixed-sign `CounterAdd` bursts broke regional PN totals after replay; errors reported for already-durable burst runs after a failed fsync; compaction failing after `rename` resumed on the unlinked file).
  - Verify: `cargo test -p rvisor-infra-data` -> 5 unit + 1 bench smoke + 33 integration + 3 raft = 42 passed, 0 failed; `cargo xtask e2e` at `fbdce1a` -> 49/49 Python unit, 27 passed / 0 skipped / 0 failed live (run by the data lead on the WSL2 host; recorded on PR #248).
  - Real NVMe (issue 255, rented 4-vCPU machine, `fbdce1a`): `COMPARATOR_BENCHMARKS.md` "Rented NVMe run".
---

## 2. In Flight

Each item names its branch; every branch is pushed.

- **PR #285 (`data-guest-3col`): guest data file and 3-column guest benchmark.** `rvisor_warden_data::DataFile` (a `FileOps` at `/run/rvisor/data` forwarding a guest's RVDT frames to `rvisor-infra-data` over a host Unix socket), a static musl guest, functional test, `benches/guest_data_3col.rs` (native | runsc systrap | rvisor SeccompTrap, same binary, same server, one invocation). Runs in a harness built from `run_task_loop_with_services` because the warden binary has no file table yet (issue 300). Review: REQUEST_CHANGES (blocking: the guest thread stays online in the quiescence domain while blocked on the host socket; plus partial-write, errno, poll, cleanup and column-order findings); fixes in progress.
- **PR #296 (`data-raft-cli`): Raft mode in the binary; hand-rolled `ReplicateLogBatch` replication removed.** `--node-id`, `--raft-listen`, `--raft-addr-file`, `--raft-peer`; 3-process leader-kill failover test; every mutation through Raft in Raft mode; ReadIndex on leader reads; post-append failures map to `Timeout`. Same-run bench at `7aab07c` (`refs/pull/296/head`): Raft 1.5k–2.4k vs hand-rolled 149–256 Counter ops/s at 16 clients. Non-author review: APPROVE at `97d0dc2`; caveat docs added at `5b286d0`, `main` merged at `66b3e14`. Waiting on CI.
- **PR #329 (`data-raft-reads`, base #296): sessions through Raft, stale rejections behind ReadIndex.** Review: REQUEST_CHANGES (blocking: a new leader reaps sessions from its stale local table; WAL version not bumped for new records); fixed in `250ec40`, second pass APPROVE at `7c4b18b`. Merges after #296. A coalesced ReadIndex (added in `7eed393`, reachable as `refs/pull/329/head`) was measured slower and removed in `76d414f`.
- **PR #315 (`data-rvrp`): RVRP v2 experiment, decision not to migrate yet.** Experimental `src/rpc.rs` (not used by the binary) and `tests/rvrp_bench.rs`; long-poll wakes lose 12/12 trials and durable P=16 is not shown level, because parked calls pay cross-thread hops and `flush_durable_batch` never runs for them (issue 321 to devex). Non-author review: APPROVE at `7b8fddd`. Contract PR #231 merged (`7e57eda`); #315 merges once its CI is green.
- **PR #337:** merged (`f071bbc`): rented NVMe run, roadmap update.

---

## 3. Next Steps, in Order

1. **Done:** Wave 3 merged (#248), #174 closed.

2. **Wire `rvisor-warden-data` + `rvisor-worker-data` into live `rvisor-warden` guest execution and add a 3-column (`native | runsc | rvisor`) guest data-primitive benchmark.**
   - **Goal:** Run a real static guest workload inside `rvisor-warden` exercising `Ring` and `Queue` through `WardenDataClient <-> rvisor-worker --personality data` (`RingPair`/`ShmRing`) and `LeaseGuardian`, and measure it head-to-head against native Linux and `runsc` in the same run.
   - **Touches:** `crates/rvisor-warden-data/src/{client,guardian,snapshot}.rs`, `crates/rvisor-worker-data/src/{daemon,relay,shm_queue}.rs`, plus coordinated integration with `rvisor-warden` (`kernel`) and `rvisor-bench` (`devex`).
   - **Done when:** A guest binary inside `rvisor-warden` passes an end-to-end `Ring` + `Queue` + `LeaseGuardian` expiry-stop test, and one committed command (`cargo xtask bench data` or crate bench) prints 3 columns (`native | runsc | rvisor`) from the same run on the same host across 3 trials, recorded in `BENCHMARKS.md`.
   - **Depends on:** `rvisor-worker --personality data` (merged, PR #182); `kernel` x86-64 warden guest execution & guest-to-warden channel seam (Issues #13, #172); `devex` `rvisor-bench` integration.
   - **Size:** Medium.

3. **Re-measure `RVDT` v1 vs `RVRP` v2 for `rvisor-infra-data` once `rvisor-rpc` has the hook in issue #321; move only if level.**
   - **State:** `DataRpcHandler` / `DataRpcServer` (`src/rpc.rs`) serve `DataService` over `RvrpServer`, tested by `tests/rvrp.rs`. The same-run bench (`tests/rvrp_bench.rs`, decision 4) did not show them level, so `main.rs` serves `RVDT`.
   - **Next:** issue #321 asks devex to call `flush_durable_batch` (or a new end-of-chunk hook) whenever a read chunk contained a `FLAG_DURABLE` call, parked or not. With it, commit parked durable writes as one burst inside the hook on the connection thread and re-run `rvrp_bench`; the long-poll hop needs its own answer. If every row is level, the move also covers `DataClient`, the `replication.rs` peer calls, `python/src/rvisor/data_client.py`, `WIRE_PROTOCOL.md`, the raw-frame tests in `tests/integration.rs`, and the per-connection gaps listed in `WIRE_PROTOCOL.md` section 7.
   - **Done when:** `rvrp_bench` shows every row level; then `cargo test -p rvisor-rpc -p rvisor-infra-data` exits 0, `cargo xtask e2e` passes `0 failed, 0 skipped`, and 3-trial `comparator_bench` matches the `RVDT` numbers within spread.
   - **Depends on:** PR #231 (contract) and issue #321 (devex).
   - **Size:** Medium.

4. **Expose Multi-Raft CLI flags on `rvisor-infra-data` and wire `DataService::live_blob_roots()` into `rvisor-infra-registry` GC (M4/M9 GC safety).**
   - **Goal:** Run real multi-process 3-node Raft `rvisor-infra-data` clusters via CLI flags (`--node-id`, `--raft-listen`, `--raft-peer`) and pin spilled >64 KiB `Dict`/`Future`/`Ring`/`Queue` blobs during registry GC sweeps.
   - **Touches:** `crates/rvisor-infra-data/src/{main,raft_log,service}.rs`, `crates/rvisor-infra-data/tests/raft_integration.rs`, and a small GC-root adapter coordinated with `storage` (`CompositeLiveRootSource`, PR #234).
   - **Done when:** `cargo test -p rvisor-infra-data --test raft_integration` passes a multi-process 3-node CLI cluster failover test and a blob-GC pinning test showing a 128 KiB spilled value survives registry sweep.
   - **Depends on:** Step 1; `storage` PR #234 (`CompositeLiveRootSource`).
   - **Size:** Small.
   - **Status:** the CLI half and its failover test are in PR #296. The blob-GC pinning half is not started.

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

4. **Keep `RVDT` v1 as the served protocol; `RvrpServer` (PR #231 hooks) was not shown level with it.**
   - **Settled by:** `crates/rvisor-infra-data/BENCHMARKS.md` ("`RVDT` v1 server vs `RVRP` v2", `794bc90`, `cargo test --release -p rvisor-infra-data --test rvrp_bench -- --ignored --nocapture --test-threads=1`, two runs × 6 same-trial pairs). One reading for every row:
     - Loss: long-poll `RingFetch` wake, with `RVRP` behind in 12/12 pairs (0.71–0.96).
     - Probable small losses, behind in 11/12 pairs: `DictGet 1c P=1` (medians 0.92 / 0.96), `RingAppend 64 B B=1024 pipe=8` (0.94 / 0.99), and `CounterAdd 16c P=16 fdatasync` (0.83 / 0.85). The P=16 ratios span 0.53–1.30, so that row is "not shown level", not a sized loss.
     - Undecided, behind in 9/12 pairs: `DictGet 16c B=64` and `CounterAdd 16c P=1 fdatasync`.
     - Cause: parked calls run on a per-connection worker and their replies cross back to the event loop. Parking cannot be skipped today: inline durable writes lose the burst (0.04–0.09× at P=16), because `flush_durable_batch` only runs when a durable call returned `Ready`.
   - **Reopen when:** issue #321 (`rvisor-rpc` end-of-chunk hook for parked `FLAG_DURABLE` calls) lands, or anything else changes the parked path. Re-run `rvrp_bench`. Move only if every row comes out level.

5. **Pipelined durable burst coalescing + decoupled `GroupCommitHandle` + disk-backed WAL without duplicate RAM clones + slice-by-16 pure-Rust CRC32C (Wave 3, `222bcdf`, not yet on `main`).**
   - **Settled by:** `crates/rvisor-infra-data/COMPARATOR_BENCHMARKS.md` on branch `data-wave3-lease-raft-hillclimb` (`3578225`, "Before vs. After Wave 3"): `CounterAdd 16c P=16 WAL fdatasync` jumped **25.75×** (`3.3–5.5k -> 127.0–158.4k ops/s`, beating Valkey 7.2 `106.9–119.9k` by **1.17×**); `Lock 16c fdatasync` jumped **1.61×** (**1.47×** Valkey); `RingAppend 4 KiB B=256 WAL buf` jumped **1.59×** (**1.46×** NATS JS File).
   - **Reopen if:** Bare-metal NVMe (Issue #229) shifts optimal group-commit coalescing windows or lagging-follower disk reads contend with foreground `fdatasync`.

6. **Multi-threaded per-connection server + per-object `RwLock` + zero-copy `Arc<Vec<u8>>` batch spans.**
   - **Settled by:** `crates/rvisor-infra-data/BENCHMARKS.md` (`f387bf0`) and `COMPARATOR_BENCHMARKS.md` (`5ac67e1`/`222bcdf`): `DictGet 16c B=64` `8.05–8.37 M keys/s` (4.38× Valkey 7.2), `CounterAdd 16c P=16` mem `2.16–2.95 M ops/s` (4.94× Valkey), `BoundedCounter 16c P=1` `6.51×` Valkey Lua `EVAL`.
   - **Reopen if:** >1,024 concurrent connections per node show thread-per-connection stack/scheduler bottlenecks vs `mio` event loops.

7. **Regional replication is `rvisor_infra_log::raft` only; the hand-rolled `ReplicateLogBatch` path is removed (PR #296).**
   - **Settled by:** `crates/rvisor-infra-data/BENCHMARKS.md` ("Regional Replication", same run at `7aab07c`). With 16 clients Raft wins outside the spread: durable `CounterAdd` 1485-2425 vs 149-256 ops/s, `RingAppend` 360-2120 vs 61-244 ops/s. With 1 client the spreads overlap. Raft also gives election and failover.
   - **Reopen if:** Real NVMe (step 5) shows the hand-rolled path ahead outside the spread.

8. **Linearizable Raft reads pay one `ReadIndex` round per read; `FLAG_STALE_OK` keeps the leader-local read (PRs #296, #329).**
   - **Settled by:** `crates/rvisor-infra-data/BENCHMARKS.md` ("Raft Leader Reads", `41c1f36` and `7eed393`). The leader-local read is unsound, because a deposed leader keeps serving until `check_quorum`. A coalescer that shares one round among concurrent reads lost outside the spread at 16 clients: 11006-16590 vs 24650-25839 ops/s.
   - **Reopen if:** `rvisor-infra-log` offers a sound leader lease (ack dated from heartbeat send time, step-down before `election_timeout_min`) or cheaper rounds.

### Open

1. **Single-client and batched durable writes behind Valkey on real NVMe.** The rented NVMe run (issue 255, `fbdce1a`, `COMPARATOR_BENCHMARKS.md` "Rented NVMe run") settled the single-node question: with 16 clients or pipelining the group-commit path beats Valkey `appendfsync=always` (CounterAdd 16c P=16 1.24–1.50x, Lock 16c 1.35–1.49x); at 1 client with 1 op in flight Valkey is ahead by 3–16%, and on 64-key `DictPut` batches by 5–10%.
   - **Settle by:** profiling the 1-client durable path on a rented NVMe machine (one more issue-229 run), then the same comparator command.
   - Multi-host 3-node Raft against NATS JetStream R3 is still open: ask for three machines once PR 296 (Raft mode in the binary) merges.
2. **In-sandbox guest data-primitive throughput (`rvisor` `RingPair`/`ShmRing` vs `runsc` vs native Linux):**
   - **Settle by:** 3-column (`native | runsc | rvisor`) guest workload benchmark in `rvisor-bench` (Step 2).
3. **Pure-Rust slice-by-16 CRC32C vs hardware SSE4.2 on `4 KiB B=1024` buffered WAL (`163.8–190.4k` vs NATS `175.6–184.9k` on WSL2, overlapping spread):**
   - **Settle by:** the buffered 4 KiB rows of the rented NVMe run are in `COMPARATOR_BENCHMARKS.md`; a CRC-only micro-benchmark (software against SSE4.2 `crc32` instructions, checking whether `std::arch` use stays inside `#![forbid(unsafe_code)]`) decides whether it matters.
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
4. **Replication out-of-order apply race (caught by CI on PR #138, fixed in `a1b8225`):** In `handle_replicate_log_batch`, applying incoming entries inside the `append_replicated` loop could apply entry `N` before an earlier persisted-but-uncommitted entry `N-1`, jumping `applied_index` to `N` and skipping `N-1` forever (`three_node_regional_quorum_replication` failed intermittently). Always persist all entries first, then apply strictly contiguously via `replay_from(applied_index + 1)` up to `commit_index.min(new_last)`. (The hand-rolled `ReplicateLogBatch` path was later removed in favour of Raft; the rule still holds for any follower apply loop.)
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
  - The 5 hooks are in PR #231. One more, issue #321 (decision 4): call `flush_durable_batch` (or a new end-of-chunk hook) at the end of every read chunk that contained a `FLAG_DURABLE` call, including parked ones, so pipelined durable writes can be committed as one burst on the connection thread without two thread hops (Step 3).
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
