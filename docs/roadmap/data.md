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

- **PR #461 (`3b9de550`): leader/follower WAL group commit.** The writing thread writes and calls `fdatasync` itself; others wait and share the sync. The committer thread is gone. A per-key clone removed from `DictPut`. Interim: see open decision 1 for what the rented NVMe run says about it.
- **PR #421 (`dd72797f`): `QueueStatsV2` (`0x0206`) oldest queued age.** Tracks per-message wait age inside `QueueEntry` padding (zero extra memory per message), exposes `QueueStatsV2` in `rvisor-infra-data` and `DataClient::queue_stats_v2`; `QueueStats` (`0x0205`) unchanged. Control wired it into `rvisor-infra-autoscaler` (`QueueSignalPoller`, PR #611, #538); devex opened PR #631 for Python SDK support (#616).
- **PR #496 (`8416dcce`): test-flake hardening under high host load.** Fixed timing-sensitive integration test assertions in `rvisor-infra-data`.
- **PR #460 (`681a1881`, `[contract][data]`): spilled blobs as registry GC roots (`BlobRoots`, `0x000A`).** Paged root enumeration + `DataBlobRootSource` + live GC sweep tests (`tests/registry_gc.rs`). Storage atomic-delete fix (#572 / #484) is **merged** (`27879b64`); registry wiring is open in storage PR #586 (#463).
- **PR #512 (`68dd5580`): RVRP flush-hook re-measurement (decision 4: stay on `RVDT` v1).** Parked durable bursts now commit in PR #425's flush hook, but long-poll wakes still lean behind in 28/36 same-trial pairs and no row was shown level (`BENCHMARKS.md`). (Remote branch `data-rvrp-hook` is kept so `BENCHMARKS.md` commit citation `6164b654` stays reachable.)

---

## 2. In Flight

State at 04:20Z on 2026-11-30. Every code branch named below is pushed and independently reviewed by a non-author agent (`APPROVE`).

### Enqueued in `main` merge queue (5 PRs — reviewed, CI green, enqueued)

| piece | PR / branch | state |
|---|---|---|
| Automatic Raft log compaction (`--raft-compact-bytes`, reaper on leaders + followers) | #613 `data-log-compact` | enqueued in merge queue |
| Multi-host harness: 3-node Raft vs NATS JetStream R3 (`MULTIHOST.md`) | #367 `data-raft-multihost` | enqueued in merge queue; rented 4-VM run next |
| Guest data file `/run/rvisor/data` (`DataFile`) and 3-column guest bench (`guest_data_3col`) | #285 `data-guest-3col` | enqueued in merge queue |
| Live full-cluster region evacuation tests (`{1,2,3} -> {4,5,6}`) & monotonic fencing (Step 12) | #637 `data-region-evac` | enqueued in merge queue |
| Clean bounded shutdown on SIGTERM (`--shutdown-timeout-ms`, `Draining` stream-0 notice) | #412 `data-graceful-term` | enqueued in merge queue (devex #570 merged `03f624b7`) |

### Approved & unstacked on `origin/main`, verifying / awaiting CI to enqueue (6 PRs)

| piece | PR / branch | state |
|---|---|---|
| Failed WAL sync: truncate back to last synced length or report `OutcomeUnknown` | #585 `data-sync-outcome` | approved; merged `origin/main` after #512 conflict, CI running |
| Rented NVMe run after group-commit change (#473) & review follow-ups | #504 `data-nvme-473` | approved (`Closes #473`); merged `origin/main` after #512 `BENCHMARKS.md` conflict, verifying |
| CRC32C on the WAL path, slice-by-16 vs hardware (`--features crc-bench`) | #492 `data-crc32c` | approved; merged `origin/main` (brings in #567 arm64 flake fix + #512), verifying |
| Multi-Raft 1 vs 16 sharded groups durable benchmark (`tests/multiraft_bench.rs`, Open Decision 5) | #644 `data-multiraft-bench` | approved; merged `origin/main` after #512 `BENCHMARKS.md` conflict, verifying |
| Raft `OutcomeUnknown` clean redirects + sound leader leases + same-run bench (Step 6) | #658 `data-raft-lease` (re-opened from #630) | approved (`4.5x–27.8x` speedup over ReadIndex); unstacked cleanly onto `origin/main` after control #434 merged, CI running |
| `RVDT` vs `RVRP` 64–1024 conn scaling + long-poll wake diagnosis + `AsyncRingWaiter` (Open Decision 4 + Step 7) | #635 `data-rvrp-fanout` | Round 2 approved; rebased cleanly onto `origin/main` after #512 merged, verifying |

### Approved stacked drafts (5 PRs — waiting for `#504` or `#285` to land)

| piece | PR / branch | stacked on | state |
|---|---|---|---|
| 5-committer hybrid WAL group commit + rotated `bench_5` (Step 3) | #558 `data-commit-hybrid` | #504 | approved (`rev-558`), both CI checks green; unstack & enqueue after #504 merges, then rented NVMe run |
| `rvisor-warden --data-socket` serving `/run/rvisor/data` via `GuestFs::add_custom_node` (Step 2b) | #596 `data-warden-file` (`[contract][data][kernel]`) | #285 (enqueued) | approved (`rev-596`), both CI checks green; unstack & ask kernel/orchestrator review after #285 merges |
| `DataScope` namespace pinning, opcode allowlist & per-sandbox object/session isolation (Step 2c) | #606 `data-warden-scoped` | #285 (enqueued) | Round 2 approved (`rev-606-r2`); unstack & enqueue after #285 merges |
| `DataFile` clone connection detachment & warden handover lock continuity (Step 10) | #632 `data-warden-snapshot` | #606 -> #285 | Round 2 approved (`rev-632-r2`), both CI checks green; unstack after #606 merges |
| `LeaseGuardian` automatic expiry stop wired into scoped `/run/rvisor/data` (Step 2 "Then") | #646 `data-guest-guardian` | #632 -> #606 -> #285 | Round 2 approved (`rev-646-r2`); unstack after #632 merges |

---

## 3. Next Steps, in Order

1. **Land PR #367 and get the multi-host run.**
   - **Status:** PR #367 is **enqueued in the merge queue**.
   - **Done when:** the PR is merged, the `[to:orchestrator]` issue is open with the script from `crates/rvisor-infra-data/MULTIHOST.md` (three 2-vCPU node machines with NVMe and one 4-vCPU driver, 10 vCPUs, inside the allowance of issue #229), and its raw output is in `BENCHMARKS.md` with what it shows: 3-node Raft against NATS JetStream R3 on real disks and a real network, and the failover gap.

2. **A data workload inside the sandbox, measured against `runsc`.**
   - **2a. Land PR #285.** **Enqueued in the merge queue.** Once merged, open the quiet-machine `[to:orchestrator]` request for `guest_data_3col` (with `runsc` and `x86_64-unknown-linux-musl`).
   - **2b. The `rvisor-warden` binary serves the file.** Implemented and approved in **PR #596** (`[contract][data][kernel]`, CI green on both arches, stacked on #285): `CustomNodeSpec` + `GuestFs::add_custom_node`, `--data-socket` in `rvisor-warden`, live real-binary test (`tests/warden_data_file.rs`). Once #285 merges: rebase/merge `main`, mark ready, ask kernel lead on #300 + orchestrator to review/merge; then wire `guest_data_3col` rvisor column through `rvisor-warden` and add `--data-namespace` scoping.
   - **2c. The endpoint is scoped.** Implemented and Round 2 approved in **PR #606** (`data-warden-scoped`, stacked on #285): `DataScope` namespace pinning, guest opcode allowlist, per-sandbox `object_id`/`session_id` isolation, bounded streaming, frame-boundary local replies.
   - **Then:** `LeaseGuardian` automatic expiry stop over `/run/rvisor/data` is implemented and Round 2 approved in **PR #646** (`data-guest-guardian`, stacked on #632 -> #606 -> #285). Remaining: wire `--data-namespace` + `LeaseGuardian` into `rvisor-warden` binary once #596 + #606 + #646 land, and bridge the same-worker `RingPair`/`ShmRing` fast path through `rvisor-worker --personality data` driven by a guest.

3. **A WAL group commit that wins at one client and at sixteen (open decision 1).**
   - **Status:** PR #504 (`Closes #473`) is approved and re-verifying after merging `origin/main` (#512); **PR #558** (`data-commit-hybrid`, 5 committers + rotated `bench_5`) is approved and CI green, stacked on #504. Once #504 merges, unstack & enqueue #558, then file the single-NVMe `[to:orchestrator]` request.

4. **Run `rvisor-infra-data` as a supervised `bare` job** (PR #327's body calls this "data roadmap step 7", its number in an earlier version of this file).
   - **Now:** PR #412 (`data-graceful-term`) is **enqueued in the merge queue**; devex PR #570 (Python `DrainingError`, #427) is **merged** (`03f624b7`).
   - **Control PR #327 (`JobRuntime::Bare`) is merged on `main`.** Once #412 merges, add the end-to-end test starting 3 replicas as `bare` jobs under `rvisor-worker` and rolling-restarting the leader (supervisor grace > `--shutdown-timeout-ms` + hard slack).
   - **After control's leadership transfer (issue #426, accepted, lands after #434):** call it before the Raft stop and re-run `bench_leader`.

5. **Feed function pools: the oldest queued age.**
   - **Status:** Rust side **merged** (PR #421, `QueueStatsV2`, `0x0206`). Control wired `QueueSignalPoller` into `rvisor-infra-autoscaler` (PR #611, #538, enqueued). Devex opened PR #631 for Python SDK support (#616).

6. **Adopt control's Raft follow-ups (issue #301, their PR #434) when they merge.**
   - **Status:** Control PR #434 is **merged**. Our adoption (**PR #658**, `data-raft-lease`, re-opened against `main` from #630) is approved, unstacked cleanly onto `origin/main`, and awaiting CI to enqueue. Same-run 5-trial WSL2 benchmark shows sound leader leases beat per-read ReadIndex by **4.51×–7.33×** (1c `DictGet`), **5.19×–27.30×** (16c `DictGet`), and **5.07×–27.80×** (16c `CounterGet`) with zero errors and disjoint spreads.

7. **Move to `RVRP` v2 only if level with `RVDT` v1.**
   - **Status:** PR #512 (flush hook) is **merged** (`68dd5580`); **PR #635** (`data-rvrp-fanout`, Round 2 approved, rebased onto `origin/main` and verifying to enqueue) diagnosed the long-poll wake gap via stage timestamps and implemented `AsyncRingWaiter` (`notify->woke` dropped from `32.4 µs` to `0.1 µs`, raising `RVRP/RVDT` from `0.83–0.86` to `0.95–0.96`, beating worker-parked `RVRP` 12/12). It also settled Open Decision 4 (64/256/1024 connections): `rvisor_rpc::RvrpServer` spawns `N+2` OS threads (not N-to-M), `RVDT` wins 12/12 pairs (`RVRP/RVDT` median `0.91`/`0.89`/`0.86`), while `RVRP` uses ~86 MiB less RSS at 1024 connections. Decision: stay on `RVDT` v1, keep `AsyncRingWaiter` in `src/rpc.rs`; remaining ~4–5% (~5–10 µs) gap is irreducible inside `rvisor-rpc::RvrpServer` unless put to the owner as an auth/TLS trade.

8. **Spilled blobs survive registry GC.**
   - **Data side:** **Merged** (PR #460, `BlobRoots` `0x000A`, `DataBlobRootSource`, `tests/registry_gc.rs`).
   - **Storage side:** #572 (fixing #484 atomic delete) is **merged** (`27879b64`); registry `--data-addr` root source (#463) is open in storage PR #586.

9. **Hardware CRC32C on the WAL path, if the end-to-end row says so (open decision 3).**
   - **Status:** PR #492 (`data-crc32c`) is approved, merged `origin/main` (bringing in #567 arm64 flake fix + #512), and verifying to enqueue. Once merged, include its one-command run in the quiet rented-machine request.

10. **Snapshot, clone and upgrade with data state (`DataSessionSnapshot`, `LeaseGuardian`).**
    - **Status:** Implemented and Round 2 approved in **PR #632** (`data-warden-snapshot`, both CI checks green, stacked on #606 -> #285): `DataFile::detach_for_clone` / `clone_for_new_sandbox`, `DataSessionSnapshot::restore_handover`, `LeaseGuardian::reject_unverified_lease`, and 6 live end-to-end tests (`tests/snapshot_clone.rs`). Remaining: wire into `rvisor-warden`'s M3 clone/resume and M8 handover paths once #596 + #632 land.

11. **Data from inside a real image.** Once `rvisor shell` (issue #356) runs a stock Ubuntu image: the Python client speaking over `/run/rvisor/data` (or guest networking to the service), and the same script in three columns.
    - **Status:** Devex opened PR #631 (`file:///run/rvisor/data` char-device transport + auto-default when `S_ISCHR` matches, #618). Ready to integrate end-to-end once #356, #596, #606, and #631 land.

12. **Live migration and region evacuation for data Raft groups and leases (M11).**
    - **Status:** Implemented and approved in **PR #637** (`data-region-evac`, **enqueued in merge queue**): full `{1,2,3} -> {4,5,6}` rolling evacuation under continuous durable `DictPut` + `LockAcquire`/`LockRenew`/`LockRelease` with mid-evacuation `compact_up_to` + `InstallSnapshot`, proving zero lost writes and strictly monotonic `FencingToken`s. Will re-verify zero-timeout leadership transfer once control #426 lands.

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
   - **Re-measured (PR #512 merged `68dd5580`; PR #635 ready):** After PR #425's flush hook landed, PR #512 re-measured and kept `RVDT` v1 (long-poll wakes behind in 28/36 pairs; no row level). PR #635 added `AsyncRingWaiter` (cutting wake latency `32.4 µs -> 0.1 µs`, raising `RVRP/RVDT` to `0.95–0.96`) and measured 64–1,024 connections (`RVDT` ahead 12/12, median `0.91`/`0.89`/`0.86`; `RvrpServer` spawns `N+2` OS threads). Decision stays on `RVDT` v1 unless `RVRP`'s auth/TLS is prioritized over the remaining 4–14% throughput gap.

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
4. **High-fanout connection scaling (64–1,024 connections) and `RvrpServer` vs thread-per-connection `RVDT`:**
   - **Measured (PR #635, `crates/rvisor-infra-data/BENCHMARKS.md`):** Both servers spawn `N+2` OS threads (`rvisor_rpc::RvrpServer` uses one thread + `mio::Poll` per connection, not an N-to-M reactor). `RVDT` wins 12/12 same-trial pairs (`RVRP/RVDT` median `0.91`/`0.89`/`0.86` at 64/256/1024 conns), while `RVRP` uses ~86 MiB less RSS at 1024 connections. Decision: stay on `RVDT` unless `RVRP`'s auth/TLS is prioritized over the remaining 4–14% throughput gap.
5. **Single Raft group per region vs sharded Multi-Raft groups (e.g., 16/64 shards) for `rvisor-infra-data`:**
   - **Harness & WSL2 baseline (PR #644, `tests/multiraft_bench.rs`):** 16 shards beats 1 shard by `1.12×–1.84×` (med `1.56×`, p99 ~2× lower) on `DictPut 16c P=1 durable` and overlaps on `CounterAdd 16c P=1 durable` on WSL2's shared VHDX (+400 threads, +3.7–7.8 MiB startup RSS).
   - **Settle by:** running `bench_multiraft_1_vs_16_shards_durable` on 3 rented NVMe hosts with independent disks (after step 1's run).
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

- **kernel, issue #300:** items 1 (file table) and 3 (interruptible reads, epoll) are on `main`; item 4 (guest vDSO) is platform PR #297; item 2 (`GuestFs::add_custom_node` + `--data-socket` in `rvisor-warden`) is implemented in our `[contract][data][kernel]` PR #596 (stacked on #285, ready for kernel/orchestrator review once #285 merges).
- **control, issue #426 (accepted):** leadership transfer in `rvisor_infra_log::raft`, after PR #434 (step 4).
- **control, issue #538 (PR #611 enqueued):** `QueueSignalPoller` wired into `rvisor-infra-autoscaler` reading `QueueStatsV2` (step 5).
- **devex, issues #616 & #618 (PR #631 open):** Python data client `QueueStatsV2` (`0x0206`) and `file:///run/rvisor/data` character-device transport with `S_ISCHR` auto-default (steps 5 & 11).
- **storage, issue #463 (PR #586 open):** the registry's root source over `BlobRoots` and `--data-addr`, now unblocked by #572 (step 8).
- **The owner (open product questions):** the SDK word for cross-region consistency (`consistency='regional' | 'global'`), and whether `RWLock` stays a top-level SDK commitment.

Answered and closed: control PR #327 (`JobRuntime::Bare`, merged); control issue #301 / PR #434 (Raft follow-ups + sound leader lease, merged; adopted in our PR #658, re-opened from #630); control issue #577 (data ack on #434); devex issue #321 (`rvisor-rpc` flush hook, contract PR #425); devex issue #427 / PR #570 (Python `DrainingError`, merged `03f624b7`); storage PR #234 (`CompositeLiveRootSource`); storage issue #484 / PR #572 (atomic `LocalDirStore` conditional delete, merged `27879b64`).

Hardware, through the orchestrator (issue #229; bare metal is not to be had):

1. **Done:** single-node NVMe comparator (issue #255); the re-run after the group-commit change with both committers in one run (issue #473).
2. **Next:** three node machines with NVMe and one driver for PR #367's harness (`MULTIHOST.md` is the script).
3. **Next:** an NVMe machine for the group-commit candidates (step 3).
4. **Next:** one quiet machine for the benchmarks the development host cannot decide at load average 100–180: `guest_data_3col` (needs `runsc` and the musl target), the CRC32C end-to-end row, the Queue rows before and after PR #421.
5. **Not available:** a bare-metal KVM host. Any KVM row on this host or a rented VM is nested and labelled so.
