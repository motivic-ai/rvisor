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

- **PR #461 (`3b9de55`): leader/follower WAL group commit.** The writing thread writes and calls `fdatasync` itself; others wait and share the sync. The committer thread is gone. A per-key clone removed from `DictPut`. Interim: see open decision 1 for what the rented NVMe run says about it.

---

## 2. In Flight

State at 22:00Z on 2026-11-29. Every branch named is pushed. Each piece has a private brief and an agent; reviews are by agents that did not write the piece.

| piece | PR / branch | state |
|---|---|---|
| Multi-host harness, 3-node Raft against NATS JetStream R3 | #367 `data-raft-multihost` | review round 2's eleven findings answered, CI green, third review running; then the rented run |
| Guest data file `/run/rvisor/data` and 3-column guest bench | #285 `data-guest-3col` | blocking read answered with the kernel's wait-queue seam; second review asked for changes (stale `POLLIN`, access mode, test bounds, claims in the record); fixes in progress |
| Rented NVMe run after the group-commit change, and review follow-ups | #504 `data-nvme-473` | in review; `Closes #473` |
| Group-commit candidates for concurrent writers | `data-commit-hybrid` | started; decided by another rented NVMe run |
| Clean bounded shutdown on SIGTERM | #412 `data-graceful-term` | two review rounds; last change: a client that does not read must not hold the Raft stop |
| `QueueStatsV2`: oldest queued age | #421 `data-queue-age` | in review |
| Spilled blobs as registry GC roots (`BlobRoots` opcode) | #460 `data-blob-roots`, `[contract]` for one root `Cargo.toml` line | two review rounds; found issue #484 in `rvisor-blob` |
| CRC32C on the WAL path, software against hardware | #492 `data-crc32c` | micro-benchmark decided, end to end not; being made one committed command for a quiet rented machine |
| Tests that failed under load | #496 `data-test-flakes` | in review |
| `RVDT` against `RVRP` again, with the flush hook of PR #425 | #512 `data-rvrp-hook` | in review; outcome: stay on `RVDT` (step 7) |

---

## 3. Next Steps, in Order

1. **Land PR #367 and get the multi-host run.**
   - **Done when:** the PR is merged, the `[to:orchestrator]` issue is open with the script from `crates/rvisor-infra-data/MULTIHOST.md` (three 2-vCPU node machines with NVMe and one 4-vCPU driver, 10 vCPUs, inside the allowance of issue #229), and its raw output is in `BENCHMARKS.md` with what it shows: 3-node Raft against NATS JetStream R3 on real disks and a real network, and the failover gap.
   - **Depends on:** a non-author approval of the fixed head; then rented machines.

2. **A data workload inside the sandbox, measured against `runsc`.**
   - **2a. Land PR #285.** Done when `cargo bench -p rvisor-warden-data --bench guest_data_3col` prints the columns in one run, `crates/rvisor-warden-data/BENCHMARKS.md` holds three runs with min-max, and the PR is merged after its review. The recorded runs were made at load average about 100 and decide only that native is ahead on the rows named there; rvisor against `runsc` needs a quiet rented machine (the rvisor column runs SeccompTrap, `runsc` runs systrap; neither needs KVM).
   - **2b. The `rvisor-warden` binary serves the file.** The warden has a file table since kernel PR #299; what is missing is a way to add a node under `/run/rvisor`. Agreed with the kernel lead on issue #300: the data swath sends the smallest version as a `[data][kernel]` pull request (one method on `GuestFs`), and the warden adds `/run/rvisor/data` only when started with a data endpoint. Done when a test starts the real warden binary with the static guest, which does Dict, Ring and Queue operations against a real `rvisor-infra-data` and exits 0, and the bench's rvisor column runs through the warden binary.
   - **2c. The endpoint is scoped.** `DataFile` is a transparent pipe: a guest can send any RVDT opcode (including `ListObjects`, `DeleteObject`, `BlobRoots` and the server-to-server sync opcodes) to any namespace. Before a warden running untrusted code gets the file, the namespace is pinned from the warden's start-up configuration and only guest opcodes pass, checked in the warden or in a per-sandbox endpoint of the worker's relay. Done when a guest that sends a forbidden opcode or names another namespace gets a clean error and the server never sees the frame, tested through the warden binary.
   - **Then:** the Ring/Queue fast path through `WardenDataClient <-> rvisor-worker --personality data` and the `LeaseGuardian` expiry stop, driven by a guest.
   - **Depends on:** PR #285 for 2b and 2c; kernel's review of the `GuestFs` method.

3. **A WAL group commit that wins at one client and at sixteen (open decision 1).**
   - **Done when:** `bench_5` of `tests/comparator_bench.rs` runs the candidates and Valkey in one invocation with rotated order on a rented NVMe machine, the record is in `BENCHMARKS.md`, and `main` carries the one that is level with leader/follower at 1 client and with the committer thread at 16, or the record says why that cannot be had and which trade was taken.
   - **Depends on:** one rented NVMe machine per iteration (issue #229; issue #473 was the first).

4. **Run `rvisor-infra-data` as a supervised `bare` job** (PR #327's body calls this "data roadmap step 7", its number in an earlier version of this file).
   - **Now:** PR #412, the clean bounded stop on SIGTERM. Done when it is merged: no acknowledged write lost, no unknown outcome caused by the stop, exit 0 inside a deadline, a rolling restart of a 3-node Raft cluster under load with zero lost and zero duplicated writes, and the SIGTERM-against-SIGKILL record in `BENCHMARKS.md`.
   - **After control's PR #327 (`JobRuntime::Bare`) merges:** an end-to-end test that starts three replicas as `bare` on-demand jobs under `rvisor-worker` and rolling-restarts the leader. A supervisor's grace must exceed `--shutdown-timeout-ms` plus its hard slack.
   - **After control's leadership transfer (issue #426, accepted, lands after their PR #434):** call it before the Raft stop and re-run `cargo test --release -p rvisor-infra-data --test shutdown -- --ignored --nocapture --test-threads=1 bench_leader`. Today a planned stop costs the same election timeout as a crash.

5. **Feed function pools: the oldest queued age.**
   - **Done when:** PR #421 is merged (`QueueStatsV2`, opcode `0x0206`; `QueueStats` unchanged), and the Rust and Python clients expose the age.
   - **Then, with control:** who polls it (the autoscaler calling the data service, or a push), once `/v1/functions` exists. `PoolLoad::Function` in `rvisor-infra-autoscaler` already takes the field.

6. **Adopt control's Raft follow-ups (issue #301, their PR #434) when they merge.**
   - `RaftError::OutcomeUnknown` lets `RaftDataLog::map_propose_error` stop treating every propose error as ambiguous: clean rejections become `NotLeader` (client redirects), only the unknown ones stay `Timeout`.
   - A sound leader lease lets linearizable reads answer locally instead of paying one ReadIndex round each (decision 8).
   - **Done when:** both are used, `cargo test -p rvisor-infra-data` passes, and "Raft Leader Reads" in `BENCHMARKS.md` is re-run in the same run against ReadIndex.

7. **Move to `RVRP` v2 only if level with `RVDT` v1.**
   - The hook asked for in issue #321 is on `main` (contract PR #425). PR #512 commits parked durable bursts inside it: in its same-trial pairs the durable rows and the small-read rows come out level; the long-poll wake (`RingFetch` parked, then woken) is still a loss (behind in 28 of 36 pairs), and `DictGet 16c B=64` is undecided. A variant that waits for the long-poll on the event loop removes both thread hops and is still behind `RVDT` in 24 of 36 pairs, so the rest of that gap is not located yet.
   - Why it matters beyond one protocol to maintain: `RVDT` has no authentication and no TLS; a client that can reach the listener can do anything. `RVRP` carries the API's tokens and TLS.
   - **Next:** locate the remaining long-poll gap with timestamps on both servers' wake paths.
   - **Done when:** `cargo test --release -p rvisor-infra-data --test rvrp_bench -- --ignored --nocapture --test-threads=1` shows every row level; then the binary serves `RVRP`, `DataClient` and `python/src/rvisor/data_client.py` speak it, `cargo test -p rvisor-infra-data` and `cargo xtask e2e` pass, and the gaps in `WIRE_PROTOCOL.md` section 7 are closed. If a row stays behind by an amount that is small against what it buys (authentication, one protocol), the trade is put to the owner with the numbers.

8. **Spilled blobs survive registry GC.**
   - **Data side:** PR #460 (`BlobRoots`, opcode `0x000A`, paged; a reference root source and real-sweep tests).
   - **Storage side:** issue #484 first (a conditional delete in `LocalDirStore` is not atomic against a put from another process, so a sweep can delete a blob just re-written), then issue #463 (the registry's root source and `--data-addr`).
   - **Done when:** all three are on `main` and `tests/registry_gc.rs` uses the registry's own source. Until then a directory store is safe only when the collector and every data-service writer share one store instance in one process.

9. **Hardware CRC32C on the WAL path, if the end-to-end row says so (open decision 3).**
   - **Done when:** PR #492's one command has run on a quiet rented machine and the record in `BENCHMARKS.md` decides: stay on slice-by-16, or take the `crc32c` crate as a dependency (the instruction needs one `unsafe` call that the data crates may not contain).

10. **Snapshot, clone and upgrade with data state (`DataSessionSnapshot`, `LeaseGuardian`).**
    - **Done when:** a cloned sandbox cannot act on its parent's `FencingToken` or unacked queue claim, an open `/run/rvisor/data` does not carry a host connection into a clone, and a sandbox holding a `Lock` survives a warden handover.
    - **Depends on:** step 2b; kernel's M3 clone/resume (PR #276 is on `main`) and M8 handover.

11. **Data from inside a real image.** Once `rvisor shell` (issue #356) runs a stock Ubuntu image: the Python client speaking over `/run/rvisor/data` (or guest networking to the service), and the same script in three columns.
    - **Done when:** a Python script using `rvisor.Dict` and `rvisor.Queue` runs inside a stock Ubuntu sandbox started through the control plane, and one command reports it native, under `runsc` and under rvisor.
    - **Depends on:** steps 2b and 2c; issue #356.

12. **Live migration and region evacuation for data Raft groups and leases (M11).**
    - **Done when:** an integration test evacuates a live 3-node group under continuous durable writes with zero lost writes and monotonic fencing tokens (`add_learner` -> catch-up -> `promote_learner` -> hand leadership over -> `remove_voter`).
    - **Depends on:** steps 4 and 10; control's M11.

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
   - **Reopened in part:** PR #461 replaced `GroupCommitHandle`'s thread with leader/follower; open decision 1 has what each wins and loses on a real disk.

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

1. **Which WAL group commit: a committer thread, leader/follower, or a hybrid.**
   - The first rented NVMe run (issue #255, `fbdce1a`, `COMPARATOR_BENCHMARKS.md` "Rented NVMe run") had the committer thread ahead of Valkey `appendfsync=always` with 16 clients or pipelining and 3–16% behind it with 1 client and 1 op in flight.
   - PR #461 replaced the thread with leader/follower. The second rented run (issue #473, raw output on the issue; record in PR #504) ran both in one `bench_5` invocation at `00f8b00`, three trials, same machine shape: leader/follower is 7–14% ahead of the committer thread on every 1-client row and 3–14% behind it on four of the five 16-client rows (0–5% on `CounterAdd 16c P=16`), all with disjoint spreads; its p99 at 16 clients is 1.18–1.50x on four rows. Against Valkey at the head of PR #461: the 1-client rows now overlap or lead; at 16 clients single-op `DictPut` and `CounterAdd` are a few percent behind and the 64-key `DictPut` batch is 11–14% behind. That run kept a fixed server order (thread, then leader, then Valkey).
   - So `main` is an interim trade: better alone, worse under concurrency.
   - **Settle by:** step 3.
   - Multi-host 3-node Raft against NATS JetStream R3 is still open: the harness is PR #367 (step 1).
2. **In-sandbox guest data-primitive throughput (`rvisor` `RingPair`/`ShmRing` vs `runsc` vs native Linux):**
   - **Settle by:** `cargo bench -p rvisor-warden-data --bench guest_data_3col` (PR #285, step 2a) on a quiet rented machine. It measures the guest data file to `rvisor-infra-data`; the `RingPair`/`ShmRing` path needs step 2b.
3. **Pure-Rust slice-by-16 CRC32C vs hardware SSE4.2 on `4 KiB B=1024` buffered WAL (`163.8–190.4k` vs NATS `175.6–184.9k` on WSL2, overlapping spread):**
   - **Settle by:** PR #492 (step 9). On the development host the micro-benchmark has the instructions 2.2–15.6x ahead of slice-by-16 outside the spread at every size, and the end-to-end row overlaps under load. Stable Rust needs one `unsafe` call to reach the instruction after runtime detection, so first-party hardware CRC belongs in a crate on the unsafe allowlist or in the `crc32c` crate.
4. **High-fanout connection scaling (>1,024 connections) and `RvrpServer` vs thread-per-connection `RVDT`:**
   - **Settle by:** a same-run 64/256/1024-connection benchmark of the `RVDT` server against `src/rpc.rs` on `RvrpServer`. It can run today; the migration itself is step 7.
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

- **kernel, issue #300:** items 1 (file table) and 3 (interruptible reads, epoll) are on `main`; item 4 (guest vDSO) is platform PR #297; item 2 (a node under `/run/rvisor`) is ours to send as a `[data][kernel]` pull request for kernel's review (step 2b).
- **control, issue #301 (their PR #434, in progress):** `RaftError::OutcomeUnknown`; heartbeats answered without waiting for the follower's disk; a sound leader lease. We adopt them in step 6.
- **control, issue #426 (accepted):** leadership transfer in `rvisor_infra_log::raft`, after PR #434 (step 4).
- **control, PR #327 (`JobRuntime::Bare`):** the supervisor that runs `rvisor-infra-data` replicas as `bare` jobs (step 4).
- **devex, issue #427:** the Python data client treats the data service's `Draining` status and its stream-0 notice as a clean refusal, not a transport error.
- **storage, issue #484:** `LocalDirStore`'s conditional delete is not atomic against a put from another process.
- **storage, issue #463:** the registry's root source over `BlobRoots` and `--data-addr`, after #484 (step 8).
- **The owner (open product questions):** the SDK word for cross-region consistency (`consistency='regional' | 'global'`), and whether `RWLock` stays a top-level SDK commitment.

Answered and closed: devex issue #321 (the `rvisor-rpc` flush hook for parked durable calls, contract PR #425); storage PR #234 (`CompositeLiveRootSource`).

Hardware, through the orchestrator (issue #229; bare metal is not to be had):

1. **Done:** single-node NVMe comparator (issue #255); the re-run after the group-commit change with both committers in one run (issue #473).
2. **Next:** three node machines with NVMe and one driver for PR #367's harness (`MULTIHOST.md` is the script).
3. **Next:** an NVMe machine for the group-commit candidates (step 3).
4. **Next:** one quiet machine for the benchmarks the development host cannot decide at load average 100–180: `guest_data_3col` (needs `runsc` and the musl target), the CRC32C end-to-end row, the Queue rows before and after PR #421.
5. **Not available:** a bare-metal KVM host. Any KVM row on this host or a rented VM is nested and labelled so.
