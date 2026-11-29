# `rvisor-infra-data` Benchmarks

## Environment

- **Commit:** `222bcdfa7e2574645fad32706144f04cc676b11d`
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `--release` (`opt-level = 3`)
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86_64, 96 MiB L3), 78 GiB RAM, Linux `6.18.58.1-microsoft-standard-WSL2` (virtualized WSL2 guest; shared host)
- **Command:**
  ```sh
  cargo test --release -p rvisor-infra-data --test bench -- --ignored --nocapture --test-threads=1
  ```

## Summary (3 back-to-back runs over TCP loopback `127.0.0.1`)

| Benchmark | Min | Max | Notes |
|---|---:|---:|---|
| Ring append (`durable=false`, 64 B, batch=1024, pipe=8) | 17,072,725 msgs/s | 18,230,646 msgs/s | 1,042.0–1,112.7 MiB/s (>17× the 1M msgs/s target) |
| Ring fetch (`durable=false`, 64 B) | 11,584,070 msgs/s | 13,466,804 msgs/s | 2,097,152 msgs fetched per run |
| Ring append (`durable=false`, 1024 B, batch=256, pipe=8) | 1,588,822 msgs/s | 1,742,817 msgs/s | 1,551.6–1,702.0 MiB/s |
| Ring fetch (`durable=false`, 1024 B) | 1,442,715 msgs/s | 1,660,511 msgs/s | 2,097,152 msgs fetched per run |
| Queue put+get single-reader (64 B, batch=256) | 1,382,388 msgs/s | 1,455,145 msgs/s | Zero claim-map / visibility-timer overhead |
| Queue put+get+ack multi-reader (64 B, batch=256) | 878,743 msgs/s | 953,890 msgs/s | Single-reader fast path is **1.53×–1.57×** faster |
| Dict put (`durable=false`, 64 B, batch=64) | 642,352 keys/s | 750,653 keys/s | Keyed wyhash-style `FastBuildHasher` + per-object `RwLock` |
| Dict get (`durable=false`, 64 B, batch=64) | 742,340 keys/s | 796,677 keys/s | Zero-copy inline wire encoding with pre-write frame-bound checks |
| Dict put (`durable=true` WAL `fdatasync`, 64 B, batch=64) | 22,567 keys/s | 52,965 keys/s | Single client, synchronous WSL2 VHDX `fdatasync` |
| Counter add (`durable=false`, unary 1-RTT) | 13,550 ops/s | 13,802 ops/s | Single-thread sequential loopback RTT |
| Counter add (`durable=true` WAL `fdatasync`, 1-thread) | 699 ops/s | 891 ops/s | Serialized by 1 `fdatasync` per RTT (zero coalescing delay for 1c) |
| Counter add (`durable=true` WAL `fdatasync`, 16-thread group-commit) | 5,237 ops/s | 6,583 ops/s | **6.80×–9.42×** coalescing speedup over 1-thread (up from 4.78×–5.79× prior baseline) |
| Lock acquire+release (`InMemory` log) | 6,561 cycles/s | 6,746 cycles/s | Backed by `rvisor-lease::LeaseEngine`; commits through `DataLog` before mutating grants |
| Lock acquire+release (WAL `fdatasync`) | 360 cycles/s | 455 cycles/s | 2 `fdatasync`s per acquire+release cycle |
| Future create+resolve+await (`InMemory` log) | 4,171 ops/s | 4,210 ops/s | 3 unary RPCs + 2 durable log commits per cycle |
| Future create+resolve+await (WAL `fdatasync`) | 356 ops/s | 451 ops/s | 2 `fdatasync`s per create+resolve cycle |

## Decisions Verified

1. **Zero-copy shared-batch frame ingestion (`Arc<Vec<u8>>` spans) + complete-frame-gated pipelined `BufReader`/`BufWriter` flushing** clears the >1,000,000 msgs/s TCP loopback target for `Ring` by >17× (17,072,725–18,230,646 msgs/s at 64 B, 1,588,822–1,742,817 msgs/s at 1 KiB) with `#![forbid(unsafe_code)]`, zero new external dependencies, and zero partial-frame flush stalls.
2. **Queue `single_reader` fast path** consistently outperforms competing multi-reader (`put + get + ack`) by **1.53×–1.57×** across all 3 runs, well outside measurement spread.
3. **Split-mutex disjoint-wave group-commit `fdatasync` + monotonic `sync_tok` one-shot `DurableApplyQueue` drain** lifts 16-thread durable `CounterAdd` coalescing from `4,186–5,039 ops/s` (`4.78×–5.79×`) to **5,237–6,583 ops/s** (**6.80×–9.42×** over 1-thread) while preserving strict WAL-before-mutate durability and exact WAL-index apply ordering.
4. **`rvisor-lease::LeaseEngine` delegation in `LockObject`** maintains **6,561–6,746 cycles/s** (`InMemory`) and **360–455 cycles/s** (`WAL fdatasync`), matching or slightly improving on the prior custom lock implementation (`6,466–6,575` / `420–451 cycles/s`).

## Caveats / Not Verified Here

- Measured inside a virtualized WSL2 guest on a shared host (VHDX `fdatasync` latency exhibits occasional multi-ms host flush jitter, e.g. Run 1 single-writer `Dict put WAL fdatasync` `22.6k` vs Runs 2–3 `48.5–53.0k`); bare-metal Linux NVMe `fdatasync` latencies, cross-AZ network RTTs, and `arm64` hardware were not measured here.
- Head-to-head comparator measurements against `valkey-server` 7.2.14 and `nats-server` 2.10.7 on this same commit are recorded in [`COMPARATOR_BENCHMARKS.md`](COMPARATOR_BENCHMARKS.md).

## Regional Replication: Hand-Rolled `ReplicateLogBatch` vs Raft (decided: Raft)

- **Commit:** `7aab07c84c1499ac1d831f2180fd9885a1f7a4e8` (both paths present; the hand-rolled half of the bench was removed with the path in the next commit)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release`
- **Machine:** x86-64 AMD Ryzen 9 9950X3D (16C/32T), 78 GiB RAM, Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`. `fdatasync` lands on a WSL2 VHDX, not real NVMe. The host was shared with other build and test jobs (load average 56-105 on 32 threads during the runs).
- **Command:**
  ```sh
  cargo test --release -p rvisor-infra-data --test replication_bench -- --ignored --nocapture --test-threads=1
  ```
- **Reproduce:** the comparison bench exists only at that commit, which stays reachable from PR #296 (`refs/pull/296/head`) and the kept `data-raft-cli` branch:
  ```sh
  git fetch origin refs/pull/296/head && git checkout 7aab07c84c1499ac1d831f2180fd9885a1f7a4e8
  ```
  then run the command above. At later commits the same command runs only the Raft cells ("Raft Leader Reads" below).
- **What it measures:** 3 in-process nodes on loopback TCP, every node `fdatasync` (hand-rolled: `LocalWalDataLog` `fdatasync` group commit on leader and followers, leader `--peer`s both followers; Raft: `RaftNode` `WalDurability::Fdatasync`, default timeouts). Each client thread owns one object and issues one durable op at a time (`CounterAdd 1`, or `RingAppend` of one 64 B item) for 2 s after 200 ms warm-up. A fresh group per cell; 3 trials in one invocation, path order alternating per trial. `redirects` counts `NotLeader` replies (a Raft leader change during the cell).

### Result (min-max over 3 trials)

| op | clients | path | ops/s (min-max) | p50 us (min-max) | p99 us (min-max) | errors |
|---|---:|---|---:|---:|---:|---:|
| CounterAdd | 1 | HandRolled | 169-236 | 3194-5198 | 11976-109767 | 0 |
| CounterAdd | 1 | Raft | 4-254 | 2668-136644 | 15030-921835 | 0 |
| CounterAdd | 16 | HandRolled | 149-256 | 49237-74011 | 393895-512709 | 0 |
| CounterAdd | 16 | Raft | 1485-2425 | 5465-8522 | 25325-196876 | 0 |
| RingAppend | 1 | HandRolled | 69-230 | 3505-8057 | 11088-105768 | 0 |
| RingAppend | 1 | Raft | 207-351 | 2427-4072 | 8837-44240 | 0 |
| RingAppend | 16 | HandRolled | 61-244 | 35295-101788 | 148035-3014188 | 0 |
| RingAppend | 16 | Raft | 360-2120 | 5771-6696 | 23899-826949 | 0 |

- **16 clients:** Raft wins outside the spread on both ops. `CounterAdd` 1485-2425 vs 149-256 ops/s (lowest Raft trial 5.8x the highest hand-rolled), p50 5.5-8.5 ms vs 49-74 ms. `RingAppend` 360-2120 vs 61-244 ops/s, p50 5.8-6.7 ms vs 35-102 ms. Likely cause (not profiled): Raft group-commits concurrent proposals into one `fdatasync` per node per round, while the hand-rolled replicator ships and syncs batches peer by peer.
- **1 client:** the spreads overlap (`CounterAdd` 169-236 vs 4-254 ops/s, `RingAppend` 69-230 vs 207-351 ops/s). Nothing is decided there.
- **Decision:** the hand-rolled path does not win anything by more than the spread, so it was removed (its `--peer` flag, `QuorumReplicator`, opcode `0x0703 ReplicateLogBatch`, `DataLog::append_replicated`, `DataServiceConfig::{peers, quorum_timeout}`, and its tests). Raft also gives what the hand-rolled path never had: leader election and failover (`tests/raft_integration.rs::raft_cli_three_process_leader_kill_failover`). Cross-region CRDT sync and `Global` home-leader forwarding (`--remote-region`) are unaffected.

### Observed, not settled

- **Raft leader changes under `fdatasync` stalls.** Two Raft cells changed leader mid-run (trial 1 `RingAppend 16`: 1454 redirects, p99 827 ms; trial 2 `CounterAdd 1`: 64 redirects, 4 ops/s). A follower withholds its `AppendEntries` reply, heartbeats included, while the entries it covers are still being written to its WAL (`rvisor-infra-log` `raft/core.rs`), and the leader steps down when no quorum has answered within `check_quorum_timeout_ms` (default 480 ms). WSL2 VHDX `fdatasync` stalls of that length are visible in the p99 columns of both paths. Whether real NVMe shows this is not measured here.
- **Hand-rolled path under the same stalls.** A second invocation at the same commit (raw output below) recorded hand-rolled `CounterAdd 16` at 0 ops/s with all 16 clients hitting `regional quorum not reached` (3 s `quorum_timeout`). The next cell then failed object creation the same way and the bench hung on its start barrier (a bench bug, fixed by creating objects before the barrier). It is reported as an incomplete run, not as a data point.
- Earlier invocations at `98f2ab5`, `590ea2a` and `ab84d26` aborted on bench bugs (no leader-change handling, missing client-address hints) and are not used.

### Raw output, run used above (`7aab07c`)

```text
trial=1 path=HandRolled op=CounterAdd clients=1 ops/s=169 p50_us=5198 p99_us=15546 redirects=0 errors=0
trial=1 path=HandRolled op=CounterAdd clients=16 ops/s=149 p50_us=74011 p99_us=512709 redirects=0 errors=0
trial=1 path=HandRolled op=RingAppend clients=1 ops/s=230 p50_us=3782 p99_us=11481 redirects=0 errors=0
trial=1 path=HandRolled op=RingAppend clients=16 ops/s=244 p50_us=56675 p99_us=328478 redirects=0 errors=0
trial=1 path=Raft op=CounterAdd clients=1 ops/s=254 p50_us=2668 p99_us=15030 redirects=0 errors=0
trial=1 path=Raft op=CounterAdd clients=16 ops/s=1485 p50_us=5840 p99_us=196876 redirects=0 errors=0
trial=1 path=Raft op=RingAppend clients=1 ops/s=211 p50_us=3365 p99_us=44240 redirects=0 errors=0
trial=1 path=Raft op=RingAppend clients=16 ops/s=360 p50_us=6696 p99_us=826949 redirects=1454 errors=0
trial=2 path=Raft op=CounterAdd clients=1 ops/s=4 p50_us=136644 p99_us=921835 redirects=64 errors=0
trial=2 path=Raft op=CounterAdd clients=16 ops/s=2425 p50_us=5465 p99_us=25325 redirects=0 errors=0
trial=2 path=Raft op=RingAppend clients=1 ops/s=351 p50_us=2427 p99_us=8837 redirects=0 errors=0
trial=2 path=Raft op=RingAppend clients=16 ops/s=2120 p50_us=5771 p99_us=35882 redirects=0 errors=0
trial=2 path=HandRolled op=CounterAdd clients=1 ops/s=186 p50_us=3194 p99_us=109767 redirects=0 errors=0
trial=2 path=HandRolled op=CounterAdd clients=16 ops/s=244 p50_us=54739 p99_us=393895 redirects=0 errors=0
trial=2 path=HandRolled op=RingAppend clients=1 ops/s=215 p50_us=3505 p99_us=11088 redirects=0 errors=0
trial=2 path=HandRolled op=RingAppend clients=16 ops/s=61 p50_us=35295 p99_us=3014188 redirects=0 errors=0
trial=3 path=HandRolled op=CounterAdd clients=1 ops/s=236 p50_us=3687 p99_us=11976 redirects=0 errors=0
trial=3 path=HandRolled op=CounterAdd clients=16 ops/s=256 p50_us=49237 p99_us=483689 redirects=0 errors=0
trial=3 path=HandRolled op=RingAppend clients=1 ops/s=69 p50_us=8057 p99_us=105768 redirects=0 errors=0
trial=3 path=HandRolled op=RingAppend clients=16 ops/s=156 p50_us=101788 p99_us=148035 redirects=0 errors=0
trial=3 path=Raft op=CounterAdd clients=1 ops/s=194 p50_us=4009 p99_us=16149 redirects=0 errors=0
trial=3 path=Raft op=CounterAdd clients=16 ops/s=1506 p50_us=8522 p99_us=27579 redirects=0 errors=0
trial=3 path=Raft op=RingAppend clients=1 ops/s=207 p50_us=4072 p99_us=12873 redirects=0 errors=0
trial=3 path=Raft op=RingAppend clients=16 ops/s=2041 p50_us=6136 p99_us=23899 redirects=0 errors=0
```

### Raw output, incomplete second run (`7aab07c`, hung in trial 2)

```text
trial=1 path=HandRolled op=CounterAdd clients=1 ops/s=11 p50_us=51319 p99_us=466109 redirects=0 errors=0
trial=1 path=HandRolled op=CounterAdd clients=16 ops/s=125 p50_us=65754 p99_us=1564162 redirects=0 errors=0
trial=1 path=HandRolled op=RingAppend clients=1 ops/s=47 p50_us=7760 p99_us=538861 redirects=0 errors=0
trial=1 path=HandRolled op=RingAppend clients=16 ops/s=268 p50_us=55072 p99_us=157952 redirects=0 errors=0
trial=1 path=Raft op=CounterAdd clients=1 ops/s=318 p50_us=2643 p99_us=9620 redirects=0 errors=0
trial=1 path=Raft op=CounterAdd clients=16 ops/s=640 p50_us=6321 p99_us=374294 redirects=0 errors=0
trial=1 path=Raft op=RingAppend clients=1 ops/s=176 p50_us=4060 p99_us=15518 redirects=0 errors=0
trial=1 path=Raft op=RingAppend clients=16 ops/s=330 p50_us=15886 p99_us=458299 redirects=0 errors=0
trial=2 path=Raft op=CounterAdd clients=1 ops/s=114 p50_us=6730 p99_us=20675 redirects=0 errors=0
trial=2 path=Raft op=CounterAdd clients=16 ops/s=1343 p50_us=11229 p99_us=30259 redirects=0 errors=0
trial=2 path=Raft op=RingAppend clients=1 ops/s=150 p50_us=6418 p99_us=15910 redirects=0 errors=0
trial=2 path=Raft op=RingAppend clients=16 ops/s=1318 p50_us=11153 p99_us=37079 redirects=0 errors=0
trial=2 path=HandRolled op=CounterAdd clients=1 ops/s=161 p50_us=5084 p99_us=16550 redirects=0 errors=0
trial=2 path=HandRolled op=CounterAdd clients=16 ops/s=0 p50_us=0 p99_us=0 redirects=0 errors=16
trial=2 path=HandRolled op=RingAppend clients=1 ops/s=9 p50_us=110214 p99_us=270305 redirects=0 errors=0
```

## Raft Leader Reads: ReadIndex vs Leader-Local (decided: ReadIndex unless `FLAG_STALE_OK`)

- **Commit:** `41c1f3627077224abb31e26ee0759e3abdd7a3f5`
- **Toolchain, machine:** as in the previous section. Load average 14-18 on 32 threads during the run.
- **Command:** the `replication_bench` command above.
- **What it measures:** the same 3-node `fdatasync` Raft group and client loop. `CounterGet` is a non-stale leader read and pays one `ReadIndex` round. `CounterGetStale` sets `FLAG_STALE_OK`, so the leader answers from its applied state without asking anyone, which is what every leader read did before this commit. The two read cells are the alternatives being compared. The write cells are listed only for context.

| op | clients | ops/s (min-max) | p50 us (min-max) | p99 us (min-max) | errors |
|---|---:|---:|---:|---:|---:|
| CounterAdd | 1 | 284-488 | 1939-2743 | 4900-14637 | 0 |
| CounterAdd | 16 | 3130-3849 | 3970-4648 | 8530-10815 | 0 |
| RingAppend | 1 | 211-553 | 1756-3445 | 2831-12241 | 0 |
| RingAppend | 16 | 2530-4225 | 3706-4996 | 5033-20392 | 0 |
| CounterGet | 1 | 2396-2579 | 374-442 | 558-663 | 0 |
| CounterGet | 16 | 25907-29305 | 541-619 | 643-1402 | 0 |
| CounterGetStale | 1 | 9908-11707 | 83-99 | 145-156 | 0 |
| CounterGetStale | 16 | 268670-721276 | 16-30 | 109-173 | 0 |

- **Cost:** `ReadIndex` is outside the spread at both client counts. p50 goes from 83-99 to 374-442 us with 1 client, and throughput falls from 268670-721276 to 25907-29305 ops/s with 16 clients.
- **Decision:** this is a correctness choice, not a speed one. The leader-local read is unsound: a deposed leader keeps `is_leader()` until `check_quorum_timeout_ms` (480 ms default) runs out, while a new leader can be elected after `election_timeout_min_ms`. A sound leader lease is not available from the data side, because `rvisor-infra-log` dates a peer's ack from when it arrives, not from when the heartbeat was sent, and does not check the lease when serving. So non-stale reads pay `ReadIndex`. `FLAG_STALE_OK` keeps the leader-local path for callers that accept stale reads.
- A run on the same tree just before this commit gave the same picture (`CounterGet` 16 clients 26709-28025 ops/s, `CounterGetStale` 182525-274393 ops/s). Its raw output is not kept.

```text
trial=1 op=CounterAdd clients=1 ops/s=284 p50_us=2743 p99_us=14637 redirects=0 errors=0
trial=1 op=CounterAdd clients=16 ops/s=3387 p50_us=4531 p99_us=9528 redirects=0 errors=0
trial=1 op=RingAppend clients=1 ops/s=445 p50_us=2150 p99_us=5396 redirects=0 errors=0
trial=1 op=RingAppend clients=16 ops/s=3041 p50_us=4801 p99_us=11890 redirects=0 errors=0
trial=1 op=CounterGet clients=1 ops/s=2500 p50_us=442 p99_us=663 redirects=0 errors=0
trial=1 op=CounterGet clients=16 ops/s=25907 p50_us=619 p99_us=1148 redirects=0 errors=0
trial=1 op=CounterGetStale clients=1 ops/s=9908 p50_us=99 p99_us=155 redirects=0 errors=0
trial=1 op=CounterGetStale clients=16 ops/s=636448 p50_us=17 p99_us=124 redirects=0 errors=0
trial=2 op=CounterAdd clients=1 ops/s=353 p50_us=2338 p99_us=10401 redirects=0 errors=0
trial=2 op=CounterAdd clients=16 ops/s=3130 p50_us=4648 p99_us=10815 redirects=0 errors=0
trial=2 op=RingAppend clients=1 ops/s=211 p50_us=3445 p99_us=12241 redirects=0 errors=0
trial=2 op=RingAppend clients=16 ops/s=2530 p50_us=4996 p99_us=20392 redirects=0 errors=0
trial=2 op=CounterGet clients=1 ops/s=2396 p50_us=408 p99_us=600 redirects=0 errors=0
trial=2 op=CounterGet clients=16 ops/s=29305 p50_us=541 p99_us=643 redirects=0 errors=0
trial=2 op=CounterGetStale clients=1 ops/s=11424 p50_us=83 p99_us=145 redirects=0 errors=0
trial=2 op=CounterGetStale clients=16 ops/s=268670 p50_us=30 p99_us=173 redirects=0 errors=0
trial=3 op=CounterAdd clients=1 ops/s=488 p50_us=1939 p99_us=4900 redirects=0 errors=0
trial=3 op=CounterAdd clients=16 ops/s=3849 p50_us=3970 p99_us=8530 redirects=0 errors=0
trial=3 op=RingAppend clients=1 ops/s=553 p50_us=1756 p99_us=2831 redirects=0 errors=0
trial=3 op=RingAppend clients=16 ops/s=4225 p50_us=3706 p99_us=5033 redirects=0 errors=0
trial=3 op=CounterGet clients=1 ops/s=2579 p50_us=374 p99_us=558 redirects=0 errors=0
trial=3 op=CounterGet clients=16 ops/s=26208 p50_us=578 p99_us=1402 redirects=0 errors=0
trial=3 op=CounterGetStale clients=1 ops/s=11707 p50_us=83 p99_us=156 redirects=0 errors=0
trial=3 op=CounterGetStale clients=16 ops/s=721276 p50_us=16 p99_us=109 redirects=0 errors=0
```

## Raft Leader Reads: Coalesced vs Per-Read ReadIndex (decided: per-read, coalescer removed)

- **Commit:** `7eed393eca8fdb2cfc2d66d642de548420ed86b1`. The commit after it removed the coalescer. It stays reachable from PR #329 (`refs/pull/329/head`) and the kept `data-raft-reads` branch:
  ```sh
  git fetch origin refs/pull/329/head && git checkout 7eed393eca8fdb2cfc2d66d642de548420ed86b1
  ```
  then run the `replication_bench` command above.
- **Toolchain, machine:** as in the sections above. Load average 23-34 on 32 threads during the run.
- **What it measures:** the same group and loop as above.
  - `CounterGet`: `RaftDataLog` shares one `ReadIndex` round among concurrent reads. A read waits for the first round that starts after it arrives, and only one round runs at a time.
  - `CounterGetUncoalesced`: `with_read_coalescing(false)`, one round per read (what ships).
  - `CounterGetStale`: the leader-local read.

| op | clients | ops/s (min-max) | p50 us (min-max) | p99 us (min-max) | errors |
|---|---:|---:|---:|---:|---:|
| CounterAdd | 1 | 153-204 | 1937-3633 | 4350-67578 | 2 |
| CounterAdd | 16 | 2188-2903 | 4880-7199 | 13893-17268 | 0 |
| RingAppend | 1 | 156-167 | 2325-5652 | 16826-27411 | 0 |
| RingAppend | 16 | 1762-2770 | 4374-7888 | 16705-23577 | 0 |
| CounterGet (coalesced) | 1 | 1947-6042 | 140-511 | 425-2643 | 0 |
| CounterGet (coalesced) | 16 | 11006-16590 | 720-1453 | 2512-6512 | 0 |
| CounterGetUncoalesced | 1 | 2132-5813 | 142-461 | 521-620 | 0 |
| CounterGetUncoalesced | 16 | 24650-25839 | 561-637 | 891-2517 | 0 |
| CounterGetStale | 1 | 9727-28190 | 17-100 | 137-166 | 0 |
| CounterGetStale | 16 | 196420-580339 | 17-104 | 130-182 | 0 |

- **16 clients:** coalescing loses outside the spread. 11006-16590 vs 24650-25839 ops/s, p50 720-1453 vs 561-637 us. A coalesced read waits for the rest of the round in flight and then for a full round of its own. Per-read rounds already overlap: the 1-client p50 is 142-461 us and the 16-client p50 is 561-637 us, so the leader is far from saturated by them.
- **1 client:** the spreads overlap, as expected with no concurrency.
- **Decision:** the coalescer was removed (fewer cycles and less code). With 16 closed-loop clients and one round per read, linearizable reads are bounded near 16 / round latency, about 25k ops/s here. Batching on the data side cannot recover the gap to `CounterGetStale`. That needs either a sound leader lease or cheaper rounds inside `rvisor-infra-log`.
- The two `CounterAdd 1` errors were leader changes during the cell (22 and 169 redirects), the `fdatasync`-stall step-down described above.

```text
trial=1 op=CounterAdd clients=1 ops/s=153 p50_us=3633 p99_us=67578 redirects=0 errors=0
trial=1 op=CounterAdd clients=16 ops/s=2903 p50_us=4934 p99_us=13893 redirects=0 errors=0
trial=1 op=RingAppend clients=1 ops/s=156 p50_us=3343 p99_us=18732 redirects=0 errors=0
trial=1 op=RingAppend clients=16 ops/s=1762 p50_us=7888 p99_us=23577 redirects=0 errors=0
trial=1 op=CounterGet clients=1 ops/s=1947 p50_us=511 p99_us=668 redirects=0 errors=0
trial=1 op=CounterGet clients=16 ops/s=11027 p50_us=1431 p99_us=2736 redirects=0 errors=0
trial=1 op=CounterGetUncoalesced clients=1 ops/s=2132 p50_us=461 p99_us=618 redirects=0 errors=0
trial=1 op=CounterGetUncoalesced clients=16 ops/s=25114 p50_us=628 p99_us=1299 redirects=0 errors=0
trial=1 op=CounterGetStale clients=1 ops/s=9727 p50_us=100 p99_us=166 redirects=0 errors=0
trial=1 op=CounterGetStale clients=16 ops/s=196420 p50_us=104 p99_us=182 redirects=0 errors=0
trial=2 op=CounterAdd clients=1 ops/s=204 p50_us=2311 p99_us=25850 redirects=22 errors=1
trial=2 op=CounterAdd clients=16 ops/s=2895 p50_us=4880 p99_us=16086 redirects=0 errors=0
trial=2 op=RingAppend clients=1 ops/s=167 p50_us=5652 p99_us=16826 redirects=0 errors=0
trial=2 op=RingAppend clients=16 ops/s=2357 p50_us=5142 p99_us=20247 redirects=0 errors=0
trial=2 op=CounterGet clients=1 ops/s=6042 p50_us=140 p99_us=425 redirects=0 errors=0
trial=2 op=CounterGet clients=16 ops/s=16590 p50_us=720 p99_us=6512 redirects=0 errors=0
trial=2 op=CounterGetUncoalesced clients=1 ops/s=5813 p50_us=142 p99_us=521 redirects=0 errors=0
trial=2 op=CounterGetUncoalesced clients=16 ops/s=25839 p50_us=561 p99_us=2517 redirects=0 errors=0
trial=2 op=CounterGetStale clients=1 ops/s=28190 p50_us=17 p99_us=137 redirects=0 errors=0
trial=2 op=CounterGetStale clients=16 ops/s=579998 p50_us=17 p99_us=131 redirects=0 errors=0
trial=3 op=CounterAdd clients=1 ops/s=192 p50_us=1937 p99_us=4350 redirects=169 errors=1
trial=3 op=CounterAdd clients=16 ops/s=2188 p50_us=7199 p99_us=17268 redirects=0 errors=0
trial=3 op=RingAppend clients=1 ops/s=165 p50_us=2325 p99_us=27411 redirects=0 errors=0
trial=3 op=RingAppend clients=16 ops/s=2770 p50_us=4374 p99_us=16705 redirects=0 errors=0
trial=3 op=CounterGet clients=1 ops/s=3155 p50_us=199 p99_us=2643 redirects=0 errors=0
trial=3 op=CounterGet clients=16 ops/s=11006 p50_us=1453 p99_us=2512 redirects=0 errors=0
trial=3 op=CounterGetUncoalesced clients=1 ops/s=2172 p50_us=454 p99_us=620 redirects=0 errors=0
trial=3 op=CounterGetUncoalesced clients=16 ops/s=24650 p50_us=637 p99_us=891 redirects=0 errors=0
trial=3 op=CounterGetStale clients=1 ops/s=10176 p50_us=94 p99_us=161 redirects=0 errors=0
trial=3 op=CounterGetStale clients=16 ops/s=580339 p50_us=17 p99_us=130 redirects=0 errors=0
```

## Multi-Host Harness: Loopback Baseline (Raft vs NATS JetStream R3)

The harness for the rented-machine run in [`MULTIHOST.md`](MULTIHOST.md), run here with all three nodes on one host over loopback. It is the WSL2 baseline for that run, not a multi-host number. Nothing is decided from it.

- **Commit:** `5ca00c1` (branch `data-raft-multihost`). Later commits on the branch change only docs and the wording of one log line.
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release`. `nats-server` v2.10.7 (Ubuntu package `2.10.7-1ubuntu0.3`).
- **Machine:** x86-64 AMD Ryzen 9 9950X3D (16C/32T), 78 GiB RAM, Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`. `fdatasync` lands on a WSL2 VHDX, not real NVMe. The host was shared with other agents' builds and tests (load average 9.0 at the start, 17.9 at the end, on 32 threads).
- **Command** (one invocation, 3 trials, 4 min 59 s wall time, exit 0):
  ```sh
  cargo test --release -p rvisor-infra-data --test multihost -- --ignored --exact --nocapture multihost_local
  ```
- **What it measures:** three node agents (the test binary re-run as `multihost_node`) each start a fresh `rvisor-infra-data --node-id N --durability fdatasync` per rvisor cell, or a fresh `nats-server` per NATS cell (`sync_interval: always`, clustered, one file stream with `num_replicas: 3`). The two systems never run at once, and the order alternates per trial. Every client owns one object (rvisor) or one subject of the one stream (NATS), so each side is a single Raft group, and every client talks to the leader. A call is one durable request: `CounterAdd 1`, a `RingAppend` of `batch` items (NATS: `batch` publishes in flight, then their acks), or a get of one 64 B value. 200 ms warm-up, 2 s measured. `DictGet` is the linearizable read (one `ReadIndex` round), `DictGetStale` sets `FLAG_STALE_OK` (the leader answers from its own state). NATS `STREAM.MSG.GET` is answered by the stream leader from its own store, so it sits in the `DictGetStale` row. `redirects` counts `NotLeader` replies, `unknown` counts timeouts and dropped connections after a request was sent. Those requests may have applied and are never resent.
- **Failover:** 4 writers alternate a durable `CounterAdd` on one counter with a durable `RingAppend` of a unique payload on one ring. After 1 s the leader's agent SIGKILLs its `rvisor-infra-data`. `failover_ms` runs from the kill being reaped to the first acknowledged write sent after it. The audit reads both objects back. A loss is an acknowledged ring payload missing at its sequence number, or a counter below its acknowledged adds. A duplicate is a payload stored twice or never sent, or a counter above acknowledged plus unresolved adds.

### Result (min-max over 3 trials)

| op | size B | batch | clients | system | calls/s | msgs/s | p50 us | p99 us | redirects | unknown | errors |
|---|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|
| CounterAdd | 8 | 1 | 1 | rvisor | 354-497 | 354-497 | 1892-2495 | 4600-7731 | 0 | 0 | 0 |
| CounterAdd | 8 | 1 | 1 | nats-js-r3 | - | - | - | - | - | - | - |
| CounterAdd | 8 | 1 | 16 | rvisor | 1587-3010 | 1587-3010 | 4353-4896 | 12846-18738 | 458 | 27 | 0 |
| CounterAdd | 8 | 1 | 16 | nats-js-r3 | - | - | - | - | - | - | - |
| RingAppend | 64 | 1 | 1 | rvisor | 385-474 | 385-474 | 1963-2087 | 4320-8417 | 0 | 0 | 0 |
| RingAppend | 64 | 1 | 1 | nats-js-r3 | 343-494 | 343-494 | 1866-2317 | 6080-8774 | 0 | 0 | 0 |
| RingAppend | 64 | 1 | 16 | rvisor | 2534-4189 | 2534-4189 | 3764-5188 | 4532-17732 | 0 | 0 | 0 |
| RingAppend | 64 | 1 | 16 | nats-js-r3 | 237-532 | 237-532 | 28568-66199 | 49965-130291 | 0 | 0 | 0 |
| RingAppend | 64 | 64 | 1 | rvisor | 417-524 | 26679-33523 | 1793-2071 | 2902-6471 | 0 | 0 | 0 |
| RingAppend | 64 | 64 | 1 | nats-js-r3 | 7-8 | 462-543 | 125323-125894 | 137708-337050 | 0 | 0 | 0 |
| RingAppend | 64 | 64 | 16 | rvisor | 2139-3973 | 136871-254259 | 3957-6070 | 5450-20723 | 0 | 0 | 0 |
| RingAppend | 64 | 64 | 16 | nats-js-r3 | 6-9 | 396-586 | 1762386-2665453 | 1869013-3140850 | 0 | 0 | 0 |
| RingAppend | 1024 | 1 | 1 | rvisor | 468-557 | 468-557 | 1768-1951 | 2222-7144 | 0 | 0 | 0 |
| RingAppend | 1024 | 1 | 1 | nats-js-r3 | 317-476 | 317-476 | 1966-2480 | 3552-11033 | 0 | 0 | 0 |
| RingAppend | 1024 | 1 | 16 | rvisor | 3211-3941 | 3211-3941 | 3989-4277 | 5807-12536 | 0 | 0 | 0 |
| RingAppend | 1024 | 1 | 16 | nats-js-r3 | 412-498 | 412-498 | 30358-35731 | 78935-101964 | 0 | 0 | 0 |
| RingAppend | 1024 | 64 | 1 | rvisor | 80-400 | 5093-25609 | 2507-9717 | 4263-48790 | 0 | 0 | 0 |
| RingAppend | 1024 | 64 | 1 | nats-js-r3 | 3-7 | 200-456 | 143995-339505 | 162934-570938 | 0 | 0 | 0 |
| RingAppend | 1024 | 64 | 16 | rvisor | 928-1799 | 59400-115150 | 7411-11476 | 19308-21332 | 224 | 21 | 0 |
| RingAppend | 1024 | 64 | 16 | nats-js-r3 | 5-8 | 316-496 | 2039001-3214799 | 2590708-3711519 | 0 | 0 | 0 |
| DictGet | 64 | 1 | 1 | rvisor | 2448-3039 | 2448-3039 | 368-397 | 489-724 | 0 | 0 | 0 |
| DictGet | 64 | 1 | 1 | nats-js-r3 | - | - | - | - | - | - | - |
| DictGet | 64 | 1 | 16 | rvisor | 26852-28855 | 26852-28855 | 550-567 | 658-2128 | 0 | 0 | 0 |
| DictGet | 64 | 1 | 16 | nats-js-r3 | - | - | - | - | - | - | - |
| DictGetStale | 64 | 1 | 1 | rvisor | 11212-42866 | 11212-42866 | 20-86 | 109-142 | 0 | 0 | 0 |
| DictGetStale | 64 | 1 | 1 | nats-js-r3 | 4461-5290 | 4461-5290 | 151-217 | 341-787 | 0 | 0 | 0 |
| DictGetStale | 64 | 1 | 16 | rvisor | 161841-399553 | 161841-399553 | 19-112 | 148-180 | 0 | 0 | 0 |
| DictGetStale | 64 | 1 | 16 | nats-js-r3 | 17062-19547 | 17062-19547 | 742-818 | 2193-4257 | 0 | 0 | 0 |
- CounterAdd on NATS: NATS 2.10 has no atomic add: a KV counter is a read plus a revision-checked write, retried under contention (stream counters arrived in 2.12).
- DictGet on NATS: NATS has no linearizable read: MSG.GET is answered by the stream leader from its own store without a quorum round, so it is measured as DictGetStale.

| failover trial | killed | new leader | failover ms | acked writes | unknown | losses | duplicates |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 1 | 2 | 173.98 | 854 | 4 | 0 | 0 |
| 2 | 1 | 3 | 155.48 | 940 | 4 | 0 | 0 |
| 3 | 2 | 1 | 243.22 | 1266 | 4 | 0 | 0 |

### Observed, not settled

- **Durable writes at 16 clients:** rvisor is ahead of NATS by more than the spread in every `RingAppend` cell. Unbatched 64 B: 2534-4189 vs 237-532 msgs/s. Unbatched 1 KiB: 3211-3941 vs 412-498. Batched 64 B: 136871-254259 vs 396-586. At 1 client, unbatched, the spreads overlap (64 B 385-474 vs 343-494, 1 KiB 468-557 vs 317-476).
- **NATS does not group-commit here.** Its msgs/s stays near 200-590 whether 1 or 1024 publishes are in flight, and at 1 client a batch of 64 x 64 B takes p50 125-126 ms against 1.9-2.3 ms for one publish, about 64 times as long. That fits one fsync per message under `sync_interval: always` on this VHDX. It was not profiled, and real NVMe may move it. NATS without `sync_interval: always` (its default flushes every 2 minutes) is not durable per ack, so it is not measured.
- **Reads:** leader-local reads beat NATS `MSG.GET` outside the spread at both client counts (1 client 11212-42866 vs 4461-5290 ops/s, 16 clients 161841-399553 vs 17062-19547). The linearizable `DictGet` (26852-28855 ops/s at 16 clients) is also above NATS's leader read, but they promise different things.
- **Step-downs:** two cells changed leader mid-run, trial 2 `CounterAdd` at 16 clients (458 redirects, 27 unknown, 1587 ops/s against 3004-3010 in the other trials) and trial 1 `RingAppend` 1 KiB x 64 at 16 clients (224 redirects, 21 unknown). These are the `fdatasync`-stall step-downs of issue 301. No NATS cell reported an error.
- **Failover:** 155-243 ms to the next acknowledged write, no acknowledged write lost and none applied twice in 3 trials. Each trial left exactly 4 outcomes unknown, one in flight per writer at the kill.
- **Spread:** wide wherever the shared host interfered (`DictGetStale` at 1 client 11212-42866, `RingAppend` 1 KiB x 64 at 1 client 5093-25609 msgs/s). Gaps smaller than that are not results.

### Raw output (`5ca00c1`)

```text
=== rvisor-infra-data Raft vs NATS JetStream R3, 3 nodes ===
trials=3 warmup_ms=200 run_ms=2000 durability=fdatasync nats-server=v2.10.7 nats_sync_interval=always
[node=1] RTT pings=1000 p50_us=98.6 p99_us=194.6 max_us=236.4
[node=2] RTT pings=1000 p50_us=95.5 p99_us=190.7 max_us=268.4
[node=3] RTT pings=1000 p50_us=97.9 p99_us=195.7 max_us=238.4
trial=1 system=rvisor op=CounterAdd size=8 batch=1 clients=1 calls/s=354 msgs/s=354 p50_us=2495 p99_us=7731 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=CounterAdd size=8 batch=1 clients=16 calls/s=3004 msgs/s=3004 p50_us=4896 p99_us=12846 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=RingAppend size=64 batch=1 clients=1 calls/s=474 msgs/s=474 p50_us=1963 p99_us=4320 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 calls/s=366 msgs/s=366 p50_us=2305 p99_us=8639 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=RingAppend size=64 batch=1 clients=16 calls/s=2534 msgs/s=2534 p50_us=5188 p99_us=17732 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 calls/s=448 msgs/s=448 p50_us=33627 p99_us=92807 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=RingAppend size=64 batch=64 clients=1 calls/s=417 msgs/s=26708 p50_us=2005 p99_us=6318 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 calls/s=8 msgs/s=490 p50_us=125323 p99_us=253112 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=RingAppend size=64 batch=64 clients=16 calls/s=2471 msgs/s=158132 p50_us=4440 p99_us=14835 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 calls/s=6 msgs/s=412 p50_us=2630986 p99_us=3140850 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=RingAppend size=1024 batch=1 clients=1 calls/s=486 msgs/s=486 p50_us=1951 p99_us=4473 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 calls/s=453 msgs/s=453 p50_us=1966 p99_us=8083 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=RingAppend size=1024 batch=1 clients=16 calls/s=3481 msgs/s=3481 p50_us=4277 p99_us=8422 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 calls/s=412 msgs/s=412 p50_us=35731 p99_us=85068 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=RingAppend size=1024 batch=64 clients=1 calls/s=231 msgs/s=14775 p50_us=3250 p99_us=7653 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 calls/s=4 msgs/s=227 p50_us=299441 p99_us=570938 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=RingAppend size=1024 batch=64 clients=16 calls/s=928 msgs/s=59400 p50_us=11476 p99_us=19673 redirects=224 unknown=21 errors=0
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 calls/s=8 msgs/s=496 p50_us=2179014 p99_us=2590708 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=DictGet size=64 batch=1 clients=1 calls/s=2448 msgs/s=2448 p50_us=397 p99_us=517 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=DictGet size=64 batch=1 clients=16 calls/s=27902 msgs/s=27902 p50_us=567 p99_us=688 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=DictGetStale size=64 batch=1 clients=1 calls/s=11212 msgs/s=11212 p50_us=86 p99_us=140 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 calls/s=4461 msgs/s=4461 p50_us=217 p99_us=343 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=DictGetStale size=64 batch=1 clients=16 calls/s=226389 msgs/s=226389 p50_us=58 p99_us=175 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 calls/s=17301 msgs/s=17301 p50_us=771 p99_us=4257 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=CounterAdd size=8 batch=1 clients=1 calls/s=469 msgs/s=469 p50_us=2011 p99_us=4951 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=CounterAdd size=8 batch=1 clients=16 calls/s=1587 msgs/s=1587 p50_us=4353 p99_us=18738 redirects=458 unknown=27 errors=0
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 calls/s=343 msgs/s=343 p50_us=2317 p99_us=8774 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=RingAppend size=64 batch=1 clients=1 calls/s=385 msgs/s=385 p50_us=2069 p99_us=8417 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 calls/s=237 msgs/s=237 p50_us=66199 p99_us=130291 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=RingAppend size=64 batch=1 clients=16 calls/s=3130 msgs/s=3130 p50_us=4608 p99_us=11847 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 calls/s=7 msgs/s=462 p50_us=125894 p99_us=337050 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=RingAppend size=64 batch=64 clients=1 calls/s=417 msgs/s=26679 p50_us=2071 p99_us=6471 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 calls/s=6 msgs/s=396 p50_us=2665453 p99_us=3001782 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=RingAppend size=64 batch=64 clients=16 calls/s=2139 msgs/s=136871 p50_us=6070 p99_us=20723 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 calls/s=317 msgs/s=317 p50_us=2480 p99_us=11033 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=RingAppend size=1024 batch=1 clients=1 calls/s=468 msgs/s=468 p50_us=1787 p99_us=7144 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 calls/s=486 msgs/s=486 p50_us=30730 p99_us=101964 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=RingAppend size=1024 batch=1 clients=16 calls/s=3211 msgs/s=3211 p50_us=4212 p99_us=12536 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 calls/s=3 msgs/s=200 p50_us=339505 p99_us=456340 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=RingAppend size=1024 batch=64 clients=1 calls/s=80 msgs/s=5093 p50_us=9717 p99_us=48790 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 calls/s=7 msgs/s=474 p50_us=2039001 p99_us=3152807 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=RingAppend size=1024 batch=64 clients=16 calls/s=1799 msgs/s=115150 p50_us=7411 p99_us=19308 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=DictGet size=64 batch=1 clients=1 calls/s=3039 msgs/s=3039 p50_us=368 p99_us=724 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=DictGet size=64 batch=1 clients=16 calls/s=26852 msgs/s=26852 p50_us=562 p99_us=2128 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 calls/s=5290 msgs/s=5290 p50_us=151 p99_us=787 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=DictGetStale size=64 batch=1 clients=1 calls/s=42866 msgs/s=42866 p50_us=20 p99_us=109 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 calls/s=19547 msgs/s=19547 p50_us=742 p99_us=2193 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=DictGetStale size=64 batch=1 clients=16 calls/s=161841 msgs/s=161841 p50_us=112 p99_us=180 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=CounterAdd size=8 batch=1 clients=1 calls/s=497 msgs/s=497 p50_us=1892 p99_us=4600 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=CounterAdd size=8 batch=1 clients=16 calls/s=3010 msgs/s=3010 p50_us=4767 p99_us=13219 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=RingAppend size=64 batch=1 clients=1 calls/s=424 msgs/s=424 p50_us=2087 p99_us=8027 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 calls/s=494 msgs/s=494 p50_us=1866 p99_us=6080 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=RingAppend size=64 batch=1 clients=16 calls/s=4189 msgs/s=4189 p50_us=3764 p99_us=4532 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 calls/s=532 msgs/s=532 p50_us=28568 p99_us=49965 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=RingAppend size=64 batch=64 clients=1 calls/s=524 msgs/s=33523 p50_us=1793 p99_us=2902 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 calls/s=8 msgs/s=543 p50_us=125507 p99_us=137708 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=RingAppend size=64 batch=64 clients=16 calls/s=3973 msgs/s=254259 p50_us=3957 p99_us=5450 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 calls/s=9 msgs/s=586 p50_us=1762386 p99_us=1869013 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=RingAppend size=1024 batch=1 clients=1 calls/s=557 msgs/s=557 p50_us=1768 p99_us=2222 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 calls/s=476 msgs/s=476 p50_us=2030 p99_us=3552 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=RingAppend size=1024 batch=1 clients=16 calls/s=3941 msgs/s=3941 p50_us=3989 p99_us=5807 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 calls/s=498 msgs/s=498 p50_us=30358 p99_us=78935 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=RingAppend size=1024 batch=64 clients=1 calls/s=400 msgs/s=25609 p50_us=2507 p99_us=4263 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 calls/s=7 msgs/s=456 p50_us=143995 p99_us=162934 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=RingAppend size=1024 batch=64 clients=16 calls/s=1666 msgs/s=106612 p50_us=8663 p99_us=21332 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 calls/s=5 msgs/s=316 p50_us=3214799 p99_us=3711519 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=DictGet size=64 batch=1 clients=1 calls/s=2621 msgs/s=2621 p50_us=372 p99_us=489 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=DictGet size=64 batch=1 clients=16 calls/s=28855 msgs/s=28855 p50_us=550 p99_us=658 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=DictGetStale size=64 batch=1 clients=1 calls/s=12199 msgs/s=12199 p50_us=77 p99_us=142 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 calls/s=4478 msgs/s=4478 p50_us=216 p99_us=341 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=DictGetStale size=64 batch=1 clients=16 calls/s=399553 msgs/s=399553 p50_us=19 p99_us=148 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 calls/s=17062 msgs/s=17062 p50_us=818 p99_us=2969 redirects=0 unknown=0 errors=0
[trial=1] FAILOVER writers=4 killed=1 new_leader=2 failover_ms=173.98 max_ack_gap_ms=175.33 acked=854 unknown=4 redirects=32 errors=0 counter=427 ring_items=429 losses=0 duplicates=0
[trial=2] FAILOVER writers=4 killed=1 new_leader=3 failover_ms=155.48 max_ack_gap_ms=154.32 acked=940 unknown=4 redirects=32 errors=0 counter=471 ring_items=471 losses=0 duplicates=0
[trial=3] FAILOVER writers=4 killed=2 new_leader=1 failover_ms=243.22 max_ack_gap_ms=236.00 acked=1266 unknown=4 redirects=44 errors=0 counter=634 ring_items=634 losses=0 duplicates=0
```

## Raw Output

```text
=== RUN 1 ===
=== rvisor-infra-data TCP loopback microbenchmarks ===
Ring append (durable=false, 64B, batch=1024, pipe=8):   17280571 msgs/s (1054.7 MiB/s) in 0.038s
Ring fetch  (durable=false, 64B):   11584070 msgs/s (2097152 msgs in 0.181s)
Ring append (durable=false, 1024B, batch=256, pipe=8):    1588822 msgs/s (1551.6 MiB/s) in 0.103s
Ring fetch  (durable=false, 1024B):    1442715 msgs/s (2097152 msgs in 1.454s)
Queue put+get single-reader (64B, batch=256):    1382388 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     878743 msgs/s (single-reader speedup: 1.57x)
Dict put (durable=false, 64B, batch=64):     642352 keys/s
Dict get (durable=false, 64B, batch=64):     742340 keys/s
Dict put (durable=true fdatasync, 64B, batch=64):      22567 keys/s
Counter add (durable=false, unary RTT):      13550 ops/s
Counter add (durable=true fdatasync, unary RTT):        699 ops/s
Lock acq+rel (InMemory log):       6561 cycles/s
Lock acq+rel (WAL fdatasync):        360 cycles/s
Future create+resolve+await (InMemory log):       4210 ops/s
Future create+resolve+await (WAL fdatasync):        356 ops/s
Counter add (durable=true fdatasync, 16-thread group-commit):       6583 ops/s (9.42x over 1-thread)
=== RUN 2 ===
=== rvisor-infra-data TCP loopback microbenchmarks ===
Ring append (durable=false, 64B, batch=1024, pipe=8):   17072725 msgs/s (1042.0 MiB/s) in 0.038s
Ring fetch  (durable=false, 64B):   13351314 msgs/s (2097152 msgs in 0.157s)
Ring append (durable=false, 1024B, batch=256, pipe=8):    1742817 msgs/s (1702.0 MiB/s) in 0.094s
Ring fetch  (durable=false, 1024B):    1660511 msgs/s (2097152 msgs in 1.263s)
Queue put+get single-reader (64B, batch=256):    1440868 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     918756 msgs/s (single-reader speedup: 1.57x)
Dict put (durable=false, 64B, batch=64):     728920 keys/s
Dict get (durable=false, 64B, batch=64):     796677 keys/s
Dict put (durable=true fdatasync, 64B, batch=64):      52965 keys/s
Counter add (durable=false, unary RTT):      13653 ops/s
Counter add (durable=true fdatasync, unary RTT):        891 ops/s
Lock acq+rel (InMemory log):       6746 cycles/s
Lock acq+rel (WAL fdatasync):        455 cycles/s
Future create+resolve+await (InMemory log):       4180 ops/s
Future create+resolve+await (WAL fdatasync):        451 ops/s
Counter add (durable=true fdatasync, 16-thread group-commit):       6308 ops/s (7.08x over 1-thread)
=== RUN 3 ===
=== rvisor-infra-data TCP loopback microbenchmarks ===
Ring append (durable=false, 64B, batch=1024, pipe=8):   18230646 msgs/s (1112.7 MiB/s) in 0.036s
Ring fetch  (durable=false, 64B):   13466804 msgs/s (2097152 msgs in 0.156s)
Ring append (durable=false, 1024B, batch=256, pipe=8):    1681152 msgs/s (1641.8 MiB/s) in 0.097s
Ring fetch  (durable=false, 1024B):    1646348 msgs/s (2097152 msgs in 1.274s)
Queue put+get single-reader (64B, batch=256):    1455145 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     953890 msgs/s (single-reader speedup: 1.53x)
Dict put (durable=false, 64B, batch=64):     750653 keys/s
Dict get (durable=false, 64B, batch=64):     789095 keys/s
Dict put (durable=true fdatasync, 64B, batch=64):      48484 keys/s
Counter add (durable=false, unary RTT):      13802 ops/s
Counter add (durable=true fdatasync, unary RTT):        770 ops/s
Lock acq+rel (InMemory log):       6656 cycles/s
Lock acq+rel (WAL fdatasync):        454 cycles/s
Future create+resolve+await (InMemory log):       4171 ops/s
Future create+resolve+await (WAL fdatasync):        443 ops/s
Counter add (durable=true fdatasync, 16-thread group-commit):       5237 ops/s (6.80x over 1-thread)
```
