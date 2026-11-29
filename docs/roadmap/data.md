# Data Swath — Roadmap for Handover

**Owned crates:** `rvisor-lease` (shared), `rvisor-infra-data` (infra), `rvisor-worker-data` (worker), `rvisor-warden-data` (warden). All four carry `#![forbid(unsafe_code)]` with zero external Rust dependencies beyond workspace crates (`rvisor-protocol`, `rvisor-blob`, `rvisor-ring`, `rvisor-infra-log`, `rvisor-rpc`).  
**Related docs on `main`:** `docs/swaths/data.md`, `crates/rvisor-infra-data/WIRE_PROTOCOL.md`, `crates/rvisor-lease/BENCHMARKS.md`, `crates/rvisor-worker-data/BENCHMARKS.md`, `crates/rvisor-infra-data/BENCHMARKS.md`, `crates/rvisor-infra-data/COMPARATOR_BENCHMARKS.md`.  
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
- **`rvisor-infra-data` — core data primitives service & binary (PR #138):** All primitives (`Ring`, `Queue` with `single_reader` fast path + multi-reader visibility/ack/nack, `Dict` with `DictCas`/`DictTx`, `Counter` with global bounds/CAS, `Lock`/`RLock`/`RWLock`, `Future` with read/write capabilities & at-least-once fanout), named vs session-ephemeral catalog, `rvisor-blob` >64 KiB spilling + `DataService::live_blob_roots()`, `LocalWalDataLog` (`memory`/`buffered`/`fdatasync` group-commit), 3-node regional majority-quorum `ReplicateLogBatch` (replaced by Raft in PR #296), 2-region CRDT delta sync (`regional`) + home-leader forwarding & `stale_ok` (`global`), `RVDT` v1 TCP/Unix server (`WIRE_PROTOCOL.md`), standalone binary `rvisor-infra-data --listen --state-dir --addr-file --durability`.
  - Unit/integration: `cargo test -p rvisor-infra-data` -> `32 passed; 0 failed` (`2` unit + `1` bench smoke + `29` integration; `1` bench ignored).
  - Benchmarks (`f387bf0`, `crates/rvisor-infra-data/BENCHMARKS.md`): `cargo test --release -p rvisor-infra-data --test bench -- --ignored --nocapture --test-threads=1` -> Ring append 64 B `B=1024, pipe=8` `18.99–19.36 M msgs/s` (`1,158.9–1,181.7 MiB/s`); Ring fetch `13.75–13.94 M msgs/s`; Queue single-reader vs multi-reader+ack `1.43–1.46 M` vs `911–934 k msgs/s` (`1.56–1.60×`); 16-thread durable Counter group-commit `4,186–5,039 ops/s` (`4.78–5.79×` 1-thread).
- **Python SDK, `rvisor local up`, and E2E `data` tier (PR #144 & PR #168, devex):** Pure-Python stdlib binary `RVDT` v1 client (`python/src/rvisor/data_client.py`), `rvisor.{Ring, Queue, Dict, Counter, Lock, RLock, RWLock, Future}` (`data.py`), `App.run()` ephemeral session reaping (`sdk.py`), `rvisor local up --mode real` spawning `rvisor-infra-data` (`crates/rvisor/src/local.rs`), `e2e/run_e2e.py --tier data` (7 live cases).
  - Verify: `cargo test -p rvisor --test local_stack_sigterm` -> `3 passed; 0 failed`; `cargo xtask e2e` -> Python unit tests + unified E2E (including all 7 `data.*` cases, 0 skipped, 0 failed; last run on Wave 3 `222bcdf` passed `38/38` Python unit + `24/24` live E2E).
- **Swath status doc (PR #213):** `docs/swaths/data.md` synced to all merged PRs above (`#108`, `#132`, `#136`, `#138`, `#144`, `#168`, `#182`, `#185`).

- **Wave 3 (PR #248, merged `1a7dca9`):** `rvisor-infra-data` locks on `rvisor_lease::LeaseEngine`, `rvisor_infra_log::raft` binding (`src/raft_log.rs`; in-process 3-node tests), pipelined durable bursts sharing one `fdatasync`, disk-backed WAL, slice-by-16 CRC32C, Valkey 7.2 / NATS 2.10 comparator suite (`tests/comparator_bench.rs`, `COMPARATOR_BENCHMARKS.md`). A non-author review found 1 blocking + 2 non-blocking bugs, fixed before merge (mixed-sign `CounterAdd` bursts broke regional PN totals after replay; errors reported for already-durable burst runs after a failed fsync; compaction failing after `rename` resumed on the unlinked file).
  - Verify: `cargo test -p rvisor-infra-data` -> 5 unit + 1 bench smoke + 33 integration + 3 raft = 42 passed, 0 failed; `cargo xtask e2e` at `fbdce1a` -> 49/49 Python unit, 27 passed / 0 skipped / 0 failed live (run by the data lead on the WSL2 host; recorded on PR #248).
  - Real NVMe (issue 255, rented 4-vCPU machine, `fbdce1a`): `COMPARATOR_BENCHMARKS.md` "Rented NVMe run".
- **PR #296 (`2d59ff1`): Raft mode in the binary; hand-rolled `ReplicateLogBatch` replication removed.** `--node-id`, `--raft-listen`, `--raft-addr-file`, `--raft-peer`; 3-process leader-kill failover test; every mutation through Raft in Raft mode; ReadIndex on leader reads; post-append failures map to `Timeout`.
- **PR #329 (`8df79d8`): sessions through Raft, stale rejections behind ReadIndex, WAL format v2.**
- **PR #315 (`549c68b`): RVRP v2 experiment** (`src/rpc.rs`, `tests/rvrp_bench.rs`); the binary stays on `RVDT` (decision 4).
- **PR #337 (`f071bbc`): rented NVMe comparator run** (`COMPARATOR_BENCHMARKS.md`, "Rented NVMe run").

---

## 2. In Flight

State at 20:20Z on 2026-11-29. Every branch named is pushed; each piece has an agent on it.

- **PR #367 (`data-raft-multihost`): multi-host harness, 3-node Raft against NATS JetStream R3.** `tests/multihost.rs` (node agent per machine, driver on a fourth, leader-kill failover audit), `MULTIHOST.md` (the rented-machine request), a loopback baseline in `BENCHMARKS.md`. Review round 1 asked for changes; all nine findings were answered. Review round 2 asked for changes again (the driver could exit 0 with every NATS cell skipped; the commands in `MULTIHOST.md` needed bash without saying so; nine smaller items); fixes in progress. After it merges: open the `[to:orchestrator]` request with the text of `MULTIHOST.md`.
- **PR #285 (`data-guest-3col`): guest data file and 3-column guest benchmark.** `rvisor_warden_data::DataFile` (a `FileOps` at `/run/rvisor/data` forwarding a guest's RVDT frames to `rvisor-infra-data` over a host Unix socket), a static musl guest, `benches/guest_data_3col.rs` (native | runsc systrap | rvisor SeccompTrap, same binary, same server, one invocation). Runs in a harness built from `run_task_loop_with_services` because the warden binary has no file table yet (issue #300). Review round 1 asked for changes; the open ones are the blocking read while the guest thread is online in the quiescence domain, `pread`/`lseek` semantics, and a 3-run benchmark record under rotated column order. Being finished.
- **`data-commit-inline` (no PR yet): leader/follower WAL group commit.** The writing thread does write + `fdatasync` itself and followers share the sync, in place of a committer thread; a per-key clone removed from `DictPut`. Aimed at open decision 1. The same-run comparison has to be re-recorded before a PR.
- **`data-graceful-term`: clean bounded shutdown on SIGTERM** (step 4 below).
- **`data-queue-age`: `QueueStats` reports the oldest queued message's age** (step 5 below).
- **`data-crc32c`: software against hardware CRC32C on the WAL path** (open decision 3).

---

## 3. Next Steps, in Order

1. **Land PR #367 and get the multi-host run.**
   - **Done when:** the PR is merged, the `[to:orchestrator]` issue is open with the request from `crates/rvisor-infra-data/MULTIHOST.md` (3 node machines with NVMe and one driver, inside the 16-vCPU allowance of issue #229), and its raw output is in `BENCHMARKS.md` with what it shows: 3-node Raft against NATS JetStream R3 on real disks and a real network, and the failover gap.
   - **Depends on:** a non-author approval of the fixed head (two rounds have asked for changes); then rented machines.

2. **Land PR #285: a data workload inside the sandbox, measured against `runsc`.**
   - **Done when:** `cargo bench -p rvisor-warden-data --bench guest_data_3col` prints the three columns in one run, `crates/rvisor-warden-data/BENCHMARKS.md` holds three runs with min-max, and the PR is merged after a second review.
   - **Then:** move `DataFile` from the test harness into the `rvisor-warden` binary when the warden has a file table and a way to add a file under `/run/rvisor` (issue #300; kernel's warden VFS work). After that the Ring/Queue fast path through `WardenDataClient <-> rvisor-worker --personality data` and the `LeaseGuardian` expiry stop can be driven by a guest.
   - **Depends on:** kernel (issue #300) for the move into the warden; nothing for the PR itself.

3. **Close the single-client durable gap (open decision 1).**
   - **Done when:** the leader/follower commit is merged with a same-run comparison against the committer thread in `BENCHMARKS.md`, and a rented-NVMe re-run of `comparator_bench` from `main` is recorded in `COMPARATOR_BENCHMARKS.md`.
   - **Depends on:** one rented NVMe machine (issue #229).

4. **Run `rvisor-infra-data` as a supervised `bare` job** (PR #327's body calls this "data roadmap step 7", its number in the earlier version of this file).
   - **Now (no dependency):** a clean, bounded stop on SIGTERM: no acknowledged write lost in any durability mode, no client left with an unknown outcome by the shutdown, exit 0 inside a deadline; a rolling restart of a 3-node Raft cluster under load with zero lost and zero duplicated writes. Done when `cargo test -p rvisor-infra-data` covers both and the SIGTERM-against-SIGKILL gap is in `BENCHMARKS.md`.
   - **After control's PR #327 (`JobRuntime::Bare`) merges:** an end-to-end test that starts three replicas as `bare` on-demand jobs under `rvisor-worker` and rolling-restarts the leader.
   - **Possibly wanted from control:** a leadership-transfer call in `rvisor_infra_log::raft`, if the measurement shows the election timeout dominates the gap. Not asked yet; issue #301 is where it would go.

5. **Feed function pools: `QueueStats` with the oldest queued age.**
   - `rvisor-infra-autoscaler`'s `PoolLoad::Function` takes `queued`, `in_flight` and `oldest_queued_age`; `QueueStatsResp` has the first two only.
   - **Done when:** a stats call returns the age (the branch adds an opcode, `QueueStatsV2`, and leaves `QueueStats` as it is), the Rust and Python clients expose it, and the Queue rows of `tests/bench.rs` show no regression outside the spread.
   - **Then, with control:** who polls it (the autoscaler calling `QueueStats`, or a push), once `/v1/functions` exists.

6. **Re-measure `RVDT` v1 against `RVRP` v2 once `rvisor-rpc` has the hook in issue #321; move only if level.**
   - **State:** `DataRpcHandler` / `DataRpcServer` (`src/rpc.rs`) serve `DataService` over `RvrpServer`, tested by `tests/rvrp.rs`, not used by the binary.
   - **Done when:** `cargo test --release -p rvisor-infra-data --test rvrp_bench -- --ignored --nocapture --test-threads=1` shows every row level; then the binary serves `RVRP`, `DataClient` and `python/src/rvisor/data_client.py` speak it, `cargo test -p rvisor-infra-data` and `cargo xtask e2e` pass, and the gaps in `WIRE_PROTOCOL.md` section 7 are closed.
   - **Depends on:** issue #321 (devex), unanswered.

7. **Pin spilled blobs during registry GC.**
   - **Done when:** a test shows a 128 KiB spilled value survives a registry sweep, with `DataService::live_blob_roots()` fed into storage's `CompositeLiveRootSource`.
   - **Depends on:** storage's PR #234 (open).

8. **Snapshot, clone and upgrade with data state (`DataSessionSnapshot`, `LeaseGuardian`).**
   - **Done when:** a cloned sandbox cannot act on its parent's `FencingToken` or unacked queue claim, and a sandbox holding a `Lock` survives a warden handover.
   - **Depends on:** step 2's move into the warden; kernel's M3 clone/resume (PR #276 is on `main`) and M8 handover.

9. **Data from inside a real image.** Once `rvisor shell` (issue #356) runs a stock Ubuntu image: the Python client speaking over `/run/rvisor/data` (or guest networking to the service), and the same script in three columns.
   - **Done when:** a Python script using `rvisor.Dict` and `rvisor.Queue` runs inside a stock Ubuntu sandbox started through the control plane, and one command reports it native, under `runsc` and under rvisor.
   - **Depends on:** step 2's move into the warden; issue #356.

10. **Live migration and region evacuation for data Raft groups and leases (M11).**
    - **Done when:** an integration test evacuates a live 3-node group under continuous durable writes with zero lost writes and monotonic fencing tokens (`add_learner` -> catch-up -> `promote_learner` -> hand leadership over -> `remove_voter`).
    - **Depends on:** steps 4 and 8; control's M11.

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

5. **Pipelined durable burst coalescing + decoupled `GroupCommitHandle` + disk-backed WAL without duplicate RAM clones + slice-by-16 pure-Rust CRC32C (Wave 3, PR #248).**
   - **Settled by:** `crates/rvisor-infra-data/COMPARATOR_BENCHMARKS.md` ("Before vs. After Wave 3": code at `222bcdf`, recorded in `3578225`, both on branch `data-wave3-lease-raft-hillclimb`, which is kept so they stay reachable): `CounterAdd 16c P=16 WAL fdatasync` jumped **25.75×** (`3.3–5.5k -> 127.0–158.4k ops/s`, beating Valkey 7.2 `106.9–119.9k` by **1.17×**); `Lock 16c fdatasync` jumped **1.61×** (**1.47×** Valkey); `RingAppend 4 KiB B=256 WAL buf` jumped **1.59×** (**1.46×** NATS JS File).
   - **Reopened in part:** the rented NVMe run (open decision 1) shows the committer-thread handoff losing at one client; the leader/follower commit on `data-commit-inline` replaces `GroupCommitHandle`'s thread if its comparison holds.

6. **Multi-threaded per-connection server + per-object `RwLock` + zero-copy `Arc<Vec<u8>>` batch spans.**
   - **Settled by:** `crates/rvisor-infra-data/BENCHMARKS.md` (`f387bf0`) and the comparator run at `5ac67e1`, whose record is `COMPARATOR_BENCHMARKS.md` at `ce2c655` on branch `data-bench-comparators` (closed PR #174): `DictGet 16c B=64` `8.05–8.37 M keys/s` (4.38× Valkey 7.2), `CounterAdd 16c P=16` mem `2.16–2.95 M ops/s` (4.94× Valkey), `BoundedCounter 16c P=1` `6.51×` Valkey Lua `EVAL`. The file on `main` holds the later run at `222bcdf`, with the same reading (multi-connection in-memory `Dict`/`Counter`/`BoundedCounter` 1.21×–5.70× Valkey).
   - **Reopen if:** >1,024 concurrent connections per node show thread-per-connection stack/scheduler bottlenecks vs `mio` event loops.

7. **Regional replication is `rvisor_infra_log::raft` only; the hand-rolled `ReplicateLogBatch` path is removed (PR #296).**
   - **Settled by:** `crates/rvisor-infra-data/BENCHMARKS.md` ("Regional Replication", same run at `7aab07c`). With 16 clients Raft wins outside the spread: durable `CounterAdd` 1485-2425 vs 149-256 ops/s, `RingAppend` 360-2120 vs 61-244 ops/s. With 1 client the spreads overlap. Raft also gives election and failover.
   - **Reopen if:** the multi-host run (step 1) shows Raft-mode durable writes behind NATS JetStream R3 outside the spread; the removed path is in history at `7aab07c` (`refs/pull/296/head`) for a re-measurement.

8. **Linearizable Raft reads pay one `ReadIndex` round per read; `FLAG_STALE_OK` keeps the leader-local read (PRs #296, #329).**
   - **Settled by:** `crates/rvisor-infra-data/BENCHMARKS.md` ("Raft Leader Reads", `41c1f36` and `7eed393`). The leader-local read is unsound, because a deposed leader keeps serving until `check_quorum`. A coalescer that shares one round among concurrent reads lost outside the spread at 16 clients: 11006-16590 vs 24650-25839 ops/s.
   - **Reopen if:** `rvisor-infra-log` offers a sound leader lease (ack dated from heartbeat send time, step-down before `election_timeout_min`) or cheaper rounds.

### Open

1. **Single-client and batched durable writes behind Valkey on real NVMe.** The rented NVMe run (issue 255, `fbdce1a`, `COMPARATOR_BENCHMARKS.md` "Rented NVMe run") settled the single-node question: with 16 clients or pipelining the group-commit path beats Valkey `appendfsync=always` (CounterAdd 16c P=16 1.24–1.50x, Lock 16c 1.35–1.49x); at 1 client with 1 op in flight Valkey is ahead by 3–16%, and on 64-key `DictPut` batches by 5–10%.
   - **Settle by:** the leader/follower group commit (`data-commit-inline`, step 3), then the same comparator command on a rented NVMe machine.
   - Multi-host 3-node Raft against NATS JetStream R3 is still open: the harness is PR #367 (step 1).
2. **In-sandbox guest data-primitive throughput (`rvisor` `RingPair`/`ShmRing` vs `runsc` vs native Linux):**
   - **Settle by:** `cargo bench -p rvisor-warden-data --bench guest_data_3col` (PR #285, step 2). It measures the guest data file to `rvisor-infra-data`; the `RingPair`/`ShmRing` path needs the warden move in step 2.
3. **Pure-Rust slice-by-16 CRC32C vs hardware SSE4.2 on `4 KiB B=1024` buffered WAL (`163.8–190.4k` vs NATS `175.6–184.9k` on WSL2, overlapping spread):**
   - **Settle by:** branch `data-crc32c`: a committed micro-benchmark (software against the hardware instruction) and the end-to-end 4 KiB buffered row with the checksum swapped. A hardware path needs `unsafe` or a safe route the toolchain allows, so where it could live is part of the answer.
4. **High-fanout connection scaling (>1,024 connections) and `RvrpServer` vs thread-per-connection `RVDT`:**
   - **Settle by:** a same-run 64/256/1024-connection benchmark of the `RVDT` server against `src/rpc.rs` on `RvrpServer`. It can run today; the migration itself waits on issue #321 (step 6).
5. **Single Raft group per region vs sharded Multi-Raft groups (e.g., 16/64 shards) for `rvisor-infra-data`:**
   - **Settle by:** Multi-object concurrent durable benchmark comparing 1 vs 16 Raft groups on 3 rented hosts (after step 1's run).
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

Open:

- **kernel, issue #300:** a file table in the `rvisor-warden` binary; a way to add a file under `/run/rvisor` (`GuestFs::add_file` or similar); blocking file reads that a signal can interrupt, with readiness for epoll; a guest vDSO. No answer yet.
- **control, issue #301:** in `rvisor_infra_log::raft`: `NotLeader` means two things (rejected cleanly, or appended and then lost leadership); followers hold heartbeat replies behind their own `fdatasync`, so a slow disk deposes a healthy leader; a sound leader lease, so linearizable reads stop paying one ReadIndex round each (24.7k–25.8k against 196k–580k ops/s at 16 clients, `BENCHMARKS.md` "Raft Leader Reads"). No answer yet.
- **control, PR #327 (`JobRuntime::Bare`):** the supervisor that runs `rvisor-infra-data` replicas as `bare` jobs (step 4).
- **devex, issue #321:** call `flush_durable_batch` (or an end-of-chunk hook) for read chunks that contained a parked `FLAG_DURABLE` call; optionally let a responder completed from another thread write straight to the socket. Gate for step 6. No answer yet.
- **storage, PR #234:** `CompositeLiveRootSource`, which `DataService::live_blob_roots()` plugs into (step 7).
- **The owner (open product questions):** the SDK word for cross-region consistency (`consistency='regional' | 'global'`), and whether `RWLock` stays a top-level SDK commitment.

Hardware, through the orchestrator (issue #229; bare metal is not to be had):

1. **Done:** single-node NVMe comparator (issue #255, results in `COMPARATOR_BENCHMARKS.md`).
2. **Next:** 3 node machines with NVMe and one driver for PR #367's harness (`MULTIHOST.md` has the request text).
3. **Next:** one NVMe machine to re-run `comparator_bench` after the group-commit change (step 3).
4. **Not available:** a bare-metal KVM host for the guest benchmark. PR #285's rvisor column runs SeccompTrap, which does not need KVM; any KVM row on this host or a rented VM is nested and labelled so.
