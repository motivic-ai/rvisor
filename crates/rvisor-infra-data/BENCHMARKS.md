# `rvisor-infra-data` Benchmarks

> **Benchmark commands changed in #1836 (#1451).** Records made before it keep the exact
> `cargo test --release ... -- --ignored` commands they were run with. Every benchmark in this crate
> is now a `[[bench]]` (`harness = false`) target under `benches/`, invoked with
> `cargo bench -p rvisor-infra-data --bench <target> [-- <case>]` (omitting `<case>` runs the cases
> that need nothing outside the local machine and fit its soft file descriptor limit, and prints
> `SKIP <case>: <reason>` for the others; a case named explicitly always runs).
>
> `cargo bench` builds with the `bench` profile. Neither the workspace root `Cargo.toml` nor
> `.cargo/config.toml` overrides `[profile.release]` or `[profile.bench]`, so both use Cargo's
> built-in defaults (`opt-level = 3`, `debug = false`, `debug-assertions = false`,
> `overflow-checks = false`, `lto = false`, `codegen-units = 16`, `panic = "unwind"`). The only
> build difference is that `cargo bench` compiles `[[bench]]` targets without `#[cfg(test)]` and
> runs the binary directly (`harness = false`) instead of through `libtest`.
>
> | Old command (before #1836) | New command |
> |---|---|
> | `cargo test --release -p rvisor-infra-data --test bench [case] -- --ignored --nocapture --test-threads=1` | `cargo bench -p rvisor-infra-data --bench loopback [-- <case>]` (`bench_tcp_loopback_scoreboard`, `bench_queue_max_wait`) |
> | `cargo test --release -p rvisor-infra-data --test comparator_bench [case] -- --ignored --nocapture --test-threads=1` | `cargo bench -p rvisor-infra-data --bench comparator [-- <case>]` (`bench_1_dict_vs_valkey`, `bench_2_counter_vs_valkey`, `bench_3_lock_vs_valkey`, `bench_4_ring_and_queue_vs_nats`, `bench_5_durable_writes`, `bench_5_commit_counters`) |
> | `cargo test --release -p rvisor-infra-data --test mtls_bench [case] -- --ignored --nocapture --test-threads=1` | `cargo bench -p rvisor-infra-data --bench mtls [-- <case>]` (`mtls_vs_plaintext_workloads`, `mtls_vs_plaintext_connection_scaling`) |
> | `cargo test --release -p rvisor-infra-data --test multiraft_bench [case] -- --ignored --nocapture --test-threads=1` | `cargo bench -p rvisor-infra-data --bench multiraft [-- bench_multiraft_1_vs_16_shards_durable]` |
> | `cargo test --release -p rvisor-infra-data --test raft_rss_bench -- --ignored --nocapture --test-threads=1` | `cargo bench -p rvisor-infra-data --bench raft_rss [-- bench_3node_raft_ring_append_rss_and_compaction]` |
> | `cargo test --release -p rvisor-infra-data --test replication_bench [case] -- --ignored --nocapture --test-threads=1` | `cargo bench -p rvisor-infra-data --bench replication [-- <case>]` (`bench_3node_raft`, `bench_3node_raft_leader_reads_lease_vs_read_index`) |
> | `cargo test --release -p rvisor-infra-data --test rvrp_bench [case] -- --ignored --nocapture --test-threads=1` | `cargo bench -p rvisor-infra-data --bench rvrp --features bench [-- <case>]` (`rvdt_vs_rvrp_same_run`, `rvdt_vs_rvrp_fanout_scaling`, `rvdt_vs_rvrp_longpoll_stages`) |
> | `cargo test --release -p rvisor-infra-data --test multihost -- --ignored --exact --nocapture <role>` | `cargo bench -p rvisor-infra-data --bench multihost -- <role>` (`multihost_local`, `multihost_node`, `multihost_driver`) |
> | `cargo test --release -p rvisor-infra-data --test raft_peer_mtls bench_raft_3node_plaintext_vs_full_mtls -- --ignored --nocapture --test-threads=1` | `cargo bench -p rvisor-infra-data --bench raft_peer_mtls [-- bench_raft_3node_plaintext_vs_full_mtls]` |
> | `cargo test --release -p rvisor-infra-data --test shutdown bench_leader_sigterm_vs_sigkill_gap -- --ignored --nocapture --test-threads=1` | `cargo bench -p rvisor-infra-data --bench shutdown [-- bench_leader_sigterm_vs_sigkill_gap]` |

> **Raw stdout logs trimmed in #2910.** Every benchmark section below preserves its exact command, commit SHA, toolchain/profile, machine hardware, settled summary tables, headline numbers, and engineering decision; bulky per-trial raw stdout dumps were removed to keep this file readable (full verbatim logs remain in git history).

## `RVDT` v1 server vs `RVRP` v2 (`rvisor_rpc::RvrpServer`) — roadmap decision 4

**Decision: stay on `RVDT` v1.** `RvrpServer` with the PR #231 hooks was not shown level with the
current server on any row of this bench: long-poll wakeups lose in all 12 same-trial pairs, and three
more rows lose in 11 of 12 by small margins. The gate for moving is "level on every row" of this
command. The `RVRP` handler (`src/rpc.rs`, `DataRpcServer`) stays in the crate, tested by
`tests/rvrp.rs`, so it can be re-measured; issue #321 asks `rvisor-rpc` for the hook that removes the
parked-path hops.

- **Command:**
  ```sh
  cargo test --release -p rvisor-infra-data --test rvrp_bench -- --ignored --nocapture --test-threads=1
  ```
  (`RVRP_BENCH_TRIALS=<n>` and `RVRP_BENCH_CASE=<substring>` narrow a run. Builds after `2a70125` print
  their commit; the two logs below predate that.)
- **Commit:** `794bc906d1e0814937b86afd2416412acb38d48f` (branch `data-rvrp`: PR #248 at `fbdce1a` merged with PR #231 at `b42017a`). The logs do not record it. How I know: `794bc90` was committed at 12:19:17 and the bench was built in the same command. Both runs then printed `Finished ... in 0.03s` with no `Compiling` line, so cargo found the sources unchanged. They ended at 12:20:31 and 12:21:33, and the next commit, which carried the next source change, is 12:24:34.
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0`, `--release` test profile.
- **Machine:** x86-64 AMD Ryzen 9 9950X3D 16C/32T, 78 GiB RAM, Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`. `fdatasync` goes to the WSL2 VHDX, not real NVMe. Shared host: other agents were building and benchmarking; 1-minute load average 15–25 at the start and end of the recorded runs (32 logical CPUs).
- **What runs:** both servers in-process over identical fresh `DataService`s (in-memory, or `LocalWalDataLog` `WalFdatasyncGroupCommit` for the durable cases) on `127.0.0.1:0`. Both clients have the same shape (blocking socket, `BufWriter` pipelining, one reused receive buffer), so the difference is server runtime + framing. Each trial runs every variant back to back and rotates their order; 6 trials per run, two runs back to back.
  - `RVDT`: the current `DataServer` (thread per connection, complete-frame-gated pipelined flush, in-connection durable bursts).
  - `RVRP`: `RvrpServer` + `DataRpcHandler`. Hot calls run inline in `handle_unary_async`. Calls that may block (durable, long-poll, lock, future, catalog) are parked and run in order on one worker thread per connection, which coalesces consecutive durable writes into one group-commit wait (`dispatch_durable_burst`) and finishes the responders.
  - `RVRP-inline` (durable cases only): same, but burst-eligible durable writes run inline on the event loop, blocking it for their own group-commit wait (no parking, no hop, no burst).

### Summary (run A = first log, run B = second; ratio = variant / `RVDT` within the same trial, median = mean of the middle two of 6)

| Workload | `RVDT` rate, both runs | `RVRP` / `RVDT`, run A | `RVRP` / `RVDT`, run B | `RVRP` below `RVDT` | Reading |
|---|---:|---|---|---:|---|
| `DictGet` 64 B, 16c, B=64, mem (keys/s) | 8.46–23.05 M | 0.52–1.29 (med 0.91) | 0.78–1.83 (med 0.93) | 9/12 | spread far wider than the gap: undecided |
| `DictGet` 64 B, 1c, P=1, mem (ops/s) | 10,960–40,881 | 0.91–0.97 (med 0.92) | 0.87–1.05 (med 0.96) | 11/12 | probable small loss (lost all 6 of run A) |
| `RingAppend` 64 B, 1c, B=1024, pipe=8, mem (msgs/s) | 14.94–19.73 M | 0.88–1.00 (med 0.94) | 0.90–1.01 (med 0.99) | 11/12 | probable small loss (never ahead in run A) |
| `CounterAdd` 16c, P=16, WAL `fdatasync` (ops/s) | 77,698–143,090 | 0.77–1.30 (med 0.83) | 0.53–0.91 (med 0.85) | 11/12 | not shown level: 0.53–1.30 against a gap of about 0.15 |
| `CounterAdd` 16c, P=1, WAL `fdatasync` (ops/s) | 3,046–8,862 | 0.83–0.99 (med 0.89) | 0.60–1.22 (med 1.04) | 9/12 | undecided |
| `RingFetch` long-poll wake, 1c (wakes/s) | 5,033–7,555 | 0.84–0.96 (med 0.86) | 0.71–0.93 (med 0.84) | **12/12** | **loss** |
| `CounterAdd` 16c, P=16, `RVRP-inline` | | 0.04–0.08 (med 0.07) | 0.05–0.09 (med 0.06) | 12/12 | no burst without parking |
| `CounterAdd` 16c, P=1, `RVRP-inline` | | 0.73–1.02 (med 0.93) | 1.00–1.56 (med 1.09) | 6/12 | undecided |

The printed `median` in the raw output below is the upper middle value (`ratios[len / 2]`), a bug fixed after these runs. The medians in this table are recomputed from the per-trial rates in the raw output.

Reading it:

- **Long-poll wake is the solid loss:** `RVRP` is behind in all 12 trials, p50 wake latency 157.9–200.6 µs vs `RVDT` 80.5–181.6 µs. The waiting worker thread finishes the parked responder, which wakes the event loop to write the reply. That is one cross-thread hop the `RVDT` connection thread, which writes its own reply, does not pay.
- **`CounterAdd` P=16 durable is not shown level.** `RVRP` is behind in 11 of 12 trials, medians 0.83 / 0.85, but the per-trial ratios span 0.53–1.30, so the size of the gap is not settled. The likely cost is the parked path's two hops per wave (event loop → worker, worker → event loop).
- **Parking cannot be skipped with today's hooks.** `RVRP-inline` loses the burst and falls to 0.04–0.09× at P=16. A burst needs the whole read chunk before committing, and `rvisor-rpc` runs `flush_durable_batch` only when a durable call in the chunk returned `Ready`. Issue #321 asks for that hook to run for parked durable calls too.
- **Not explained:** one earlier run (commit `c6931dc`, before the harness was made panic-safe) hung in `CounterAdd` P=16 on the `RVRP` side: all 16 client threads had exited and the harness waited on its barrier, so some client failed but its message was lost. A later 42-trial soak of that case and the 12 trials here did not reproduce it; the soak output was not kept. Treat it as open.
- **Not verified here:** bare-metal NVMe `fdatasync`, an idle host, arm64, TLS, Unix sockets (TCP loopback only), more than 16 connections.

> *Raw output, run A (`794bc90`, first): trimmed in #2910 (106 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw output, run B (`794bc90`, back to back): trimmed in #2910 (106 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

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

> *Raw output, run used above (`7aab07c`): trimmed in #2910 (24 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw output, incomplete second run (`7aab07c`, hung in trial 2): trimmed in #2910 (15 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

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

> *(Raw output block trimmed in #2910 — 24 lines omitted; settled summary/headline numbers are preserved in this section and full raw logs remain in git history.)*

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

> *(Raw output block trimmed in #2910 — 30 lines omitted; settled summary/headline numbers are preserved in this section and full raw logs remain in git history.)*

## Multi-Host Harness: Loopback Baseline (Raft vs NATS JetStream R3)

The harness for the rented-machine run in [`MULTIHOST.md`](MULTIHOST.md), run here with all three nodes on one host over loopback. It is the WSL2 baseline for that run, not a multi-host number. It decides only that the harness runs end to end on this host with its defaults: every cell ran, no failover trial failed, and the driver and the three agents exited 0. No comparison is decided from it.

- **Commit:** `7a7b14e` (branch `data-raft-multihost`: the third review's harness changes, on a merge of `main` that includes #461). Later commits change only docs, comments, rustfmt (`32f01a9`), or merges of `main`.
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release`. `nats-server` v2.10.7 (Ubuntu package `2.10.7-1ubuntu0.3`).
- **Machine:** x86-64 AMD Ryzen 9 9950X3D (16C/32T), 78 GiB RAM, Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`. `fdatasync` lands on a WSL2 VHDX, not real NVMe. The host was shared with other agents' builds and tests: `uptime` gave a 1-minute load average of 41.40 at the start and 38.40 at the end, on 32 threads.
- **Command** (one invocation, exit 0; wall time 14 min 8 s from `time`, at the end of the raw output):
  ```sh
  timeout 2400 cargo test --release -p rvisor-infra-data --test multihost -- --ignored --exact --nocapture multihost_local
  ```
- **Settable durations, at their defaults** (none of the variables was set): `RVISOR_BENCH_RUN_MS=5000` (5 s measured per cell, after a 200 ms warm-up), `RVISOR_BENCH_TRIALS=4`, `RVISOR_BENCH_FAILOVER_TRIALS=5`. Failover writers run 1 s before the kill and 1 s after the first write that follows it.
- **What it measures:**
  - Three node agents (the test binary re-run as `multihost_node`) each start a fresh `rvisor-infra-data --node-id N --durability fdatasync` per rvisor cell, or a fresh `nats-server` per NATS cell (`sync_interval: always`, clustered, one file stream with `num_replicas: 3`), in an emptied cell directory. The two systems never run at once, and their order alternates per trial.
  - Every client owns one object (rvisor) or one subject of the one stream (NATS), so each side is a single Raft group. Every client talks to the leader, except in `DictGetReplica`, where client `t` uses member `t mod 3` and must still be on it at the end of the cell.
  - A call is one durable request: `CounterAdd 1`, a `RingAppend` of `batch` items (NATS: `batch` publishes in flight, then their acks), or a get of one 64 B value. The rvisor rings of a cell share 1 GiB of payload per member (64 MiB each at 16 clients, one item per 256 B); at NVMe rates a high-rate ring cell may evict (each evicting ring logs on stderr and adds 1 to `errors`, which does not fail a cell under the 1% error rule), whereas the NATS ring stream has no limit.
  - `DictGet` is the linearizable read (one `ReadIndex` round). `DictGetStale` sets `FLAG_STALE_OK` on the leader, against NATS `DIRECT.GET` sent through the stream leader's server. `DictGetReplica` is `FLAG_STALE_OK` on whichever member the client is on, against NATS `DIRECT.GET` with the clients spread over the three servers. NATS has `allow_direct: true`, and a `DIRECT.GET` is answered by one replica from its own store.
  - `samples` is the number of successful calls in a trial's measured window. p50 and p99 are nearest-rank over them, so below 100 samples p99 is the slowest call. `redirects` counts `NotLeader` replies. `unknown` counts timeouts and dropped connections after a request was sent; those requests may have applied and are never resent.
  - `peak RSS MiB` is the largest `VmHWM` of a server in the cell, read from `/proc` just before the agent stops it, maximum over the trials.
  - A cell or failover trial that panics, loses a server, has no successful call, or has errors in more than 1% of its calls is printed as `FAILED` and fails the run at the end; so does a node built from another commit (`RVISOR_BENCH_COMMIT`, unset here and so `unknown` on all four). None did (`failures=0`).
- **Failover** (run first):
  - 4 writers alternate a durable `CounterAdd` on one counter with a durable `RingAppend` of a unique payload on one ring. After 1 s a `ReadIndex` read confirms the leader, and that node's agent SIGKILLs its `rvisor-infra-data`.
  - `failover_ms` runs from the kill being reaped to the first acknowledgement of a write sent after it, so it includes that write's latency. `max_ack_gap_ms` is the longest stretch without any acknowledgement in the trial. A trial fails if no writer saw a redirect or an unknown outcome (`disrupted=false`), which would mean the killed node was not leading.
  - The audit reads both objects back. **The ring's per-sequence check is the authoritative loss and duplicate check.** Every acknowledged payload must sit at its acknowledged sequence number, and no payload may be stored twice or be one that was never sent. The counter check only bounds the value between `counter_acked` and `counter_acked + counter_failed`. It can hide a lost add behind an outcome-unknown add that did apply.

### Result (min-max over 4 trials)

| op | size B | batch | clients | system | trials | samples | calls/s | msgs/s | p50 us | p99 us | redirects | unknown | errors | peak RSS MiB |
|---|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| CounterAdd | 8 | 1 | 1 | rvisor | 4 | 545-1834 | 109-367 | 109-367 | 2465-8002 | 7659-35960 | 0 | 0 | 0 | 4 |
| CounterAdd | 8 | 1 | 1 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| CounterAdd | 8 | 1 | 16 | rvisor | 4 | 4952-16789 | 988-3355 | 988-3355 | 4683-15435 | 11417-42766 | 0 | 0 | 0 | 10 |
| CounterAdd | 8 | 1 | 16 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| RingAppend | 64 | 1 | 1 | rvisor | 4 | 676-1307 | 135-261 | 135-261 | 2553-7227 | 11419-37456 | 129 | 1 | 0 | 5 |
| RingAppend | 64 | 1 | 1 | nats-js-r3 | 4 | 521-1510 | 104-302 | 104-302 | 2373-5959 | 8300-99734 | 0 | 0 | 0 | 20 |
| RingAppend | 64 | 1 | 16 | rvisor | 4 | 6461-16691 | 1289-3337 | 1289-3337 | 4520-11442 | 9789-35741 | 0 | 0 | 0 | 16 |
| RingAppend | 64 | 1 | 16 | nats-js-r3 | 4 | 810-1699 | 160-339 | 160-339 | 43338-98919 | 91301-212013 | 0 | 0 | 0 | 22 |
| RingAppend | 64 | 64 | 1 | rvisor | 4 | 809-1734 | 162-341 | 10351-21838 | 2482-5002 | 8407-19201 | 0 | 0 | 0 | 39 |
| RingAppend | 64 | 64 | 1 | nats-js-r3 | 4 | 11-22 | 2-4 | 141-280 | 194433-356110 | 462515-1697074 | 0 | 0 | 0 | 20 |
| RingAppend | 64 | 64 | 16 | rvisor | 4 | 4992-10804 | 997-2160 | 63833-138231 | 6229-10968 | 18321-49311 | 401 | 7 | 0 | 227 |
| RingAppend | 64 | 64 | 16 | nats-js-r3 | 4 | 16-32 | 2-5 | 129-351 | 2891184-7965280 | 3703436-9195725 | 0 | 0 | 0 | 22 |
| RingAppend | 1024 | 1 | 1 | rvisor | 4 | 733-1594 | 147-318 | 147-318 | 2351-3933 | 10218-20579 | 154 | 1 | 0 | 9 |
| RingAppend | 1024 | 1 | 1 | nats-js-r3 | 4 | 376-1841 | 73-368 | 73-368 | 2467-7777 | 5101-159885 | 0 | 0 | 0 | 20 |
| RingAppend | 1024 | 1 | 16 | rvisor | 4 | 9033-11557 | 1806-2307 | 1806-2307 | 5670-6868 | 14925-44988 | 0 | 0 | 0 | 47 |
| RingAppend | 1024 | 1 | 16 | nats-js-r3 | 4 | 650-1394 | 128-278 | 128-278 | 51877-118463 | 143836-401075 | 0 | 0 | 0 | 22 |
| RingAppend | 1024 | 64 | 1 | rvisor | 4 | 507-1073 | 101-215 | 6483-13733 | 3971-8091 | 12052-49088 | 0 | 0 | 0 | 226 |
| RingAppend | 1024 | 64 | 1 | nats-js-r3 | 4 | 4-27 | 1-5 | 46-342 | 162899-743422 | 435057-3232339 | 0 | 0 | 0 | 22 |
| RingAppend | 1024 | 64 | 16 | rvisor | 4 | 2910-5146 | 553-1028 | 35378-65789 | 8082-23806 | 69955-150570 | 5211 | 38 | 0 | 1112 |
| RingAppend | 1024 | 64 | 16 | nats-js-r3 | 4 | 16-32 | 2-6 | 133-359 | 2857009-7868010 | 3267462-9839222 | 0 | 0 | 0 | 31 |
| DictGet | 64 | 1 | 1 | rvisor | 4 | 10984-13600 | 2197-2720 | 2197-2720 | 312-480 | 644-1130 | 0 | 0 | 0 | 4 |
| DictGet | 64 | 1 | 1 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| DictGet | 64 | 1 | 16 | rvisor | 4 | 118706-126711 | 23738-25342 | 23738-25342 | 567-641 | 980-3236 | 0 | 0 | 0 | 9 |
| DictGet | 64 | 1 | 16 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| DictGetStale | 64 | 1 | 1 | rvisor | 4 | 117881-159991 | 23576-31998 | 23576-31998 | 20-23 | 142-170 | 0 | 0 | 0 | 4 |
| DictGetStale | 64 | 1 | 1 | nats-js-r3 | 4 | 25814-44658 | 5163-8928 | 5163-8928 | 65-169 | 517-617 | 0 | 0 | 0 | 21 |
| DictGetStale | 64 | 1 | 16 | rvisor | 4 | 1036609-2234798 | 207227-446955 | 207227-446955 | 21-25 | 138-888 | 0 | 0 | 0 | 8 |
| DictGetStale | 64 | 1 | 16 | nats-js-r3 | 4 | 74211-125037 | 14836-25004 | 14836-25004 | 416-500 | 2361-9348 | 0 | 0 | 0 | 24 |
| DictGetReplica | 64 | 1 | 1 | rvisor | 4 | 16225-159215 | 3245-31843 | 3245-31843 | 21-328 | 140-511 | 0 | 0 | 0 | 4 |
| DictGetReplica | 64 | 1 | 1 | nats-js-r3 | 4 | 13232-23533 | 2646-4707 | 2646-4707 | 141-412 | 584-1019 | 0 | 0 | 0 | 21 |
| DictGetReplica | 64 | 1 | 16 | rvisor | 4 | 355089-1126499 | 71012-225296 | 71012-225296 | 21-56 | 804-3631 | 0 | 0 | 0 | 5 |
| DictGetReplica | 64 | 1 | 16 | nats-js-r3 | 4 | 48413-179099 | 9680-35818 | 9680-35818 | 402-675 | 1478-12396 | 0 | 0 | 0 | 22 |
- CounterAdd on NATS: no NATS atomic add is driven: on 2.10 a KV counter is a read plus a revision-checked write, retried under contention (stream counters arrived in 2.12 and are not driven here).
- DictGet on NATS: NATS has no linearizable read: DIRECT.GET is answered by one replica from its own store without a quorum round (DictGetStale asks through the stream leader's server, DictGetReplica through all three).
- Each range is min-max over a cell's trials; a trial that did not finish is not in it. p50 and p99 are nearest-rank over one trial's successful calls, so below 100 samples p99 is the largest. A trial with errors in more than 1% of its calls is in the range and also FAILED. Peak RSS is the largest server's VmHWM over the cell's trials.

| failover trial | killed | new leader | failover ms | max ack gap ms | acked writes | unknown | counter acked / failed / value | ring items | losses | duplicates |
|---:|---:|---:|---:|---:|---:|---:|---|---:|---:|---:|
| 1 | 1 | 3 | 89.34 | 2557.41 | 386 | 4 | 192 / 3 / 193 | 195 | 0 | 0 |
| 2 | 2 | 1 | 290.79 | 295.10 | 564 | 4 | 281 / 3 / 282 | 284 | 0 | 0 |
| 3 | 1 | 3 | 235.39 | 233.73 | 618 | 4 | 309 / 2 / 310 | 310 | 0 | 0 |
| 4 | 1 | 3 | 142.70 | 142.86 | 820 | 4 | 409 / 3 / 410 | 412 | 0 | 0 |
| 5 | 1 | 2 | 167.39 | 166.24 | 884 | 4 | 443 / 1 / 444 | 442 | 0 | 0 |

### Observed, not settled

- **The harness ran end to end:** 112 cells, 5 failover trials, `failures=0`, exit 0. Every failover trial killed the confirmed leader and lost or duplicated nothing; `failover_ms` 89-291. In trial 1 the longest gap between acknowledgements (2557 ms) was not the failover one: `failover_ms` was 89. That trial's line does not show where the gap fell; it was not investigated.
- **Memory:** the rvisor `RingAppend` 1 KiB x 64 cell at 16 clients peaked at 1112 MiB RSS in one server, writing 35378-65789 msgs/s; no other cell passed 227 MiB, and no NATS server passed 31 MiB. Where the memory went (rings, Raft log, buffers) was not profiled. This is what sized the 16 GiB per node in `MULTIHOST.md`.
- **Nothing is compared.** The host was shared, several rvisor write cells changed leader during the run (5211 redirects over the four trials of `RingAppend` 1 KiB x 64 at 16 clients), and spreads within one cell reach 10x (`DictGetReplica` at 1 client, rvisor: 3245-31843 calls/s).
- Earlier runs of this harness on this host (`351d545`, `8edcafa`, `5ca00c1`) are in this file's history at `05d4c73` and `b752a44`.

> *Raw output (`7a7b14e`): trimmed in #2910 (171 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## Multi-Host NVMe Run: 3-Node Raft vs NATS JetStream R3 (Issue #710)

- **Command:** `crates/rvisor-infra-data/MULTIHOST.md` harness (`multihost_node` on nodes 1–3, `multihost_driver` on machine 4, followed by `multihost_local` on node 1) in `--release` profile, driven by the orchestrator in issue #710.
- **Commit:** `b091ee226e2e4abcc4681cb9a6b03507672fca6b` (`main` at PR #367's squash merge; already includes control PR #434 and PR #613 with default 64 MiB `--raft-compact-bytes`, and predates control PR #709 Raft heartbeat retry starvation fix and PR #658 sound leader leases).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` test profile, `nats-server v2.10.7` (`sync_interval=always`).
- **Machines & Placement (AWS `us-east-1c`, single VPC private subnet):**
  - **Nodes 1–3:** 3× `i4i.large` spot (2 vCPU, 16 GiB RAM, Intel Xeon Platinum 8375C, 468 GB AWS Nitro NVMe instance store each), formatted `mkfs.ext4 -q -F -E lazy_itable_init=0,lazy_journal_init=0 /dev/nvme1n1` and mounted `ext4` with `-o noatime` at `/mnt/nvme`.
  - **Driver (machine 4):** 1× `c7i.xlarge` on-demand (4 vCPU, 8 GiB RAM, Intel Xeon Platinum 8488C, Linux `7.0.0-1018-aws`).
  - **Measured driver-to-node RTT (1,000 pings each):** node 1 `p50 241.2 us / p99 525.8 us`, node 2 `p50 686.3 us / p99 1015.4 us`, node 3 `p50 510.0 us / p99 725.8 us`.
- **What was decided & engineering findings:**
  1. **Decision 7 (Raft stays the sole regional replication path) confirmed on real disks and real NICs:** Across 4 distributed trials (5 s each, `failures=0`), 3-node `rvisor-infra-data` Raft beats 3-node NATS JetStream R3 outside the spread on every multi-client write and read row:
     - `RingAppend 64 B B=1 16c`: `15,530–18,414` vs `5,882–6,084 msgs/s` (**2.55–3.13×**; p50 `851–1,013 us` vs `2,548–2,660 us`).
     - `RingAppend 64 B B=64 16c`: `460,194–498,125` vs `6,395–6,504 msgs/s` (**70.8–77.9×**; p50 `1.34–1.37 ms` vs `157.5–160.7 ms`).
     - `RingAppend 1024 B B=1 16c`: `12,637–14,129` vs `5,236–5,390 msgs/s` (**2.34–2.70×**; p50 `976–1,163 us` vs `2,867–2,978 us`).
     - `RingAppend 1024 B B=64 16c`: `55,198–70,229` vs `5,731–5,834 msgs/s` (**9.46–12.25×**; p50 `4.25–4.82 ms` vs `175.5–179.2 ms`).
     - `DictGetStale 64 B 16c`: `48,847–69,194` vs `31,831–40,808 ops/s` (**1.20–2.17×**); `DictGetReplica 64 B 16c`: `53,147–57,871` vs `28,761–33,202 ops/s` (**1.60–2.01×**).
     - At 1 client `B=1` (`64 B` and `1024 B`), rvisor and NATS spreads overlap (`1,032–1,393` vs `943–1,289` and `1,116–1,308` vs `1,002–1,287`), because single-op latency is dominated by the inter-host RTT + NVMe sync floor. At 1 client `B=64`, rvisor leads by **7.1–10.6×** (`64 B`) and **4.0–5.0×** (`1024 B`).
  2. **Leader-kill failover (5 trials, 4 concurrent writers):** `failover_ms = 131.88–212.57 ms` (`max_ack_gap_ms = 131.94–213.20 ms`), **0 losses, 0 duplicates, 0 errors** across all 5 trials (`disrupted=true`).
  3. **Actionable Phase 2 finding (heavy-write RSS & redirects/unknown):** Commit `b091ee22` already ran with default 64 MiB `--raft-compact-bytes` (`#613`) and control `#434`, yet `RingAppend 1024 B B=64 16c` still reached **2,569 MiB peak RSS** and saw **816 redirects / 96 unknown / 218–362 ms p99** (and `RingAppend 1024 B B=64 1c` saw `15` redirects in trial 4). The 2,569 MiB RSS root cause is still unexplained (candidates: in-memory Ring retention/allocation growth or compaction lag under ~70k × 1 KiB/s sustained bursts), and the redirects/unknown predated control `#709` (Raft heartbeat retry starvation fix; hypothesis: heartbeat retry starvation or heavy-batch fsync stalls causing leadership churn, though the raw output does not log election events). Diagnosing/bounding the RSS spike and re-running `MULTIHOST.md` on `main` (which now adds `#709` and `#658` sound leader leases) are tracked in `docs/roadmap/data.md` Phase 2 (P2.6(1)).

> *Raw Output — Distributed 4-VM Driver (`issue #710`, verbatim): trimmed in #2910 (191 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw Output — Same-Host NVMe Loopback on Node 1 (`issue #710`, environment + `multihost_local` output): trimmed in #2910 (124 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## Multi-Host NVMe Run (Phase 2.6, Issue #972): 3-Node Raft vs NATS JetStream R3 + Sound Leader Leases

- **Command:** `crates/rvisor-infra-data/MULTIHOST.md` harness (`multihost_node` on nodes 1–3, `multihost_driver` on machine 4, followed by `multihost_local` on node 1), plus single-NVMe companion runs (`cargo test --release -p rvisor-infra-data --test raft_rss_bench -- --ignored --nocapture --test-threads=1` and `cargo test --release -p rvisor-infra-data --test shutdown bench_leader_sigterm_vs_sigkill_gap -- --ignored --nocapture --test-threads=1`), driven by the orchestrator in issue #972.
- **Commit:** `37be950fd55cf98810831fa7669e74081932d4ad` (`origin/main`; includes control PR `#935` chunked `InstallSnapshot`, `#918` heavy-write RSS & compaction pre-check, `#658` sound leader leases, control `#709` Raft heartbeat retry starvation fix, and `#690` graceful leadership transfer on `SIGTERM`; predates `#999` >32 MiB chunked snapshot compaction).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` test profile, `nats-server v2.10.7` (`sync_interval=always`, file streams `num_replicas=3`).
- **Machines & Placement (AWS `us-east-1c`, single VPC private subnet):**
  - **Distributed 4-VM cluster:** Nodes 1–3: 3× `i4i.large` (2 vCPU Intel Xeon Platinum 8375C @ 2.90 GHz, 16 GiB RAM, 435.9 GiB local AWS EC2 NVMe Instance Storage; nodes 1–2 Spot, node 3 On-Demand), `mkfs.ext4 -q -F -E lazy_itable_init=0,lazy_journal_init=0`, mounted `-o noatime` at `/mnt/nvme` (`RVISOR_DATA_DIR=/mnt/nvme/rvisor-bench`). Driver: 1× `c7i.xlarge` On-Demand (4 vCPU Intel Xeon Platinum 8488C, 8 GiB RAM, Linux `7.0.0-1018-aws`).
  - **Measured driver-to-node RTT (1,000 pings each):** node 1 `p50 421.7 us / p99 944.4 us`, node 2 `p50 575.4 us / p99 893.8 us`, node 3 `p50 756.5 us / p99 986.1 us`.
  - **Single-NVMe companion host (`raft_rss_bench`, `shutdown`):** 1× `i4i.xlarge` Spot (4 vCPU Intel Xeon Platinum 8375C @ 2.90 GHz, 32 GiB RAM, 872.6 GiB local AWS EC2 NVMe Instance Storage, `ext4 noatime` at `/mnt/nvme`, `TMPDIR=/mnt/nvme/tmp`, Linux `7.0.0-1018-aws`).
- **What was decided & key findings vs Issue `#710`:**
  1. **Zero redirects and zero unknown across every cell (`#709` verified on real NVMe):** Across all 4 distributed trials (`failures=0`), `redirects=0, unknown=0` on every workload. `RingAppend 1024 B B=64 16c` jumped from `55.2–70.2k msgs/s` (`p99 218–362 ms`, `816 redirects`, `96 unknown`) in `#710` to **`259,367–272,206 msgs/s`** (`p50 3.66–3.87 ms`, `p99 6.10–6.32 ms`, **`41.9–46.5×`** NATS JetStream R3's `5,855–6,194 msgs/s`, ~`43.9×` at peak). `RingAppend 64 B B=64 16c` rose from `460–498k` to **`794,674–824,126 msgs/s`** (**`120.2–131.9×`** NATS `6,250–6,609 msgs/s`).
  2. **Why `peak_rss_mib=3595` and `errors=64` (16 per trial) appeared on `RingAppend 1024 B B=64 16c`:** Commit `37be950f` predated PR `#999`'s >32 MiB chunked snapshot compaction, so `#918`'s pre-check skipped compaction once the live in-memory `Ring` exceeded `31.75 MiB` during the ~1.36 GiB 5-second burst, letting the uncompacted Raft log grow in RAM (`peak_rss_mib=3595`); `errors=16` per trial (one per client) are the harness's `a ring evicted ... items within its cell` budget-eviction notices, not Raft failures (`failures=0`). On single-NVMe `raft_rss_bench` (1 GiB ring budget, 5 s × 3 trials), `#918` held `0.0 MiB` HWM-RSS overshoot (`max_vmhwm_mib = max_vmrss_mib = 1,475.6–1,490.1 MiB`, `90.8–91.6 MiB/s`, `p99 11.42–11.60 ms`, `redirects=0`, `errors=0`).
  3. **Sound leader leases (`#658`) verified over real AWS VPC:** Linearizable `DictGet 64 B 16c` reached **`48,012–77,145 ops/s`** (`p50 198–337 us`, `p99 268–471 us`), matching leader-local `DictGetStale` (`48,347–78,068 ops/s`, `p50 198–331 us`) with zero quorum-round overhead and beating NATS `DictGetStale` (`33,644–45,138 ops/s`) by **`1.4–1.7×`** on matching leader placement (up to `2.3×` on local-AZ leader). On `multihost_local`, linearizable `DictGet 16c` reached **`106,459–107,346 ops/s`** (`p50 145–146 us`), matching `DictGetStale` (`107,335–107,734 ops/s`) vs `37.6–38.3k` under pre-lease `ReadIndex` in `#710` (**2.8×** faster).
  4. **Failover & graceful `SIGTERM` leadership transfer (`#690`):** Distributed leader-kill failover (5/5 trials) completed in **`137.88–209.86 ms`** (`max_ack_gap_ms 138.69–210.43 ms`, `losses=0`, `duplicates=0`, `errors=0`); local NVMe failover completed in **`133.66–229.09 ms`** (`max_ack_gap_ms 134.49–229.62 ms`). On single-NVMe `shutdown bench_leader_sigterm_vs_sigkill_gap` (3 trials, 4 durable writers), graceful `SIGTERM` cut the write-unavailable gap to **`16.9–27.3 ms`** (`failover_ms 18.9–29.1 ms`, **`0` unknown**) vs `SIGKILL`'s **`140.2–237.2 ms`** (`4` unknown on stopped leader).

> *Raw Output — Distributed 4-VM Driver (`issue #972`, verbatim, hostname scrubbed): trimmed in #2910 (275 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw Output — Node 1 `multihost_local` on Local NVMe (`issue #972`, verbatim, hostname scrubbed): trimmed in #2910 (144 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw Output — Single-NVMe `raft_rss_bench` & `shutdown` SIGTERM vs SIGKILL (`issue #972`, verbatim): trimmed in #2910 (46 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## Raft Leader Reads: Sound Leader Lease vs ReadIndex (decided: sound leader leases enabled by default)

- **Command:**
  ```sh
  cargo test --release -p rvisor-infra-data --test replication_bench bench_3node_raft_leader_reads_lease_vs_read_index -- --ignored --nocapture --test-threads=1
  ```
- **Commit:** `af27095ca0953e2ee220edf33f0224429bdf36f2` (branch `data-raft-lease`, stacked on control PR #434 `control-raft-followups`).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` test profile.
- **Machine:** x86-64 AMD Ryzen 9 9950X3D 16C/32T, Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`. Shared host: 1-minute load average 16.76 at start, 26.25 at end (32 logical CPUs).
- **What it measures:** 3-node `WalDurability::Fdatasync` Raft cluster over TCP loopback (`127.0.0.1:0`), 5 trials, 2 s per cell after 200 ms warmup, alternating mode order on every trial (odd trials: `ReadIndex` then `LeaderLease`; even trials: `LeaderLease` then `ReadIndex`) within the same invocation. Both modes serve linearizable reads (`FLAG_STALE_OK` unset) on 64 B `DictGet` and `CounterGet` with 1 and 16 closed-loop clients:
  - `ReadIndex`: `RaftConfig::lease_reads = false`; every linearizable read pays a `ReadIndex` quorum heartbeat round.
  - `LeaderLease`: `RaftConfig::lease_reads = true`, `lease_margin_ms = 30` (default `heartbeat_interval_ms = 30`, `election_timeout_min_ms = 120`); `RaftDataLog::linearize_barrier()` checks `ReplicatedLog::has_lease()` (lock-free atomic deadline check) and falls back to `ReadIndex` whenever the lease is inactive or expired.

| op | clients | mode | ops/s (min-max) | p50 us (min-max) | p99 us (min-max) | speedup vs ReadIndex (min-max, med) | errors |
|---|---:|---|---:|---:|---:|---:|---:|
| DictGet | 1 | ReadIndex | 2339-2509 | 336-412 | 500-2772 | 1.00x | 0 |
| DictGet | 1 | LeaderLease | 10546-17371 | 23-90 | 145-178 | 4.51x-7.33x (4.75x) | 0 |
| DictGet | 16 | ReadIndex | 25309-29481 | 537-619 | 644-2499 | 1.00x | 0 |
| DictGet | 16 | LeaderLease | 152902-691144 | 16-113 | 109-179 | 5.19x-27.30x (21.43x) | 0 |
| CounterGet | 1 | ReadIndex | 2085-2865 | 332-479 | 671-1449 | 1.00x | 0 |
| CounterGet | 1 | LeaderLease | 10587-31062 | 16-91 | 145-154 | 3.69x-13.97x (5.56x) | 0 |
| CounterGet | 16 | ReadIndex | 25971-29276 | 556-582 | 665-2220 | 1.00x | 0 |
| CounterGet | 16 | LeaderLease | 144592-721942 | 16-113 | 94-194 | 5.07x-27.80x (6.19x) | 0 |

- **Decision:** enable sound leader leases by default in `rvisor-infra-data` Raft mode (with `--no-raft-lease-reads` and `--raft-lease-margin-ms` overrides in `main.rs`, and automatic `ReadIndex` fallback in `RaftDataLog::linearize_barrier()` when `has_lease()` is false). Every row is decisively outside the spread across all 5 alternating trials with 0 errors and 0 redirects: 1-client linearizable read throughput improves by 3.69x-13.97x (p50 down from 332-479 us to 16-91 us), and 16-client throughput improves by 5.07x-27.80x (up to 691k-722k ops/s, matching leader-local `CounterGetStale` while preserving linearizability).
- **Not verified here:** bare-metal Linux (non-WSL2), idle host, arm64, or cross-host network latency (where avoiding a quorum RTT per read will widen the advantage further).

> *(Raw output block trimmed in #2910 — 40 lines omitted; settled summary/headline numbers are preserved in this section and full raw logs remain in git history.)*

> *Raw Output: trimmed in #2910 (54 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## Raft Heavy-Write RSS & `MAX_SNAPSHOT_BYTES` Compaction Pre-Check (Phase 2 P2.6 / Issue #710)

- **Command:** `cargo test --release -p rvisor-infra-data --test raft_rss_bench -- --ignored --nocapture --test-threads=1`
- **Commits:** back-to-back on the same checkout: `743af6d1` (`origin/main`, before) vs branch `data-raft-rss-compaction` (after: `estimated_snapshot_bytes()` pre-check against `MAX_SNAPSHOT_BYTES - 64 KiB`, clean 2 s / 5 s oversized backoff, adaptive compaction threshold, pre-sized single-buffer `encode_snapshot()` without `body_w`, and `StoredValue::SharedSlice` in `WAL_CMD_RING_APPEND_INLINE`).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` test profile.
- **Machine:** x86-64 AMD Ryzen 9 9950X3D (16C/32T), 78 GiB RAM, Linux `6.18.58.1-microsoft-standard-WSL2` (WSL2 VHDX disk, not bare-metal NVMe).
- **Method:** Each trial spawns 3 fresh `rvisor-infra-data --node-id {1,2,3} --durability fdatasync` child processes on ephemeral loopback ports (default `raft_compact_bytes = 64 MiB`), creates one Ring with `max_bytes = 1 GiB` and `capacity = 2_000_000`, and runs 16 client threads issuing durable `RingAppend` batches of `B=64` items x `1024 B` (`64 KiB`/batch) for 5 s after a 200 ms warm-up. At the end of each trial, `VmHWM` and `VmRSS` are read from `/proc/<pid>/status` for all 3 child processes before teardown. 3 trials per variant.

### Result (min-max across 3 trials)

| Variant | Throughput (`MiB/s`) | Throughput (`msgs/s`) | `p50` (ms) | `p99` (ms) | Redirects | Transient `VmHWM - VmRSS` overshoot (MiB) | Max `VmHWM` (MiB) |
|---|---|---|---|---|---|---|---|
| Before (`743af6d1`) | 10.4–16.1 | 10,611–16,524 | 53.5–57.9 | 194.4–1,673.9 | 0 | 0.0–159.2 (`+146.5` to `+156.2` on leader when >64 MiB written) | 187.0–433.6 |
| After (`data-raft-rss-compaction`) | 23.1–23.9 | 23,692–24,460 | 39.3–42.6 | 58.2–96.0 | 0 | **0.0** on all 9 nodes across all 3 trials | 387.0–400.7 (writing +46% more data) |

### Decision & Caveats

- **Decided (outside the spread):** Throughput rose **+48% to +122%** (`23.1–23.9` vs `10.4–16.1 MiB/s`), `p50` dropped **20–32%**, `p99` dropped **2x–17x** (`58.2–96.0 ms` vs `194.4–1,673.9 ms`), and transient `VmHWM - VmRSS` compaction overshoot dropped from **+146.5–159.2 MiB** down to **0.0 MiB** across every node and trial. Normalized per MiB of live ring data written in 5 s, peak `VmHWM` dropped from `5.05–5.39x` down to `3.35x` (on trials that crossed the 64 MiB compaction trigger).
- **Not verified here:** 4-VM AWS `c6i.large` NVMe multi-host runs (where higher NVMe throughput pushes >150–400 MiB within 5–10 s and previously triggered 816 redirects and 2,569 MiB `VmHWM` on `origin/main`). Unifying `DataService` and `DataRaftStateMachine` into a single replica was evaluated and deferred because all 20+ mutating handlers in `service.rs` hold `durable_gate` across `commit_wal_bytes()` and apply locally afterward using `SystemClock` (whereas `DataRaftStateMachine` applies deterministically inside `RaftNode::propose()` with `ManualClock::new(0)`); chunked `InstallSnapshot` for >31.75 MiB states is tracked separately in Issue #891.

### Raw Output (Before — `743af6d1`)

```text
=== 3-node Raft RingAppend 1024 B B=64 16c (1 GiB ring budget, durability=fdatasync, 5s x 3 trials) ===
trial=1 batches/s=258.2 msgs/s=16524 mib/s=16.1 p50_us=53484 p99_us=194386 redirects=0 errors=0 max_vmhwm_mib=433.6 max_vmrss_mib=277.4 nodes(hwm/rss)=[n1:341.1/181.9, n2:433.6/277.4, n3:340.0/182.2]
trial=2 batches/s=243.4 msgs/s=15577 mib/s=15.2 p50_us=54391 p99_us=230030 redirects=0 errors=0 max_vmhwm_mib=409.2 max_vmrss_mib=262.7 nodes(hwm/rss)=[n1:409.2/262.7, n2:321.0/172.0, n3:322.5/173.0]
trial=3 batches/s=165.8 msgs/s=10611 mib/s=10.4 p50_us=57915 p99_us=1673900 redirects=0 errors=0 max_vmhwm_mib=187.0 max_vmrss_mib=187.0 nodes(hwm/rss)=[n1:187.0/187.0, n2:121.6/121.6, n3:121.7/121.7]
SUMMARY: mib/s=10.4-16.1 p99_us=194386-1673900 redirects=0 errors=0 max_vmhwm_mib=187.0-433.6
```

### Raw Output (After — `data-raft-rss-compaction`)

```text
=== 3-node Raft RingAppend 1024 B B=64 16c (1 GiB ring budget, durability=fdatasync, 5s x 3 trials) ===
trial=1 batches/s=375.8 msgs/s=24051 mib/s=23.5 p50_us=42596 p99_us=58227 redirects=0 errors=0 max_vmhwm_mib=393.6 max_vmrss_mib=393.6 nodes(hwm/rss)=[n1:257.9/257.9, n2:393.6/393.6, n3:258.0/258.0]
trial=2 batches/s=370.2 msgs/s=23692 mib/s=23.1 p50_us=42031 p99_us=81422 redirects=0 errors=0 max_vmhwm_mib=387.0 max_vmrss_mib=387.0 nodes(hwm/rss)=[n1:387.0/387.0, n2:253.7/253.7, n3:253.6/253.6]
trial=3 batches/s=382.2 msgs/s=24460 mib/s=23.9 p50_us=39271 p99_us=95989 redirects=0 errors=0 max_vmhwm_mib=400.7 max_vmrss_mib=400.7 nodes(hwm/rss)=[n1:262.7/262.7, n2:262.8/262.8, n3:400.7/400.7]
SUMMARY: mib/s=23.1-23.9 p99_us=58227-95989 redirects=0 errors=0 max_vmhwm_mib=387.0-400.7
```

## Raft Leader Stop: SIGTERM vs SIGKILL (write-unavailable gap)

- **Command:** `cargo test --release -p rvisor-infra-data --test shutdown -- --ignored --nocapture --test-threads=1 bench_leader`, run three times back to back.
- **Commit:** `e514ce7` (branch `data-graceful-term`). There the Raft stop waited on a per-request count of replicated mutations. The stop order changed after review (`d0d3885`: count connections in their request loop, then the reaper), so the measurement was repeated at `3fb7e75`, and again at `61ed502` after the stop moved to per-connection dispatch flags. Both are in the subsections after the raw output below; the latest is the one that describes the code. The first two are kept for the record.
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` test profile.
- **Machine:** x86-64 AMD Ryzen 9 9950X3D (16C/32T), 78 GiB RAM, Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`. `fdatasync` lands on a WSL2 VHDX, not real NVMe. Shared host: 1-minute load average 70-108 on 32 threads during the runs.
- **Method:** every trial starts a fresh three-process cluster (`--durability fdatasync`, default election timeout 120-240 ms with PreVote) and runs four clients that alternate a durable `CounterAdd` and a one-item durable `RingAppend`, follow `NotLeader` hints, and leave a member that answers `Draining` for one second. Each trial sends one signal to the leader: SIGTERM, SIGKILL, or nothing (the control, same load for the same time). `gap_ms` is the silence, across all clients, that ends at the first write acknowledged by another member after the signal; `failover_ms` runs from the signal to that write; `max_silence_ms` is the longest silence in the trial. An unknown outcome is a write whose answer was neither an acknowledgement nor a clean refusal (`NotLeader`, `Draining`). After each trial the counter and the ring are read back: `lost` and `duplicated` were 0 in every trial. The order of the three kinds rotates from trial to trial.

### Result (min-max over 3 trials per kind, per run)

| run | leader gets | gap_ms | failover_ms | unknown outcomes on the stopped leader | unknown on other members |
|---|---|---|---|---|---|
| 1 | SIGTERM | 144.0-212.7 | 189.9-244.3 | 0 | 0 |
| 1 | SIGKILL | 195.6-860.8 | 195.2-629.8 | 4 | 0-1 |
| 1 | nothing | - | - | 0 | 0-1 |
| 2 | SIGTERM | 177.5-280.1 | 192.9-335.4 | 0 | 0-2 |
| 2 | SIGKILL | 160.3-202.9 | 159.1-195.2 | 4 | 0-2 |
| 2 | nothing | - | - | 0 | 0 |
| 3 | SIGTERM | 161.7-198.0 | 200.5-248.1 | 0 | 0 |
| 3 | SIGKILL | 154.6-202.0 | 155.0-183.7 | 4 | 0 |
| 3 | nothing | - | - | 0 | 0 |

### Decided

- SIGTERM ends every request the leader had taken with an answer: 0 unknown outcomes on the stopped leader in 9 of 9 trials, against 4 in 9 of 9 for SIGKILL (one per client, the request in flight: "server closed connection before reply").
- The gap is not shortened. The SIGTERM and SIGKILL ranges overlap in every run, so nothing is decided about which is shorter. Both are bounded below by the followers' election timeout, because `rvisor_infra_log::raft` has no leadership transfer: a stopping leader stops its node and the group waits out the timeout as it does after a crash. SIGTERM's `failover_ms` includes the drain before the Raft node stops (the leader exits 164-206 ms after the signal, most of it waiting for idle connections to go quiet; the Raft node stops before that).
- The unknown outcomes on other members (0-2 per run, in the SIGTERM, SIGKILL and control rows alike, at times up to 2.4 s before or 2 s after the signal) are `proposal outcome unknown: not leader`: a leader deposed under a slow `fdatasync` (issue 301), not the shutdown.
- The first SIGKILL trial of run 1 was the first cluster of the run and saw a 7.5 s silence with 2581 redirects; the host was loaded and that trial says nothing about either signal.

> *Raw output: trimmed in #2910 (96 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

### Re-run at `3fb7e75` (stop after every connection leaves its request loop)

- **Command, toolchain, machine, method:** as above, three runs back to back. The host was busier: 1-minute load average 125-181 on 32 threads.
- **What changed:** a Raft member now stops its node once every connection has left its request loop and the reaper has stopped. An idle connection notices the stop within its 100 ms read timeout, so the Raft stop can come up to 100 ms later than at `e514ce7`. The process still exits 164-171 ms after SIGTERM.

| run | leader gets | gap_ms | failover_ms | unknown outcomes on the stopped leader | unknown on other members |
|---|---|---|---|---|---|
| 1 | SIGTERM | 263.1-291.2 | 294.9-328.0 | 0 | 0-2 |
| 1 | SIGKILL | 171.0-299.7 | 168.9-294.2 | 4 | 0 |
| 1 | nothing | - | - | 0 | 0 |
| 2 | SIGTERM | 211.7-466.3 | 248.9-483.6 | 0 | 0-3 |
| 2 | SIGKILL | 171.5-373.5 | 171.3-367.8 | 4 | 0-2 |
| 2 | nothing | - | - | 0 | 0 |
| 3 | SIGTERM | 213.6-265.6 | 250.6-303.3 | 0 | 0 |
| 3 | SIGKILL | 179.8-419.1 | 176.3-345.0 | 4 | 0 |
| 3 | nothing | - | - | 0 | 0 |

- Unknown outcomes on the stopped leader: 0 in 9 of 9 SIGTERM trials and 4 in 9 of 9 SIGKILL trials, as at `e514ce7`.
- Gap: the SIGTERM and SIGKILL ranges overlap in every run, so again nothing is decided. In each run the lowest SIGTERM gap (212-263 ms) is above the lowest SIGKILL gap (171-180 ms). That is the direction the extra wait predicts, but the spread is wider than the difference, so it is an observation and not a measured cost.
- The unknown outcomes on other members (`proposal outcome unknown: not leader`, 0.9-1.8 s after the signal, after SIGTERM and after SIGKILL) come from the new leader being deposed under slow `fdatasync` (issue 301). This time the control trials saw none.

#### Run 1 at `3fb7e75`

> *(Raw output block trimmed in #2910 — 32 lines omitted; settled summary/headline numbers are preserved in this section and full raw logs remain in git history.)*

#### Run 2 at `3fb7e75`

> *(Raw output block trimmed in #2910 — 35 lines omitted; settled summary/headline numbers are preserved in this section and full raw logs remain in git history.)*

#### Run 3 at `3fb7e75`

> *(Raw output block trimmed in #2910 — 30 lines omitted; settled summary/headline numbers are preserved in this section and full raw logs remain in git history.)*

### Re-run at `61ed502` (stop once no connection is dispatching)

- **Command, toolchain, machine, method:** as above, three runs back to back. 1-minute load average 32-45 on 32 threads.
- **What changed since `3fb7e75`:** each connection in Raft mode raises its own flag around a dispatch, and the Raft stop waits for those flags and for the reaper. It no longer waits for idle connections. A connection blocked writing to a client that does not read no longer holds the stop either; `tests/shutdown.rs` `raft_leader_stop_is_not_held_by_a_client_that_does_not_read` covers that. The listener closes at the start of the drain. The process exits 161-171 ms after SIGTERM.

| run | leader gets | gap_ms | failover_ms | unknown outcomes on the stopped leader | unknown on other members |
|---|---|---|---|---|---|
| 1 | SIGTERM | 128.1-1482.1 | 134.6-1497.1 | 0 | 0 |
| 1 | SIGKILL | 140.8-221.2 | 140.9-220.4 | 4 | 0 |
| 1 | nothing | - | - | 0 | 0 |
| 2 | SIGTERM | 144.0-164.2 | 151.5-188.6 | 0 | 0 |
| 2 | SIGKILL | 142.8-229.8 | 142.4-228.6 | 4 | 0 |
| 2 | nothing | - | - | 0 | 0 |
| 3 | SIGTERM | 166.3-270.4 | 176.1-279.3 | 0 | 0 |
| 3 | SIGKILL | 171.5-246.8 | 171.1-245.0 | 4 | 0 |
| 3 | nothing | - | - | 0 | 0 |

- Unknown outcomes on the stopped leader: 0 in 9 of 9 SIGTERM trials and 4 in 9 of 9 SIGKILL trials, as in the two earlier measurements.
- Gap: the ranges overlap in every run, so nothing is decided. One SIGTERM trial (run 1, trial 3) took 1497 ms to fail over, with 1140 redirects. That is the sign of an election that took several rounds; the other eight SIGTERM trials took 135-279 ms. The earlier measurements had a SIGKILL trial like it (630 ms at `e514ce7`), so this one trial says nothing about the signal.
- Issue 426 (leadership transfer, accepted by control) is what would shorten the gap after SIGTERM.

#### Run 1 at `61ed502`

> *(Raw output block trimmed in #2910 — 30 lines omitted; settled summary/headline numbers are preserved in this section and full raw logs remain in git history.)*

#### Run 2 at `61ed502`

> *(Raw output block trimmed in #2910 — 30 lines omitted; settled summary/headline numbers are preserved in this section and full raw logs remain in git history.)*

#### Run 3 at `61ed502`

> *(Raw output block trimmed in #2910 — 30 lines omitted; settled summary/headline numbers are preserved in this section and full raw logs remain in git history.)*

### With Raft §3.10 planned leadership transfer on SIGTERM (`data-raft-transfer`)

- **Command:** `RVISOR_DATA_SHUTDOWN_TRIALS=5 timeout 300 cargo test --release -p rvisor-infra-data --test shutdown bench_leader_sigterm_vs_sigkill_gap -- --ignored --nocapture --test-threads=1`
- **Branch / base:** `data-raft-transfer` (on top of merge commit `2e7d7f4a` combining `data-graceful-term` PR #412 and `control-raft-transfer` PR #657), adding `RaftDataLog::transfer_leadership` and `DataServer::with_raft_shutdown` so a stopping leader transfers leadership via `TimeoutNow` before calling `raft_log.shutdown()`.
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` test profile.
- **Machine:** x86-64 AMD Ryzen 9 9950X3D (16C/32T), 78 GiB RAM, Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2` (`fdatasync` on WSL2 VHDX). 1-minute load average `5.99` on 32 threads at start of run.

#### Result (5 trials per kind, same run, min-max)

| leader gets | trials | gap_ms | failover_ms | max_silence_ms | unknown on stopped leader | unknown elsewhere | redirects |
|---|---|---|---|---|---|---|---|
| SIGTERM (with transfer) | 5 | 10.0-19.8 | 21.9-27.1 | 16.1-45.5 | 0 | 0 | 8-14 |
| SIGKILL (no transfer) | 5 | 137.0-182.4 | 135.5-182.5 | 137.0-182.4 | 4 | 0 | 96-132 |
| nothing (control) | 5 | - | - | 7.6-204.2 | 0 | 0 | 0 |

#### Decided

- Planned leadership transfer before `raft_log.shutdown()` eliminates the election-timeout floor from planned leader stops: across 5/5 trials in the same run, `SIGTERM` write-unavailable `gap_ms` is `10.0-19.8 ms` vs `137.0-182.4 ms` for `SIGKILL` (zero range overlap, ~9-14x shorter) and `failover_ms` is `21.9-27.1 ms` vs `135.5-182.5 ms` (~6-7x faster).
- Redirect churn during failover drops from `96-132` (`SIGKILL`) to `8-14` (`SIGTERM`), while preserving `0` unknown outcomes on the stopped leader (vs `4` in 5/5 trials for `SIGKILL`) and `0` lost / `0` duplicated writes across all 15 trials.

> *Raw output (`data-raft-transfer`, 5 trials): trimmed in #2910 (45 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## WAL Group Commit: Thread Committer vs Leader/Follower (tmpfs: leader/follower; WSL2 disk: nothing decided)

- **Commit:** `00f8b00`, the last commit where both committers are selectable (`RVISOR_DATA_WAL_COMMITTER=thread` picks the old dedicated committer thread; unset is leader/follower). The commit after it removed the thread committer. It stays reachable from the `data-commit-inline` branch and its pull request head. Run from a detached worktree at that commit (`git worktree add --detach <dir> 00f8b00`):
  ```sh
  for i in 1 2 3; do TMPDIR=/dev/shm timeout 900 cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1 bench_5; done
  for i in 1 2 3; do TMPDIR=/tmp timeout 900 cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1 bench_5; done
  ```
  `TMPDIR` holds every server's state directory and Valkey's AOF, so it picks the filesystem. Each trial `1 passed; 0 failed`.
- **Toolchain, profile:** `rustc 1.100.0`, release.
- **Machine:** AMD Ryzen 9 9950X3D (16 cores, 32 threads), 78 GiB, Ubuntu 24.04 on WSL2, kernel 6.18. `/dev/shm` is tmpfs; `/tmp` is ext4 on the WSL2 virtual disk. Shared host: load average 110-119 on 32 threads during the run. Valkey 7.2.14, `appendfsync=always`.
- **What it measures:** `bench_5`, every durable write row of the comparator bench, four servers in one process run: `rvisor WAL buffered` (no sync), `rvisor fsync thread`, `rvisor fsync leader`, Valkey. Both committers carry the `DictPut` change of `00f8b00`, so the columns differ only in the committer. tmpfs makes `fdatasync` nearly free, so the tmpfs rows measure the CPU and thread hand-off cost of each committer, not disk latency.

### tmpfs, 3 trials, min-max

| row | buffered /s | thread /s | leader /s | Valkey /s | thread p50 us | leader p50 us | leader/thread (same trial) | throughput; p50 |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| CounterAdd 1c P=1 | 7,168-35,189 | 9,739-27,589 | 13,314-31,224 | 14,644-29,666 | 32.5-35.2 | 23.0-23.9 | 0.87x-1.45x | overlap; p50 leader lower, disjoint |
| CounterAdd 1c P=16 | 305,273-382,899 | 242,484-359,725 | 205,453-477,826 | 136,318-263,621 | 36.3-39.1 | 26.7-27.7 | 0.85x-1.54x | overlap; p50 leader lower, disjoint |
| DictPut 1c P=1 | 24,738-35,856 | 9,209-16,878 | 26,136-39,928 | 16,777-28,320 | 34.6-36.0 | 22.2-23.4 | 1.83x-3.17x | leader ahead, disjoint; p50 leader lower, disjoint |
| DictPut 1c B=64 | 781,474-1,161,507 | 403,186-1,096,755 | 553,401-1,192,279 | 351,437-1,016,970 | 49.8-65.9 | 41.2-42.6 | 1.09x-1.82x | overlap; p50 leader lower, disjoint |
| Lock 1c | 6,204-11,708 | 1,595-9,948 | 9,744-12,172 | 2,943-6,850 | 84.1-102.2 | 64.9-69.8 | 0.98x-7.63x | overlap; p50 leader lower, disjoint |
| CounterAdd 16c P=1 | 51,228-114,201 | 22,403-31,528 | 26,982-33,189 | 20,148-23,540 | 304.4-597.4 | 216.1-289.4 | 1.02x-1.21x | overlap; p50 leader lower, disjoint |
| CounterAdd 16c P=16 | 688,697-1,009,686 | 249,022-392,831 | 253,416-490,157 | 80,000-293,299 | 346.5-532.5 | 221.9-350.5 | 1.02x-1.48x | overlap; p50 overlap |
| DictPut 16c P=1 | 32,372-83,647 | 13,547-35,830 | 24,293-38,266 | 29,415-34,212 | 261.0-643.0 | 220.8-334.5 | 1.07x-2.40x | overlap; p50 overlap |
| DictPut 16c B=64 | 1,023,082-1,130,326 | 418,809-546,174 | 645,222-706,738 | 620,334-1,115,558 | 1059.9-1207.0 | 645.5-1006.6 | 1.25x-1.69x | leader ahead, disjoint; p50 leader lower, disjoint |
| Lock 16c | 21,161-27,585 | 7,834-10,258 | 16,237-20,816 | 8,853-11,293 | 742.3-1050.3 | 439.9-559.7 | 2.03x-2.07x | leader ahead, disjoint; p50 leader lower, disjoint |

### WSL2 disk (ext4 on the virtual disk), 3 trials, min-max

| row | buffered /s | thread /s | leader /s | Valkey /s | thread p50 us | leader p50 us | leader/thread (same trial) | throughput; p50 |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| CounterAdd 1c P=1 | 25,043-37,537 | 142-349 | 116-278 | 84-259 | 1906.8-6424.9 | 2616.0-4660.6 | 0.33x-1.96x | overlap; p50 overlap |
| CounterAdd 1c P=16 | 271,980-541,936 | 1,536-2,943 | 1,992-3,564 | 294-3,603 | 4293.2-6461.9 | 3429.6-6216.2 | 1.01x-1.30x | overlap; p50 overlap |
| DictPut 1c P=1 | 20,449-34,090 | 100-161 | 76-157 | 86-166 | 5304.0-7714.8 | 4402.9-6207.8 | 0.47x-1.32x | overlap; p50 overlap |
| DictPut 1c B=64 | 468,740-1,281,428 | 10,295-17,848 | 6,948-21,101 | 6,793-14,660 | 2580.3-5323.8 | 2178.5-6640.1 | 0.53x-1.35x | overlap; p50 overlap |
| Lock 1c | 1,689-12,323 | 30-131 | 82-131 | 31-143 | 6426.0-12092.9 | 6297.7-8320.8 | 0.82x-2.73x | overlap; p50 overlap |
| CounterAdd 16c P=1 | 65,103-92,583 | 718-4,812 | 922-3,971 | 510-3,714 | 2586.7-6928.9 | 3023.5-10001.0 | 0.83x-1.28x | overlap; p50 overlap |
| CounterAdd 16c P=16 | 511,312-829,599 | 4,320-33,569 | 25,736-33,385 | 34,448-39,482 | 5333.4-7580.6 | 4640.0-8228.4 | 0.91x-5.96x | overlap; p50 overlap |
| DictPut 16c P=1 | 49,416-82,143 | 579-2,033 | 1,488-2,802 | 1,888-4,056 | 3688.9-8453.9 | 4775.4-7898.3 | 0.94x-2.57x | overlap; p50 overlap |
| DictPut 16c B=64 | 505,515-1,143,995 | 62,263-116,262 | 23,464-116,837 | 54,215-98,273 | 6964.0-11951.0 | 8013.8-12016.9 | 0.38x-1.50x | overlap; p50 overlap |
| Lock 16c | 4,019-38,441 | 190-1,352 | 266-951 | 143-999 | 10393.9-21091.0 | 15634.6-32608.3 | 0.57x-1.40x | overlap; p50 overlap |

### What was decided

- **tmpfs (hand-off cost):** leader/follower has the lower p50 with disjoint spreads on 8 of 10 rows (1-client rows: 22-24 vs 33-36 us for CounterAdd and DictPut P=1, 65-70 vs 84-102 us for Lock); on `CounterAdd 16c P=16` and `DictPut 16c P=1` the p50 spreads overlap. Throughput spreads are disjoint in its favour on `DictPut 1c P=1` (1.83-3.17x), `DictPut 16c B=64` (1.25-1.69x) and `Lock 16c` (2.03-2.07x) and overlap on the other rows; the throughput mean is dominated by load-induced tails on this host. No row has the thread committer ahead outside the spread. This supports dropping the thread committer, as `2b42313` did.
- **WSL2 disk:** a synced op cost 1.9-7.7 ms at p50 on the 1-client P=1 rows during this run (one `fdatasync` each, slowed by the shared disk), and every row overlaps on both throughput and p50. Nothing is decided on this disk, in either direction.
- **Not measured here:** a real NVMe disk, where `fdatasync` is 50-150 us and the hand-off saved on tmpfs is a visible share of an op. The 1-client gap to Valkey found in "Rented NVMe run" (`COMPARATOR_BENCHMARKS.md`) needs that machine to re-measure.
- The leader/follower code at `00f8b00` predates two fixes on the branch (`085ec9b`: count writers, not enqueue calls, when deciding to wait for company; `96cbfbf`: read the thread id before taking the lock). By reading the code neither should move these rows (each `bench_5` client touches one object per burst, so enqueue calls and writers count the same); that is not measured, and the numbers above are for `00f8b00`, not the branch head.

> *Raw output (`00f8b00`, six trials back to back, rows only): trimmed in #2910 (264 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## WAL Group Commit on a Rented NVMe Disk: Thread Committer vs Leader/Follower (issue 473: leader ahead at 1 client, thread ahead at 16 clients; which committer `main` carries is not decided)

- **Commit:** `00f8b00`, the commit where both committers are selectable (see the section above). The orchestrator ran, from a clean checkout:
  ```sh
  git checkout -q 00f8b00
  for i in 1 2 3; do timeout 900 cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1 bench_5; echo "step=committers-$i exit=$?"; done
  ```
  with `TMPDIR` on the NVMe, so every server's state directory and Valkey's AOF are on it. Each trial `1 passed; 0 failed`, every step exit 0. It ran right after the three comparator trials at `bf6e6b7` recorded in `COMPARATOR_BENCHMARKS.md`, "Rented NVMe run after the group-commit change".
- **Toolchain, profile:** `rustc 1.100.0`, release.
- **Machine:** one rented x86-64 virtual machine, 4 vCPUs (Intel Xeon Platinum 8375C), 15 GiB, one local NVMe disk of 220.7 GiB (instance storage, non-rotational; ext4, `noatime`), Ubuntu 24.04.5, kernel `7.0.0-1018-aws`. Nothing else ran on it. Valkey 7.2.14, `appendfsync=always`.
- **Run order:** this run predates the order rotation. At `00f8b00` every row runs buffered, thread, leader, Valkey in that fixed order, so the thread committer always runs directly before leader/follower and leader/follower directly before Valkey. `bench_5_durable_writes` now runs row `r` of trial `t` in order `k = t + r` (`t` is `RVISOR_BENCH_TRIAL`): the servers rotated by `k % n`, in reverse direction on alternate blocks of `n`. With `n = 3` servers on `main`, 3 consecutive trials balance which server runs first in every row, and 6 consecutive trials also balance which server directly precedes which (all 6 orders once per row); 3 trials cannot balance both. With `RVISOR_BENCH_TRIAL` unset, `t` comes from the clock and is printed with the output, but trials started seconds apart get arbitrary rather than consecutive `t`, so a multi-trial run must set it: `for i in 1 2 3; do RVISOR_BENCH_TRIAL=$i timeout 900 cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1 bench_5; done`. That code has not been run on any machine yet.

### NVMe, 3 trials, min-max

| row | buffered /s | thread /s | leader /s | Valkey /s | thread p50 us | leader p50 us | Valkey p50 us | leader/thread (same trial) | throughput; p50 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| CounterAdd 1c P=1 | 47,396-47,931 | 6,668-6,778 | 7,152-7,420 | 7,077-7,315 | 144.6-147.3 | 132.3-137.6 | 135.0-141.7 | 1.07x-1.11x | leader ahead, disjoint; p50 leader lower, disjoint |
| CounterAdd 1c P=16 | 524,811-574,577 | 102,155-103,940 | 111,752-112,792 | 100,564-103,175 | 150.6-153.0 | 138.8-140.4 | 148.0-152.1 | 1.08x-1.10x | leader ahead, disjoint; p50 leader lower, disjoint |
| DictPut 1c P=1 | 44,240-46,618 | 6,475-6,591 | 7,112-7,465 | 6,946-7,240 | 147.2-152.7 | 130.4-138.0 | 134.6-142.6 | 1.08x-1.14x | leader ahead, disjoint; p50 leader lower, disjoint |
| DictPut 1c B=64 | 1,390,023-1,529,320 | 301,442-303,807 | 323,296-325,593 | 311,637-327,314 | 207.6-209.8 | 194.5-196.6 | 193.3-205.0 | 1.07x-1.08x | leader ahead, disjoint; p50 leader lower, disjoint |
| Lock 1c | 13,811-16,028 | 3,001-3,168 | 3,416-3,479 | 3,272-3,328 | 310.9-330.3 | 283.0-288.8 | 294.6-301.3 | 1.09x-1.14x | leader ahead, disjoint; p50 leader lower, disjoint |
| CounterAdd 16c P=1 | 180,909-193,117 | 54,826-55,420 | 52,216-53,171 | 56,195-56,298 | 283.2-286.5 | 290.0-294.1 | 260.3-261.0 | 0.95x-0.96x | thread ahead, disjoint; p50 thread lower, disjoint |
| CounterAdd 16c P=16 | 1,533,429-1,651,433 | 639,866-649,257 | 618,208-637,222 | 472,193-475,943 | 389.7-398.1 | 364.1-368.8 | 486.6-490.4 | 0.95x-1.00x | thread ahead, disjoint; p50 leader lower, disjoint |
| DictPut 16c P=1 | 161,176-168,815 | 50,705-51,940 | 48,554-49,218 | 51,813-52,485 | 303.0-311.0 | 315.2-316.0 | 281.8-284.3 | 0.93x-0.97x | thread ahead, disjoint; p50 thread lower, disjoint |
| DictPut 16c B=64 | 2,169,809-2,189,891 | 1,271,470-1,296,539 | 1,172,575-1,189,189 | 1,392,755-1,423,769 | 777.9-785.3 | 867.7-877.7 | 641.6-654.0 | 0.92x-0.93x | thread ahead, disjoint; p50 thread lower, disjoint |
| Lock 16c | 57,841-66,115 | 24,446-24,841 | 21,255-21,825 | 17,062-17,211 | 641.1-650.6 | 674.8-691.7 | 874.6-882.1 | 0.86x-0.88x | thread ahead, disjoint; p50 thread lower, disjoint |

Against Valkey in the same trials (throughput ratio):

| row | leader/Valkey | thread/Valkey |
|---|---:|---:|
| CounterAdd 1c P=1 | 0.99x-1.04x | 0.92x-0.96x |
| CounterAdd 1c P=16 | 1.08x-1.12x | 1.00x-1.03x |
| DictPut 1c P=1 | 0.99x-1.07x | 0.89x-0.95x |
| DictPut 1c B=64 | 0.99x-1.04x | 0.93x-0.97x |
| Lock 1c | 1.04x-1.05x | 0.92x-0.95x |
| CounterAdd 16c P=1 | 0.93x-0.94x | 0.97x-0.99x |
| CounterAdd 16c P=16 | 1.30x-1.35x | 1.35x-1.37x |
| DictPut 16c P=1 | 0.93x-0.95x | 0.97x-1.00x |
| DictPut 16c B=64 | 0.84x-0.84x | 0.90x-0.91x |
| Lock 16c | 1.24x-1.27x | 1.43x-1.44x |

### What was decided

- **Which committer `main` should carry: nothing is decided.** On NVMe, leader/follower gains 7-14% throughput at 1 client. At 16 clients it costs 3-14% throughput on four of the five rows (0-5% on `CounterAdd 16c P=16`) and has 1.18-1.50x the p99 on four of the five (not `DictPut 16c B=64`). `main` carries leader/follower as an interim trade. The candidates for concurrent writers are being built on branch `data-commit-hybrid` for another rented run.
- **Thread committer against leader/follower on a real disk, row by row:** neither wins everywhere. With 1 client, leader/follower is ahead on all 5 rows with disjoint spreads on throughput (1.07-1.14x in the same trial) and p50 (9-42 us lower in the same trial); its same-trial p99 is lower on 4 of the 5 (`CounterAdd 1c P=16`: 0.95-1.01x). With 16 clients, the thread committer is ahead on all 5 rows with disjoint throughput spreads (leader/thread 0.86-1.00x), with the lower p50 on 4 of them (all but `CounterAdd 16c P=16`) and the lower p99 on 4 of them (all but `DictPut 16c B=64`, 0.74-1.08x; on the other four the leader's p99 is 1.18-1.50x the thread's in the same trial, for example `Lock 16c` 1101.5-1156.0 against 767.9-772.0 us). This is the first disk on which the 16-client rows separate; on tmpfs (above) no row had the thread committer ahead, and on the WSL2 disk every row overlapped.
- **The two 16-client rows the review of PR 461 flagged on the WSL2 disk** (`Lock 16c`, `CounterAdd 16c P=1`) lean the same way here and are now disjoint: `Lock 16c` leader/thread 0.86-0.88x, p50 674.8-691.7 against 641.1-650.6 us; `CounterAdd 16c P=1` 0.95-0.96x, p50 290.0-294.1 against 283.2-286.5 us.
- **Against Valkey `appendfsync=always`:** the single-client gap is closed by leader/follower (every 1-client row 0.99x or better; the thread committer is behind Valkey at 0.89-0.97x on four of the five). The 64-key `DictPut` batch row at 16 clients is not: leader 0.84x of Valkey, thread 0.90-0.91x. At 16 clients with one op in flight, leader/follower is 5-7% behind Valkey on `CounterAdd` and `DictPut`, where the thread committer is at 0.97-1.00x.
- **Caveats, run order:** every row ran in the same fixed order: thread directly before leader, leader directly before Valkey (and, in the comparator trials at `bf6e6b7`, rvisor before Valkey in every section). So both the thread/leader readings and the against-Valkey readings rest on an unbalanced order. On this idle machine the thread and leader spreads at 16 clients are 1-3% wide and the gaps 3-14% on four rows (0-5% on `CounterAdd 16c P=16`); a drift that large in one direction is not ruled out by this run, and the rotation above is for the next one. Two facts from this run are evidence against a pure order effect, not proof: the sign flips between the 1-client rows (leader ahead) and the 16-client rows (thread ahead) under the same order, which a drift in one direction by position would not produce; and the leader-only `[5]` rows at `bf6e6b7`, where the fsync server follows the buffered one rather than the thread committer, overlap this run's leader column on all 10 rows, which suggests that following the thread committer did not move the leader numbers (it says nothing about the thread column).
- **Caveats, code:** the leader/follower code at `00f8b00` predates `085ec9b` and `96cbfbf`; the leader-only `bench_5` rows at `bf6e6b7`, run on the same machine just before (in `COMPARATOR_BENCHMARKS.md`), overlap this run's leader column on every row (for example `Lock 16c` 21,599-21,897, `DictPut 16c B=64` 1,169,102-1,177,953 keys/s): no measurable change from those two commits. The spreads overlap, and these were two binaries run one after the other, not one run.

> *Raw output (`00f8b00`, three trials back to back): trimmed in #2910 (163 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## WAL Group Commit Candidates for Concurrent Writers (development host: counts explain the mechanism, throughput decides nothing)

- **Commit:** `b09e131`. `RVISOR_DATA_WAL_COMMIT` picks the group committer when a log opens; `bench_5_durable_writes` starts one server per committer and runs them, buffered and Valkey in one invocation, every row at 1, 4 and 16 clients, the server order shuffled per row from `RVISOR_BENCH_TRIAL`. `bench_5_commit_counters` runs the same rows against one in-process server per committer and prints its `CommitStats` (client and server threads share the process there, so its throughput is not comparable to `bench_5_durable_writes`; its counts include each row's warm-up). Commands, run back to back:
  ```sh
  for i in 0 1 2; do TMPDIR=/dev/shm RVISOR_BENCH_TRIAL=$i timeout 1800 cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1 bench_5_durable_writes; done
  for i in 0 1 2; do TMPDIR=/dev/shm RVISOR_BENCH_TRIAL=$i timeout 1800 cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1 bench_5_commit_counters; done
  for i in 0 1 2; do TMPDIR=/dev/shm RVISOR_BENCH_TRIAL=$i RVISOR_BENCH_SYNC_DELAY_US=60 timeout 1800 cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1 bench_5_commit_counters; done
  for i in 0 1 2; do TMPDIR=/tmp RVISOR_BENCH_TRIAL=$i timeout 1800 cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1 bench_5_durable_writes; done
  for i in 0 1 2; do TMPDIR=/tmp RVISOR_BENCH_TRIAL=$i timeout 1800 cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1 bench_5_commit_counters; done
  ```
  Every step `1 passed; 0 failed`, exit 0.
- **Toolchain, profile:** `rustc 1.100.0`, release.
- **Machine:** AMD Ryzen 9 9950X3D (16 cores, 32 threads), 78 GiB, Ubuntu 24.04 on WSL2, kernel 6.18. `/dev/shm` is tmpfs; `/tmp` is ext4 on the WSL2 virtual disk. Shared host, load average 14-80 on 32 threads during the run (logged per step in the raw output).
- **Candidates** (`WalCommitter`): `leader` (leader/follower as on `main`, the default; no thread); `patient` (`leader` with the coalescing wait capped at 450 us as the thread committer's is, instead of at the last sync's duration; no thread); `relay` (`leader`, but a leader that finds records queued when its sync completes leads one more batch before returning; no thread); `hybrid` (`patient` while writers are alone; when records are queued as a sync completes, a helper thread leads the following batches until one completes with nothing queued; the thread starts on first need and exits after 1 s idle, so at most one per log, none for a log that never has concurrent writers); `thread` (the dedicated committer thread of `00f8b00`, one per log, as the control).
- **Counters** (`CommitStats`, per sync): records covered; time in `write` + `fdatasync`; share of syncs that held the batch open for company and their mean wait; share of syncs that found records already queued when the previous sync completed ("hand-over") and the mean time from that completion until the next round took its batch; mean time from a sync's completion to each waiter it covered running.
- **Synthetic disk:** `RVISOR_BENCH_SYNC_DELAY_US=60` sleeps 60 us after every `fdatasync` on tmpfs; with timer slack each sync took 139-217 us (the `write+fdatasync` counter), in the range of the rented NVMe disk of issue 473 (about 110 us per synced op). It stands in for disk latency only; the CPU and scheduler are this host's.

### Why `leader` loses to `thread` with 16 clients: the counts

Synthetic disk, 3 trials, min-max, 16-client rows:

*records per sync:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 11.1-11.5 | 15.0-15.4 | 10.7-11.1 | 12.5-15.3 | 15.8-15.9 |
| CounterAdd 16c P=16 | 11.0-11.2 | 14.0-15.0 | 11.0-11.3 | 14.6-15.2 | 15.4-15.6 |
| DictPut 16c P=1 | 11.2-11.4 | 14.9-15.5 | 11.1-11.4 | 14.9-15.4 | 15.9-15.9 |
| DictPut 16c B=64 | 9.1-9.9 | 12.1-14.0 | 6.8-10.5 | 10.7-14.3 | 12.6-14.1 |
| Lock 16c | 9.8-10.1 | 14.1-14.1 | 9.6-10.1 | 14.2-14.6 | 13.5-15.1 |

*mean coalescing wait, us:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 173-187 | 386-423 | 186-195 | 298-370 | 242-282 |
| CounterAdd 16c P=16 | 176-179 | 404-411 | 188-190 | 361-369 | 242-249 |
| DictPut 16c P=1 | 174-187 | 414-420 | 190-196 | 369-375 | 251-258 |
| DictPut 16c B=64 | 208-230 | 435-445 | 206-269 | 425-428 | 405-413 |
| Lock 16c | 181-195 | 426-436 | 167-189 | 390-401 | 326-394 |

*syncs that found records queued at the previous completion (hand-over), %:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 92-95 | 24-27 | 49-57 | 12-30 | 2-4 |
| CounterAdd 16c P=16 | 91-92 | 26-33 | 51-58 | 25-32 | 4-6 |
| DictPut 16c P=1 | 94-95 | 21-33 | 50-54 | 20-28 | 1-2 |
| DictPut 16c B=64 | 95-97 | 57-70 | 80-93 | 49-80 | 39-52 |
| Lock 16c | 95-95 | 34-36 | 53-65 | 21-28 | 4-21 |

*mean hand-over gap (previous completion to next batch taken), us:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 124-131 | 127-139 | 133-258 | 172-315 | 233-263 |
| CounterAdd 16c P=16 | 143-151 | 128-168 | 229-239 | 289-327 | 230-240 |
| DictPut 16c P=1 | 131-135 | 141-157 | 238-245 | 278-327 | 257-276 |
| DictPut 16c B=64 | 122-150 | 184-202 | 129-202 | 270-276 | 238-246 |
| Lock 16c | 110-117 | 166-178 | 195-226 | 286-320 | 229-252 |

*mean waiter wake (sync completion to waiter running), us:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 117-128 | 146-153 | 91-140 | 100-161 | 157-171 |
| CounterAdd 16c P=16 | 119-121 | 148-158 | 130-149 | 152-166 | 160-171 |
| DictPut 16c P=1 | 119-131 | 145-160 | 130-142 | 148-161 | 158-168 |
| DictPut 16c B=64 | 102-106 | 133-137 | 113-118 | 142-145 | 142-147 |
| Lock 16c | 109-116 | 150-166 | 128-138 | 150-168 | 159-167 |

WSL2 disk (1.6-11.5 ms per sync), same rows:

*records per sync:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 10.8-14.4 | 10.4-14.7 | 11.1-13.5 | 11.6-14.4 | 13.6-15.7 |
| CounterAdd 16c P=16 | 9.9-14.2 | 10.7-14.3 | 9.9-13.8 | 10.9-14.5 | 12.3-15.2 |
| DictPut 16c P=1 | 10.2-13.0 | 10.1-14.4 | 11.1-13.9 | 11.6-14.6 | 12.8-14.4 |
| DictPut 16c B=64 | 8.4-8.7 | 8.5-9.1 | 9.6-10.0 | 10.3-10.7 | 10.1-11.2 |
| Lock 16c | 9.6-10.4 | 9.3-9.7 | 9.6-10.2 | 10.5-11.4 | 12.4-13.3 |

*mean coalescing wait, us:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 449-557 | 446-583 | 461-610 | 372-551 | 326-424 |
| CounterAdd 16c P=16 | 445-567 | 440-521 | 435-584 | 373-470 | 336-471 |
| DictPut 16c P=1 | 483-592 | 462-720 | 459-560 | 391-449 | 389-560 |
| DictPut 16c B=64 | 566-816 | 553-659 | 575-739 | 448-707 | 417-546 |
| Lock 16c | 530-588 | 560-698 | 491-578 | 389-469 | 390-560 |

*syncs that found records queued at the previous completion (hand-over), %:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 48-78 | 47-79 | 52-57 | 36-51 | 10-46 |
| CounterAdd 16c P=16 | 47-80 | 45-82 | 45-61 | 37-53 | 10-47 |
| DictPut 16c P=1 | 62-81 | 52-85 | 53-59 | 40-53 | 32-38 |
| DictPut 16c B=64 | 90-94 | 83-93 | 60-67 | 56-70 | 53-66 |
| Lock 16c | 72-82 | 80-82 | 54-61 | 51-52 | 32-45 |

*mean hand-over gap (previous completion to next batch taken), us:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 127-185 | 131-203 | 264-744 | 365-974 | 293-334 |
| CounterAdd 16c P=16 | 157-212 | 116-210 | 291-612 | 364-1008 | 319-327 |
| DictPut 16c P=1 | 114-187 | 139-293 | 288-600 | 375-989 | 273-756 |
| DictPut 16c B=64 | 266-418 | 116-424 | 607-1118 | 386-2222 | 338-579 |
| Lock 16c | 124-167 | 151-175 | 520-694 | 701-830 | 344-828 |

tmpfs (4-43 us per sync), same rows:

*records per sync:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 3.4-3.6 | 9.9-13.7 | 3.9-4.0 | 12.7-13.6 | 13.3-15.5 |
| CounterAdd 16c P=16 | 3.0-3.2 | 11.8-12.2 | 3.2-3.4 | 12.1-12.4 | 14.2-15.0 |
| DictPut 16c P=1 | 3.3-3.4 | 13.2-13.3 | 3.8-3.8 | 13.3-13.7 | 14.6-15.8 |
| DictPut 16c B=64 | 2.5-3.0 | 5.7-6.0 | 2.6-3.3 | 8.9-11.1 | 6.8-12.5 |
| Lock 16c | 3.3-3.5 | 11.8-12.2 | 3.6-3.6 | 9.6-12.2 | 11.5-14.4 |

*mean coalescing wait, us:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 41-42 | 352-404 | 43-46 | 379-398 | 239-278 |
| CounterAdd 16c P=16 | 46-49 | 366-370 | 48-49 | 371-387 | 234-254 |
| DictPut 16c P=1 | 42-44 | 403-408 | 44-48 | 401-406 | 242-278 |
| DictPut 16c B=64 | 53-72 | 312-326 | 58-77 | 383-413 | 379-402 |
| Lock 16c | 46-52 | 378-429 | 49-51 | 266-413 | 221-327 |

*syncs that found records queued at the previous completion (hand-over), %:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 27-33 | 3-7 | 28-30 | 3-7 | 1-4 |
| CounterAdd 16c P=16 | 18-22 | 3-5 | 20-21 | 5-7 | 2-5 |
| DictPut 16c P=1 | 25-29 | 5-6 | 29-31 | 3-8 | 1-3 |
| DictPut 16c B=64 | 25-30 | 41-53 | 23-30 | 62-68 | 50-59 |
| Lock 16c | 27-28 | 7-12 | 25-27 | 5-11 | 3-5 |

*mean hand-over gap (previous completion to next batch taken), us:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 10-11 | 37-46 | 39-46 | 221-293 | 110-182 |
| CounterAdd 16c P=16 | 15-18 | 27-40 | 34-36 | 142-212 | 172-191 |
| DictPut 16c P=1 | 12-13 | 27-37 | 39-40 | 243-289 | 177-266 |
| DictPut 16c B=64 | 28-37 | 16-26 | 48-65 | 205-240 | 162-223 |
| Lock 16c | 11-11 | 21-40 | 44-49 | 154-266 | 65-200 |

*mean waiter wake (sync completion to waiter running), us:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 34-36 | 131-145 | 39-44 | 129-148 | 107-168 |
| CounterAdd 16c P=16 | 36-39 | 123-133 | 41-44 | 130-136 | 153-162 |
| DictPut 16c P=1 | 36-37 | 127-135 | 41-44 | 132-147 | 138-169 |
| DictPut 16c B=64 | 38-77 | 90-106 | 43-90 | 127-144 | 121-143 |
| Lock 16c | 38-41 | 110-142 | 43-46 | 72-147 | 63-167 |

### Throughput, 3 trials, min-max

`bench_5_durable_writes`, tmpfs (measures CPU and hand-off cost only):

| row | buffered /s | leader /s | patient /s | relay /s | hybrid /s | thread /s | valkey /s |
|---|---:|---:|---:|---:|---:|---:|---:|
| CounterAdd 1c P=1 | 9,732-42,056 | 9,415-15,054 | 9,565-39,991 | 10,087-10,859 | 9,433-29,664 | 6,130-30,102 | 9,424-16,657 |
| CounterAdd 1c P=16 | 142,674-383,117 | 130,800-274,871 | 134,038-409,402 | 171,252-558,502 | 166,127-558,891 | 85,859-381,992 | 150,657-477,535 |
| DictPut 1c P=1 | 10,115-39,772 | 9,558-42,087 | 9,708-34,733 | 10,731-38,736 | 10,888-39,539 | 6,191-26,655 | 8,933-36,740 |
| DictPut 1c B=64 | 498,529-995,389 | 572,807-1,479,425 | 502,714-955,076 | 527,392-1,328,517 | 516,705-669,233 | 349,807-894,276 | 515,598-1,199,804 |
| Lock 1c | 3,813-10,939 | 3,476-12,059 | 3,849-9,830 | 3,767-13,544 | 3,702-14,802 | 2,488-9,689 | 3,450-10,509 |
| CounterAdd 4c P=1 | 37,076-52,311 | 20,363-24,179 | 16,925-20,378 | 19,243-26,755 | 16,213-24,593 | 14,371-17,419 | 20,739-28,202 |
| CounterAdd 4c P=16 | 501,113-801,899 | 266,722-529,639 | 254,993-563,659 | 316,752-366,089 | 217,092-350,213 | 192,198-478,560 | 265,947-432,858 |
| DictPut 4c P=1 | 35,039-67,501 | 21,749-22,795 | 13,257-15,370 | 19,025-26,901 | 12,107-15,827 | 15,253-20,245 | 24,737-36,443 |
| DictPut 4c B=64 | 1,189,362-1,357,295 | 752,753-1,012,417 | 618,299-973,708 | 751,278-904,050 | 592,602-795,416 | 604,833-895,129 | 961,453-1,245,422 |
| Lock 4c | 13,704-32,871 | 7,500-14,387 | 6,045-9,107 | 7,884-13,130 | 5,264-7,512 | 6,640-7,409 | 7,688-12,537 |
| CounterAdd 16c P=1 | 97,339-128,630 | 57,946-66,297 | 23,302-30,962 | 57,069-60,217 | 24,906-30,713 | 29,177-47,501 | 28,159-37,850 |
| CounterAdd 16c P=16 | 959,477-1,038,633 | 532,978-627,958 | 396,945-457,264 | 498,337-622,190 | 392,984-447,987 | 459,668-513,585 | 327,032-412,869 |
| DictPut 16c P=1 | 76,601-106,431 | 45,208-51,780 | 27,679-29,528 | 30,743-54,658 | 28,732-30,077 | 30,510-32,904 | 27,905-31,207 |
| DictPut 16c B=64 | 1,141,115-1,618,531 | 803,062-1,292,495 | 863,034-1,344,820 | 864,294-1,267,296 | 758,403-1,283,733 | 948,939-1,315,132 | 1,185,429-1,444,259 |
| Lock 16c | 39,894-52,170 | 24,843-28,037 | 13,245-13,794 | 24,390-26,141 | 13,220-13,701 | 12,364-12,897 | 9,006-10,247 |

Same-trial throughput ratio to `leader` (min-max; * = spreads of the two columns disjoint):

| row | patient/leader | relay/leader | hybrid/leader | thread/leader | valkey/leader |
|---|---:|---:|---:|---:|---:|
| CounterAdd 1c P=1 | 1.02-2.66 | 0.69-1.09 | 0.95-3.04 | 0.62-2.00 | 0.63-1.77 |
| CounterAdd 1c P=16 | 1.02-1.49 | 1.06-4.26 | 1.02-2.03 | 0.62-1.39 | 0.93-3.65 |
| DictPut 1c P=1 | 0.25-3.63 | 0.92-2.84 | 0.94-3.65 | 0.61-0.66 | 0.87-0.95 |
| DictPut 1c B=64 | 0.65-1.01 | 0.78-0.97 | 0.45-0.95 | 0.53-0.61 | 0.76-0.93 |
| Lock 1c | 0.82-1.28 | 1.06-2.79 | 1.07-1.66 | 0.62-2.00 | 0.49-2.16 |
| CounterAdd 4c P=1 | 0.71-1.00 | 0.91-1.11 | 0.68-1.02 | 0.59-0.86* | 1.00-1.18 |
| CounterAdd 4c P=16 | 0.75-1.31 | 0.69-1.19 | 0.66-0.81 | 0.72-0.90 | 0.82-1.09 |
| DictPut 4c P=1 | 0.58-0.71* | 0.86-1.18 | 0.53-0.73* | 0.70-0.89* | 1.09-1.66* |
| DictPut 4c B=64 | 0.82-1.07 | 0.89-1.00 | 0.76-0.93 | 0.61-1.04 | 0.97-1.45 |
| Lock 4c | 0.63-0.81 | 0.91-1.05 | 0.45-0.78 | 0.46-0.95* | 0.87-1.03 |
| CounterAdd 16c P=1 | 0.38-0.53* | 0.86-1.04 | 0.38-0.53* | 0.44-0.77* | 0.42-0.61* |
| CounterAdd 16c P=16 | 0.73-0.79* | 0.94-1.17 | 0.71-0.79* | 0.79-0.96* | 0.52-0.77* |
| DictPut 16c P=1 | 0.53-0.61* | 0.59-1.13 | 0.58-0.64* | 0.61-0.67* | 0.60-0.62* |
| DictPut 16c B=64 | 0.86-1.11 | 0.98-1.08 | 0.76-1.17 | 1.02-1.18 | 1.12-1.48 |
| Lock 16c | 0.47-0.55* | 0.93-0.98 | 0.47-0.53* | 0.44-0.50* | 0.36-0.40* |

`bench_5_durable_writes`, WSL2 disk:

Same-trial throughput ratio to `leader` (min-max; * = spreads of the two columns disjoint):

| row | patient/leader | relay/leader | hybrid/leader | thread/leader | valkey/leader |
|---|---:|---:|---:|---:|---:|
| CounterAdd 1c P=1 | 0.38-1.06 | 0.76-1.08 | 0.57-1.55 | 0.77-0.96 | 0.72-1.54 |
| CounterAdd 1c P=16 | 0.88-1.08 | 0.94-1.07 | 0.92-1.16 | 0.98-1.09 | 0.95-1.14 |
| DictPut 1c P=1 | 0.68-0.97 | 0.49-1.00 | 0.73-1.85 | 0.83-1.79 | 0.85-1.00 |
| DictPut 1c B=64 | 0.87-1.25 | 0.71-1.33 | 0.64-1.22 | 0.59-1.18 | 0.90-1.03 |
| Lock 1c | 0.52-0.94 | 0.89-1.09 | 0.98-1.11 | 0.51-0.85 | 0.22-0.83 |
| CounterAdd 4c P=1 | 0.51-0.89 | 0.46-0.81 | 0.58-1.02 | 0.75-0.81 | 0.36-0.72 |
| CounterAdd 4c P=16 | 0.77-1.11 | 1.01-1.17 | 0.55-1.19 | 0.86-1.27 | 0.21-0.72* |
| DictPut 4c P=1 | 0.25-1.44 | 0.86-1.38 | 0.47-1.33 | 0.32-1.47 | 0.34-0.89* |
| DictPut 4c B=64 | 0.90-1.25 | 0.35-1.14 | 1.02-1.41 | 0.95-1.15 | 0.21-0.85 |
| Lock 4c | 0.66-1.32 | 0.75-1.08 | 0.47-1.46 | 0.80-1.55 | 0.25-0.79* |
| CounterAdd 16c P=1 | 0.96-1.05 | 0.47-0.86* | 0.82-0.97* | 0.74-0.97* | 0.87-1.12 |
| CounterAdd 16c P=16 | 0.66-1.97 | 1.10-1.49 | 0.83-1.81 | 1.24-3.46* | 0.52-1.84 |
| DictPut 16c P=1 | 0.62-1.75 | 0.63-1.22 | 1.08-1.35 | 0.55-1.44 | 1.15-2.02 |
| DictPut 16c B=64 | 0.94-1.14 | 0.20-1.59 | 0.92-2.06 | 0.66-1.97 | 1.23-1.81 |
| Lock 16c | 0.67-1.48 | 0.73-1.31 | 0.87-1.12 | 0.84-1.18 | 0.50-0.64 |

`bench_5_commit_counters` on the synthetic disk (in-process servers):

| row | leader /s | patient /s | relay /s | hybrid /s | thread /s |
|---|---:|---:|---:|---:|---:|
| CounterAdd 1c P=1 | 3,757-4,338 | 4,095-5,278 | 3,959-4,214 | 3,599-4,410 | 3,188-3,412 |
| CounterAdd 1c P=16 | 62,395-66,534 | 60,201-66,583 | 67,367-69,287 | 65,930-66,414 | 48,737-52,939 |
| DictPut 1c P=1 | 4,080-4,261 | 3,815-4,277 | 4,200-4,331 | 4,249-4,332 | 2,976-3,398 |
| DictPut 1c B=64 | 226,135-250,327 | 248,039-257,652 | 208,656-253,249 | 203,457-253,597 | 165,949-205,169 |
| Lock 1c | 1,772-2,060 | 1,774-2,053 | 1,591-1,888 | 1,664-1,835 | 1,417-1,551 |
| CounterAdd 4c P=1 | 10,102-11,371 | 9,447-11,199 | 8,892-10,927 | 9,563-11,378 | 10,252-11,242 |
| CounterAdd 4c P=16 | 171,310-178,647 | 170,864-178,958 | 164,757-175,831 | 164,370-181,028 | 158,801-172,361 |
| DictPut 4c P=1 | 9,074-11,404 | 9,569-11,397 | 9,260-11,072 | 9,855-11,065 | 8,980-11,106 |
| DictPut 4c B=64 | 453,826-609,854 | 438,882-607,676 | 417,804-597,422 | 496,588-608,219 | 491,287-610,715 |
| Lock 4c | 4,598-5,012 | 3,935-4,561 | 3,860-4,637 | 4,179-4,848 | 4,263-4,544 |
| CounterAdd 16c P=1 | 23,800-25,539 | 21,808-22,361 | 20,067-25,683 | 21,377-23,114 | 22,414-24,250 |
| CounterAdd 16c P=16 | 373,130-386,814 | 326,085-328,166 | 324,163-341,710 | 321,951-343,285 | 371,206-376,510 |
| DictPut 16c P=1 | 23,483-25,148 | 20,703-21,971 | 20,740-21,480 | 20,672-22,455 | 22,887-23,982 |
| DictPut 16c B=64 | 1,103,438-1,207,091 | 954,694-1,059,244 | 635,522-1,150,190 | 743,468-1,056,684 | 938,016-1,060,879 |
| Lock 16c | 10,998-11,609 | 9,673-9,851 | 9,467-10,277 | 9,857-10,398 | 8,892-10,604 |

### What was decided

- **Nothing about which committer to ship.** On this host a woken thread waits 34-2074 us for a CPU (the wake counter), more than a synced op costs on the rented NVMe disk; a candidate that adds a wake-up is penalised here in a way a 4-vCPU VM with nothing else running need not repeat. The WSL2 disk overlaps on nearly every row. The rented NVMe run requested in the pull request decides; until then `leader` stays the default.
- **Why `leader` loses at 16 clients (mechanism, from the synthetic disk):** its batches close with about two thirds of the writers (synthetic: 9-11.5 records per sync of 16, against 12.6-15.9 for `thread`), because its coalescing wait is capped at the last sync's duration (173-230 us) and the writers the previous sync released take longer than that to come back. The rest queue behind the sync, so 91-97% of `leader`'s syncs start with records already queued, and the next sync cannot start until one of those sleeping writers wakes: 110-151 us of idle disk per sync on the synthetic disk. `thread` waits up to 450 us (242-413 us measured), takes nearly every writer in one batch and has a hand-over on 1-52% of syncs. `patient` (the same 450 us cap on the leader/follower path) closes most of that gap in records per sync (12.1-15.5) and hand-over share (21-70%) with no thread. On the WSL2 disk every sync outlasts 450 us, so both caps are 450 us; `leader` still has the hand-over on 47-94% of 16-client syncs against 10-66% for `thread`, and 8.4-14.4 records per sync against 10.1-15.7: the hand-over itself, not only the cap, costs `leader` writers per batch.
- **The cost of patience where syncs are cheap:** on tmpfs, `patient` and `hybrid` reach 0.38-0.79x of `leader`'s throughput on four 16-client rows (spreads disjoint), because they wait up to 450 us to share a sync that costs 4-6 us. A disk faster than the rented one would sit between the two. Whether patience pays on NVMe is the first thing the rented run has to show.
- **Neither relaying nor a helper thread removes the hand-over on this host:** the mean hand-over gap is longer for `relay` (133-258 us synthetic) and `hybrid` (172-327 us) than for `leader` (110-151 us), and on tmpfs 142-293 us for `hybrid` against 10-37 us for `leader`. Both keep leadership on a thread that has just woken every waiter, and that thread then waits for a CPU behind them (a reading of the counts, not measured directly); `hybrid`'s helper also sleeps between turns.
- **1 client:** `patient` runs exactly `leader`'s code path for a lone writer (coalescing needs more than one recent writer); `relay` and `hybrid` differ only when records are queued at a sync's completion, which a lone writer never causes. No 1-client row separates `leader` from them on either filesystem here.
- **Not measured:** lock hold times and cache-line traffic on the shared state, and the cost of `notify_all` itself; any disk other than tmpfs and the WSL2 virtual disk.

> *Raw output (`b09e131`, rows only, in run order): trimmed in #2910 (2109 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## WAL Group Commit: 5-Committer NVMe Run (Issue #972; decided: `Patient`)

- **Command:** 6 deterministic rotated trials (`RVISOR_BENCH_TRIAL=0..=5`) of `cargo test --release -p rvisor-infra-data --test comparator_bench bench_5_durable_writes -- --ignored --nocapture --test-threads=1`, plus `bench_5_commit_counters`, on a single quiet AWS NVMe host (issue #972).
- **Commit:** `37be950fd55cf98810831fa7669e74081932d4ad` (`origin/main`, includes PR `#558`).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` test profile, `valkey-server 7.2.14` (`appendfsync=always`).
- **Machine:** 1× AWS `i4i.xlarge` Spot (`us-east-1c`), 4 vCPU Intel Xeon Platinum 8375C @ 2.90 GHz, 32 GiB RAM, 872.6 GiB local AWS EC2 NVMe Instance Storage formatted `mkfs.ext4 -q -F -E lazy_itable_init=0,lazy_journal_init=0` and mounted `-o noatime` at `/mnt/nvme` (`TMPDIR=/mnt/nvme/tmp`), Linux `7.0.0-1018-aws`.
- **Decision (settles Open Decision 1):** **Adopt `Patient` as the sole WAL committer and delete `Leader`, `Relay`, `Hybrid`, and `Thread`** (follow-up cleanup PR).
  - At **1 client**, `Patient` ties `Leader`/`Hybrid`/`Relay` across every workload (`CounterAdd 1c P=1` median `7,474` vs `7,434`/`7,364`/`7,513 ops/s`, `Lock 1c` `3,384` vs `3,384`/`3,378`/`3,378 cyc/s`) and beats `Thread` by **+10–15%** (`7,474` vs `6,474 ops/s`, `DictPut 1c P=1` `7,316` vs `6,482 ops/s`, `Lock 1c` `3,384` vs `3,086 cyc/s`) and Valkey `appendfsync=always` (`7,210`, `7,141`, `3,236`).
  - At **4 clients**, `Patient` ties `Leader`/`Hybrid`/`Relay` (`CounterAdd 4c P=1` `23,138` vs `23,068`/`22,855`/`22,930 ops/s`, `Lock 4c` `10,560` vs `10,598`/`10,458`/`10,449 cyc/s`), beats `Thread` by **+8%** on `CounterAdd 4c P=1` (`23,138` vs `21,475`) and `Lock 4c` (`10,560` vs `9,792`), and beats Valkey by **1.32×–2.03×**.
  - At **16 clients**, `Patient` matches `Hybrid` and `Thread` on `CounterAdd 16c P=16` (`628,946` vs `623,522`/`624,150 ops/s`; **1.37×** Valkey's `459,996`) and `DictPut 16c P=1` (`49,016` vs `49,391`/`49,224 ops/s`), while cutting **16c p99 latency by 14–23% over `Leader`** (`CounterAdd 16c P=1` `453.9` vs `581.1 us` [-22%]; `CounterAdd 16c P=16` `584.5` vs `681.4 us` [-14%]; `DictPut 16c P=1` `474.9` vs `596.9 us` [-20%]; `Lock 16c` `879.4` vs `1,145.5 us` [-23%], and **-30–42%** vs `Relay`) because `Patient` holds `gap=0–1%` and `rec/sync=15.13–15.98` (vs `Leader`'s `gap=13–73%`, `rec/sync=11.28–15.48`).
  - `Thread` only pulls ahead on two 16-client bulk/lock rows (`DictPut 16c B=64` `1.31M` vs `1.18M`, `Lock 16c` `24.8k` vs `22.4k`) at the cost of a dedicated background thread and a 10–15% 1-client regression; `Hybrid` adds thread-handoff complexity for identical numbers to `Patient`. `Patient` is the simplest mechanism (zero background thread) with top-tier throughput and tightest tail latency across 1c, 4c, and 16c.

### Summary Table — 6 Rotated Trials (`RVISOR_BENCH_TRIAL=0..=5`, median and min–max)

| Workload | Committer / Server | Throughput (median, min–max) | p50 us (median, min–max) | p99 us (median, min–max) |
|---|---|---:|---:|---:|
| `CounterAdd 1c P=1` | `rvisor fsync patient` | **7,474** (7,237–7,835) ops/s | 128.9 (124.0–134.1) | 193.5 (180.9–248.2) |
| `CounterAdd 1c P=1` | `rvisor fsync leader` | 7,434 (7,308–7,744) ops/s | 130.9 (127.0–132.7) | 190.8 (185.2–197.8) |
| `CounterAdd 1c P=1` | `rvisor fsync hybrid` | 7,364 (6,893–7,722) ops/s | 132.1 (125.8–133.6) | 194.2 (186.0–375.4) |
| `CounterAdd 1c P=1` | `rvisor fsync relay` | 7,513 (7,314–7,934) ops/s | 129.8 (122.5–132.7) | 190.8 (182.2–195.1) |
| `CounterAdd 1c P=1` | `rvisor fsync thread` | 6,474 (6,078–6,880) ops/s | 148.9 (142.1–161.9) | 224.6 (196.1–299.8) |
| `CounterAdd 1c P=1` | `valkey appendfsync=always` | 7,210 (6,872–7,589) ops/s | 135.5 (129.4–141.2) | 199.1 (183.8–207.7) |
| `CounterAdd 1c P=16` | `rvisor fsync patient` | **110,090** (106,243–117,888) ops/s | 140.9 (131.9–146.1) | 207.1 (192.1–215.3) |
| `CounterAdd 1c P=16` | `rvisor fsync leader` | 110,111 (105,211–116,281) ops/s | 141.7 (135.1–147.7) | 203.7 (188.3–207.2) |
| `CounterAdd 1c P=16` | `rvisor fsync hybrid` | 112,950 (106,868–118,282) ops/s | 137.6 (131.2–145.8) | 209.3 (186.7–224.4) |
| `CounterAdd 1c P=16` | `rvisor fsync relay` | 110,047 (106,380–120,420) ops/s | 141.6 (129.0–146.5) | 212.2 (189.1–221.9) |
| `CounterAdd 1c P=16` | `rvisor fsync thread` | 100,066 (93,235–107,415) ops/s | 155.6 (144.9–167.1) | 214.0 (199.6–239.8) |
| `CounterAdd 1c P=16` | `valkey appendfsync=always` | 99,438 (93,186–106,725) ops/s | 152.9 (142.3–163.6) | 228.3 (194.6–251.5) |
| `DictPut 1c P=1` | `rvisor fsync patient` | **7,316** (7,008–7,604) ops/s | 132.0 (127.5–137.4) | 194.9 (187.2–209.4) |
| `DictPut 1c P=1` | `rvisor fsync leader` | 7,243 (7,061–7,629) ops/s | 133.0 (127.1–136.5) | 199.1 (186.0–206.6) |
| `DictPut 1c P=1` | `rvisor fsync hybrid` | 7,166 (6,903–7,618) ops/s | 134.2 (127.2–139.9) | 200.8 (184.5–214.8) |
| `DictPut 1c P=1` | `rvisor fsync relay` | 7,374 (7,027–7,554) ops/s | 131.1 (128.4–137.0) | 192.3 (186.5–208.6) |
| `DictPut 1c P=1` | `rvisor fsync thread` | 6,482 (6,076–6,569) ops/s | 149.1 (147.8–159.2) | 214.7 (211.4–235.3) |
| `DictPut 1c P=1` | `valkey appendfsync=always` | 7,141 (6,888–7,467) ops/s | 135.2 (130.0–140.1) | 196.1 (187.1–213.3) |
| `DictPut 1c B=64` | `rvisor fsync patient` | **325,739** (320,545–328,485) keys/s | 192.9 (191.7–196.6) | 238.2 (227.4–246.8) |
| `DictPut 1c B=64` | `rvisor fsync leader` | 320,536 (307,104–341,083) keys/s | 195.3 (184.3–205.2) | 246.1 (224.9–257.7) |
| `DictPut 1c B=64` | `rvisor fsync hybrid` | 325,136 (311,560–334,725) keys/s | 193.6 (188.3–201.7) | 236.6 (228.8–276.4) |
| `DictPut 1c B=64` | `rvisor fsync relay` | 324,056 (319,385–337,819) keys/s | 194.2 (186.6–196.4) | 239.7 (218.7–247.8) |
| `DictPut 1c B=64` | `rvisor fsync thread` | 296,136 (285,295–311,865) keys/s | 212.4 (202.8–220.9) | 258.4 (243.3–267.2) |
| `DictPut 1c B=64` | `valkey appendfsync=always` | 306,526 (296,165–330,733) keys/s | 205.4 (189.4–211.9) | 257.7 (230.9–265.9) |
| `Lock 1c` | `rvisor fsync patient` | **3,384** (3,334–3,551) cyc/s | 289.9 (279.8–295.6) | 364.4 (345.3–377.0) |
| `Lock 1c` | `rvisor fsync leader` | 3,384 (3,301–3,501) cyc/s | 289.2 (279.4–296.0) | 372.3 (353.5–381.4) |
| `Lock 1c` | `rvisor fsync hybrid` | 3,378 (3,282–3,432) cyc/s | 291.2 (285.9–297.5) | 377.9 (356.6–393.9) |
| `Lock 1c` | `rvisor fsync relay` | 3,378 (3,260–3,574) cyc/s | 289.5 (275.3–293.3) | 374.6 (345.4–493.3) |
| `Lock 1c` | `rvisor fsync thread` | 3,086 (3,010–3,180) cyc/s | 317.4 (308.3–324.7) | 392.0 (375.4–407.6) |
| `Lock 1c` | `valkey appendfsync=always` | 3,236 (3,208–3,266) cyc/s | 302.9 (300.1–306.2) | 385.0 (380.7–394.8) |
| `CounterAdd 4c P=1` | `rvisor fsync patient` | **23,138** (22,170–23,775) ops/s | 169.1 (165.0–176.9) | 236.3 (228.7–257.9) |
| `CounterAdd 4c P=1` | `rvisor fsync leader` | 23,068 (21,467–24,328) ops/s | 169.9 (161.5–181.9) | 241.3 (222.2–278.5) |
| `CounterAdd 4c P=1` | `rvisor fsync hybrid` | 22,855 (22,052–23,997) ops/s | 171.8 (163.3–177.8) | 239.1 (228.6–254.9) |
| `CounterAdd 4c P=1` | `rvisor fsync relay` | 22,930 (20,897–24,246) ops/s | 169.1 (161.8–183.5) | 250.9 (225.8–340.7) |
| `CounterAdd 4c P=1` | `rvisor fsync thread` | 21,475 (21,045–22,476) ops/s | 182.5 (174.2–186.3) | 256.1 (242.6–260.3) |
| `CounterAdd 4c P=1` | `valkey appendfsync=always` | 15,537 (14,787–15,941) ops/s | 261.2 (253.4–271.3) | 338.9 (329.5–364.8) |
| `CounterAdd 4c P=16` | `rvisor fsync patient` | **289,445** (280,450–294,799) ops/s | 218.0 (213.2–225.0) | 290.0 (281.3–300.6) |
| `CounterAdd 4c P=16` | `rvisor fsync leader` | 288,099 (274,133–297,475) ops/s | 217.4 (212.5–229.8) | 297.6 (287.6–309.8) |
| `CounterAdd 4c P=16` | `rvisor fsync hybrid` | 288,131 (276,934–299,280) ops/s | 219.1 (210.3–226.7) | 296.1 (281.8–313.8) |
| `CounterAdd 4c P=16` | `rvisor fsync relay` | 287,264 (272,841–303,445) ops/s | 219.3 (208.3–231.2) | 292.6 (272.2–325.3) |
| `CounterAdd 4c P=16` | `rvisor fsync thread` | 290,014 (266,343–301,218) ops/s | 216.8 (209.9–227.0) | 292.0 (273.0–415.8) |
| `CounterAdd 4c P=16` | `valkey appendfsync=always` | 181,174 (179,573–189,636) ops/s | 353.4 (335.0–358.7) | 441.8 (418.8–452.2) |
| `DictPut 4c P=1` | `rvisor fsync patient` | **20,677** (19,315–21,422) ops/s | 189.4 (183.0–202.1) | 268.6 (260.6–294.5) |
| `DictPut 4c P=1` | `rvisor fsync leader` | 20,600 (19,727–21,517) ops/s | 190.4 (182.3–197.7) | 267.0 (258.2–280.1) |
| `DictPut 4c P=1` | `rvisor fsync hybrid` | 20,603 (19,959–21,299) ops/s | 190.3 (184.0–196.0) | 271.7 (262.3–280.8) |
| `DictPut 4c P=1` | `rvisor fsync relay` | 20,599 (19,648–21,325) ops/s | 190.5 (183.8–199.4) | 269.1 (258.8–280.9) |
| `DictPut 4c P=1` | `rvisor fsync thread` | 20,242 (19,090–21,460) ops/s | 193.0 (181.1–204.2) | 275.1 (256.6–296.2) |
| `DictPut 4c P=1` | `valkey appendfsync=always` | 15,096 (14,267–15,955) ops/s | 268.1 (256.6–279.2) | 354.1 (337.1–367.3) |
| `DictPut 4c B=64` | `rvisor fsync patient` | **749,694** (720,253–752,863) keys/s | 339.8 (337.4–352.6) | 403.5 (402.0–430.0) |
| `DictPut 4c B=64` | `rvisor fsync leader` | 746,898 (724,071–757,394) keys/s | 342.0 (335.8–351.0) | 408.3 (403.7–421.8) |
| `DictPut 4c B=64` | `rvisor fsync hybrid` | 742,257 (704,319–768,767) keys/s | 342.3 (331.2–358.3) | 411.7 (395.8–465.8) |
| `DictPut 4c B=64` | `rvisor fsync relay` | 746,134 (737,084–769,130) keys/s | 340.9 (331.5–346.6) | 407.9 (393.7–413.4) |
| `DictPut 4c B=64` | `rvisor fsync thread` | 747,408 (726,159–771,719) keys/s | 340.6 (330.0–350.6) | 411.1 (395.3–428.1) |
| `DictPut 4c B=64` | `valkey appendfsync=always` | 568,006 (546,143–584,202) keys/s | 447.5 (434.6–466.0) | 532.0 (518.5–555.3) |
| `Lock 4c` | `rvisor fsync patient` | **10,560** (9,919–11,080) cyc/s | 375.8 (358.3–400.1) | 468.5 (448.7–495.3) |
| `Lock 4c` | `rvisor fsync leader` | 10,598 (10,017–10,833) cyc/s | 374.2 (366.8–398.5) | 473.5 (447.3–496.7) |
| `Lock 4c` | `rvisor fsync hybrid` | 10,458 (9,970–10,876) cyc/s | 380.1 (364.4–396.3) | 471.3 (453.8–513.8) |
| `Lock 4c` | `rvisor fsync relay` | 10,449 (9,785–10,605) cyc/s | 379.6 (370.6–401.6) | 472.7 (465.9–503.8) |
| `Lock 4c` | `rvisor fsync thread` | 9,792 (9,419–10,005) cyc/s | 405.4 (397.2–419.9) | 491.5 (476.3–511.6) |
| `Lock 4c` | `valkey appendfsync=always` | 5,206 (5,028–5,467) cyc/s | 780.2 (726.7–808.1) | 938.0 (911.3–967.4) |
| `CounterAdd 16c P=1` | `rvisor fsync patient` | **51,130** (47,379–54,492) ops/s | 306.4 (287.7–316.9) | 453.9 (429.4–598.7) |
| `CounterAdd 16c P=1` | `rvisor fsync leader` | 50,949 (46,627–53,164) ops/s | 298.7 (284.1–312.9) | 581.1 (545.3–701.9) |
| `CounterAdd 16c P=1` | `rvisor fsync hybrid` | 52,577 (50,868–53,833) ops/s | 297.9 (291.3–307.0) | 445.0 (434.8–475.4) |
| `CounterAdd 16c P=1` | `rvisor fsync relay` | 46,434 (45,076–47,787) ops/s | 308.4 (296.9–318.7) | 766.4 (739.9–777.5) |
| `CounterAdd 16c P=1` | `rvisor fsync thread` | 52,956 (50,975–55,617) ops/s | 297.1 (282.4–307.4) | 437.4 (411.6–471.9) |
| `CounterAdd 16c P=1` | `valkey appendfsync=always` | 55,360 (54,108–56,211) ops/s | 264.1 (257.5–269.7) | 514.3 (508.3–525.1) |
| `CounterAdd 16c P=16` | `rvisor fsync patient` | **628,946** (612,876–647,843) ops/s | 401.4 (390.5–412.3) | 584.5 (570.4–609.9) |
| `CounterAdd 16c P=16` | `rvisor fsync leader` | 621,114 (595,702–636,714) ops/s | 373.8 (363.7–390.7) | 681.4 (647.2–698.9) |
| `CounterAdd 16c P=16` | `rvisor fsync hybrid` | 623,522 (616,207–648,131) ops/s | 404.6 (390.1–411.6) | 587.1 (565.0–616.8) |
| `CounterAdd 16c P=16` | `rvisor fsync relay` | 575,000 (568,310–597,184) ops/s | 387.9 (374.1–391.7) | 890.1 (854.5–959.2) |
| `CounterAdd 16c P=16` | `rvisor fsync thread` | 624,150 (604,963–646,601) ops/s | 407.8 (392.8–422.9) | 573.8 (566.5–603.6) |
| `CounterAdd 16c P=16` | `valkey appendfsync=always` | 459,996 (449,944–469,149) ops/s | 506.2 (494.0–518.6) | 976.8 (953.8–1003.4) |
| `DictPut 16c P=1` | `rvisor fsync patient` | **49,016** (46,862–50,216) ops/s | 320.9 (312.0–336.1) | 474.9 (469.0–500.1) |
| `DictPut 16c P=1` | `rvisor fsync leader` | 48,446 (45,975–49,936) ops/s | 319.9 (310.4–335.6) | 596.9 (558.2–636.9) |
| `DictPut 16c P=1` | `rvisor fsync hybrid` | 49,391 (46,806–50,781) ops/s | 318.8 (310.5–335.6) | 466.3 (452.7–506.2) |
| `DictPut 16c P=1` | `rvisor fsync relay` | 45,103 (43,903–46,248) ops/s | 328.7 (319.6–340.2) | 790.5 (767.5–817.1) |
| `DictPut 16c P=1` | `rvisor fsync thread` | 49,224 (47,403–51,271) ops/s | 319.6 (307.0–331.8) | 470.8 (447.7–487.2) |
| `DictPut 16c P=1` | `valkey appendfsync=always` | 52,406 (50,109–53,152) ops/s | 283.0 (279.0–296.6) | 550.5 (545.2–574.9) |
| `DictPut 16c B=64` | `rvisor fsync patient` | **1,180,473** (1,130,625–1,222,984) keys/s | 871.2 (844.1–910.1) | 1105.0 (1071.3–1168.8) |
| `DictPut 16c B=64` | `rvisor fsync leader` | 1,215,888 (1,183,225–1,240,150) keys/s | 847.4 (834.7–874.7) | 1173.1 (1139.7–1229.3) |
| `DictPut 16c B=64` | `rvisor fsync hybrid` | 1,190,730 (1,122,430–1,204,483) keys/s | 866.8 (857.3–918.8) | 1088.7 (1077.3–1186.3) |
| `DictPut 16c B=64` | `rvisor fsync relay` | 1,235,527 (1,197,563–1,263,167) keys/s | 833.0 (803.0–849.6) | 1292.8 (1278.1–1346.2) |
| `DictPut 16c B=64` | `rvisor fsync thread` | 1,308,732 (1,244,953–1,332,899) keys/s | 768.5 (757.7–803.4) | 1046.2 (1010.8–1194.8) |
| `DictPut 16c B=64` | `valkey appendfsync=always` | 1,423,013 (1,388,927–1,455,307) keys/s | 641.2 (626.1–657.1) | 1249.2 (1221.9–1278.7) |
| `Lock 16c` | `rvisor fsync patient` | **22,364** (21,281–23,249) cyc/s | 710.1 (685.7–746.1) | 879.4 (830.0–931.6) |
| `Lock 16c` | `rvisor fsync leader` | 21,533 (20,598–22,162) cyc/s | 678.5 (667.0–707.4) | 1145.5 (1078.2–1195.9) |
| `Lock 16c` | `rvisor fsync hybrid` | 22,500 (21,499–23,346) cyc/s | 709.6 (683.3–740.3) | 871.1 (852.2–921.1) |
| `Lock 16c` | `rvisor fsync relay` | 19,622 (18,762–19,916) cyc/s | 752.0 (742.0–788.6) | 1509.4 (1456.7–1528.7) |
| `Lock 16c` | `rvisor fsync thread` | 24,774 (22,997–25,209) cyc/s | 641.5 (628.1–693.4) | 799.1 (749.5–845.4) |
| `Lock 16c` | `valkey appendfsync=always` | 17,318 (16,840–17,738) cyc/s | 877.8 (849.7–895.2) | 1317.3 (1275.9–1348.3) |

> *Raw Output — 5-Committer NVMe Trials `0..=5` & `bench_5_commit_counters` (`issue #972`, verbatim): trimmed in #2910 (893 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## Queue put stamp for `QueueStatsV2` (before/after, no regression visible; nothing decided)

`QueueStatsV2` needs the time each queued message was put. Each `QueueEntry` keeps the low 32 bits
of `Clock::now_ms` at put, in the 4 bytes of padding after `attempts` (`size_of::<QueueEntry>()` is
unchanged, asserted by a unit test). A put batch reads the clock once. This measures whether that
read and store show on the Queue rows of the TCP loopback scoreboard.

- Command (one binary per side, built from a clean checkout of each commit, then run alternately,
  8 trials each):
  `cargo test --release -p rvisor-infra-data --test bench -- --ignored --nocapture --test-threads=1`
- Before: `c468eec` (`main`). After: `ba711de` (this change; later commits on the branch touch
  only tests and docs).
- Toolchain: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `release` profile.
- Machine: AMD Ryzen 9 9950X3D (16 cores, 32 threads), Ubuntu 24.04 on WSL2, Linux 6.18. The host
  was shared: load average 71-96 during the run.

| Row (64 B, batch 256) | before min-max (median) | after min-max (median) |
|---|---|---|
| Queue put+get single-reader | 1.68-3.77 M msgs/s (3.32) | 0.85-3.91 M msgs/s (3.54) |
| Queue put+get+ack multi-reader | 1.21-2.48 M msgs/s (1.95) | 0.52-2.22 M msgs/s (1.84) |

Decided: nothing. The spread on each side is wider than any gap between them, so a regression
smaller than that spread can be neither seen nor excluded on this host. The put stamp is kept on
cost grounds: zero bytes per message and one read per put batch of the clock the multi-reader `QueueGet`
already reads for its visibility deadline. An earlier run of 5 trials each at load 106-116 spread
wider still (single-reader 0.52-3.91 M msgs/s across both sides; 2 of its 10 trials stopped at the
scoreboard's Ring threshold assertion before reaching the Queue rows). Before trial 3
below exited 101 because its multi-reader row beat its single-reader row, which the scoreboard
asserts against; its rows are printed before the assertion and are included.

> *Raw Output (Queue rows of each trial): trimmed in #2910 (64 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

### Clock read under the queue lock (1a598e1c vs its parent 40b008ac; no cost visible)

A review found that reading the clock before taking the queue lock lets two concurrent puts land in
queue order with their stamps in the opposite order, so the age could be short by the time between
the read and the lock. `1a598e1c` reads the clock inside `put_batch`/`commit_put_batch` under the
lock. Same command, machine and toolchain as above, binaries built from `40b008ac` (the branch after
merging `main` at `2a775768`) and `1a598e1c`, run alternately, 8 trials each, load average 23-36.

| Row (64 B, batch 256) | `40b008ac` min-max (median) | `1a598e1c` min-max (median) |
|---|---|---|
| Queue put+get single-reader | 0.87-1.80 M msgs/s (1.08) | 1.00-1.22 M msgs/s (1.12) |
| Queue put+get+ack multi-reader | 0.56-2.24 M msgs/s (0.67) | 0.57-0.77 M msgs/s (0.70) |

Decided: the read stays under the lock. The spreads overlap and the medians do not put it lower,
so no cost is visible at this batch size; per request it is one clock read inside the critical
section. `40b008ac` trial 5 exited 101 on the scoreboard's single-reader-beats-multi-reader
assertion after printing its rows, which are included.

> *(Raw output block trimmed in #2910 — 64 lines omitted; settled summary/headline numbers are preserved in this section and full raw logs remain in git history.)*

## WAL Checksum: Slice-by-16 vs the `crc32c` Crate (not settled; waits for a quiet machine)

- **Commit:** `64ac0c3a888391b9ee809169b56002f00f7bec3b`
- **Toolchain, profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile (inherits `release`, `opt-level = 3`), `--features crc-bench`.
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86_64, SSE4.2), 78 GiB RAM, Linux `6.18.58.1-microsoft-standard-WSL2` (virtualized WSL2 guest, shared host). Load average 36-44 on 32 threads during the three runs.
- **Command** (three back-to-back invocations, 16 s each):
  ```sh
  cargo bench -p rvisor-infra-data --features crc-bench --bench crc32c
  ```
- **The two implementations:**
  - `slice-by-16`: `util::crc32c_slice16`, what ships.
  - `crc32c-crate`: `crc32c::crc32c_append` from `crc32c` 0.6.9, which uses SSE4.2 `crc32` on this CPU after run-time detection (arm64: `crc32c` when `crc` is detected; otherwise its own software fallback).
  - The off-by-default `crc-bench` feature makes `crc32c` an optional dependency and makes `util::crc32c_update` choose between the two from `RVISOR_DATA_CRC32C` (`slice-by-16`, the default, or `crc32c-crate`), read once on first use. Without the feature, `crc32c_update` is a re-export of `crc32c_slice16`: no dispatch and no dependency.
- **What it measures:**
  - Part 1: both functions on the same buffer, five alternating 100 ms windows each, median.
  - Part 2: the server binary of the same build, started once per implementation per trial in rotating order, `--durability buffered`, state under `TMPDIR`. One client over TCP loopback appends `B=1024` batches with `durable=true`: the comparator's `RingAppend 4 KiB B=1024 WAL buf` row, and the same at 1 KiB and 64 B. Each trial moves 256 MiB of items (64 batches at 4 KiB, 256 at 1 KiB, 4096 at 64 B) after 2 warm-up batches.
  - `server cpu/batch` is the server's on-CPU time over the timed batches (sum of `/proc/<pid>/task/*/schedstat`) divided by the batch count.
  - `checksum of one batch's items` times one call per item over the batch in-process, for scale.

### Part 1, GB/s (1e9 bytes), min-max of the 3 runs

| bytes | slice-by-16 | `crc32c` crate | ratio within a run |
|---:|---:|---:|---:|
| 64 | 2.72-2.79 | 9.71-10.11 | 3.5-3.6x |
| 1 KiB | 2.72-2.78 | 22.40-22.93 | 8.1-8.3x |
| 4 KiB | 2.67-2.75 | 26.71-28.58 | 10.0-10.4x |
| 64 KiB | 2.51-2.79 | 30.65-35.60 | 12.1-12.8x |
| 4 MiB | 2.60-2.74 | 32.65-34.72 | 12.6-12.7x |

### Part 2, `RingAppend B=1024 WAL buf`, min-max of the 3 trials within each run

| run | items | implementation | msgs/s | batch p50 us | server cpu/batch us | one batch's checksum us |
|---|---|---|---:|---:|---:|---:|
| 1 | 4 KiB | slice-by-16 | 103433-142361 | 7339.3-9089.2 | 6204.0-8484.2 | 1629.8 |
| 1 | 4 KiB | crc32c-crate | 137182-206395 | 4636.7-6073.2 | 4324.1-5339.9 | 165.9 |
| 2 | 4 KiB | slice-by-16 | 139339-163234 | 5935.4-7403.1 | 5603.5-6781.2 | 1830.6 |
| 2 | 4 KiB | crc32c-crate | 129097-256361 | 3909.1-8412.3 | 3593.2-6414.5 | 175.5 |
| 3 | 4 KiB | slice-by-16 | 118363-216475 | 4704.5-8258.0 | 4387.8-7790.4 | 1507.5 |
| 3 | 4 KiB | crc32c-crate | 213865-293440 | 3505.5-4692.3 | 3186.7-4027.8 | 150.2 |
| 1 | 1 KiB | slice-by-16 | 708001-738439 | 1371.0-1420.9 | 1193.1-1226.8 | 397.1 |
| 1 | 1 KiB | crc32c-crate | 890952-972579 | 1048.0-1218.0 | 849.6-928.6 | 54.6 |
| 2 | 1 KiB | slice-by-16 | 380353-800844 | 1299.4-1860.5 | 1100.4-1651.5 | 404.4 |
| 2 | 1 KiB | crc32c-crate | 929619-999126 | 1010.8-1093.6 | 822.8-881.1 | 53.1 |
| 3 | 1 KiB | slice-by-16 | 819470-923715 | 1115.5-1198.7 | 953.5-1099.5 | 386.7 |
| 3 | 1 KiB | crc32c-crate | 1076609-1137585 | 900.7-950.9 | 733.4-781.9 | 45.7 |
| 1 | 64 B | slice-by-16 | 4154166-5437467 | 162.0-242.6 | 138.8-171.8 | 23.5 |
| 1 | 64 B | crc32c-crate | 4500512-6106117 | 138.5-221.7 | 121.1-150.8 | 6.6 |
| 2 | 64 B | slice-by-16 | 3907814-4238145 | 238.2-254.7 | 168.0-180.1 | 23.9 |
| 2 | 64 B | crc32c-crate | 4448823-4974275 | 186.9-232.7 | 136.9-155.5 | 7.9 |
| 3 | 64 B | slice-by-16 | 4430980-4683729 | 214.1-225.4 | 151.8-160.6 | 23.7 |
| 3 | 64 B | crc32c-crate | 4556484-5025339 | 199.4-220.0 | 136.0-151.0 | 8.6 |

- **Spread against gap, within each run:**
  - **1 KiB:** `crc32c-crate` is outside the spread on msgs/s, batch p50 and server CPU in all three runs.
  - **4 KiB (the comparator row):** msgs/s overlaps in all three runs. Batch p50 and server CPU are outside the spread in runs 1 and 3, and overlap in run 2.
  - **64 B:** msgs/s, p50 and CPU are outside the spread in run 2 only. CPU is barely outside in run 3 (151.0 against 151.8 us). Everything else overlaps.
- **Decision:** not settled; the WAL stays on slice-by-16 for now.
  - On this host the 1 KiB end-to-end row is ahead for the `crc32c` crate, with disjoint spreads on msgs/s, p50 and CPU in all three runs.
  - The 4 KiB row, the one the question is about, overlaps on msgs/s.
  - The production decision waits for two things: a re-run of the command on a quiet machine, and a choice of where the `unsafe` lives (see below).
  - The one-batch checksum (1507.5-1830.6 us of slice-by-16 against 150.2-175.5 us at 4 KiB) is the right size to explain the 4 KiB p50 and CPU gaps.
- **Earlier runs:** six runs at load average 100-190 (commits `6d74aecb183bc40ccfd84c00b99fce3ab4af19a2` and `56109b3c917f9e72fb81c73eb0e9777a8d86efd6`, the 4 KiB row only, with server builds swapped by hand) overlapped on every end-to-end metric. They are superseded by this section and their raw output is not reproduced.
- **Where hardware CRC32C could live (rustc 1.100.0, checked with the compiler):**
  - A safe `#[target_feature(enable = "sse4.2")]` function may call `_mm_crc32_u64` without `unsafe`.
  - Calling that function from any function without the feature is `E0133` (needs `unsafe`). That holds after `is_x86_feature_detected!`, and also when the whole build has `-C target-feature=+sse4.2` or `-C target-cpu=x86-64-v2`. rustc: "the sse4.2 target feature being enabled in the build configuration does not remove the requirement to list it in `#[target_feature]`".
  - Such a function does not coerce to a safe `fn` pointer, and `main` may not carry `#[target_feature]`.
  - The same holds on arm64 for `crc` and `__crc32cd`.
  - The workspace sets no `target-cpu` or `rustflags`. `x86_64-unknown-linux-gnu` enables only `fxsr`, `sse` and `sse2`, and the arm64 Linux targets only `neon`.
  - No other dependency computes CRC32C (`crc32fast` is CRC-32/IEEE), and no crate on the unsafe allowlist does.
  - So first-party hardware CRC32C needs one `unsafe` call and belongs in an allowlisted crate. The other route is the `crc32c` crate as a reviewed dependency, with its `unsafe` inside it.
- **Not run:** arm64 and macOS. `crc32c` was type-checked for `aarch64-unknown-linux-musl` here; its build script turned on its arm64 instruction path. `rvisor-infra-data` itself was not built for arm64 here: `ring` needs a cross C compiler that this host lacks.
- **Not built by CI:** CI builds and tests the default configuration only. `crc-bench` is a short-lived measurement switch: the quiet-machine run will either promote the crate path to the default or delete the feature. Check it by hand with these two commands. Both exited 0 on this host at the commit that added this line:
  ```sh
  cargo clippy -p rvisor-infra-data --features crc-bench --all-targets -- -D warnings
  timeout 900 cargo test -p rvisor-infra-data --features crc-bench
  ```
  The test run reported 61 passed and 10 ignored; the 2 ignored beyond the default 8 are the child halves of the cross-implementation test, which runs them itself.

> *(Raw output block trimmed in #2910 — 117 lines omitted; settled summary/headline numbers are preserved in this section and full raw logs remain in git history.)*

## WAL Checksum on a Quiet AWS Machine (Issue #972; decided: adopt `crc32c`)

- **Command:** `cargo bench -p rvisor-infra-data --features crc-bench --bench crc32c` (issue #972).
- **Commit:** `37be950fd55cf98810831fa7669e74081932d4ad` (`origin/main`, includes PR `#492`).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` bench profile.
- **Machine:** 1× AWS `i4i.xlarge` Spot (`us-east-1c`), 4 vCPU Intel Xeon Platinum 8375C @ 2.90 GHz (x86-64 SSE4.2 `crc32`), 32 GiB RAM, 872.6 GiB local NVMe (`ext4 noatime` at `/mnt/nvme`), Linux `7.0.0-1018-aws`.
- **Decision (settles Open Decision 3):** **Adopt `crc32c` unconditionally** in `rvisor-infra-data` and delete the pure-Rust slice-by-16 fallback (follow-up cleanup PR). Every end-to-end buffered-WAL `RingAppend` workload separated cleanly outside the 3-trial min–max spread:
  - **4 KiB, `B=1024`:** `crc32c` **`230,922–240,897`** vs slice-by-16 `162,569–173,103 msgs/s` (**+38–42%**, batch p50 `4.24–4.44 ms` vs `5.89–6.25 ms`, server CPU/batch `3.70–3.86 ms` vs `5.34–5.64 ms`).
  - **1 KiB, `B=1024`:** `crc32c` **`1,175,097–1,199,208`** vs slice-by-16 `750,622–808,953 msgs/s` (**+47–56%**, batch p50 `970–975 us` vs `1,353–1,450 us`).
  - **64 B, `B=1024`:** `crc32c` **`7,584,255–7,670,315`** vs slice-by-16 `6,261,746–6,273,112 msgs/s` (**+21–22%**, batch p50 `129.8–131.0 us` vs `158.5–159.3 us`).
  - **Micro-benchmark (x86-64 SSE4.2):** `6.41–25.84 GB/s` vs `2.56–2.59 GB/s` (**2.5×–10.1×**).

> *Raw Output (`issue #972`, verbatim): trimmed in #2910 (40 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## `RVDT` v1 vs `RVRP` v2 after the parked-durable flush hook (PR #425) — roadmap decision 4, re-measured

**Outcome: stay on `RVDT` v1.** No row was shown level. The long-poll wake leans behind in 28 of 36
same-trial pairs (11 of 12 in the two full runs), and every other row is undecided: balanced or
lopsided pair counts with spreads wider than any gap. The gate is "level on every row", so the decision
follows directly. The readings use the vocabulary of the section above: "loss" for 12 of 12 behind,
"probable small loss" for 11 of 12, "undecided" where the pairs show no direction against the spread.

- **Command:**
  ```sh
  cargo test --release -p rvisor-infra-data --test rvrp_bench -- --ignored --nocapture --test-threads=1
  ```
  run twice back to back (runs A and B, 6 trials each). Runs C and D repeat the long-poll row alone,
  12 trials each: `RVRP_BENCH_CASE=RingFetch RVRP_BENCH_TRIALS=12` with the same command.
- **Commit:** `6164b6547575c88b4c21474c07e03c1a7491a568` (branch `data-rvrp-hook`, clean tree; each log prints it).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0`, `--release` test profile.
- **Machine:** x86-64 AMD Ryzen 9 9950X3D 16C/32T, 78 GiB RAM, Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`. `fdatasync` goes to the WSL2 VHDX, not real NVMe. Shared host: 1-minute load average 42–58 during the four runs (32 logical CPUs), so absolute rates swing by 2–3× between trials and only same-trial pairs are read.
- **What runs:** as in the section above (same clients, same workloads, variant order rotated per trial), with these variants:
  - `RVDT`: the current `DataServer`.
  - `RVRP`: `RvrpServer` + `DataRpcHandler`. Burst-eligible writes flagged `FLAG_DURABLE` on the wire park on the connection thread and are committed together in `flush_durable_batch` at the end of their read chunk (one `dispatch_durable_burst`, one `fdatasync` at best; the 64-write and 4 MiB caps, chunk cuts and one-by-one fallback writes add more), finished there with no thread hop. Any other call on the connection commits them first. Long-poll and other blocking calls still park on the per-connection worker.
  - `RVRP-worker` (durable rows): wire-durable writes park on the worker, the shape the earlier section measured (two hops per wave). It runs in the same trials, so it is the only before/after comparison in this record.
  - `RVRP-inl-fetch` (long-poll row): `RingFetch` runs inline on the connection's event loop, its wait included, so the connection thread wakes from the ring's condition variable itself, as an `RVDT` connection thread does.
  - `RVRP-inline` is dropped: with the hook, a burst no longer needs the event loop blocked per call.
- One change to the parked path besides the hook: the worker now counts a call off its queue before finishing the responder, not after. Before, a client could see the reply, send its next call, and find the finished call still counted as queued, which sent that call to the worker too. `RVRP-worker` carries this change, so it is not byte-for-byte the code of the earlier section.

### Summary (ratio = variant / `RVDT` in the same trial; median = mean of the middle two of 6; "behind" counts pairs in runs A and B)

| Workload | other day: `RVRP` / `RVDT`, `794bc90` | `RVRP-worker` / `RVDT`, A ; B | `RVRP` / `RVDT`, run A | `RVRP` / `RVDT`, run B | `RVRP` behind | Reading |
|---|---|---|---|---|---:|---|
| `DictGet` 64 B, 16c, B=64, mem | med 0.91 / 0.93, behind 9/12 | | 0.60–1.16 (med 0.91) | 0.50–1.12 (med 0.79) | 10/12 | undecided, leaning behind (spread 0.50–1.16; path not touched by this change) |
| `DictGet` 64 B, 1c, P=1, mem | med 0.92 / 0.96, behind 11/12 | | 0.69–1.08 (med 0.98) | 0.72–2.49 (med 0.99) | 6/12 | undecided (spread 0.69–2.49) |
| `RingAppend` 64 B, 1c, B=1024, pipe=8, mem | med 0.94 / 0.99, behind 11/12 | | 0.55–1.09 (med 0.99) | 0.91–1.12 (med 0.96) | 7/12 | undecided (spread 0.55–1.12) |
| `CounterAdd` 16c, P=16, WAL `fdatasync` | med 0.83 / 0.85, behind 11/12 | med 0.74 ; 0.96, behind 10/12 | 0.41–1.25 (med 0.98) | 0.67–1.23 (med 0.82) | 7/12 | undecided (spread 0.41–1.25) |
| `CounterAdd` 16c, P=1, WAL `fdatasync` | med 0.89 / 1.04, behind 9/12 | med 0.89 ; 0.84, behind 8/12 | 0.45–1.91 (med 0.98) | 0.57–1.34 (med 1.00) | 5/12 | undecided (spread 0.45–1.91) |
| `RingFetch` long-poll wake, 1c | med 0.86 / 0.84, behind 12/12 | | 0.42–0.85 (med 0.63) | 0.46–1.14 (med 0.77) | **11/12** (28/36 over A–D) | **probable small loss** |
| `RingFetch` long-poll wake, `RVRP-inl-fetch` | | | 0.68–1.19 (med 0.95) | 0.59–1.79 (med 0.87) | 8/12 (24/36 over A–D) | undecided, leaning behind |

`CounterAdd P=1` run B prints `ahead 4/6`: one trial's two rates are equal at the printed precision and `RVRP` is ahead unrounded.

The "other day" column is the record above, taken at load average 15–25 against 42–58 here. `DictGet 1c P=1` and `RingAppend` moved from 11/12 behind to 6–7/12 with their code path unchanged, so cross-day noise is as large as anything this change could have moved, and that column does not read as before/after. The `RVRP-worker` column, from the same trials, does.

Same-trial pairs between the `RVRP` variants (from the per-trial rates in the raw output):

| Pair | run A | run B | run C | run D |
|---|---|---|---|---|
| `CounterAdd P=16`: `RVRP` (hook) / `RVRP-worker` | ahead 6/6, med 1.20 (1.10–1.33) | ahead 3/6, med 1.06 (0.69–1.30) | | |
| `CounterAdd P=1`: `RVRP` (hook) / `RVRP-worker` | ahead 3/6, med 1.05 (0.79–1.46) | ahead 5/6, med 1.12 (0.69–1.41) | | |
| long-poll: `RVRP-inl-fetch` / `RVRP` | ahead 6/6, med 1.58 (1.02–1.95) | ahead 6/6, med 1.23 (1.00–1.57) | ahead 7/12, med 1.21 (0.66–1.83) | ahead 7/12, med 1.32 (0.56–2.22) |
| long-poll: `RVRP` / `RVDT` | ahead 0/6 | ahead 1/6 | ahead 3/12, med 0.82 (0.51–1.39) | ahead 4/12, med 0.70 (0.38–1.79) |
| long-poll: `RVRP-inl-fetch` / `RVDT` | ahead 3/6 | ahead 1/6 | ahead 4/12, med 0.93 (0.55–1.46) | ahead 4/12, med 0.88 (0.33–2.35) |

Reading it:

- **Hook against the worker shape, same trials:** the hook path was ahead in 9 of 12 `P=16` pairs (0.69–1.33) and 8 of 12 `P=1` pairs (0.69–1.46). Undecided, leaning ahead. Against `RVDT` both durable rows are undecided (behind 7/12 and 5/12, spreads 0.41–1.25 and 0.45–1.91).
- **Long-poll wake, probable small loss:** `RVRP` is behind `RVDT` in 11 of 12 pairs in runs A and B and 28 of 36 over all four runs; p50 wake 75.0–241.8 µs against `RVDT` 54.4–188.1 µs (runs A and B). The path: the parked `RingFetch` waits on the per-connection worker thread; the appender's connection thread notifies the ring; the worker wakes (hop 1), finishes the responder, which queues the reply and wakes the event loop through its `mio` waker (hop 2); the event loop writes the socket. When the append lands before the fetch has reached the worker, the event-loop-to-worker handoff (hop 0) is on the measured path too. `RVDT` pays one wake: its connection thread waits on the ring itself and writes its own reply.
- **Inline fetch:** `RVRP-inl-fetch` (no worker, the event loop waits) was ahead of parked `RVRP` in 26 of 36 pairs (12 of 12 in runs A and B), and behind `RVDT` in 24 of 36 (medians 0.87–0.95; p50 58.8–197.7 µs): undecided against `RVDT`, leaning behind. Where the rest of the gap goes was not located; nothing here separates the event loop's own per-wake cost from noise at this load.
- **Not explained:** why `DictGet 16c B=64` leans behind (10/12); this change does not touch the inline hot path except for one empty-vector check per call.
- **Not verified here:** bare-metal NVMe `fdatasync`, an idle host, arm64, TLS, Unix sockets (TCP loopback only), more than 16 connections, and `rvisor-rpc`'s unshipped direct-socket-write experiment (issue #321, ask 2) on this row.

> *Raw output, run A (`6164b65`, first): trimmed in #2910 (114 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw output, run B (`6164b65`, back to back): trimmed in #2910 (114 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw output, run C (`6164b65`, `RVRP_BENCH_CASE=RingFetch RVRP_BENCH_TRIALS=12`): trimmed in #2910 (54 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw output, run D (`6164b65`, `RVRP_BENCH_CASE=RingFetch RVRP_BENCH_TRIALS=12`, back to back): trimmed in #2910 (54 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## Single Raft Group vs Sharded Multi-Raft (1 vs 16 Shards) — roadmap open decision 5

- **Commit:** `7dc3e1b7942cc079278f0fd0f0e9e970b2288213`
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` (`opt-level = 3`)
- **Machine:** x86-64 AMD Ryzen 9 9950X3D (16C/32T), 78 GiB RAM, Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`. `fdatasync` lands on a single shared WSL2 VHDX, not real NVMe. Shared host; 1-minute load average `6.93` at start and `16.11` at end (32 logical CPUs).
- **Command:**
  ```sh
  ulimit -n 16384 && cargo test --release -p rvisor-infra-data --test multiraft_bench bench_multiraft_1_vs_16_shards_durable -- --ignored --nocapture --test-threads=1
  ```
- **What it measures:** 1 three-node Raft group vs 16 independent three-node Raft groups (48 Raft nodes + 48 `DataServer` TCP listeners in-process on `127.0.0.1:0`), every node running `WalDurability::Fdatasync` in a fresh temp directory per cell. Sixteen concurrent client threads each own one object (`shard = client_id % shards`) and issue durable `P=1` writes (`DictPut` with distinct 16 B keys + 64 B values, and `CounterAdd 1`) for 2 s after 200 ms warm-up. Four trials in one invocation, alternating `(1, 16)` on odd trials and `(16, 1)` on even trials.

### Summary (4 trials, min-max; ratio = 16-shard / 1-shard within the same trial)

| workload | shards | ops/s (min-max) | p50 us (min-max) | p99 us (min-max) | ratio (16s/1s) min-max (med) | errors |
|---|---:|---:|---:|---:|---:|---:|
| DictPut 16c P=1 durable | 1 | 2196-3772 | 4103-5960 | 6774-20196 | 1.00x | 0 |
| DictPut 16c P=1 durable | 16 | 3839-4315 | 3589-3656 | 5646-10328 | 1.12-1.84 (1.56x) | 0 |
| CounterAdd 16c P=1 durable | 1 | 3160-4791 | 3444-4353 | 5288-16073 | 1.00x | 0 |
| CounterAdd 16c P=1 durable | 16 | 3855-4370 | 3595-3654 | 5554-9186 | 0.91-1.22 (1.14x) | 0 |

### Process footprint (`/proc/self/status` sampled before and after starting each topology)

| workload | shards | VmRSS KiB (min-max) | VmRSS delta KiB | Threads (min-max) | Threads delta |
|---|---:|---:|---:|---:|---:|
| DictPut 16c P=1 durable | 1 | 4924-145648 | +76..+1752 | 27-29 | +25..+27 |
| DictPut 16c P=1 durable | 16 | 22772-136532 | +3760..+7836 | 402-410 | +400..+408 |
| CounterAdd 16c P=1 durable | 1 | 41792-158140 | +64..+132 | 27-29 | +25..+27 |
| CounterAdd 16c P=1 durable | 16 | 57504-158776 | +3756..+5340 | 402-406 | +400..+404 |

### Reading it (not yet settled for multi-host production)

- **`DictPut 16c P=1 durable`:** 16 shards wins in all 4 trials outside the spread (`3839-4315` vs `2196-3772 ops/s`, same-trial ratio `1.12x-1.84x`, median `1.56x`), with lower and tighter latency (`p50 3.59-3.66 ms` vs `4.10-5.96 ms`, `p99 5.65-10.33 ms` vs `6.77-20.20 ms`).
- **`CounterAdd 16c P=1 durable`:** spreads overlap (`3855-4370` vs `3160-4791 ops/s`, same-trial ratio `0.91x-1.22x`, median `1.14x`, 3/4 trials >= 1.10x and trial 4 at 0.91x). Nothing is decided here on this host.
- **Why scaling is sub-linear on this host:** in 1-shard mode, Raft group-commits up to 16 concurrent client proposals into one 3-node `fdatasync` round; in 16-shard mode, each shard has 1 client (`P=1`), issuing up to 16 independent 3-node `fdatasync` rounds concurrently against the **same single WSL2 VHDX**. Zero redirects and zero errors occurred across all 16 cells.
- **Resource cost:** each 3-node Raft group + `DataServer`s adds ~25 threads (`+25..+27` for 1 shard vs `+400..+408` for 16 shards) and ~3.8–7.8 MiB startup RSS for 16 shards (cumulative `VmRSS` grows across sequential cells as the allocator retains freed arenas). Running 16 in-process shards requires raising the default soft `RLIMIT_NOFILE=1024` (e.g., `ulimit -n 16384`).
- **Not verified here:** a rented 3-host NVMe cluster with independent local NVMe devices and real cross-host network RTT is required to make the final Roadmap Open Decision 5 call on single Raft group vs sharded Multi-Raft.

> *Raw output (`7dc3e1b7`): trimmed in #2910 (27 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## Single Raft Group vs Sharded Multi-Raft on Real NVMe (Issue #972; decided: single Raft group per region)

- **Command:** `ulimit -n 16384 && cargo test --release -p rvisor-infra-data --test multiraft_bench bench_multiraft_1_vs_16_shards_durable -- --ignored --nocapture --test-threads=1` (issue #972).
- **Commit:** `37be950fd55cf98810831fa7669e74081932d4ad` (`origin/main`, includes PR `#644`).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` test profile.
- **Machine:** 1× AWS `i4i.xlarge` Spot (`us-east-1c`), 4 vCPU Intel Xeon Platinum 8375C @ 2.90 GHz, 32 GiB RAM, 872.6 GiB local NVMe (`ext4 noatime` at `/mnt/nvme`, `TMPDIR=/mnt/nvme/tmp`), Linux `7.0.0-1018-aws`.
- **Decision (settles Open Decision 4 and closes P2.8):** **Keep a single Raft group per region; do not add Multi-Raft sharding.** On real NVMe, 1 shard beats 16 shards cleanly outside the 4-trial spread by **2.5×–2.8×** on both workloads (`ratio 16s/1s = 0.39–0.40×` on `DictPut`, `0.36×` on `CounterAdd`) while using **15× fewer OS threads** (`27` vs `402–404` threads):
  - **`DictPut 16c P=1 durable`:** 1 shard **`28,611–29,255 ops/s`** (`p50 523–531 us`, `p99 956–1,135 us`) vs 16 shards `11,429–11,475 ops/s` (`p50 1,382–1,390 us`, `p99 2,087–2,106 us`).
  - **`CounterAdd 16c P=1 durable`:** 1 shard **`33,224–33,664 ops/s`** (`p50 467–473 us`, `p99 674–691 us`) vs 16 shards `12,021–12,143 ops/s` (`p50 1,315–1,329 us`, `p99 1,871–1,923 us`).
  - **Why:** Splitting 16 concurrent writers across 16 independent Raft groups fragments group-commit batching into 16× concurrent per-shard `fdatasync` calls on the same NVMe device instead of coalescing all 16 writers into a single Raft log sync. (On WSL2's virtualized VHDX earlier, serialized ~1.5 ms host flushes hid that advantage.)

> *Raw Output (`issue #972`, verbatim): trimmed in #2910 (49 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## `RVDT` v1 vs `RVRP` v2: 64–1024 Connection Scaling & Long-Poll Wake Diagnosis (Open Decision 4 + Step 7)

**Decision: stay on `RVDT` v1; keep the direct `AsyncRingWaiter` optimization in `src/rpc.rs`.**
1. **High-fanout scaling (64 / 256 / 1024 connections):** Both `DataServer` (`RVDT`) and `RvrpServer` (`RVRP`) spawn `N + 2` OS threads (`+66`, `+258`, `+1026`), because `RvrpServer` currently runs one `rvrpc-srv-conn` thread + one `mio::Poll` (epoll fd + eventfd waker = 3 server fds/conn vs `RVDT`'s 2 server fds/conn) per accepted connection rather than a shared N-to-M reactor. `RVDT` wins **12 of 12** same-trial pairs across 64, 256, and 1024 connections (median `RVRP / RVDT` 0.91 at 64c, 0.89 at 256c, 0.86 at 1024c; 10–18 µs lower p50). `RVRP` uses ~86 MiB less `VmRSS` at 1024 connections (+159.1–161.1 MiB vs `RVDT` +246.0–249.0 MiB, peak ~204–206 MiB vs ~291–293 MiB) because `RVDT`'s `handle_connection` allocates 256 KiB `BufReader` + 256 KiB `BufWriter` per connection vs `RvrpServer`'s 64 KiB `read_buf` + 64 KiB `OutBuf` + 16 KiB `reply_slab`.
2. **Long-poll `RingFetch` wake diagnosis + `AsyncRingWaiter` fix:** Fine-grained stage timestamps located both parts of the PR #512 gap:
   - **Worker-hop cost (~38 µs in `parked-sync`):** Previously (`RVRP-wk-fetch`), `RingFetch` always parked on a per-connection `ConnWorker` thread, paying `RingObject::cv` -> worker wake (32.4 µs) **plus** `UnaryResponder::finish` / `eventfd` `waker.wake()` (19.4 µs) -> `epoll_wait` -> `drive_write` (65.8 µs). In the back-to-back `racing` benchmark shape, only 82/1500 fetches even parked in `RingObject::cv` because the event-loop-to-worker handoff lost the race to `RingAppend`, yet every call still paid the worker-to-event-loop wake.
   - **Fix inside `rvisor-infra-data` (`AsyncRingWaiter` + `AsyncGate`):** `DataRpcHandler` now checks `RingObject::try_fetch_or_register_waiter` inline (returning `Ready` immediately when data is present) and otherwise registers an `AsyncRingWaiter` directly on `RingObject` without spawning a `ConnWorker`. `RingObject::append_batch` encodes ready inline entries and completes the `UnaryResponder` directly on the producer thread (`notify->woke` drops from 32.4 µs to 0.1 µs). Across 12 same-trial pairs (2 × 6 trials), `RVRP` beats `RVRP-wk-fetch` **12/12** (median ratio vs `RVDT` rises from **0.86 / 0.83** to **0.96 / 0.95**), matching blocking `RVRP-inl-fetch` (**0.97 / 0.94**) while staying non-blocking, cancellable (`CancelStream` and `FRAME_CANCEL`), and preserving per-connection arrival order (`AsyncGate`).
   - **Irreducible remaining `RvrpServer` cost (~4–5%, ~5–10 µs):** `RVRP` still trails `RVDT` in 10 of 12 same-trial pairs (median 0.95–0.96). Stage timestamps attribute this to `rvisor-rpc::RvrpServer`: +4.1–4.3 µs on inbound `send -> app_in` (`epoll_wait` + `drive_read_bounded` issuing `read` + extra `read(WouldBlock)` vs `RVDT`'s single blocking `read()`) and +1–5 µs on outbound wake+write (`eventfd` `waker.wake()` + `epoll_wait` + `shared.inner` mutex locks + `reply_slab`/`OutBuf` copy vs `RVDT`'s `Condvar` wake + direct `write()`).

- **Commands:**
  ```sh
  ulimit -n 16384
  RVRP_BENCH_TRIALS=4 cargo test --release -p rvisor-infra-data --test rvrp_bench rvdt_vs_rvrp_fanout_scaling -- --ignored --nocapture --test-threads=1
  cargo test --release -p rvisor-infra-data --test rvrp_bench rvdt_vs_rvrp_longpoll_stages -- --ignored --nocapture --test-threads=1
  RVRP_BENCH_CASE=RingFetch RVRP_BENCH_TRIALS=6 cargo test --release -p rvisor-infra-data --test rvrp_bench rvdt_vs_rvrp_same_run -- --ignored --nocapture --test-threads=1
  ```
  (The third command was run twice back to back, runs A and B.)
- **Commit:** `641d4cdcd26e0cd2d242e638e3878c7410236602` (branch `data-rvrp-fanout`, clean tree; printed in each log).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0`, `--release` test profile.
- **Machine:** x86-64 AMD Ryzen 9 9950X3D 16C/32T, 78 GiB RAM, Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`. Shared host: 1-minute load average 12.40 (start), 10.71 (mid), 9.67 (end) on 32 logical CPUs.
- **Not verified here:** bare-metal Linux, arm64, TLS, Unix sockets, or >1024 connections. In-process `VmRSS` deltas reflect glibc arena retention across trials in the same process (first trial delta is higher than later trials; both before->peak and delta are reported).

### Summary: High-Fanout Connection Scaling (4 trials per tier, alternating `RVDT`/`RVRP` order)

| Connections | `RVDT` ops/s (p50 µs) | `RVRP` ops/s (p50 µs) | `RVRP / RVDT` (ahead) | `RVDT` RSS delta / peak | `RVRP` RSS delta / peak | Threads delta (`RVDT` / `RVRP`) |
|---:|---|---|---|---:|---:|---:|
| 64 | 132,224–134,243 (115.4–116.3) | 115,006–122,978 (126.3–128.9) | 0.86–0.93, med 0.91 (0/4) | +8.4–18.8 / 22.0–25.9 MiB | +8.4–9.8 / 23.0–25.6 MiB | +66 / +66 |
| 256 | 132,012–141,897 (111.8–117.4) | 115,363–123,234 (124.8–131.6) | 0.82–0.92, med 0.89 (0/4) | +33.8–59.4 / 76.6–79.4 MiB | +33.8–38.7 / 78.1–79.3 MiB | +258 / +258 |
| 1024 | 124,778–143,742 (112.0–120.0) | 106,778–116,251 (131.2–135.1) | 0.81–0.87, med 0.86 (0/4) | +246.0–249.0 / 290.3–293.2 MiB | +159.1–161.1 / 204.0–206.1 MiB | +1026 / +1026 |

### Summary: Long-Poll `RingFetch` Stage Breakdown (`parked-sync`, 1500/1500 parked, p50 / p99 µs)

| Variant | `send->app_in` | `app_in->notify` | `notify->woke` | `woke->enc` | `enc->disp` | `disp->recv` | Total (`send->cons_recv`) |
|---|---:|---:|---:|---:|---:|---:|---:|
| `RVDT` | 47.2 / 91.9 | 0.3 / 4.7 | 32.3 / 67.1 | 1.2 / 2.6 | 31.9 / 52.8 | 16.3 / 47.2 | **131.6 / 217.9** |
| `RVRP` (direct `AsyncRingWaiter`) | 51.5 / 93.4 | 0.3 / 0.4 | **0.1 / 0.4** | 0.3 / 0.6 | 18.9 / 39.4 | 63.4 / 102.4 | **137.1 / 208.8** |
| `RVRP-wk-fetch` (before: `ConnWorker`) | 52.8 / 89.9 | 0.2 / 0.4 | 32.4 / 60.0 | 1.4 / 2.7 | 19.4 / 38.0 | 65.8 / 118.9 | **174.9 / 264.5** |
| `RVRP-inl-fetch` (blocking event loop) | 51.3 / 82.4 | 0.3 / 4.7 | 32.2 / 57.4 | 1.3 / 2.7 | 0.1 / 0.5 | 48.9 / 77.9 | **136.2 / 191.4** |

### Summary: Long-Poll `RingFetch` Same-Run Before vs After (2 × 6 trials = 12 trials)

| Variant | Run A wakes/s (`ratio` vs `RVDT`, ahead) | Run B wakes/s (`ratio` vs `RVDT`, ahead) | Combined ahead vs `RVDT` | `RVRP` ahead vs `RVRP-wk-fetch` |
|---|---|---|---|---|
| `RVDT` | 6,010–6,900 | 5,464–7,734 | — | — |
| `RVRP` (direct `AsyncRingWaiter`) | 6,030–6,304 (0.89–1.00, med **0.96**, 1/6) | 5,758–6,104 (0.74–1.08, med **0.95**, 1/6) | 2/12 | **12/12** |
| `RVRP-wk-fetch` (before) | 5,166–5,793 (0.77–0.89, med 0.86, 0/6) | 4,955–5,470 (0.70–0.97, med 0.83, 0/6) | 0/12 | — |
| `RVRP-inl-fetch` (blocking) | 5,817–6,558 (0.88–1.01, med 0.97, 1/6) | 5,395–6,250 (0.81–1.00, med 0.94, 0/6) | 1/12 | — |

> *Raw output (`641d4cdc`): trimmed in #2910 (71 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## `RVDT` v1 Plaintext TCP vs mTLS 1.3 (`rvisor-infra-svid`) — Phase 2 Step 4

**Decision: stay on `RVDT` v1 with single-owner `BufferedConn` (no `try_clone()`).** Adding internal mTLS 1.3 (`rustls` + `rvisor-infra-svid` Ed25519 X.509-SVID + `PeerPolicy`, session resumption disabled so every connection verifies the live trust bundle) costs **~7–14% throughput** on small and pipelined in-memory RPCs (median `mTLS / Plain` **0.86–0.93×**, ~1.9–2.4M ops/s on 16c P=16 `DictGet` and ~1.8–2.1M ops/s on 16c P=16 `CounterAdd`) and **~20%** on AEAD-heavy 64 KiB `RingAppend` batches (median **0.80×**, ~482–530k msgs/s ≈ 482–530 MiB/s on 1 core). At 256–1,024 concurrent connections, steady-state `DictGet` throughput stays within **0.90–0.92×** median of plaintext, full mutual TLS 1.3 + Ed25519 SVID handshake adds ~0.4–1.0 ms median connect+ping latency, and `VmRSS` delta rises by ~30–50 KiB per connection (both client and server TLS state in-process). Replacing split `BufReader`/`BufWriter` + `try_clone()` with single-owner `BufferedConn` also halves server socket fd usage (1 fd/conn instead of 2) while preserving B1 complete-frame-gated pipelined flush coalescing over TLS 1.3. This does **not** shift the `RVDT` vs `RvrpServer` decision.

- **Command:**
  ```sh
  ulimit -n 16384 && timeout 300 cargo test --release -p rvisor-infra-data --test mtls_bench -- --ignored --nocapture --test-threads=1
  ```
- **Commit:** `data-p24-mtls-svid` (stacked on `61b3782c` / PR #921).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` test profile.
- **Machine:** x86-64 AMD Ryzen 9 9950X3D 16C/32T, 78 GiB RAM, Linux `6.18.58.1-microsoft-standard-WSL2`. Shared host: 1-minute load average 7.95 at start (32 logical CPUs).
- **What runs:** both variants in-process on `127.0.0.1:0` over identical fresh in-memory `DataService`s, alternating `Plain` / `mTLS1.3` order across 3 trials (150 ms warmup, 1 s measurement window per variant).
- **Not verified here:** bare-metal Linux, arm64, multi-host NICs, or >1,024 concurrent connections. In-process `VmRSS` deltas reflect glibc arena retention across trials in the same process and include both client and server TLS state.

### Summary: Workloads (3 trials, alternating `Plain` / `mTLS1.3` order)

| Workload | `Plain` min–max | `mTLS1.3` min–max | `mTLS1.3 / Plain` (median) |
|---|---:|---:|---|
| `DictGet 64B 1c P=1 mem` (ops/s) | 12,750–49,211 | 11,687–37,672 | 0.77–1.18 (med **0.92**) |
| `DictGet 64B 1c P=16 mem` (ops/s) | 171,166–197,056 | 148,931–178,689 | 0.87–0.91 (med **0.87**) |
| `DictGet 64B 16c P=1 mem` (ops/s) | 147,904–682,338 | 127,015–259,685 | 0.38–0.94 (med **0.86**) |
| `DictGet 64B 16c P=16 mem` (ops/s) | 2,108,661–2,153,598 | 1,916,971–2,392,086 | 0.89–1.12 (med **0.93**) |
| `CounterAdd 16c P=16 mem` (ops/s) | 2,055,712–2,246,727 | 1,846,012–2,139,298 | 0.90–0.95 (med **0.90**) |
| `RingAppend 1024B 1c B=64 mem` (msgs/s) | 600,050–817,985 | 482,335–530,001 | 0.65–0.80 (med **0.80**) |

### Summary: Connection Scaling (3 trials per tier, 16 active workers round-robin `DictGet 64B`)

| Connections | `Plain` ops/s (conn+ping p50) | `mTLS1.3` ops/s (conn+ping p50) | `mTLS1.3 / Plain` (median) | `Plain` RSS delta | `mTLS1.3` RSS delta | Threads delta |
|---:|---|---|---|---:|---:|---:|
| 64 | 129,349–168,203 (1.30–9.44 ms) | 138,085–362,183 (1.59–7.10 ms) | 1.07–2.40 (med 1.46; WSL2 jitter) | +6.4–14.6 MiB | +7.9–16.0 MiB | +82 |
| 256 | 130,684–196,937 (1.25–3.23 ms) | 117,155–120,157 (1.58–1.92 ms) | 0.61–0.91 (med **0.90**) | +18.1–39.5 MiB | +32.4–42.2 MiB | +274 |
| 1024 | 112,293–130,188 (1.24–1.46 ms) | 116,305–171,833 (1.62–2.48 ms) | 0.89–1.53 (med **0.92**) | +107.6–153.4 MiB | +123.4–204.3 MiB | +1042 |

> *Raw output: trimmed in #2910 (78 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## 3-Node Raft Plaintext vs Full mTLS 1.3 (`DataRaftPeerMtlsConfig` + `RVDT` mTLS) — Phase 3 / Issue #1180

**Observation: enabling mTLS 1.3 on BOTH Raft peer links (`DataRaftPeerMtlsConfig` / `rvisor-infra-log::raft::RaftPeerMtlsConfig`) and `RVDT` client listeners (`DataServer::bind_tcp_tls`) adds negligible overhead on replicated Raft writes (`1.003×` on `DictPut`, `0.988×` on `RingAppend B=64`, within trial spread) and ~10% on leader-local sound-lease reads (`0.901×` on `DictGet`, p50 `109.9 µs` → `119.7 µs`, matching the single-node `RVDT` mTLS baseline above).** Persistent `TCP_NODELAY` TLS 1.3 peer connections amortize the Ed25519 X.509-SVID handshake across the lifetime of the Raft peer link, so steady-state `AppendEntries` replication cost is dominated by Raft consensus/framing rather than TLS 1.3 AEAD.

- **Command:**
  ```sh
  timeout 300 cargo test --release -p rvisor-infra-data --test raft_peer_mtls bench_raft_3node_plaintext_vs_full_mtls -- --ignored --nocapture --test-threads=1
  ```
- **Commit:** `data-raft-peer-mtls` (stacked on control PR #1225 `c9443a1b`).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` test profile.
- **Machine:** x86-64 AMD Ryzen 9 9950X3D 16C/32T, 78 GiB RAM, Linux `6.18.58.1-microsoft-standard-WSL2`.
- **What runs:** 3-node `rvisor-infra-data` Raft cluster on `127.0.0.1:0` with `WalDurability::InMemory` (isolating Raft + TLS 1.3 CPU overhead from WSL2 VHDX `fdatasync` variance) and `lease_reads = true`, alternating `Plain` / `FullMtls` order across 3 trials (200 ms warmup, 1 s measurement window per workload).
- **Not verified here:** bare-metal Linux, arm64, multi-host NICs, or `WalDurability::Fdatasync` on NVMe.

### Summary (median [min–max] across 3 rotated trials)

| Workload | `Plain` median [min–max] | `FullMtls` median [min–max] | `mTLS / Plain` | p50 Plain / mTLS (µs) | p99 Plain / mTLS (µs) |
|---|---:|---:|---:|---:|---:|
| `DictPut 64B 16c P=1` (ops/s) | 3,100 [2,819–3,198] | 3,110 [3,077–3,145] | **1.003×** | 5,145.9 / 5,136.1 | 5,569.7 / 5,477.1 |
| `DictGet 64B 16c P=1 (lease)` (ops/s) | 149,591 [144,985–171,083] | 134,826 [132,795–174,694] | **0.901×** | 109.9 / 119.7 | 168.3 / 176.8 |
| `RingAppend 64B B=64 16c` (msgs/s) | 191,027 [176,293–191,429] | 188,671 [184,285–192,797] | **0.988×** | 5,331.8 / 5,397.4 | 6,474.3 / 5,886.1 |

> *Raw output (`data-raft-peer-mtls`, verbatim): trimmed in #2910 (26 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## Queue message maximum wait: cost for queues that do not use it, and for those that do (#1384; about 1.5% on the multi-reader row when unused, a few percent when used; accepted)

`QueuePut` may carry `max_wait_ms` (`WIRE_PROTOCOL.md`, Queue). The wait is per message because a caller's cold-start budget is per call; a per-queue wait was not built, so this section measures what the per-message form costs, not a choice between the two.

- **Commands**, from the repository root, at each commit:
  ```sh
  cargo test --release -p rvisor-infra-data --test bench bench_tcp_loopback_scoreboard -- --ignored --nocapture --test-threads=1
  cargo test --release -p rvisor-infra-data --test bench bench_queue_max_wait -- --ignored --nocapture --test-threads=1
  ```
  The runs below executed the test binary those commands build, directly, with the same arguments after the `--`, so that no `cargo` start-up sat between the two sides of a pair.
- **Commits:** change `3379f96c` (the pull request for #1384 as reviewed) against its parent `02015d80` on `main`. Each was built in its own checkout on the same machine. `bench_queue_max_wait` exists only at the change.
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` test profile.
- **Machine:** x86-64, 64 vCPU `Intel(R) Xeon(R) Platinum 8488C`, 248 GiB RAM, Linux `7.0.0-1014-aws`. A shared, virtualised host with other builds running: the 1-minute load average at the start and end of each set is given with it. Not bare metal, not quiet.
- **Entry size:** `size_of::<QueueEntry>()` is 64 bytes at the change and 56 at the parent (`expire_at_ms: u64` is stored in the entry).

### Unused: the existing queue rows, change against parent

Pairs alternate which side runs first. Two sets of 30 and 30 pairs were run back to back. The scoreboard asserts that its single-reader row beats its multi-reader row; on this host that fails now and then at either commit (three of the parent's 60 runs here, none of the change's), after both rows are printed, and the runs ignore it.

| Set | Pairs | Load avg (start, end) | Row | Parent median [q1, q3] msgs/s | Change median [q1, q3] msgs/s | Same-pair change / parent: median [q1, q3] (min, max) | Change faster in |
|---|---:|---|---|---:|---:|---|---:|
| 1 | 30 | 6.75, 4.25 | put+get single-reader (64 B, batch 256) | 2,751,436 [2,543,325, 2,994,712] | 2,770,800 [2,657,874, 2,946,231] | 1.011 [0.978, 1.057] (0.781, 2.438) | 16/30 |
| 1 | 30 | 6.75, 4.25 | put+get+ack multi-reader (64 B, batch 256) | 1,932,522 [1,903,095, 1,954,861] | 1,911,757 [1,878,723, 1,916,720] | 0.986 [0.969, 0.996] (0.241, 1.350) | 7/30 |
| 2 | 30 | 4.25, 6.50 | put+get single-reader (64 B, batch 256) | 2,812,188 [2,573,074, 2,949,164] | 2,752,366 [2,641,627, 2,920,599] | 1.010 [0.936, 1.052] (0.821, 5.357) | 16/30 |
| 2 | 30 | 4.25, 6.50 | put+get+ack multi-reader (64 B, batch 256) | 1,943,369 [1,908,125, 1,958,502] | 1,905,650 [1,876,115, 1,929,713] | 0.985 [0.961, 0.999] (0.924, 4.077) | 8/30 |

- **Reading.** The multi-reader row is slower with the change in both sets: median same-pair ratios of 0.986 and 0.985, the interquartile range below 1.0 in both, and the change faster in 7 and 8 of 30 pairs. That is a cost of about 1.5% for a queue that never uses a wait. The single-reader row shows none: medians of 1.011 and 1.010 with 1.0 inside the interquartile range, and the change faster in 16 of 30 pairs in both sets.
- **Decided:** the per-message wait goes in with this cost. #1384 needs the wait per message, and about 1.5% on one row is accepted for it. Nothing here compares it with another way of storing the expiry time, so this does not say the cost is as low as it could be.
- **Not settled:** where the multi-reader cost comes from (the 8 bytes per entry, or the checks on the get and ack paths). Earlier revisions of this section measured earlier commits of the pull request against another parent; those runs are not comparable with these and are not repeated here.

### Used: `bench_queue_max_wait` at the change (9 runs, after set 2; load average 6.50 before and 6.12 after)

Case (a) puts with no wait, case (b) gives every put a wait of one hour that never expires during the run, case (c) fills a queue with 102,400 messages in interleaved batches of 128, of which 76,800 expire at deadlines staggered across the drain: the clock is a manual one, advanced 10 ms before each of the 100 gets.

| Case | Row | Median [min, max] msgs/s | (b) / (a) in the same run: median [min, max] | (b) faster in |
|---|---|---:|---|---:|
| (a) no wait | put+get single-reader | 3,036,023 [2,354,511, 3,112,466] | | |
| (b) unexpired wait | put+get single-reader | 2,879,030 [2,525,977, 2,911,961] | 0.942 [0.818, 1.223] | 3/9 |
| (a) no wait | put+get+ack multi-reader | 1,924,944 [1,872,467, 1,944,473] | | |
| (b) unexpired wait | put+get+ack multi-reader | 1,871,107 [1,515,981, 1,906,993] | 0.973 [0.810, 1.008] | 1/9 |
| (c) 75% expiring | put | 2,689,174 [1,037,849, 2,741,306] | | |
| (c) 75% expiring | drain, over all messages put | 2,729,201 [2,494,507, 4,206,479] | | |
| (c) 75% expiring | drain, over the 25,600 delivered | 682,300 [623,627, 1,051,620] | | |

- **Reading.** With a wait on every put, (b) is slower than (a) in 6 of 9 runs on the single-reader row and in 8 of 9 on the multi-reader row, with median ratios of 0.942 and 0.973. So using waits costs a few percent on these rows; single runs range from 0.81 to 1.22, so the size is not settled. Within a run (a) always executes before (b); the order was not varied. Case (c) has no comparison: it shows the drain of a mostly expiring queue completing at these rates and says nothing about what another removal scheme would cost.
- **Not measured:** durable or Raft-replicated queues with waits, arm64, a quiet or bare-metal machine, several consumers on one expiring queue.

> *Raw output, set 1 (30 pairs; `change` is `3379f96c`, `base` is `02015d80`): trimmed in #2910 (184 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw output, set 2 (30 pairs; `change` is `3379f96c`, `base` is `02015d80`): trimmed in #2910 (183 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw output, `bench_queue_max_wait` at `3379f96c` (9 runs): trimmed in #2910 (46 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## `DictScan` (`0x0309`) lazy ordered key index vs full-pass scan under `RwLock` and in-process models (#1580)

- **Commands:**
  - Indexed service (3 runs):
    ```sh
    cargo bench -p rvisor-infra-data --bench dict_scan
    ```
  - Smoke run at small size:
    ```sh
    DICT_SCAN_BENCH_KEYS=10000 DICT_SCAN_BENCH_PAGES=20 DICT_SCAN_BENCH_WRITER_SECS=1 cargo bench -p rvisor-infra-data --bench dict_scan
    ```
  - Back-to-back alternating comparison (2 pairs: `b9c1be13` full-pass binary built in `bench` profile and copied to `target/dict_scan_b9c1be13` before edits, alternated against this tree's `bench`-profile binary copied to `target/dict_scan_indexed`, without `git stash`):
    ```sh
    ./target/dict_scan_b9c1be13 && ./target/dict_scan_indexed && ./target/dict_scan_b9c1be13 && ./target/dict_scan_indexed
    ```
- **Commits:**
  - Full-pass design: `b9c1be13`
  - Lazy ordered key index design: `0c3d0bf0` (the tree that ran was this commit's, before it was committed). Changed after these runs, and run once more at the end of this entry (not part of the ranges): the branch was rebased over #1717 (one role check per request), the out-of-lock build is attempted once instead of three times before the build under the write lock, the unreachable per-page cap on keys examined is gone, and the time of the last scan is kept with `fetch_max`.
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` (`release` optimised) profile.
- **Machine:** Linux `7.0.0-1014-aws`, x86-64, Intel Xeon Platinum 8488C (32 cores / 64 logical CPUs), 247 GiB RAM. Shared host with concurrent background load; 1-minute load average ranged from `8.82` to `10.61` across the 3 standalone indexed runs and `7.36` to `10.35` across the 2 alternating back-to-back pairs.
- **What runs:** standalone `DataServer` + `DataService::in_memory()` (no Raft, equivalent to `--durability memory`) over loopback TCP (`127.0.0.1:0`), seeded with 1,000,000 keys (24-byte keys across 4 prefixes, 64-byte inline values). `limit = 200`, `preview_bytes = 4096`, 200 measured pages per cursor bucket after 5 warmup pages, 4 writer threads over 5 s windows. Phase 4 measures bulk loading 1,000,000 shuffled new keys in 1,000-key batches with no index vs with a warm index, plus a cold build with no writers. Phase 5 measures in-process data-structure models (`HashMap` alone, `HashMap` + `BTreeSet<Vec<u8>>`, `BTreeMap` alone; the maps use the service's `FastBuildHasher`, and the model's set holds `Vec<u8>` keys, a 24-byte header per key where the service's index holds a 16-byte `Box<[u8]>`; plus full-pass vs `BTreeSet` page models; no `RwLock`, wire framing, or TCP).

### Shared rows: full-pass (`b9c1be13`) vs lazy index (`0c3d0bf0`), alternating back-to-back pairs

| Shared metric (1,000,000 keys) | `b9c1be13` Pair 1 | `b9c1be13` Pair 2 | `b9c1be13` spread | Indexed Pair 1 | Indexed Pair 2 | Indexed spread (Pairs 1–2) |
|---|---:|---:|---|---:|---:|---|
| Seed 1,000,000 keys (keys/s) | 803,183 | 815,377 | 803,183–815,377 | 804,464 | 852,639 | 804,464–852,639 |
| `scan_no_writers` start p50 / p99 / max (ms) | 67.221 / 70.903 / 75.873 | 65.545 / 77.018 / 82.977 | p50 65.545–67.221; p99 70.903–77.018 | 0.093 / 0.364 / 0.506 | 0.087 / 0.517 / 0.531 | p50 0.087–0.093; p99 0.364–0.517 |
| `scan_no_writers` middle p50 / p99 / max (ms) | 60.638 / 63.671 / 64.117 | 60.812 / 63.064 / 64.226 | p50 60.638–60.812; p99 63.064–63.671 | 0.089 / 0.478 / 0.499 | 0.083 / 0.098 / 0.099 | p50 0.083–0.089; p99 0.098–0.478 |
| `scan_no_writers` end p50 / p99 / max (ms) | 48.717 / 49.541 / 50.455 | 49.291 / 50.074 / 50.604 | p50 48.717–49.291; p99 49.541–50.074 | 0.405 / 0.648 / 0.713 | 0.082 / 0.096 / 0.098 | p50 0.082–0.405; p99 0.096–0.648 |
| `scan_with_writers` start p50 / p99 / max (ms) | 66.951 / 77.535 / 109.942 | 67.534 / 86.092 / 91.488 | p50 66.951–67.534; p99 77.535–86.092 | 0.094 / 0.623 / 0.687 | 0.083 / 0.106 / 0.129 | p50 0.083–0.094; p99 0.106–0.623 |
| `scan_with_writers` middle p50 / p99 / max (ms) | 60.783 / 63.366 / 63.592 | 60.718 / 63.618 / 65.706 | p50 60.718–60.783; p99 63.366–63.618 | 0.089 / 0.112 / 0.215 | 0.083 / 0.102 / 0.118 | p50 0.083–0.089; p99 0.102–0.112 |
| `scan_with_writers` end p50 / p99 / max (ms) | 49.206 / 50.931 / 55.220 | 49.673 / 70.756 / 87.885 | p50 49.206–49.673; p99 50.931–70.756 | 0.090 / 0.106 / 0.274 | 0.083 / 0.104 / 0.120 | p50 0.083–0.090; p99 0.104–0.106 |
| `writers_no_viewer` throughput (ops/s) | 140,033 | 142,726 | 140,033–142,726 | 144,296 | 153,892 | 144,296–153,892 |
| `writers_no_viewer` p50 / p99 / max (ms) | 0.027 / 0.045 / 0.884 | 0.026 / 0.045 / 4.833 | p50 0.026–0.027; p99 0.045 | 0.026 / 0.043 / 2.525 | 0.025 / 0.042 / 0.702 | p50 0.025–0.026; p99 0.042–0.043 |
| `writers_with_1_viewer` throughput (ops/s) | 54 | 83 | 54–83 (75 viewer pages) | 62,185 | 51,584 | 51,584–62,185 (37,364–49,377 pages) |
| `writers_with_1_viewer` p50 / p99 / max (ms) | 66.997 / 267.067 / 332.341 | 0.070 / 268.241 / 402.970 | p99 267.067–268.241; max 332.341–402.970 | 0.027 / 0.552 / 2.652 | 0.030 / 0.612 / 5.658 | p50 0.027–0.030; p99 0.552–0.612 |

### Lazy ordered key index (`0c3d0bf0`): 3 standalone runs and spread

| Metric (1,000,000 keys) | Run 1 | Run 2 | Run 3 | Spread (Runs 1–3) |
|---|---:|---:|---:|---|
| Seed 1,000,000 keys (keys/s) | 809,317 | 795,676 | 844,081 | 795,676–844,081 keys/s |
| `first_page_build_with_writers` (ms) | 255.993 | 257.834 | 265.496 | 255.993–265.496 ms |
| `writers_during_first_page` p50 / p99 / max (ms) | 0.026 / 0.044 / 46.598 | 0.026 / 0.050 / 49.542 | 0.026 / 0.368 / 48.401 | p50 0.026; p99 0.044–0.368; max 46.598–49.542 |
| `scan_no_writers` start p50 / p99 / max (ms) | 0.121 / 0.675 / 0.763 | 0.092 / 0.122 / 0.128 | 0.095 / 0.128 / 0.323 | p50 0.092–0.121; p99 0.122–0.675 |
| `scan_no_writers` middle p50 / p99 / max (ms) | 0.097 / 0.130 / 0.135 | 0.091 / 0.152 / 0.483 | 0.092 / 0.110 / 0.113 | p50 0.091–0.097; p99 0.110–0.152 |
| `scan_no_writers` end p50 / p99 / max (ms) | 0.111 / 0.627 / 0.701 | 0.115 / 0.366 / 0.385 | 0.091 / 0.109 / 0.114 | p50 0.091–0.115; p99 0.109–0.627 |
| `scan_with_writers` start p50 / p99 / max (ms) | 0.366 / 0.675 / 0.737 | 0.120 / 0.162 / 0.171 | 0.095 / 0.630 / 0.699 | p50 0.095–0.366; p99 0.162–0.675 |
| `scan_with_writers` middle p50 / p99 / max (ms) | 0.092 / 0.114 / 0.118 | 0.103 / 0.537 / 0.768 | 0.096 / 0.563 / 0.612 | p50 0.092–0.103; p99 0.114–0.563 |
| `scan_with_writers` end p50 / p99 / max (ms) | 0.092 / 0.113 / 0.117 | 0.126 / 0.626 / 0.750 | 0.094 / 0.112 / 0.121 | p50 0.092–0.126; p99 0.112–0.626 |
| `writers_no_viewer` (no index, overwrite) (ops/s; p99 ms) | 145,163 (0.043) | 141,736 (0.048) | 145,308 (0.045) | 141,736–145,308 ops/s; p99 0.043–0.048 ms |
| `writers_warm_index_overwrite` (ops/s; ratio; p99 ms) | 144,672 (1.00x; 0.045) | 144,685 (1.02x; 0.045) | 141,025 (0.97x; 0.046) | 141,025–144,685 ops/s (0.97x–1.02x); p99 0.045–0.046 ms |
| `writers_with_1_viewer` (ops/s; ratio; p99 ms; pages) | 53,260 (0.37x; 0.677; 38,654) | 67,352 (0.48x; 0.467; 35,578) | 76,961 (0.53x; 0.468; 29,008) | 53,260–76,961 ops/s; p99 0.467–0.677 ms; 29,008–38,654 pages |
| `writers_warm_index_churn` (put+del RPCs; ratio; p99 ms) | 145,064 (1.00x; 0.043) | 142,394 (1.00x; 0.047) | 144,009 (0.99x; 0.044) | 142,394–145,064 ops/s (0.99x–1.00x); p99 0.043–0.047 ms |
| `writers_warm_index_insert` (new keys; ratio; p99 / max ms) | 123,439 (0.85x; 0.051 / 425.288) | 127,033 (0.90x; 0.048 / 417.655) | 125,477 (0.86x; 0.048 / 419.536) | 123,439–127,033 ops/s (0.85x–0.90x); p99 0.048–0.051 ms |
| `bulk_load_no_index` (s; keys/s) | 1.125 (889,268) | 1.144 (874,489) | 1.246 (802,355) | 1.125–1.246 s (802,355–889,268 keys/s) |
| `first_page_build_no_writers` (ms) | 265.612 | 219.308 | 199.736 | 199.736–265.612 ms (Pair 2B: 427.127 ms) |
| `bulk_load_warm_index` (s; keys/s; time ratio) | 2.149 (465,239; 1.91x) | 2.101 (475,997; 1.84x) | 2.091 (478,145; 1.68x) | 2.091–2.149 s (465,239–478,145 keys/s; 1.68x–1.91x) |
| `model_insert HashMap alone` (ms; ns/key) | 239.15 (239.1) | 250.00 (250.0) | 236.64 (236.6) | 236.64–250.00 ms (236.6–250.0 ns/key) |
| `model_insert HashMap + BTreeSet` (ms; ns/key; ratio) | 882.84 (882.8; 3.69x) | 943.47 (943.5; 3.77x) | 930.84 (930.8; 3.93x) | 882.84–943.47 ms (882.8–943.5 ns/key; 3.69x–3.93x) |
| `model_insert BTreeMap alone` (ms; ns/key; ratio) | 810.96 (811.0; 3.39x) | 862.61 (862.6; 3.45x) | 816.25 (816.2; 3.45x) | 810.96–862.61 ms (811.0–862.6 ns/key; 3.39x–3.45x) |
| `model_get HashMap alone` (ms; ns/key) | 95.23 (95.2) | 97.60 (97.6) | 95.28 (95.3) | 95.23–97.60 ms (95.2–97.6 ns/key) |
| `model_get BTreeMap alone` (ms; ns/key; ratio) | 931.16 (931.2; 9.78x) | 943.54 (943.5; 9.67x) | 928.72 (928.7; 9.75x) | 928.72–943.54 ms (928.7–943.5 ns/key; 9.67x–9.78x) |
| `model_overwrite HashMap alone` (ms; ns/key) | 110.31 (110.3) | 115.37 (115.4) | 111.50 (111.5) | 110.31–115.37 ms (110.3–115.4 ns/key) |
| `model_overwrite BTreeMap alone` (ms; ns/key; ratio) | 902.17 (902.2; 8.18x) | 923.47 (923.5; 8.00x) | 919.95 (920.0; 8.25x) | 902.17–923.47 ms (902.2–923.5 ns/key; 8.00x–8.25x) |
| `model_fullpass_page` start / mid / end p50 (ms) | 48.366 / 46.908 / 32.275 | 49.795 / 48.999 / 33.485 | 48.574 / 47.192 / 32.554 | start 48.366–49.795; mid 46.908–48.999; end 32.275–33.485 |
| `model_btree_page` start / mid / end p50 (µs) | 76.16 / 74.70 / 74.32 | 85.16 / 82.69 / 81.34 | 80.92 / 80.20 / 80.46 | start 76.16–85.16; mid 74.70–82.69; end 74.32–81.34 |

### What these numbers show and what they do not

What they show:
- In the back-to-back alternating pairs on 1,000,000 keys, the lazy `BTreeSet<Box<[u8]>>` index cuts warm `DictScan` page latency from `48.7–67.5 ms` p50 (`49.5–86.1 ms` p99) down to `0.082–0.405 ms` p50 (`0.096–0.648 ms` p99), independent of cursor position.
- Under 4 continuous `DictPut` writer threads and 1 continuous `DictScan` viewer over 5 s, writer throughput rises from `54–83 ops/s` (`p99 = 267.1–268.2 ms`, `max = 332.3–403.0 ms`, `75` viewer pages) at `b9c1be13` to `51,584–62,185 ops/s` (`53,260–76,961 ops/s` in the 3 standalone runs; `p99 = 0.467–0.677 ms`, `max = 2.652–5.658 ms`, `29,008–49,377` viewer pages).
- Building the index on the first scan of a 1,000,000-key dict takes `249.7–265.5 ms` with 4 concurrent writers (`194.3–427.1 ms` without writers). During that build, writers continue executing (`25,782–30,351` puts completed during the build; `p50 = 0.025–0.026 ms`, `p99 = 0.044–0.368 ms`), while the longest single `DictPut` latency observed is `45.3–49.5 ms` (corresponding to the Phase 2 read-lock key-copy pass; sorting and `BTreeSet` construction run outside any lock).
- Standing write cost with a warm index and no viewer:
  - Overwrites of existing keys (`141,025–156,117 ops/s`, `0.97x–1.02x` of no-index `writers_no_viewer`) show no measurable slowdown because overwrites do not touch the `BTreeSet`.
  - Unbatched single-key put-then-delete churn (`142,394–155,657 ops/s`, `0.99x–1.01x` of `writers_no_viewer`, which overwrites existing keys with no index; there is no unindexed churn row) is dominated by per-RPC loopback TCP overhead rather than the ~1 µs `BTreeSet` insert/remove.
  - Unbatched single-key inserts of new keys (`123,439–135,506 ops/s`, `0.85x–0.90x` of the same overwrite row; there is no unindexed insert row, `p99 = 0.045–0.051 ms`, `max = 412.6–425.3 ms` from a single 1M→2M `HashMap` table resize during the 5 s window).
  - Batched bulk load of 1,000,000 shuffled new keys (`batch = 1,000`), where per-RPC overhead is amortized: `1.125–1.277 s` (`783k–889k keys/s`) without an index vs `2.053–2.154 s` (`464k–487k keys/s`, `1.68x–1.91x` wall time, `0.85–1.02 µs` extra per new key, taking each run's own difference) with a warm index.
- In-process data-structure models on 1,000,000 keys (24 B key, 64 B value):
  - Replacing `HashMap` with `BTreeMap` as the sole map costs `809–863 ns/key` vs `234–250 ns/key` for inserts (`3.39x–3.62x`, +`~575–615 ns/key`), `923–944 ns/key` vs `92.5–97.6 ns/key` for random point reads (`9.67x–9.99x`, +`~830–846 ns/op`), and `892–923 ns/key` vs `109–115 ns/key` for random overwrites (`8.00x–8.37x`, +`~782–808 ns/op`).
  - Maintaining `HashMap + BTreeSet<Vec<u8>>` costs `879–943 ns/key` for new-key inserts (`3.69x–4.01x`, +`~644–703 ns/key` over `HashMap` alone, each run's own difference), while keeping `HashMap` point-read (`~95 ns/key`) and overwrite (`~112 ns/key`) speeds unchanged.
  - Full-pass `HashMap` page scan in-process takes `32.3–49.8 ms` p50 vs `74.3–85.2 µs` p50 for `BTreeSet` range + `HashMap` lookup.

What they do not show:
- Shared host under concurrent background load (1-minute load average `7.36–10.61` on 64 logical CPUs); occasional scheduler preemptions show up in p99/max spikes (e.g. `scan_no_writers` p99 occasionally jumping from `~0.11 ms` to `~0.65 ms`, and `first_page_build_no_writers` hitting `427 ms` in Pair 2B vs `194–266 ms` in the other 4 runs). Not an idle host, and not arm64.
- Loopback TCP only, standalone (`--durability memory`, no WAL `fdatasync`, no Raft `ReadIndex` or quorum replication).
- One key size (24 B) and one inline value size (64 B); no spilled blobs (`BlobStore::get_range` I/O), no large tombstone populations in the benchmark dict, and no RSS/memory profiling of the server process.
- In `writers_warm_index_insert`, the max latency (`412–425 ms`) reflects a single `HashMap` rehash across the 1M-entry threshold during the 5 s window; the unindexed baseline (`writers_no_viewer`) overwrites existing keys and does not trigger a table resize.
- Phase 5 is an in-process data-structure model, not an implementation of `BTreeMap` in `DataService` (no `RwLock`, wire framing, or TCP).

### Decision

- **Adopted: the ordered key index built on a dict's first scan and dropped when idle (`0c3d0bf0`).** One pass per page (`b9c1be13`) is rejected: at 1,000,000 keys a page takes 48.7 to 67.5 ms (p50) and four writers fall to 54 to 83 ops/s while one viewer walks, against 0.08 to 0.4 ms and 51,584 to 62,185 ops/s with the index in the same alternating runs (53,260 to 76,961 ops/s in three more runs of the index alone). The two ranges are two to three orders of magnitude apart on both rows, far more than either varies between runs, so the shared host does not put the ordering in doubt.
- **Rejected: keeping every dict ordered all the time** (an ordered map as the only map). The model puts a point read at 923 to 944 ns against 92.5 to 97.6 ns and an overwrite at 892 to 923 ns against 109 to 115 ns per key, on every dict whether anyone browses it or not. It is a model in one process, not the service, so it does not say what a request would lose; it says the cost falls on the read and overwrite paths of all dicts, where the index built on demand costs nothing (overwrites with a warm index: 0.97x to 1.02x). It was not built into the service to confirm.
- **Accepted costs of the adopted design**, each measured above: the first page of a 1,000,000-key dict takes 250 to 265 ms with four writers running (194 to 427 ms with none) across the five runs and holds writers out once for 45 to 50 ms; while the index is warm, inserting new keys is slower (0.85x to 0.90x of unindexed overwrites, unbatched; 1.68x to 1.91x wall time for a batched bulk load of new keys) and the dict holds a second copy of its keys; both end 60 s after the last scan.
- **Not decided here:** the 60 s idle period and the 200-entry and 4096-byte maxima are first values, not measured choices. Raft, a durable WAL, spilled values and arm64 were not run.

> *Raw output, indexed standalone runs 1–3 (`0c3d0bf0`): trimmed in #2910 (143 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw output, alternating back-to-back pairs (`b9c1be13` vs `0c3d0bf0`): trimmed in #2910 (151 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

### One run after the review changes

One run of the same command at the tree that carries the changes listed under **Commits** above (same host and toolchain; 1-minute load `8.49` before and `9.57` after). It is not part of the ranges above. Against the five-run ranges: `writers_with_1_viewer` is lower (`46,253 ops/s` against `51,584–76,961`, with the viewer's `49,558` pages just above its range `29,008–49,377` and the writers' p99 `0.766 ms` above `0.467–0.677 ms`), `bulk_load_warm_index` is `1.97x` the wall time of `bulk_load_no_index` (against `1.68x–1.91x`; both loads were faster than in the five runs), and the other rows are inside the ranges or within a few percent of them. One run on a shared host does not separate these from the spread.

> *(Raw output block trimmed in #2910 — 47 lines omitted; settled summary/headline numbers are preserved in this section and full raw logs remain in git history.)*

## `OpenObject` / `ObjectScan` and ordered `CatalogState.by_name` (`benches/object_scan.rs`)

- **Commands:**
  - Full run (3 times):
    ```sh
    cargo bench -p rvisor-infra-data --bench object_scan
    ```
  - Smoke run:
    ```sh
    cargo bench -p rvisor-infra-data --bench object_scan -- --smoke
    ```
  - Alternating base-vs-new comparison on `CreateOrOpenObject` existing names (3 pairs, back to back):
    built the `object_scan` bench binary against the uncommitted tree and copied it to `target/object_scan_new`; temporarily checked out `e7ba0803`'s `crates/rvisor-infra-data/src/` with `open_object`/`object_scan` branches stubbed in `benches/object_scan.rs` (same `target/` directory, no second target dir), built and copied to `target/object_scan_base`, restored the tree, then ran:
    ```sh
    ./target/object_scan_base --only-create-or-open
    ./target/object_scan_new  --only-create-or-open
    ./target/object_scan_new  --only-create-or-open
    ./target/object_scan_base --only-create-or-open
    ./target/object_scan_base --only-create-or-open
    ./target/object_scan_new  --only-create-or-open
    ```
- **Commits:** base `e7ba0803`; change `07ffef4f`. The tree that ran the alternating pairs and the first three full runs was this commit's before it was committed, without the reaper and small-catalog rows of the bench; the three further runs ran the bench as committed there. The three runs after the first review ran at `944a276a`, which changes how the bench measures those rows (below) and includes `main` up to `f725b5fc`.
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` (`bench` profile, optimized).
- **Machine:** x86-64 Intel(R) Xeon(R) Platinum 8488C (1 socket, 32 cores / 64 threads), 247 GiB RAM, Linux `7.0.0-1014-aws`. **Shared host:** 1-minute load average 11.00–12.34 during the alternating pairs and 7.69–10.62 during the three full runs, 4.39–8.89 during the three further runs, 6.32–7.61 during the three runs after the first review.
- **What runs:** standalone in-memory `DataService` behind `DataServer` over loopback TCP (`127.0.0.1:0`).
  - Phase 1 seeds 1,000,000 named objects across 1,000 namespaces (1,000 objects per namespace; 50% `Dict`, 25% `Counter`, 25% `Ring` with `capacity = 1`). Seeding took `1,407.2–1,713.5 ms` over all runs and pairs, so the full 1,000,000-object default is kept.
  - Phase 2 seeds 500,000 named objects in `"ns500k"` (7-byte names so all 500,000 rows fit in one 16 MiB `ListObjects` frame: `16,000,004 <= 16,777,216` bytes) plus 500,000 objects across 500 other namespaces (`1,102.8–1,210.4 ms` to seed over all runs).
  - Phase 3 is an in-process model (not the service): 1,000,000 random lookups over 1,000,000 entries (1,000 namespaces x 1,000 names) comparing `HashMap<(String, String), u64, FastBuildHasher>` (clone lookup as in `main`, and zero-alloc borrowed lookup), `HashMap<String, BTreeMap<String, u64>, FastBuildHasher>` (chosen), and `BTreeMap<(String, String), u64>` (alternative not chosen, borrowed and clone).

### Shared-row comparison (`CreateOrOpenObject` existing names, 4t, random over 1,000,000 objects)

| Pair / order | Base (`HashMap<(String, String), u64>`) | New (`HashMap<String, BTreeMap<String, u64>>`) | New / Base (ops/s) |
|---|---:|---:|---:|
| Pair 1 (`base`, `new`) | 134,901 ops/s (p50 25.3 us, p99 45.2 us) | 150,327 ops/s (p50 25.3 us, p99 39.0 us) | 1.114 |
| Pair 2 (`new`, `base`) | 158,004 ops/s (p50 24.5 us, p99 38.3 us) | 143,711 ops/s (p50 25.1 us, p99 39.9 us) | 0.910 |
| Pair 3 (`base`, `new`) | 151,544 ops/s (p50 24.5 us, p99 39.7 us) | 150,932 ops/s (p50 25.3 us, p99 39.4 us) | 0.996 |
| **Spread (min–max, med)** | **134,901–158,004 (med 151,544)**; p99 38.3–45.2 us | **143,711–150,932 (med 150,327)**; p99 39.0–39.9 us | **0.910–1.114 (med 0.996)** |

### Summary across the 3 full runs (`07ffef4f`)

| Workload | Run 1 | Run 2 | Run 3 | Spread (min–max) |
|---|---|---|---|---|
| Seed 1,000,000 objects (1,000 ns) | 1,456.5 ms | 1,489.5 ms | 1,500.7 ms | 1,456.5–1,500.7 ms |
| `CreateOrOpenObject` existing (4t, rand) | 145,528 ops/s (p99 40.3 us) | 148,723 ops/s (p99 39.9 us) | 154,587 ops/s (p99 39.4 us) | 145,528–154,587 ops/s (p99 39.4–40.3 us) |
| `OpenObject` existing (4t, rand) | 146,566 ops/s (p99 39.0 us) | 153,403 ops/s (p99 39.1 us) | 149,550 ops/s (p99 38.7 us) | 146,566–153,403 ops/s (p99 38.7–39.1 us) |
| `ObjectScan` 1k ns, start (300 pg) | p50 40.8 / p99 529.9 / max 611.5 us | p50 39.3 / p99 68.3 / max 379.3 us | p50 39.6 / p99 75.5 / max 327.3 us | p50 39.3–40.8 us, p99 68.3–529.9 us |
| `ObjectScan` 1k ns, middle (300 pg) | p50 39.6 / p99 54.6 / max 60.3 us | p50 39.2 / p99 53.2 / max 59.1 us | p50 39.4 / p99 52.7 / max 62.0 us | p50 39.2–39.6 us, p99 52.7–54.6 us |
| `ObjectScan` 1k ns, end (300 pg) | p50 39.6 / p99 54.2 / max 55.4 us | p50 39.1 / p99 53.7 / max 61.1 us | p50 39.5 / p99 52.6 / max 55.4 us | p50 39.1–39.6 us, p99 52.6–54.2 us |
| `Create+Delete` churn (4t, no viewer) | 62,945 ops/s (p99 367.7 us, max 29.8 ms) | 50,933 ops/s (p99 418.1 us, max 28.8 ms) | 45,343 ops/s (p99 438.1 us, max 25.7 ms) | 45,343–62,945 ops/s (p99 367.7–438.1 us) |
| `Create+Delete` churn (4t + 1 viewer) | 27,994 ops/s (p99 686.7 us, max 30.4 ms) | 26,058 ops/s (p99 734.1 us, max 29.6 ms) | 27,218 ops/s (p99 631.2 us, max 26.6 ms) | 26,058–27,994 ops/s (p99 631.2–734.1 us) |
| Viewer during churn | 1,431 pg/s (p50 415.6 us, p99 26.4 ms) | 2,055 pg/s (p50 123.0 us, p99 888.0 us) | 2,484 pg/s (p50 105.0 us, p99 702.8 us) | 1,431–2,484 pg/s (p50 105.0–415.6 us) |
| `ObjectScan` 500k ns, start (300 pg) | p50 344.8 / p99 597.1 / max 790.1 us | p50 37.6 / p99 238.4 / max 450.2 us | p50 354.3 / p99 574.1 / max 690.2 us | p50 37.6–354.3 us, p99 238.4–597.1 us |
| `ObjectScan` 500k ns, middle (300 pg) | p50 37.3 / p99 58.1 / max 173.6 us | p50 37.9 / p99 51.4 / max 70.5 us | p50 37.7 / p99 51.3 / max 59.7 us | p50 37.3–37.9 us, p99 51.3–58.1 us |
| `ObjectScan` 500k ns, end (300 pg) | p50 38.0 / p99 50.7 / max 53.8 us | p50 38.2 / p99 48.0 / max 56.7 us | p50 37.9 / p99 48.9 / max 55.0 us | p50 37.9–38.2 us, p99 48.0–50.7 us |
| `ListObjects` 500k ns (1 frame, 5 runs) | med 488.51 ms (457.72–499.08) | med 483.46 ms (454.38–487.20) | med 494.84 ms (460.81–514.44) | med 483.46–494.84 ms |
| **MODEL** `HashMap<(String,String),u64>` (clone) | 431.9 ns/op (2.32 M/s) | 421.7 ns/op (2.37 M/s) | 435.8 ns/op (2.29 M/s) | 421.7–435.8 ns/op |
| **MODEL** `HashMap<(String,String),u64>` (zero-alloc) | 420.9 ns/op (2.38 M/s) | 408.1 ns/op (2.45 M/s) | 421.2 ns/op (2.37 M/s) | 408.1–421.2 ns/op |
| **MODEL** `HashMap<String,BTreeMap<String,u64>>` (chosen) | 598.7 ns/op (1.67 M/s) | 597.1 ns/op (1.67 M/s) | 594.5 ns/op (1.68 M/s) | 594.5–598.7 ns/op |
| **MODEL** `BTreeMap<(String,String),u64>` (alt, zero-alloc) | 900.5 ns/op (1.11 M/s) | 868.2 ns/op (1.15 M/s) | 917.1 ns/op (1.09 M/s) | 868.2–917.1 ns/op |
| **MODEL** `BTreeMap<(String,String),u64>` (alt, clone) | 913.7 ns/op (1.09 M/s) | 904.8 ns/op (1.11 M/s) | 932.4 ns/op (1.07 M/s) | 904.8–932.4 ns/op |

### What the numbers show and do not show

- **Existing-name lookup (`CreateOrOpenObject` and `OpenObject`):** In the in-process model at 1,000,000 cold-cache random entries, over the nine full runs in this entry, `HashMap<String, BTreeMap<String, u64>>` costs `592–653 ns/op` versus `422–458 ns/op` for `HashMap<(String, String), u64>` (clone) and `408–478 ns/op` (zero-alloc): `158–198 ns` more than the clone lookup, run by run. `BTreeMap<(String, String), u64>` costs `855–941 ns/op`. Through the loopback TCP service, a single RPC round-trip is ~25 us, so the map difference disappears into transport and shared-host variance: across three alternating base/new pairs, `new / base` is `0.910–1.114` (median `0.996`), and p99 is `39.0–39.9 us` vs `38.3–45.2 us`. `OpenObject` matches `CreateOrOpenObject` existing (`146.6–153.4k ops/s`, p50 `24.7–24.9 us`, p99 `38.7–39.1 us` in the first three runs).
- **Page latency vs `ListObjects`:** Over the nine full runs, an `ObjectScan` page of 200 objects takes `37.1–50.4 us` p50 at the middle and end of a 500,000-object namespace and `28.1–59.0 us` at any cursor of a 1,000-object namespace. At the start cursor of the large namespace, which is the first phase after seeding, three runs show `345–356 us` and six `37.6–46.6 us`; whole phases shift like this on this shared host in the crate's other loopback benchmarks. On the same 500,000-object namespace in a 1,000,000-object catalog, `ListObjects` takes `483–543 ms` median, because it scans all 1,000,000 `by_id` entries and ships ~16 MiB in one frame.
- **Writer contention during continuous scanning:** Four writer threads doing creates and deletes drop from `45.3–62.9k ops/s` (p50 `25.1–25.2 us`, p99 `367.7–438.1 us`) without a viewer to `26.1–28.0k ops/s` (p50 `25.5–26.0 us`, p99 `631.2–734.1 us`) while one viewer continuously walks `ObjectScan` at `1,431–2,484 pages/s`. Writers stay sub-millisecond at p99. Both rows carry a `max` of ~26–30 ms. The later runs below look at where it comes from.
- **Not shown:** durability (`fdatasync` WAL or Raft quorum commits), mTLS overhead, worst-case kind-filter pages hitting the 4,096-examined cap on every page, queues with large numbers of unswept expired messages, arm64, or an idle host.

### Three further runs: the reaper's pass, and the churn rows on a small catalog

Added to the bench after the three runs above, and run three more times with the same command at the same tree (1-minute load `4.39–8.89`): the time of one `DataService::tick_reaper` call, which the server's reaper thread makes every 25 ms, and the two churn rows repeated on a 10,000-object catalog. The other rows of these runs are in the raw output at the end of this entry and are not in the table above.

| Row | Run 1 | Run 2 | Run 3 |
|---|---|---|---|
| Reaper tick, 1,000,000-object catalog (median of 5 calls) | 86.650 ms | 92.377 ms | 94.691 ms |
| Reaper tick, 10,000-object catalog | 0.311 ms | 0.243 ms | 0.270 ms |
| Churn, 1,000,000 objects, no viewer | 43,604 ops/s (p99 425.6 us, max 28.6 ms) | 75,000 ops/s (p99 68.5 us, max 39.3 ms) | 66,641 ops/s (p99 71.6 us, max 32.2 ms) |
| Churn, 1,000,000 objects, one viewer | 30,699 ops/s (p99 672.9 us, max 29.2 ms) | 34,916 ops/s (p99 316.1 us, max 41.2 ms) | 34,781 ops/s (p99 501.6 us, max 30.8 ms) |
| Churn, 10,000 objects, no viewer | 150,215 ops/s (p99 56.6 us, max 3.1 ms) | 147,407 ops/s (p99 46.6 us, max 4.3 ms) | 130,297 ops/s (p99 61.9 us, max 4.3 ms) |
| Churn, 10,000 objects, one viewer | 121,654 ops/s (p99 70.5 us, max 5.0 ms) | 134,230 ops/s (p99 59.7 us, max 1.2 ms) | 127,410 ops/s (p99 61.3 us, max 5.1 ms) |
| Viewer during churn, 10,000 objects | 15,660 pages/s (p50 58.2 us) | 10,527 pages/s (p50 38.8 us) | 21,188 pages/s (p50 41.3 us) |

These rows are kept as they ran. The first review found three things wrong with how they were measured: the tick was timed while the server's own reaper thread was also running, so calls collided (the `131.753 ms` maximum in run 3); the small catalog had 100 objects per namespace, so its viewer read half pages; and the viewer started before the writers. The statements below rest on the runs of the next section instead.

### Three runs after the first review (`944a276a`)

The bench now times the reaper tick before the server and its reaper thread start, gives the small catalog 10 namespaces of 1,000 objects so the viewer reads pages of 200, and starts the viewer on the same barrier as the writers. Same command, three runs (1-minute load `6.32–7.61`). The other rows are in the raw output at the end of this entry.

| Row | Run 1 | Run 2 | Run 3 |
|---|---|---|---|
| Reaper tick alone, 1,000,000-object catalog (median of 5 calls; range) | 107.394 ms (105.901–111.812) | 108.329 ms (105.040–112.571) | 109.847 ms (107.911–114.796) |
| Reaper tick alone, 10,000-object catalog | 0.294 ms (0.285–0.525) | 0.326 ms (0.301–0.519) | 0.300 ms (0.277–0.551) |
| Churn, 1,000,000 objects, no viewer | 35,312 ops/s (p99 469.9 us, max 41.5 ms) | 45,443 ops/s (p99 419.5 us, max 41.2 ms) | 52,862 ops/s (p99 411.9 us, max 41.4 ms) |
| Churn, 1,000,000 objects, one viewer | 25,134 ops/s (p99 654.1 us, max 43.7 ms) | 27,639 ops/s (p99 665.6 us, max 44.9 ms) | 23,514 ops/s (p99 665.5 us, max 42.0 ms) |
| Viewer / no viewer, 1,000,000 objects | 0.71 | 0.61 | 0.44 |
| Churn, 10,000 objects, no viewer | 127,206 ops/s (p99 146.5 us, max 5.3 ms) | 141,919 ops/s (p99 49.4 us, max 5.2 ms) | 123,577 ops/s (p99 152.8 us, max 5.8 ms) |
| Churn, 10,000 objects, one viewer | 114,790 ops/s (p99 308.9 us, max 5.3 ms) | 97,451 ops/s (p99 368.1 us, max 1.6 ms) | 109,745 ops/s (p99 338.7 us, max 1.1 ms) |
| Viewer / no viewer, 10,000 objects | 0.90 | 0.69 | 0.89 |
| Viewer during churn, 10,000 objects | 6,279 pages/s (p50 51.7 us) | 4,410 pages/s (p50 81.4 us) | 2,642 pages/s (p50 405.8 us) |

- **The reaper's tick.** Timed alone, one `tick_reaper` call takes `105–115 ms` at 1,000,000 objects (medians `107.4–109.8 ms`), four times the 25 ms between ticks, and `0.28–0.55 ms` at 10,000. It makes two passes over the catalog under its read lock (one collects the rings and, since #1752, reads a flag in every dict to find those holding a scan index; one clones every entry) and then visits every cloned entry outside the lock; the time under the lock was not measured separately. This is the service as it is on `main`, not part of this change. The reviewer timed the same call alone on this branch before `main` was merged into it and got medians of `86.8–88.8 ms`; those runs and these were not made back to back, so the difference is not attributed here (#1802).
- **The viewer's cost, small catalog.** With full pages, one viewer walking continuously leaves creates and deletes at `0.90`, `0.69` and `0.89` of their throughput (`97.5–114.8k` against `123.6–141.9k ops/s`; the ranges do not overlap) and raises their p99 from `49–153 us` to `309–368 us`. A fourth run, by the second reviewer at a lower load (`5.4–5.8`; its output is in the review on the pull request, not here), gave `0.89` with a p99 of `65 us` beside `53 us`: the ratio holds, the p99 moves with the host. The half-page rows of the previous section (`0.81–0.98`, overlapping ranges) understated it.
- **At 1,000,000 objects** creates and deletes do `35.3–52.9k ops/s` without a viewer and `23.5–27.6k` with one (`0.44–0.71`), with a `max` of `41–45 ms` either way against `1–6 ms` on the small catalog. No run has the reaper off, so these runs do not separate the reaper's passes, the viewer's read lock and the larger working set of the catalog from one another.

### Decision

- **Adopted: `CatalogState.by_name` as a map from namespace to an ordered map of names**, replacing the hash map keyed by `(namespace, name)`. Opening an existing name through the service is unchanged within the spread (`new / base` `0.910`, `0.996`, `1.114` over three alternating pairs), and the model's extra `158–198 ns` per lookup is under 1 percent of a 25 us request. One structure owns the names; `ObjectScan` reads a page from it in `37–50 us` p50 at the middle and end of a 500,000-object namespace, where `ListObjects` takes `483–543 ms`.
- **Rejected: one ordered map keyed by `(namespace, name)`.** In the model it costs `855–941 ns` per lookup against `592–653 ns`, and a lookup has to build an owned key or go through a borrow wrapper.
- **Accepted cost:** one viewer walking full pages continuously takes a tenth to a third of create and delete throughput on a 10,000-object catalog (ratios `0.69–0.90`) and raises their p99 from `49–153 us` to `309–368 us` in these runs (to `65 us` in a run at lower load). That is the worst case of the read, a walk that never pauses; a dashboard asks for a page when a person does.
- **Not decided here, and not caused by this change:** the reaper's pass over the whole catalog on every tick, `105–115 ms` at 1,000,000 objects. Creates and deletes at that size do `35–53k ops/s` against `124–142k` on the small catalog, with maxima of `41–45 ms`; how much of that is the reaper was not isolated. It is tracked in #1802.

> *Raw output, alternating base vs new pairs (`--only-create-or-open`): trimmed in #2910 (29 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw output, 3 full runs + smoke run (`07ffef4f`): trimmed in #2910 (98 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw output, the three further runs (with the reaper and small-catalog rows): trimmed in #2910 (90 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw output, the three runs after the first review (`944a276a`): trimmed in #2910 (84 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## `QueuePeek` (`0x0207`) at 1,000,000 messages (standalone TCP loopback, in-memory)

- **Commands:**
  - Full `queue_peek` run (final tree, 3 runs):
    ```sh
    cargo bench -p rvisor-infra-data --bench queue_peek
    ```
  - Smoke `queue_peek` run (smaller sizes):
    ```sh
    QUEUE_PEEK_BENCH_MSGS=10000 QUEUE_PEEK_BENCH_IN_FLIGHT=1000 QUEUE_PEEK_BENCH_REDELIVERED=500 \
      QUEUE_PEEK_BENCH_SHUFFLED_LARGE=2000 QUEUE_PEEK_BENCH_PAGES=20 QUEUE_PEEK_BENCH_WINDOW_SECS=1 \
      cargo bench -p rvisor-infra-data --bench queue_peek
    ```
  - Alternating comparison of A (`5c8d90eb`, both on-demand indexes) vs. final tree (`2b83ba9f`, in-flight index only, direct bounded-heap pass for front): two back-to-back alternating pairs (`A`, `final`, `A`, `final`) using the compiled `bench`-profile binaries (`target/qp_A` and `target/qp_final`).
  - Unpeeked queue cost (`tests/bench.rs`, release profile; `tests/mtls_bench.rs` has no queue rows): built `cargo test --release -p rvisor-infra-data --test bench --no-run` from the final tree and copied the binary aside to `target/bench_final`; reverse-patched `Cargo.toml` and `src/` to `main` (`6d7595a6`) in the same build directory (no second target directory), built `--test bench --no-run`, copied to `target/bench_main`, restored the final tree, and ran three alternating pairs of `--ignored --nocapture --test-threads=1` (`bench_queue_max_wait` and `bench_tcp_loopback_scoreboard`) followed by three alternating pairs of `bench_queue_max_wait --ignored --nocapture --test-threads=1`.
- **Commits:**
  - `main` base (unpeeked queue rows): `6d7595a6`
  - A (round 1, both `front_by_seq` and `in_flight_by_seq`): `5c8d90eb`
  - Final tree (round 2, `in_flight_by_seq` only, bounded-heap `limit + 1` direct pass): `2b83ba9f` (the tree that ran was this commit's, before it was committed). Changed after these runs: the comparison that decides when the idle in-flight index is dropped after the clock steps back (`e8933864`), and the changes of the first review (`17f2e9e3`, on `main` at `31d84c74`), which were run three more times; see "After the first review".
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` / `release` profile (`opt-level = 3`, release-optimized).
- **Machine:** x86-64 Linux (`7.0.0-1014-aws`), Intel Xeon Platinum 8488C (1 socket, 32 cores / 64 threads, 105 MiB L3), 247 GiB RAM. **Shared host:** other jobs were active throughout; 1-minute / 5-minute / 15-minute load averages are recorded with every raw run below (`6.17–13.07` 1-minute load across 64 logical CPUs). On this host, idle TCP loopback series intermittently show whole phases around ~340–425 µs p50 where the same work takes ~53 µs when warm; the same host-level scheduler effect appears across both A and the final tree and in `bench_tcp_loopback_scoreboard`.
- **Prior one-line variant note:** A prior uncommitted one-line variant B (`5c8d90eb` with `PEEK_INDEX_BUILD_THRESHOLD = usize::MAX`, never building either index) measured 60.8–62.8 µs p50 on the 10,000-redelivered front and 566–2,770 µs p50 on 100,000 in flight; it was uncommitted and is superseded below by the committed alternating A-vs-final runs and the committed in-process `HashMap` model rows.

### Final tree (`2b83ba9f`): 3 full runs and spread

| Scenario | Run 1 | Run 2 | Run 3 | Spread (min–max) |
|---|---|---|---|---|
| `mr_waiting` idle p50 (start / mid / end) | 53.00 / 53.49 / 53.26 µs | 340.31 / 76.63 / 53.38 µs | 61.91 / 52.88 / 52.71 µs | 52.71–340.31 µs |
| `sr_waiting` idle p50 (start / mid / end) | 351.78 / 54.04 / 53.10 µs | 56.02 / 53.71 / 53.53 µs | 344.73 / 52.68 / 52.84 µs | 52.68–351.78 µs |
| `mr_inflight` (100k in flight) first page (index build) | 4.520 ms | 4.874 ms | 4.746 ms | 4.520–4.874 ms |
| `mr_inflight` idle p50 (start / mid / end) | 411.24 / 55.73 / 53.35 µs | 93.66 / 53.66 / 53.81 µs | 405.56 / 347.12 / 355.62 µs | 53.35–411.24 µs |
| `inflight_no_viewer` 4P+4C: prod / cons ops/s (p99 ms) | 161,241 (0.038) / 81,443 (0.068) | 159,936 (0.039) / 79,741 (0.068) | 161,967 (0.038) / 80,277 (0.067) | prod 160k–162k; cons 80k–81k |
| `inflight_with_1_viewer` 4P+4C: prod / cons ops/s (p99 ms) | 125,693 (0.122) / 62,144 (0.356) | 136,753 (0.106) / 66,518 (0.152) | 126,207 (0.123) / 62,455 (0.234) | `tput_ratio` 0.77x–0.85x |
| `inflight` continuous viewer (pages / 5s, p50 / p99 µs) | 62,966 (58.19 / 508.14 µs) | 39,979 (59.16 / 599.17 µs) | 49,693 (61.19 / 559.53 µs) | 7,996–12,593 pages/s |
| `mr` 4P+4C no viewer: prod / cons ops/s (p99 ms) | 160,007 (0.039) / 81,773 (0.066) | 173,249 (0.038) / 81,076 (0.067) | 164,112 (0.038) / 80,395 (0.068) | prod 160k–173k; cons 80k–82k |
| `mr` 4P+4C + 1 viewer: prod / cons ops/s (p99 ms) | 139,603 (0.066) / 69,159 (0.105) | 138,983 (0.064) / 71,516 (0.099) | 142,404 (0.063) / 70,705 (0.101) | `tput_ratio` 0.83x–0.87x |
| `sr` 4P+4C no viewer: prod / cons ops/s (p99 ms) | 162,061 (0.038) / 164,781 (0.037) | 164,038 (0.038) / 164,443 (0.038) | 163,230 (0.038) / 164,553 (0.038) | prod 162k–164k; cons 164k–165k |
| `sr` 4P+4C + 1 viewer: prod / cons ops/s (p99 ms) | 140,322 (0.065) / 141,563 (0.064) | 143,473 (0.061) / 140,610 (0.062) | 143,454 (0.061) / 144,413 (0.061) | `tput_ratio` 0.86x–0.88x |
| `mr_redelivered` (10k ordered front) first page | 0.419 ms | 0.414 ms | 0.104 ms | 0.104–0.419 ms |
| `mr_redelivered` idle p50 (start / mid / end) | 365.02 / 64.23 / 64.27 µs | 346.41 / 63.40 / 63.69 µs | 64.30 / 63.62 / 63.44 µs | 63.40–365.02 µs (warm 63.4–64.3 µs) |
| `redel` 4P+4C + 1 viewer `tput_ratio` (front drain time) | 0.87x (183.2 ms / 3.7%) | 0.83x (162.6 ms / 3.3%) | 0.85x (171.3 ms / 3.4%) | 0.83x–0.87x (162.6–183.2 ms) |
| `mr_shuf_10000` (10k shuffled front) idle p50 (start / mid / end) | 385.94 / 64.94 / 64.67 µs | 69.54 / 65.70 / 65.51 µs | 65.14 / 63.48 / 63.50 µs | 63.48–385.94 µs (warm 63.5–69.5 µs) |
| `mr_shuf_100000` (100k shuffled front) idle p50 (start / mid / end) | 815.50 / 591.60 / 579.74 µs | 816.24 / 569.92 / 525.90 µs | 816.89 / 544.09 / 588.22 µs | start 815.5–816.9 µs; mid/end 525.9–591.6 µs |
| `mr_shuf_100000` idle p99 (start / mid / end) | 1158.1 / 779.4 / 786.0 µs | 1207.4 / 808.4 / 774.3 µs | 1212.7 / 804.8 / 798.6 µs | start 1158–1213 µs; mid/end 774–808 µs |
| Model: naive `VecDeque` 1M pass p50 (start / mid / end) | 5.835 / 5.500 / 4.625 ms | 5.900 / 5.332 / 4.569 ms | 5.636 / 5.085 / 4.679 ms | 4.569–5.900 ms |
| Model: unindexed `HashMap` 100k pass p50 (start / mid / end) | 0.842 / 0.890 / 0.779 ms | 0.831 / 0.877 / 0.762 ms | 0.808 / 0.866 / 0.743 ms | 0.743–0.890 ms |
| Model: unindexed `HashMap` 1M pass p50 (start / mid / end) | 18.249 / 21.291 / 13.072 ms | 18.121 / 20.875 / 12.511 ms | 17.378 / 20.505 / 12.227 ms | 12.227–21.291 ms |
| Model: threshold sweep `n=64 / 256 / 1024 / 4096 / 16384 / 100k` direct p50 | 1.77 / 7.11 / 12.28 / 22.99 / 96.82 / 606.11 µs | 1.82 / 6.64 / 12.27 / 21.82 / 93.35 / 595.64 µs | 1.80 / 6.84 / 12.29 / 21.77 / 90.99 / 567.60 µs | indexed p50 0.58–2.08 µs; breakeven 0.6–5.4 pages |

### Alternating pairs: A (`5c8d90eb`, both indexes) vs. Final (`2b83ba9f`, in-flight index only)

| Shared row | A Pair 1 | Final Pair 1 | A Pair 2 | Final Pair 2 | Spread (A vs. Final) |
|---|---|---|---|---|---|
| `mr_waiting` p50 (start / mid / end) | 53.86 / 53.60 / 54.03 µs | 54.44 / 52.99 / 52.74 µs | 55.34 / 53.85 / 53.75 µs | 355.47 / 53.56 / 53.28 µs | A 53.6–55.3 µs; Final 52.7–355.5 µs |
| `sr_waiting` p50 (start / mid / end) | 53.84 / 53.27 / 53.30 µs | 352.09 / 355.72 / 364.19 µs | 355.77 / 54.74 / 53.54 µs | 345.13 / 354.21 / 53.99 µs | A 53.3–355.8 µs; Final 54.0–364.2 µs |
| `mr_inflight` first page (index build) | 4.720 ms | 5.277 ms | 4.999 ms | 4.706 ms | A 4.72–5.00 ms; Final 4.71–5.28 ms |
| `mr_inflight` p50 (start / mid / end) | 416.16 / 355.19 / 345.37 µs | 420.44 / 52.93 / 52.70 µs | 426.04 / 357.24 / 359.72 µs | 424.67 / 342.22 / 52.88 µs | A 345.4–426.0 µs; Final 52.7–424.7 µs |
| `mr_redelivered` (10k front) first page | 0.393 ms (builds index) | 0.084 ms (direct pass) | 0.116 ms (builds index) | 0.102 ms (direct pass) | A 0.116–0.393 ms; Final 0.084–0.102 ms |
| `mr_redelivered` (10k front) p50 (start / mid / end) | 53.17 / 53.17 / 53.06 µs | 64.00 / 62.56 / 62.77 µs | 34.48 / 34.76 / 34.51 µs | 64.92 / 64.19 / 64.26 µs | A 34.5–53.2 µs; Final 62.6–64.9 µs |
| `mr` 4P+4C `tput_ratio` (prod / cons p99 ms w/ viewer) | 0.88x (0.064 / 0.101) | 0.87x (0.062 / 0.101) | 0.89x (0.061 / 0.097) | 0.87x (0.066 / 0.109) | A 0.88–0.89x; Final 0.87x |
| `sr` 4P+4C `tput_ratio` (prod / cons p99 ms w/ viewer) | 0.89x (0.059 / 0.059) | 0.87x (0.061 / 0.061) | 0.88x (0.064 / 0.064) | 0.87x (0.065 / 0.065) | A 0.88–0.89x; Final 0.87x |
| `redel` 4P+4C `tput_ratio` (prod / cons p99 ms w/ viewer) | 0.88x (0.062 / 0.099) | 0.86x (0.065 / 0.105) | 0.88x (0.062 / 0.102) | 0.91x (0.065 / 0.108) | A 0.88x; Final 0.86–0.91x |
| `model_naive_pass` p50 (start / mid / end) | 5.389 / 5.067 / 4.718 ms | 5.499 / 4.826 / 5.011 ms | 5.552 / 4.921 / 4.871 ms | 5.762 / 5.003 / 4.157 ms | A 4.72–5.55 ms; Final 4.16–5.76 ms |

### Unpeeked queue cost (`tests/bench.rs`, release): `main` (`6d7595a6`) vs. Final (`2b83ba9f`)

`QueueEntry` size is `64` bytes on both `main` and the final tree. Three alternating pairs of full `--test bench` (load avg `10.35–10.98`) plus three alternating pairs of `bench_queue_max_wait` (load avg `11.46–13.07`):

| Row (`tests/bench.rs`, 64B, B=256) | `main` (`6d7595a6`) spread (min–max) | Final (`2b83ba9f`) spread (min–max) |
|---|---|---|
| `bench_queue_max_wait` (a) no waits SR put+get (6 runs each) | 1,696,466–3,810,810 msgs/s (median 3,037k) | 2,838,028–3,005,715 msgs/s (median 2,970k) |
| `bench_queue_max_wait` (a) no waits MR put+get+ack (6 runs each) | 1,451,514–2,004,464 msgs/s (median 1,911k) | 1,298,507–1,885,107 msgs/s (median 1,871k) |
| `bench_queue_max_wait` (b) unexpired waits SR put+get (6 runs each) | 2,428,801–2,896,006 msgs/s (median 2,812k) | 1,088,963–2,734,140 msgs/s (median 2,700k) |
| `bench_queue_max_wait` (b) unexpired waits MR put+get+ack (6 runs each) | 1,399,268–1,879,431 msgs/s (median 1,736k) | 1,601,105–1,778,889 msgs/s (median 1,738k) |
| `bench_queue_max_wait` (c) deep 75%-expiring put (6 runs each) | 2,657,294–3,307,153 msgs/s (median 2,672k) | 2,485,294–2,710,606 msgs/s (median 2,643k) |
| `bench_queue_max_wait` (c) deep 75%-expiring drain(put_total) (6 runs each) | 2,626,211–9,304,609 msgs/s (median 2,758k) | 2,516,157–3,381,808 msgs/s (median 2,715k) |
| `bench_tcp_loopback_scoreboard` Queue MR put+get+ack (3 runs each) | 1,873,994–1,927,471 msgs/s | 1,797,746–1,866,192 msgs/s |
| `bench_tcp_loopback_scoreboard` Queue SR put+get (3 runs each, un-warmed 200 iters) | 507,115–2,056,875 msgs/s (2/3 panicked on `sr > mr`) | 522,883–1,801,159 msgs/s (3/3 panicked on `sr > mr`) |

### What the numbers show and do not show

- **What they show:**
  - **Removing the front index (`A` vs. `Final`):** on an idle 10,000-entry ordered redelivered front (`mr_redelivered`), the direct bounded-heap pass adds ~10 µs over the ~53 µs warm TCP loopback floor (`62.6–64.9 µs` p50 vs. `34.5–53.2 µs` for A) while removing the first-page front-index build (`0.084–0.102 ms` vs. `0.116–0.393 ms`). Under 4P+4C traffic (`redel_with_1_viewer`), consumers drain the 10,000-message front in `162.6–183.2 ms` (`3.3–3.7%` of the 5-second window), and throughput ratios overlap (`0.86–0.91x` Final vs. `0.88x` A).
  - **Shuffled front worst case (`mr_shuf_10000`, `mr_shuf_100000`):** at 10,000 shuffled redelivered entries, warm idle page p50 is `45.6–69.5 µs` (indistinguishable from ordered at this size, with shared-host scheduler spikes to `360–386 µs`). At 100,000 shuffled entries, idle page p50 is `544.6–816.9 µs` (`p99` `723–1266 µs`) at `cursor = start` and `267.7–591.6 µs` at `middle`/`end`.
  - **Keeping `in_flight_by_seq` under live traffic (`Phase 2b` + `HashMap` models):** with 100,000 messages held in flight under long leases while 4 producers and 4 consumers run on the rest, a continuous viewer walking `8,000–12,600 pages/s` (`p50 58.2–61.2 µs`) keeps combined producer+consumer throughput at `0.77x–0.85x` and producer/consumer p99 at `0.106–0.124 ms` / `0.152–0.388 ms` (vs. `0.038–0.040 ms` / `0.067–0.069 ms` with no viewer). By contrast, even an in-process full scan over a `HashMap` of `100,000` `InFlightEntry`-sized structs keeping the 201 smallest `seq > cursor` (with no mutex, framing, or TCP) costs `0.74–0.90 ms` p50 per page, and `11.1–21.3 ms` p50 at `1,000,000` in flight.
  - **Threshold crossover model (`model_threshold`):** in-process, the `BTreeMap` range page stays flat at `0.58–2.46 µs` p50 while the direct `HashMap` scan grows from `1.77 µs` (`n=64`) and `6.64–7.11 µs` (`n=256`) to `12.3–12.6 µs` (`n=1024`), `21.7–23.0 µs` (`n=4096`), `91.0–96.8 µs` (`n=16384`), and `567.6–606.1 µs` (`n=100,000`) over the five full runs of this tree. Amortizing the `BTreeMap` build takes `0.6–0.8` pages at `n=64..256`, `1.5–1.8` pages at `n=1024`, `3.1–3.4` pages at `n=4096`, and `4.6–5.4` pages at `n=16384..100000`. Relative to a ~53 µs TCP RTT, the direct scan at `n=256` (`~7 µs`) is small (~13% of RTT) and avoids allocating/maintaining a `BTreeMap` for small in-flight sets; at `n >= 4096` (`>= 22 µs`) the direct scan becomes comparable to TCP RTT and lock hold times under contention.
  - **Unpeeked queue cost (`main` vs. Final):** not resolved. On `bench_tcp_loopback_scoreboard`, the multi-reader row is lower on the final tree in all three alternating pairs and the ranges do not overlap (`1,797,746–1,866,192` against `1,873,994–1,927,471 msgs/s`, medians 2.7 percent apart). Across the six alternating pairs of `bench_queue_max_wait` the ranges overlap on every row, and five of the six medians are lower on the final tree, by 1 to 4 percent (load average `10.4–13.1`). A second comparison after the first review is below; it does not resolve it either.
- **What they do not show:**
  - Spilled blobs (`> 64 KiB` payloads) reading from disk/object storage (`get_range` I/O runs outside the queue mutex).
  - Replicated Raft `ReadIndex` round-trip latency, WAL durability (`fdatasync`), TLS, or cross-region forwarding.
  - Performance on an idle dedicated host or on arm64 (shared-host load `6.2–13.1` caused bimodal `~53 µs` vs. `~350 µs` idle cursor phases and made the short un-warmed `bench_tcp_loopback_scoreboard` single-reader row unstable on both `main` and the final tree).
  - The worst-case wall of dead/unswept-expired entries (`PEEK_MAX_SCAN_STEPS = 4,096` per lock hold) or a queue whose `front_unsorted` was expanded by the mixed durable/non-durable put race.

### After the first review (`17f2e9e3`)

What changed in the code that these rows can see: the counts of overdue, unswept messages are computed once per page instead of on every lock hold; a message returned to the front below the entry already there no longer counts as out of order, so the ordered front of `mr_redelivered` is now read by the binary search and only the shuffled rows use the direct pass; the idle check also runs on a multi-reader get. Same command, three full runs (1-minute load `11.1–14.3`, higher than in the runs above).

| Row | Run 1 | Run 2 | Run 3 |
|---|---|---|---|
| `mr_waiting` idle p50 (start / mid / end) | 53.67 / 53.55 / 53.38 µs | 54.15 / 53.72 / 53.85 µs | 310.37 / 54.01 / 53.93 µs |
| `sr_waiting` idle p50 (start / mid / end) | 53.85 / 53.91 / 53.91 µs | 55.52 / 53.52 / 53.43 µs | 53.33 / 53.46 / 53.22 µs |
| `mr_inflight` first page (index build) | 4.406 ms | 4.749 ms | 5.271 ms |
| `mr_inflight` idle p50 (start / mid / end) | 90.04 / 53.99 / 54.04 µs | 418.33 / 355.70 / 54.02 µs | 433.06 / 367.06 / 361.35 µs |
| `inflight_with_1_viewer` `tput_ratio` (viewer p50) | 0.76x (62.46 µs) | 0.75x (60.63 µs) | 0.87x (59.10 µs) |
| `mr` / `sr` / `redel` with one viewer, `tput_ratio` | 0.88x / 0.87x / 0.88x | 0.86x / 0.89x / 0.89x | 0.86x / 0.90x / 0.85x |
| `mr_redelivered` (10,000 returned in `seq` order) idle p50 | 53.13 / 52.60 / 52.82 µs | 53.47 / 53.65 / 57.90 µs | 52.65 / 52.57 / 52.56 µs |
| `mr_shuf_10000` idle p50 | 332.19 / 62.67 / 61.54 µs | 61.52 / 61.68 / 60.25 µs | 62.29 / 61.64 / 62.12 µs |
| `mr_shuf_100000` idle p50 | 786.91 / 564.60 / 468.49 µs | 805.29 / 581.35 / 521.88 µs | 775.08 / 443.83 / 453.26 µs |
| Model: full pass over 1,000,000 entries, p50 | 4.756 / 4.405 / 4.330 ms | 4.856 / 4.298 / 4.100 ms | 4.802 / 4.374 / 4.044 ms |
| Model: unindexed in-flight pass at 100,000, p50 | 0.815 / 0.868 / 0.749 ms | 0.824 / 0.889 / 0.753 ms | 0.807 / 0.864 / 0.736 ms |
| Model: unindexed in-flight pass at 1,000,000, p50 | 17.054 / 20.279 / 11.540 ms | 16.994 / 21.796 / 13.184 ms | 16.597 / 20.138 / 10.883 ms |

- The ordered redelivered front now reads at the plain page cost (`52.6–57.9 µs`, against `62.6–64.9 µs` before the change and `34.5–53.2 µs` with the front index of `5c8d90eb`). The direct pass is left for a front out of put order: `60.3–62.7 µs` at 10,000 (one phase at `332 µs`) and `0.44–0.81 ms` at 100,000.
- The other rows moved by a few percent in both directions against the five earlier runs, at a higher load: the first page with 100,000 in flight was `4.406 ms` in one run (five-run range `4.520–5.277 ms`), `mr` and `sr` with one viewer reached `0.88x` and `0.90x` (five-run ranges `0.83x–0.87x` and `0.86x–0.88x`), `inflight_with_1_viewer` widened to `0.75x–0.87x`, and the model rows found new minima (`4.044 ms`, `0.736 ms`, `10.883 ms`). The table above and the eight-run ranges in the decision are exact.
- Over the eight full runs the threshold model's direct pass costs `1.75–1.85 µs` at 64 in flight, `6.64–7.11 µs` at 256, `12.27–12.99 µs` at 1,024, `21.22–22.99 µs` at 4,096, `90.1–96.8 µs` at 16,384 and `561–606 µs` at 100,000.
- The models are heavier than the service's structures and say so here: the model's waiting entry is 88 bytes against 64, its in-flight entry 128 against 104, its map uses the standard hasher, the full-pass model keeps 200 entries where the service keeps 201, and the threshold model has no warm-up. None of it changes an order of magnitude.

**Unpeeked queue cost, second comparison.** Three builds of `tests/bench.rs` in the release profile, run back to back in six rounds with the order rotated (`ABC`, `BCA`, `CAB`, `ACB`, `BAC`, `CBA`): A is `main`'s sources of the crate at `31d84c74`, B this tree, C this tree with `PrimitiveBody::Queue` holding the `QueueObject` directly instead of in a `Box` (a one-line variant that is not committed). 1-minute load `11.4–13.6`. Medians in thousands of messages per second, with the range of the per-round ratio to A:

| Row | A (`main`) median (min–max) | B (this tree) median (min–max) | C (unboxed) median (min–max) | B / A median (per round) | C / A median (per round) |
|---|---|---|---|---|---|
| scoreboard, single-reader put+get | 2,711 (464–2,998) | 2,733 (2,662–2,960) | 2,744 (2,503–2,959) | 1.008 (0.888–6.316) | 1.012 (0.868–5.790) |
| scoreboard, multi-reader put+get+ack | 1,765 (992–1,886) | 1,714 (1,471–1,866) | 1,730 (1,488–1,829) | 0.971 (0.780–1.853) | 0.980 (0.881–1.674) |
| (a) no waits, single-reader | 2,964 (2,254–3,035) | 2,607 (2,215–2,986) | 2,796 (1,537–3,021) | 0.879 (0.802–1.204) | 0.943 (0.516–1.340) |
| (a) no waits, multi-reader | 1,773 (1,555–1,875) | 1,631 (1,477–1,779) | 1,702 (1,434–1,891) | 0.920 (0.794–1.077) | 0.960 (0.851–1.183) |
| (b) unexpired waits, single-reader | 2,713 (2,457–2,742) | 2,609 (2,404–2,775) | 2,573 (1,761–2,782) | 0.962 (0.882–1.089) | 0.948 (0.647–1.110) |
| (b) unexpired waits, multi-reader | 1,708 (1,263–1,771) | 1,437 (998–1,799) | 1,800 (1,579–1,827) | 0.841 (0.570–1.424) | 1.054 (0.928–1.447) |
| (c) deep, 75% expiring, put | 2,630 (2,582–2,723) | 2,541 (1,682–2,655) | 2,634 (2,460–2,677) | 0.966 (0.640–0.989) | 1.002 (0.935–1.020) |
| (c) deep, 75% expiring, drain | 2,528 (2,441–8,985) | 3,371 (2,432–7,435) | 2,850 (2,416–7,688) | 1.334 (0.280–3.046) | 1.128 (0.298–3.019) |

Every row's ranges overlap for all three builds, and the per-round ratios run from `0.52` to `1.45` on the five rows of `bench_queue_max_wait` other than the drain row, from `0.78` to `1.85` on the scoreboard's multi-reader row, and from `0.28` to `6.3` on the scoreboard's single-reader row and the drain row: at this load the host cannot resolve a difference of a few percent. What can be said: the medians of this tree are below `main`'s on six of the eight rows in this comparison and on six of seven in the first one (its eighth, the scoreboard's single-reader row, was unstable on both trees), by 3 percent on the scoreboard's multi-reader row both times. The unboxed build's ranges overlap the boxed one's on every row, so it is not shown to differ; it does lean ahead: its median is higher on six of the eight rows, and on the multi-reader row with unexpired waits it is ahead in all six rounds (B / C `0.58–0.99`, median `0.80`), as `main` is ahead of this tree in all six rounds on the deep put row. One round of A panicked on the scoreboard's assertion that the single-reader row beats the multi-reader row (its single-reader row read `464k`); that assertion is #1451.

### Decision

- **Adopted.** A page is found without a pass over the queue: a binary search over the ascending part of `ready`, one direct pass over the redelivered messages at its front, and for in-flight messages one direct pass up to 256 of them and an ordered index built on the first peek above that. At 1,000,000 waiting messages a page takes `52.7–56.0 µs` p50 at any cursor in most phases (two phases at `61.9` and `76.6 µs`, and whole phases at `310–364 µs` on this shared host, on both trees; the three runs after the review are inside this), against `4.0–5.9 ms` for a full pass as a model.
- **Rejected: an index for the front** (`5c8d90eb`). It saves about 10 µs per page at a 10,000-message front (`34.5–53.2 µs` with it, `62.6–64.9 µs` without, alternating pairs) and needs a position per entry that every removal from the middle of `ready` and every compaction invalidates. Without it a front of 100,000 messages in arbitrary order costs `0.27–0.82 ms` per page; `5c8d90eb` was not run at that size. Since the first review a front returned in put order does not use the pass at all.
- **Rejected: no index for in-flight messages.** As a model, with no lock, framing or TCP, the pass costs `0.74–0.90 ms` per page at 100,000 in flight and `10.9–21.8 ms` at 1,000,000, all of it under the queue's lock in the service. With the index, the first page at 100,000 in flight takes `4.4–5.3 ms` once and later pages are a range read.
- **Accepted costs, each measured above:** one viewer walking continuously leaves four producers and four consumers at `0.83–0.91` of their throughput, and at `0.75–0.87` while 100,000 messages are in flight and the index is live; a front widened by the mixed durable and non-durable put race is read by the direct pass until it drains.
- **Not decided here: what a queue nobody peeks pays.** Two comparisons against `main` lean lower on most rows (by 1 to 4 percent in the first; by 3 to 16 percent on six rows of the second, at a higher load) and 3 percent lower on the scoreboard's multi-reader row both times, with spreads wider than that. The change adds to those paths one or two predictable branches per message, one field update per pop, and a `Box` around the queue object. It merges as an interim choice on that evidence and is to be measured again on a quiet host (#1832). Holding the queue object without the `Box` was tried: its ranges overlap this tree's and it leans ahead on the multi-reader rows. The `Box` stays for now, since without it every object of every kind grows to the queue's size; moving only the peek fields behind a pointer, so that the queue object needs no `Box`, is the variant to measure with the rest (#1832).
- **Also not decided here:** the threshold of 256, the 30 s idle period and the cap of 4,096 entries examined per lock hold are first values; the model's crossover table says only that 256 is not too high. Keeping `ready` ascending in the put race by inserting the committed batch at its `seq` position was considered and not taken: it changes the order consumers see in that race.

> *Raw output, final tree full run 1 (`2b83ba9f`, load avg `6.17 6.13 6.42`): trimmed in #2910 (80 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw output, final tree full run 2 (`2b83ba9f`, load avg `8.35 7.65 6.99`): trimmed in #2910 (80 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw output, final tree full run 3 (`2b83ba9f`, load avg `9.31 7.42 6.87`): trimmed in #2910 (80 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw output, final tree smoke run (`2b83ba9f`, load avg `6.25 6.14 6.43`): trimmed in #2910 (78 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw output, alternating pair 1: A (`5c8d90eb`, load avg `8.08 7.78 7.09`) and Final (`2b83ba9f`, load avg `8.87 7.97 7.18`): trimmed in #2910 (126 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw output, alternating pair 2: A (`5c8d90eb`, load avg `8.74 8.22 7.33`) and Final (`2b83ba9f`, load avg `10.58 8.74 7.53`): trimmed in #2910 (126 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw output, unpeeked queue cost (`tests/bench.rs`, release): `main` (`6d7595a6`) vs. Final (`2b83ba9f`): trimmed in #2910 (101 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw output, three full runs after the first review (`17f2e9e3`): trimmed in #2910 (216 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw output, unpeeked queue cost, second comparison (A = `main` at `31d84c74`, B = `17f2e9e3`, C = B without the `Box`): trimmed in #2910 (91 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## One object, many clients: where a durable write's time goes (#1941)

`replication` gives every client its own object. This is the other case: every client writes to the same queue, dict or counter, which is what a function's input queue is.

- **Command:**
  ```sh
  cargo bench -p rvisor-infra-data --bench shared_object
  ```
  Three invocations back to back in one sitting.
- **Commit:** `de33a2e7` (the benchmark and the timers it reads arrive in that commit; the write path is that of `1939b81e`). The benchmark has since been changed to read the timers while every client is parked between its warm-up and the measured window; in these runs it read them just after releasing the clients, so up to one write per client is in a row's latencies and not in its timer sums.
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, Cargo `bench` profile.
- **Machine:** Linux `7.0.0-1014-aws` x86-64, Intel Xeon Platinum 8488C, 64 logical CPUs. A shared host under heavy load from other work: 1-minute load 8.6 before the first invocation, 23.0 before the second, 11.8 before the third, 32.9 after it. The three Raft logs are under the system temporary directory, here ext4 (`relatime`) on the NVMe root volume, so every `fdatasync` reaches a disk; on a host whose temporary directory is tmpfs the commit would cost far less and mean something else.
- **What runs:** three nodes with Raft and `fdatasync` in one process, loopback, one durable object, closed-loop clients on the leader, 2 s per row after a 0.3 s warm-up. The leader runs with `time_durable_writes` and reports, per durable write, the wait for the object's gate (`gate_us`) and the time in `DataLog::append` / `append_batch`, which in Raft mode is the whole replicated commit (`commit_us`). `rest_us` is the client's mean minus the two. The timers cover `DataLog::append` and `append_batch`, which is every durable write these clients send; writes the service enqueues to the log without waiting (the local group-commit path and a pipelined burst on one object) are in neither `commits` nor `commit_us`, and no row goes that way. `counter_add_own_object` is the control: one counter per client, as in `replication`. The two `queue_get` rows run against a queue preloaded with 400,000 messages.

### Summary (range over the three invocations)

| operation | clients | ops/s | client mean, ms | gate wait, ms | commit, ms | rest, ms |
|---|---:|---:|---:|---:|---:|---:|
| `counter_add` | 1 | 203 to 215 | 4.6 to 4.9 | 0.0 to 0.0 | 4.5 to 4.6 | 0.2 to 0.3 |
| `counter_add` | 4 | 182 to 213 | 18.8 to 22.0 | 14.0 to 16.3 | 4.7 to 5.4 | 0.2 to 0.3 |
| `counter_add` | 8 | 186 to 216 | 37.0 to 42.9 | 32.3 to 37.4 | 4.6 to 5.3 | 0.1 to 0.4 |
| `counter_add` | 16 | 196 to 239 | 66.8 to 81.4 | 62.5 to 76.2 | 4.2 to 5.1 | 0.1 to 0.2 |
| `counter_add` | 64 | 222 to 257 | 248.9 to 289.5 | 245.1 to 285.0 | 4.0 to 4.8 | -0.4 to -0.2 |
| `counter_add_own_object` | 1 | 192 to 214 | 4.7 to 5.2 | 0.0 to 0.0 | 4.4 to 4.9 | 0.2 to 0.3 |
| `counter_add_own_object` | 4 | 488 to 540 | 7.4 to 8.2 | 0.0 to 0.0 | 7.1 to 8.0 | 0.2 to 0.3 |
| `counter_add_own_object` | 8 | 938 to 962 | 8.3 to 8.5 | 0.0 to 0.0 | 8.0 to 8.2 | 0.3 to 0.3 |
| `counter_add_own_object` | 16 | 1,790 to 2,147 | 7.5 to 8.9 | 0.0 to 0.0 | 7.2 to 8.6 | 0.3 to 0.3 |
| `counter_add_own_object` | 64 | 6,206 to 7,845 | 8.2 to 10.3 | 0.0 to 0.0 | 8.0 to 10.2 | 0.1 to 0.2 |
| `dict_put` | 1 | 174 to 205 | 4.9 to 5.7 | 0.0 to 0.0 | 4.5 to 5.4 | 0.3 to 0.4 |
| `dict_put` | 4 | 186 to 229 | 17.5 to 21.5 | 12.9 to 16.0 | 4.3 to 5.4 | 0.2 to 0.4 |
| `dict_put` | 8 | 202 to 228 | 35.1 to 39.6 | 30.5 to 34.4 | 4.3 to 4.9 | 0.2 to 0.3 |
| `dict_put` | 16 | 214 to 223 | 71.9 to 74.7 | 67.3 to 69.7 | 4.5 to 4.6 | 0.1 to 0.3 |
| `dict_put` | 64 | 227 to 250 | 255.7 to 282.1 | 251.3 to 277.3 | 4.1 to 4.7 | -0.3 to 0.3 |
| `queue_put` | 1 | 193 to 205 | 4.9 to 5.2 | 0.0 to 0.0 | 4.7 to 4.9 | 0.2 to 0.4 |
| `queue_put` | 4 | 138 to 211 | 18.9 to 29.1 | 14.0 to 21.8 | 4.6 to 7.2 | 0.1 to 0.3 |
| `queue_put` | 8 | 107 to 211 | 38.0 to 75.3 | 33.1 to 65.9 | 4.6 to 9.5 | -0.2 to 0.3 |
| `queue_put` | 16 | 117 to 210 | 76.1 to 137.5 | 71.1 to 128.6 | 4.7 to 8.7 | 0.1 to 0.3 |
| `queue_put` | 64 | 140 to 208 | 308.1 to 454.3 | 303.5 to 447.4 | 5.0 to 7.8 | -0.9 to -0.4 |
| `queue_get_ack` | 1 | 81 to 98 | 10.2 to 12.4 | 0.0 to 0.0 | 8.2 to 9.7 | 1.9 to 2.7 |
| `queue_get_ack` | 4 | 92 to 133 | 30.0 to 43.5 | 18.9 to 27.6 | 7.4 to 10.7 | 3.8 to 5.2 |
| `queue_get_ack` | 8 | 83 to 141 | 56.6 to 96.7 | 46.2 to 79.3 | 7.0 to 11.7 | 3.4 to 5.7 |
| `queue_get_ack` | 16 | 81 to 141 | 113.7 to 197.9 | 102.9 to 179.6 | 7.1 to 12.2 | 3.5 to 6.1 |
| `queue_get_ack` | 64 | 121 to 159 | 402.3 to 530.4 | 392.3 to 517.5 | 6.8 to 9.1 | 3.2 to 3.8 |
| `queue_get_one_call` | 1 | 113 to 141 | 7.1 to 8.8 | 0.0 to 0.0 | 6.9 to 8.5 | 0.1 to 0.3 |
| `queue_get_one_call` | 4 | 120 to 136 | 29.4 to 33.3 | 21.9 to 24.8 | 7.3 to 8.3 | 0.2 to 0.3 |
| `queue_get_one_call` | 8 | 132 to 135 | 59.0 to 60.7 | 51.5 to 52.8 | 7.3 to 7.6 | 0.1 to 0.3 |
| `queue_get_one_call` | 16 | 103 to 137 | 117.2 to 157.1 | 109.5 to 147.5 | 7.4 to 10.0 | -0.4 to 0.3 |
| `queue_get_one_call` | 64 | 109 to 149 | 428.4 to 597.7 | 422.2 to 589.0 | 7.3 to 10.7 | -2.0 to 0.3 |

### What it shows

- **On one object, throughput does not move with the number of clients:** 182 to 257 `counter_add` per second from 1 to 64 clients; `dict_put` and `queue_put` the same. Removal from a queue is lower, 81 to 159 per second, because its commit takes longer (below).
- **The time a client waits is the queue for the object's gate:** close to (clients - 1) commits. The commit itself stays at 4 to 5 ms for a write (a removal's is longer, and four `queue_put` rows are slow; both below), and what is left for transport, dispatch and apply is under half a millisecond in every row but those of `queue_get_ack`.
- **`queue_get_ack` spends 2 to 6 ms outside both timers.** Its two requests are a claim, which takes neither the gate nor a commit (`commits` and `gate_waits` equal the row's operations), and a durable acknowledge. The claim is the rest: 1.9 to 2.7 ms with one client and 3.2 to 6.1 ms with more, on a queue of 400,000 messages. The one-call removal, which claims and removes in one durable request, has a rest of at most 0.3 ms.
- **The same group batches when the writes are to different objects:** 1,790 to 2,147 per second at 16 clients and 6,206 to 7,845 at 64, with a commit of 7 to 10 ms that carries many writes. One object gets a tenth of that at 16 clients and a thirtieth at 64.
- The cause is in `commit_ordered_durable_prefixed` and the queue's put, get and acknowledge paths in `src/service.rs`: the object's gate is held from before the write takes its place in the log until it has been applied, so two writes to one object are never in the same commit.

### Not explained, and what the load did

- A removal's commit (`queue_get_ack`, `queue_get_one_call`) takes 7 to 12 ms where a put's takes 5. Those rows run on a queue holding 400,000 messages; whether the size of the log or of the queue is the reason was not looked at.
- Why a claim on a queue of 400,000 messages costs 2 to 6 ms was not looked at.
- `queue_put` at 4 to 64 clients spans 107 to 211 ops/s across the invocations. The low values are from the first invocation, where the median client latency was 8 to 11 ms and the 99th percentile 0.5 to 2.7 s: one client kept taking the gate while the others starved (the gate is a plain mutex and is not fair). The other two invocations show 198 to 211. The starvation accounts for the shape of the latencies, not for the throughput: in those four rows the commit itself took 7.2 to 9.5 ms against 4.6 to 5.4 in every other `queue_put` row, and 1 / 9.5 ms is 105 per second. The two `queue_get_one_call` rows of the third invocation with a median far below the mean (16 and 64 clients) show the same pair, a commit of 10.0 and 10.7 ms against 6.9 to 8.5 in the other rows of that operation. Why the commit is slower in the rows where one client holds the gate was not looked at.
- "rest" comes out slightly below zero in some rows with 8 or more clients: the two timers and the client's clock disagree by under one percent of a 75 to 600 ms mean.
- Every number is from a loaded shared host. The comparison that matters, one object against many in the same invocation, is a factor of 8 to 30, far outside the spread.

### Decision

The gate held across the commit is the limit on writes to one object, not Raft, the disk or the client. #1941 changes the write path so that writes to one object share a commit; this benchmark is its yardstick, with `counter_add_own_object` as the target.

> *Raw output: trimmed in #2910 (103 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## Active-Object Reaper Registry (#1802)

### Commands

```bash
cargo bench -p rvisor-infra-data --bench reaper
cargo bench -p rvisor-infra-data --bench reaper -- --only-idle
cargo bench -p rvisor-infra-data --bench reaper -- --only-design-model
cargo bench -p rvisor-infra-data --bench object_scan
```

### Environment

- **Commits compared**:
  - Pre-#1752 vs `main`: `4797f5153af05312beff77bbc1f08253b4b01aca` vs `557849b8e00eb73c1abcc9ecafaef572fde8d3a9` (5 alternated rounds in one sitting).
  - Old vs New: `557849b8e00eb73c1abcc9ecafaef572fde8d3a9` (`main`) vs `c1a12cc5`, called `this change` below (3 alternated rounds each of `reaper` and `object_scan`, plus 3 rounds of `--only-design-model`, all in one sitting).
- **Toolchain & profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--bench` (`release` optimised profile).
- **Machine**: Shared AWS Linux `x86_64` host (`Linux 7.0.0-1014-aws`, `Intel(R) Xeon(R) Platinum 8488C`, 64 logical CPUs). Because the host is shared, 1-minute load average is recorded with every run and spreads across all rounds are reported below.

### Summary Tables

#### 1. `Reaper tick` — `main` (`557849b8`) vs `this change` (3 alternated rounds, 1-min load 6.99–10.18)

| Workload | `main` median (range across 3 rounds) | `this change` median (range across 3 rounds) | Speedup |
|---|---:|---:|---:|
| `benches/reaper`: 10,000 idle objects | 0.312 ms (0.306–0.337 ms) | 0.0001 ms (0.0001–0.0001 ms) | ~3,100x |
| `benches/reaper`: 1,000,000 idle objects | 109.115 ms (101.006–109.751 ms) | 0.0001 ms (0.0001–0.0001 ms) | ~1,000,000x |
| `benches/reaper`: 1,000,000 objects, 1,000 active (333Q/333L/334R) | 109.838 ms (107.224–111.219 ms) | 0.0218 ms (0.0209–0.0244 ms) | ~5,038x |
| `benches/reaper`: 1,000,000 objects, 100,000 active (33,333Q/33,333L/33,334R) | 120.251 ms (117.013–122.146 ms) | 6.2126 ms (5.8276–8.0817 ms) | ~19.4x |
| `benches/object_scan`: 10,000 idle objects (load 5.52–6.77) | 0.302 ms (0.294–0.305 ms) | 0.000 ms (0.000–0.000 ms) | >1,000x |
| `benches/object_scan`: 1,000,000 idle objects (load 5.52–6.77) | 103.556 ms (101.692–110.092 ms) | 0.000 ms (0.000–0.000 ms) | >100,000x |

#### 2. `Create+Delete churn` (1,000,000 objects, 4 threads, background reaper running every 25 ms)

| Benchmark row | `main` throughput / p99 / max (range across 3 rounds) | `this change` throughput / p99 / max (range across 3 rounds) |
|---|---|---|
| `benches/reaper` (load 6.99–10.18) | 58,938 ops/s (55,146–58,969) / p99 54.9–353.9 us / max 43.7–51.2 ms | 138,020 ops/s (131,221–146,612) / p99 43.2–46.7 us / max 5.40–5.75 ms |
| `benches/object_scan`, no viewer (load 5.52–6.77) | 44,702 ops/s (36,364–48,375) / p99 424.1–432.8 us / max 41.9–43.0 ms | 138,809 ops/s (120,317–142,414) / p99 43.9–74.8 us / max 0.62–3.62 ms |
| `benches/object_scan`, +1 viewer (load 5.52–6.77) | 26,609 ops/s (24,543–29,510) / p99 520.5–716.8 us / max 42.9–44.0 ms | 95,728 ops/s (91,298–105,073) / p99 103.0–415.5 us / max 1.62–3.04 ms |

#### 3. Hot-path registration cost (background reaper running every 25 ms, load 6.99–10.18)

| Hot path | `main` median ops/s (range) / p50 | `this change` median ops/s (range) / p50 | Assessment |
|---|---|---|---|
| Queue get+ack (MR, 64B, 1 msg) | 21,028 (20,437–21,449) / 45.5–46.6 us | 21,177 (20,788–21,406) / 45.4–45.8 us | Within noise (1 `Acquire` load) |
| Lock acquire+release (Exclusive, TTL) | 21,059 (19,945–21,243) / 45.8–47.1 us | 21,386 (21,051–21,425) / 45.4–46.6 us | Within noise (1 `Acquire` load) |
| Ring long-poll (RVRP park + wake, 64B) | 13,944 (10,717–17,515) / 55.2–62.3 us | 14,217 (6,919–14,915) / 61.0–61.6 us | Within shared-host scheduling spread |

#### 4. Design comparison & safety-net audit model (1,000,000 objects, 3 rounds, load 8.66–9.06)

| Model row | Median (range across 3 rounds) |
|---|---:|
| Safety-net non-cloning full scan (`1,000,000` idle, under `catalog.read()`) | 50.123 ms (48.650–50.732 ms) |
| Active-Weak (`HashMap<u64, Weak<Entry>>`, zero catalog lock) — 1,000 active | 0.017 ms (0.016–0.017 ms) |
| Active-ID+cat (`HashSet<u64>` + `catalog.read()` lookup) — 1,000 active | 0.022 ms (0.022–0.023 ms) |
| Active-Weak (`HashMap<u64, Weak<Entry>>`, zero catalog lock) — 100,000 active | 1.916 ms (1.867–1.949 ms) |
| Active-ID+cat (`HashSet<u64>` + `catalog.read()` lookup) — 100,000 active | 4.423 ms (4.361–4.540 ms) |
| Expiry-Heap (`BTreeSet<(u64, u64)>`) peek when nothing due — 100,000 active | 0.000 ms (0.000–0.000 ms) |
| Expiry-Heap (`BTreeSet<(u64, u64)>`) per-op remove+insert (100k heap, 1t) | 89.1 ns/op (88.2–89.4 ns/op) |

#### 5. The #1752 question: pre-#1752 (`4797f515`) vs `main` (`557849b8`), 5 alternated rounds (load 6.40–7.97)

| Catalog size | pre-#1752 (`4797f515`) median (range) | `main` (`557849b8`) median (range) | Delta |
|---|---:|---:|---:|
| 10,000 idle objects | 0.233 ms (0.223–0.241 ms) | 0.307 ms (0.292–0.335 ms) | +0.074 ms (+32%) |
| 1,000,000 idle objects | 94.726 ms (89.626–95.609 ms) | 108.269 ms (104.495–109.469 ms) | +13.543 ms (+14%, per-round +8.9 to +19.8 ms) |

### After the first review (`e8adae95`)

The review found two things in this record. The `main` side of tables 1 to 3 was measured with an edited copy of `benches/reaper.rs` that was not committed (the committed file called a hook, `reaper_full_scan_audit_pass`, that `main` does not have), so those rows could not be run again. And the registry changed in the review: it is keyed by a per-entry key instead of the object id, the registered flag became a three-valued state, and an entry that leaves the catalog is retired.

The hook is removed and the bench no longer prints the audit row of table 4 (that row was measured at `c1a12cc5`, which had the hook), so `benches/reaper.rs` now builds unchanged against `main`'s sources, and the comparison was run again. This section replaces tables 1 to 3 for `benches/reaper`; the `object_scan` rows and table 5 were not rerun.

- **`this change`**: `e8adae95`, `cargo bench -p rvisor-infra-data --bench reaper`.
- **`main`**: the same checkout with the crate's sources from `main`: `git checkout 557849b8 -- crates/rvisor-infra-data/src`, then the same command. The bench file, the manifest and every other crate are those of `e8adae95` (which differs from `557849b8` only inside this crate).
- The two binaries were built once each and run in alternation, three rounds, in one sitting. Toolchain, profile and machine as above; 1-minute load average 7.67–9.43, recorded with each run below.

| Row | `main` (`557849b8`) median (range, 3 rounds) | `this change` (`e8adae95`) median (range, 3 rounds) |
|---|---:|---:|
| Tick, 10,000 idle objects | 0.3014 ms (0.2972–0.3289) | 0.0001 ms (0.0001–0.0001) |
| Tick, 1,000,000 idle objects | 102.15 ms (101.30–106.44) | 0.0001 ms (0.0001–0.0001) |
| Tick, 1,000,000 objects, 1,000 active | 111.55 ms (104.37–118.99) | 0.0219 ms (0.0215–0.0248) |
| Tick, 1,000,000 objects, 100,000 active | 117.69 ms (116.61–121.35) | 7.40 ms (6.98–7.67) |
| Create+delete churn, 1,000,000 objects, 4 threads | 44,199 ops/s (39,715–62,714); p99 49.3–448.9 us; max 42.4–42.8 ms | 145,286 ops/s (137,714–150,838); p99 41.5–45.6 us; max 5.43–5.53 ms |
| Queue get+ack | 20,999 ops/s (20,973–21,412); p50 45.7–46.5 us | 21,474 ops/s (21,427–21,789); p50 44.7–45.7 us |
| Lock acquire+release | 21,078 ops/s (21,061–21,501); p50 45.4–46.3 us | 21,175 ops/s (21,087–21,430); p50 45.6–46.3 us |
| Ring long-poll | 10,875 ops/s (10,803–15,183); p99 89.9–912.6 us | 13,464 ops/s (7,196–14,669); p99 87.8–1,033.2 us |

What this shows: the tick and churn rows are far outside the spread in every round, and the conclusion of the first measurement stands with the reworked registry. The 100,000-active tick is 7.0–7.7 ms here against 5.8–8.1 ms before the rework, which overlap. The queue and lock rows overlap between the two sides, so registration on those paths is not measurable on this host. The ring row is bimodal on both sides (a p99 near 90 us or near 1 ms, run by run) and decides nothing.

Not measured: arm64, a host without other load, a catalog larger than 1,000,000 objects, and a snapshot restore that replaces a large catalog: `replace_all` does one store per replaced entry with the catalog's write lock and the three registry locks held, after a restore that has already decoded every object under that catalog lock.

> *Raw output, three alternated rounds (`main` sources vs `e8adae95`): trimmed in #2910 (103 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

### Decision

1. **Split Active-Weak Registry + a per-entry registered state + `BTreeSet` standalone expiry** was chosen over both `HashSet<u64>` + `catalog.read()` and a universal per-kind expiry heap:
   - Compared to `HashSet<u64>` + `catalog.read()`, `HashMap<u64, Weak<ObjectEntry>>` is **2.3x faster** at 100,000 active objects in the model (1.92 ms vs 4.42 ms) (table 4, measured at `c1a12cc5` and not rerun) and eliminates `catalog.read()` from `tick_reaper()` completely. In the rerun after the first review (`benches/reaper`), create+delete at 1,000,000 objects goes from **44,199 ops/s** (39,715–62,714) to **145,286 ops/s** (137,714–150,838) and its longest call from **42.4–42.8 ms** to **5.43–5.53 ms**; the `object_scan` rows of table 2 were not rerun.
   - Compared to a per-kind expiry heap, a `BTreeSet` of `(expiry, object id, entry key)` is used for **immutable** standalone ephemeral expiries (O(1) peek, zero hot-path updates), while mutable primitives use a per-entry registered state (idle, registered, retired) + `HashMap<u64, Weak<ObjectEntry>>` keyed by the entry's own key (zero global lock on steady-state hot paths, avoiding ~89 ns/op serialized mutex updates, while still supporting Ring `is_cancelled()` per-tick polling and `RWLock` multi-holder TTLs without modifying `rvisor-lease`). Even at 100,000 active objects, a full tick takes **7.40 ms** (6.98–7.67 in the rerun; 5.8–8.1 before the rework), under the 25 ms interval.
2. **No periodic full-catalog pass, and none on taking leadership**: a pass over 1,000,000 idle objects is what the tick on `main` does, 101–106 ms in the rounds after the first review, with `catalog.read()` held while it copies the entry list; creates and deletes on `main` show a 42 ms maximum in the same rounds and 5.5 ms with the registry. A periodic pass would bring that hold back and would hide a missed registration. Instead every change that gives an object something to expire registers it where it is applied (the leader's handlers, `apply_wal_command` on every node and at start-up), and a snapshot restore builds the registry from the restored objects (`restore_snapshot_unlocked`). The first version also walked the catalog once when a node took leadership without restoring a snapshot; that pass is removed, since start-up replay already relied on registration at apply and no test could tell the pass from a no-op.
3. **#1752 attribution**: before #1752 (`4797f515`), a 1,000,000-object idle tick already took **94.7 ms** (89.6–95.6 ms) due to cloning 1M `Arc`s and scanning `by_id`. Adding #1752's per-dict `has_scan_index()` atomic read across 500,000 idle dicts added **+13.5 ms** (+8.9 to +19.8 ms per round), accounting for most of the ~20 ms step the reviewer observed.

> *Raw Output: trimmed in #2910 (169 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## Follower queue counts and deposed-leader `in_flight` replay cleanup (#1584)

No existing benchmark row under `crates/rvisor-infra-data/benches/` drives Raft state-machine apply of `WAL_CMD_QUEUE_ACK_SEQS` or `WAL_CMD_QUEUE_EXPIRE_SEQS` (`replay_ack_seqs` / `replay_expire_seqs`): the Raft benches (`replication`, `multiraft`, `raft_peer_mtls`, `raft_rss`, `shutdown`, `multihost`) exercise `Counter`, `Dict`, and `Ring`, while the queue benches (`loopback`, `queue_peek`, `comparator`) run standalone non-durable queues. On the empty-`in_flight` path (every pure follower, `DataRaftStateMachine`, and start-up WAL replay), `replay_ack_seqs` removes its former `accounted` `HashSet` allocation, exits the `ready` scan early once `seq_set.is_empty()`, and gates the `in_flight` sweep behind `if !seq_set.is_empty() && !g.in_flight.is_empty()`.

Measured instead: `bench_queue_max_wait` in `benches/loopback.rs` (standalone TCP loopback queue put/get/ack/stats with `max_wait_ms` and 75%-expiring deep drain) to check for unintended regression in `QueueObject`.

- **Command:**
  ```sh
  cargo bench -p rvisor-infra-data --bench loopback -- bench_queue_max_wait
  ```
- **Commits:** `bf67ce73` (base) vs. `c7076c1c`, called `this change` below, compiled in the same target directory (old binary copied aside before building the new binary) and run back to back in three alternating pairs (`old, new, old, new, old, new`) in one sitting.
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, Cargo `bench` profile (`opt-level = 3`, default workspace settings).
- **Machine:** x86_64 Intel Xeon Platinum 8488C (1 socket, 32 cores / 64 threads), Linux `7.0.0-1014-aws`. Shared host; 1-minute load average `6.89–7.31` across the run (15-minute `6.84–6.87`).

### Summary (3 alternating runs each, msgs/s)

| Row | `bf67ce73` (min–max, median) | `this change` (min–max, median) | Reading |
|---|---:|---:|---|
| (a) no waits SR put+get | 2,849,313–3,031,835 (2,998,848) | 1,941,747–3,077,578 (3,050,745) | ranges overlap (shared-host spread) |
| (a) no waits MR put+get+ack | 1,731,229–1,885,516 (1,869,557) | 1,881,631–1,920,043 (1,917,833) | ranges overlap |
| (b) unexpired waits SR put+get | 2,741,477–2,768,028 (2,756,398) | 1,776,657–2,757,276 (2,694,664) | ranges overlap (shared-host spread) |
| (b) unexpired waits MR put+get+ack | 1,357,985–1,753,531 (1,404,715) | 1,575,567–1,789,934 (1,759,700) | ranges overlap |
| (c) deep 75%-expiring put | 1,324,876–2,685,409 (1,729,217) | 2,662,002–2,715,939 (2,694,917) | ranges overlap |
| (c) deep 75%-expiring drain(put_total) | 2,632,230–2,691,109 (2,682,525) | 2,585,736–2,608,330 (2,590,023) | new below old in all three pairs (ranges 0.9% apart, medians 3.5%); see below |

**Decision:** none rests on these rows. They do not run the functions this change edits (`replay_ack_seqs`, `replay_expire_seqs`, the read-only counts), and nothing covers Raft apply of queue acks or expiries, so their cost is unmeasured; in the case every follower and start-up replay hits, the change removes one `HashSet` allocation per call and stops the scan of `ready` early. The rows are kept as a check that put, get and ack did not move: five of six overlap. `(c) drain` is 1 to 4% lower on the new binary in each of the three pairs; `put_batch` and `get_into_writer` are not edited by this change, `QueueEntry` is still 64 bytes, and three pairs on a shared host cannot say whether that is code placement or chance. Not explained.

> *Raw output (`bf67ce73` vs. `this change`, 3 alternating pairs): trimmed in #2910 (32 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## One object, many clients: the gate held only until a write has its place in the log (#1941)

The change this measures: in Raft mode `RingAppend`, `DictPut`, `DictDelete`, unbounded `CounterAdd`, `QueuePut`, the one-call `QueueGet`, `QueueAck` and the reaper's expiry flush hold the object's durable gate only while the write is validated and submitted, wait for the commit outside it, and are applied in submission order. The acknowledgment is where it was: after the Raft commit, same quorum, same `fdatasync` on each member. The same change replaces the scan in `replay_ack_seqs` and `replay_expire_seqs` (a front pop or a binary search in place of a pass over the queue), which is what the removal rows show at one client.

- **Command**: `cargo bench -p rvisor-infra-data --bench shared_object`
- **`head`**: `4c0e1610`. **`base`**: `3304ebd0`, the record above (the two differ only in `crates/rvisor-infra-data` and `crates/rvisor-infra-log`; the bench file is the same).
- The two binaries were built once each and run in alternation, three rounds, in one sitting.
- **Toolchain & profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--bench` (release).
- **Machine**: shared AWS Linux `x86_64` host (`Linux 7.0.0-1014-aws`, `Intel(R) Xeon(R) Platinum 8488C`, 64 logical CPUs), three members on loopback, each with its log on the host's disk. 1-minute load average 5.6 to 11.2, recorded with each run below.

Ranges are over the three rounds. `gate` and `commit` are per durable write on the leader.

| row | clients | ops/s, base | ops/s, head | client p99 ms, base | client p99 ms, head | gate ms, base | gate ms, head | commit ms, base | commit ms, head |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `counter_add` | 1 | 185 to 194 | 183 to 200 | 7.6 to 7.9 | 6.4 to 8.3 | 0.00 to 0.00 | 0.00 to 0.00 | 4.9 to 5.0 | 4.7 to 5.1 |
| `counter_add` | 16 | 199 to 212 | 2,029 to 2,060 | 152.8 to 160.2 | 10.9 to 11.3 | 70.67 to 75.39 | 0.02 to 0.03 | 4.7 to 5.0 | 7.2 to 7.3 |
| `counter_add` | 64 | 212 to 230 | 7,147 to 7,941 | 638.2 to 963.5 | 12.0 to 12.9 | 274.32 to 297.17 | 0.21 to 0.28 | 4.5 to 4.9 | 7.1 to 8.0 |
| `counter_add_own_object` | 1 | 187 to 199 | 179 to 194 | 7.3 to 8.7 | 7.5 to 8.6 | 0.00 to 0.00 | 0.00 to 0.00 | 4.7 to 5.0 | 4.9 to 5.2 |
| `counter_add_own_object` | 16 | 2,052 to 2,145 | 1,995 to 2,136 | 10.4 to 12.4 | 10.1 to 11.6 | 0.00 to 0.00 | 0.00 to 0.00 | 7.1 to 7.5 | 7.1 to 7.7 |
| `counter_add_own_object` | 64 | 7,677 to 8,395 | 7,153 to 7,659 | 10.2 to 12.3 | 10.8 to 12.1 | 0.00 to 0.00 | 0.00 to 0.00 | 7.5 to 8.2 | 8.2 to 8.8 |
| `dict_put` | 1 | 179 to 196 | 189 to 197 | 7.6 to 8.2 | 7.6 to 7.9 | 0.00 to 0.00 | 0.00 to 0.00 | 4.7 to 5.2 | 4.8 to 4.9 |
| `dict_put` | 16 | 203 to 211 | 1,842 to 1,942 | 150.1 to 164.9 | 10.1 to 11.2 | 70.83 to 73.62 | 0.01 to 0.04 | 4.7 to 4.9 | 7.7 to 8.0 |
| `dict_put` | 64 | 217 to 232 | 6,548 to 6,818 | 643.8 to 866.3 | 13.3 to 13.7 | 271.37 to 291.25 | 0.25 to 0.26 | 4.5 to 4.8 | 8.3 to 8.7 |
| `queue_put` | 1 | 193 to 202 | 187 to 190 | 7.3 to 7.8 | 7.8 to 8.0 | 0.00 to 0.00 | 0.00 to 0.00 | 4.6 to 4.8 | 4.9 to 5.0 |
| `queue_put` | 16 | 205 to 231 | 1,716 to 1,932 | 152.2 to 207.1 | 11.1 to 12.4 | 64.70 to 72.87 | 0.03 to 0.05 | 4.3 to 4.8 | 7.7 to 8.7 |
| `queue_put` | 64 | 221 to 236 | 6,598 to 6,869 | 852.4 to 1227.1 | 13.7 to 13.7 | 266.83 to 284.17 | 0.23 to 0.28 | 4.4 to 4.7 | 8.3 to 8.6 |
| `queue_get_ack` | 1 | 90 to 99 | 142 to 152 | 12.3 to 13.8 | 8.1 to 10.0 | 0.00 to 0.00 | 0.00 to 0.00 | 7.9 to 8.9 | 4.6 to 5.1 |
| `queue_get_ack` | 16 | 135 to 140 | 1,366 to 1,481 | 123.3 to 131.2 | 16.6 to 19.7 | 103.45 to 107.30 | 0.04 to 0.08 | 7.2 to 7.5 | 6.4 to 7.3 |
| `queue_get_ack` | 64 | 146 to 153 | 4,438 to 4,610 | 487.4 to 509.8 | 20.0 to 20.9 | 406.47 to 428.93 | 0.32 to 0.34 | 7.0 to 7.5 | 6.6 to 6.8 |
| `queue_get_one_call` | 1 | 128 to 129 | 187 to 198 | 10.6 to 11.6 | 7.6 to 8.1 | 0.00 to 0.00 | 0.00 to 0.00 | 7.4 to 7.5 | 4.7 to 5.0 |
| `queue_get_one_call` | 16 | 135 to 140 | 2,055 to 2,106 | 226.0 to 239.8 | 10.2 to 11.9 | 106.51 to 111.16 | 0.03 to 0.04 | 7.2 to 7.5 | 7.1 to 7.2 |
| `queue_get_one_call` | 64 | 145 to 150 | 7,289 to 7,549 | 953.0 to 1380.3 | 12.7 to 13.2 | 421.29 to 435.98 | 0.33 to 0.38 | 7.3 to 7.6 | 7.3 to 7.7 |

What this shows:

- **One object is no longer limited to one commit at a time.** At 16 clients the shared-object rows go from 199 to 231 operations a second (135 to 140 for the removals) to 1,366 to 2,106, and at 64 clients from 145 to 236 to 4,438 to 7,941; the wait for the gate goes from 65 to 436 ms to under 0.4 ms. The ranges of base and head do not come near each other on any of these rows.
- **One object now commits what one object per client commits**: `counter_add` at 64 clients is 7,147 to 7,941 on one counter against 7,153 to 7,659 on 64 counters. The limit is the Raft group: a commit shared by 16 or 64 writers takes 6.4 to 8.7 ms against 4.6 to 5.2 alone.
- **Removals at one client are faster as well** (`queue_get_one_call` 128 to 129, then 187 to 198; commit 7.4 to 7.5 ms, then 4.7 to 5.0): with nobody waiting for the gate this is the replay scan, which on the base walked the queue for each removal on every member.
- **One counter per client at 64 clients: lower on the head in these three rounds, not in ten.** Here it is 7,153 to 7,659 against 7,677 to 8,395, the head lower in each round. Writes to different objects never waited for a gate, so they gain nothing and pay for the bookkeeping (a slot in the object's apply queue, a pending proposal looked up by token). That row alone was then run ten more times in alternation with the same two binaries (below): base 7,411 to 8,236, head 7,268 to 8,264, the head ahead in 3 rounds of 10, means 7,931 and 7,813. The spread of either is several times the gap between them, so no difference is established.

What it does not show: anything across machines (loopback hides the network round trip that a commit adds on a fleet), arm64, or a quiet host. The single-run numbers posted on #1941 for `08ac91a8` agree with these.

Decided: writes to one object share a commit (the shared-object rows). Nothing is decided about one object per client: the three rounds suggested a cost of a few percent at 64 clients and ten rounds do not confirm one.

> *Raw output, ten more alternated rounds of `counter_add_own_object` at 64 clients: trimmed in #2910 (40 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw output, three alternated rounds (`base` `3304ebd0`, `head` `4c0e1610`): trimmed in #2910 (199 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## What checking a job's grant costs (`job_grant`, #1606)

### Command

```bash
cargo bench -p rvisor-infra-data --bench job_grant
```

Three parts. Each compares its variants inside one invocation, a round at a time in an order that rotates, and prints the median of the rounds with the fastest and the slowest round. `--rounds <n>` changes the number of rounds (30 by default).

- **(a) The check alone**, in process: one read of the service clock and one `JobGrant::check_object` for `DictGet`, 2,000,000 a round, for a grant of 1 entry and one of 64 (the most a grant holds), beside the clock read by itself.
- **(b) A request** over loopback mTLS, 5,000 a round on one connection per variant: `DictGet` of one 64-byte value and `RingAppend` of 64 bytes, sent by an `api` peer (no grant and no check) and by a `worker` peer under a grant of 2 entries and of 64.
- **(c) Taking up a job**, 50 a round: `GrantPresent` on a connection that is already open, against a new mTLS connection and a `Ping`, which is what one connection per job would cost in place of a handle.

### Environment

- **Commit**: `6ef5325b` (the tree the three invocations below ran at; this record is the commit after it).
- **Toolchain and profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--bench` (the optimised `release` profile).
- **Machine**: shared AWS Linux `x86_64` host (`Linux 7.0.0-1014-aws`, `Intel(R) Xeon(R) Platinum 8488C`, 64 logical CPUs, 248 GiB of memory). The host is shared, so the command was run three times back to back and all three outputs are below.

### Decided

1. **The grant is checked on every request, clock included.** The check adds 3 ns to a request for a grant of one entry and 23 ns for a grant of 64 (37.8 to 38.8 ns and 57.7 to 59.2 ns against 34.6 to 35.4 ns for the clock read, over the three runs). The clock read is the larger part, 35 ns, and it is what makes a grant stop at its expiry without being presented again. Together that is under 60 ns on a request that takes 25 µs over loopback.
2. **Over the wire the check cannot be seen.** In (b) a request under a grant is between 5.4% faster and 6.4% slower than the same request from a peer with no grant, the sign changes from run to run and from row to row, and in every pair the ranges of the rounds overlap. Nothing is decided by (b) beyond that the cost is below what this host resolves.
3. **A handle on a shared connection, not a connection per job.** Presenting a grant takes 65 to 75 µs at the median (a signature check and one exchange). A new mTLS connection with one `Ping` takes 5.1 ms, about seventy times as long, and would be paid for every job at every data endpoint, with a server thread held per job. The handle costs four bytes a request and the lookup counted in (a) and (b).

### Not measured

- **arm64**, and a host that is not shared.
- **A real network.** Loopback makes the request as short as it gets, so the check's share is at its largest here.
- **The relay's side.** Nothing presents grants yet outside the tests; what a worker pays to keep handles for its jobs comes with that change.
- **Many grants on one connection.** A presentation scans the connection's grants for the job (at most 4,096); (c) presents 50 a round on a connection that grows to about 1,500, and its slowest rounds are in the output.

> *Raw output: trimmed in #2910 (48 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## What a job's fence costs (`job_grant`, #1606)

### Command

```bash
cargo bench -p rvisor-infra-data --bench job_grant
```

The benchmark of the section above with two additions, compared the same way (variants inside one invocation, a round at a time in an order that rotates, the median of 30 rounds with the fastest and the slowest):

- **In (a)**, a fourth row: the clock read, the check and the look at the job's fence that every request under a presented grant makes (one atomic load and a compare while the fence has not moved).
- **(d) What the fence costs a presentation**, on a node whose local log syncs every commit (`WalFdatasyncGroupCommit`, in a fresh directory under the system's temporary directory), over loopback mTLS: a job's first `GrantPresent`, which raises the job's fence and commits one record, 50 a round, each for a different job; the same 50 grants presented again, ten passes a round, which commit nothing; and a durable `DictPut` of 64 bytes by an `api` peer, 50 a round, which is one commit on the same log.

In (c) every grant is a job's first, so since this change each presentation there also raises a fence, on a log kept in memory.

### Environment

- **Commit**: `d1348139` (the tree the three invocations below ran at; this record is the commit after it).
- **Toolchain and profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--bench` (the optimised `release` profile).
- **Machine**: shared AWS Linux `x86_64` host (`Linux 7.0.0-1014-aws`, `Intel(R) Xeon(R) Platinum 8488C`, 64 logical CPUs, 248 GiB of memory). The log of (d) is on the host's root volume, ext4 on an NVMe-attached cloud volume. The host is shared, so the command was run three times back to back and all three outputs are below.

### Decided

1. **Every request under a grant is compared with its job's fence.** The look adds 0.7 to 0.8 ns to the check (38.4 ns in all three runs against 37.6 to 37.7 ns without it). It is what stops a superseded placement's handle on another connection while its grant has not expired.
2. **The fence a grant raises is committed, not kept in memory.** A job's first presentation on a shard takes 4.3 to 4.4 ms at the median, and a durable `DictPut` on the same log takes 4.1 to 4.3 ms in the same runs: the difference is between 0.1% and 4.0%, and the ranges of the rounds overlap in all three. So the raise costs one commit and nothing measurable beyond it. It is paid once for each placement of a job on each shard it has a grant for; the same grant presented again commits nothing and takes 0.12 ms at the median. Kept in memory instead, the fence would be gone after a restart or a leader change until the current placement presented again, and the superseded placement's unexpired grant would be accepted in between.
3. **(c) is unchanged by the raise on a log in memory**: 67 to 75 µs at the median, against 65 to 75 µs in the section above.

### Not measured

- **A Raft group.** There the raise is a quorum commit and not one local `fdatasync`; (d) is a single node. The comparison that carries over is that it costs what any other durable write costs on that deployment.
- **A disk other than this one.** One commit here is about 4 ms; the raise follows whatever the log's commit costs.
- **Why the repeated presentation in (d) is slower than a presentation in (c)** (122 µs against 67 to 75 µs at the median, with rounds from 65 to 346 µs), when it does less. The rounds of (d) alternate with ones that sleep in `fdatasync`; I did not separate that effect.
- **arm64**, a host that is not shared, a real network.

> *Raw output: trimmed in #2910 (63 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

### WAL handoff lock and equal-pair Raft admission (`job_grant`, #1606)

#### Command

```bash
cargo bench -p rvisor-infra-data --bench job_grant
```

Extends `job_grant` with two measurements in the same rotating-round invocation:

- **In (b)**, `RingAppend (durable)` over loopback mTLS on the in-memory log, comparing an `api` peer (no grant, skips `order_job_write`) against a `worker` peer under a grant of 2 and 64 entries (acquires `fences_ready.read()`, `grant_fences`, per-job `FenceCell::order.read()`, and `sessions` to re-compare the fence at the WAL handoff).
- **(e)**, repeated equal-pair `GrantPresent` on a one-voter Raft leader (which runs the leadership barrier before taking the equal-pair path).

#### Environment

- **Tree**: fix-round tree on top of merge `2a8b147d7` (recorded in the same commit).
- **Toolchain and profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--bench` (optimised `release` profile).
- **Machine**: shared Linux `x86_64` host (`Linux 6.18.58.1-microsoft-standard-WSL2`, `AMD Ryzen 9 9950X3D 16-Core Processor`, 32 logical CPUs, 78 GiB memory). Run three times back to back; all three outputs are below.

#### Observed

1. **WAL handoff lock (`RingAppend (durable)` in (b)).** Across the three runs, the medians for `api` vs `worker` (2 entries / 64 entries) are 97.1 vs 98.9 / 100.2 µs (run 1), 92.1 vs 93.3 / 92.0 µs (run 2), and 28.1 vs 43.5 / 61.4 µs (run 3), with round ranges overlapping completely in every run (`[24.6 to 113.7]` vs `[23.7 to 125.7]` in run 1; `[83.9 to 110.4]` vs `[32.4 to 105.7]` in run 2; `[20.6 to 98.7]` vs `[20.3 to 99.6]` in run 3). On this shared host, loopback mTLS scheduling jitter is wider than the uncontended `order_job_write` lock and fence comparison overhead, so no extra latency above the transport noise floor is resolved.
2. **Equal-pair Raft admission ((e)).** Repeated equal-pair `GrantPresent` on a one-voter in-memory Raft leader takes 169.5 to 263.8 µs at the median across the three runs (`[165.1 to 326.0]` across all rounds).

#### Not measured

- Contended multi-job admission or raise-vs-writer contention on `fenced_session_gate` / `FenceCell::order`.
- Multi-voter Raft quorum latency for (e), arm64, or a dedicated unshared host.

> *Raw output: trimmed in #2910 (78 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## One object, many clients: a write whose wait ran out keeps its place (#1991)

The change this measures: a durable write whose wait for the Raft commit runs out is parked in its object's apply queue instead of dropped, and the reaper's tick asks the log what became of it. On the acknowledged path that adds one status comparison per drained slot and `PendingProposal::wait_or_keep` in place of `wait`. The question is whether writes that do not time out pay for it.

- **Command**: `cargo bench -p rvisor-infra-data --bench shared_object`
- **`head`**: `1ad6ff78`. **`base`**: `c33c5118`, the pipelining change of the record above with `main` merged in. The base binary was built from the head's tree with the seven `.rs` files that differ between the two commits replaced by `c33c5118`'s (`git diff --name-only c33c5118 1ad6ff78 -- '*.rs'`); the bench file is the same in both.
- The two binaries were built once each and run in alternation, three rounds, in one sitting.
- **Toolchain & profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--bench` (release).
- **Machine**: shared AWS Linux `x86_64` host (`Linux 7.0.0-1014-aws`, `Intel(R) Xeon(R) Platinum 8488C`, 64 logical CPUs), three members on loopback, each with its log on the host's disk. 1-minute load average 6.7 to 9.0, recorded with each run below.

Ranges are over the three rounds. `commit` is per durable write on the leader. `head ahead` counts the rounds in which the head's ops/s was the higher of the pair; `*` marks a row whose two ranges do not overlap.

| row | clients | ops/s, base | ops/s, head | client p99 ms, base | client p99 ms, head | commit ms, base | commit ms, head | head ahead |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `counter_add` | 1 | 181 to 194 | 194 to 217 | 7.5 to 8.0 | 6.7 to 8.1 | 4.8 to 5.1 | 4.3 to 4.8 | 3 of 3 |
| `counter_add` | 4 | 452 to 532 | 491 to 562 | 9.2 to 13.3 | 9.6 to 10.5 | 7.2 to 8.4 | 6.8 to 7.7 | 2 of 3 |
| `counter_add` | 8 | 906 to 1,000 | 1,027 to 1,080 | 10.4 to 11.9 | 10.1 to 11.1 | 7.5 to 8.4 | 7.0 to 7.4 | 3 of 3 * |
| `counter_add` | 16 | 1,768 to 2,081 | 1,930 to 2,022 | 10.8 to 11.0 | 11.5 to 11.8 | 7.2 to 8.6 | 7.3 to 7.8 | 2 of 3 |
| `counter_add` | 64 | 7,253 to 7,546 | 7,392 to 7,476 | 12.5 to 12.9 | 11.3 to 12.2 | 7.5 to 7.9 | 7.5 to 7.7 | 2 of 3 |
| `counter_add_own_object` | 1 | 185 to 192 | 193 to 200 | 7.6 to 8.3 | 7.3 to 8.0 | 4.9 to 5.0 | 4.6 to 4.8 | 3 of 3 * |
| `counter_add_own_object` | 4 | 497 to 542 | 499 to 548 | 10.3 to 11.9 | 9.6 to 12.0 | 7.0 to 7.7 | 6.9 to 7.7 | 2 of 3 |
| `counter_add_own_object` | 8 | 912 to 1,056 | 1,003 to 1,043 | 10.2 to 11.5 | 10.0 to 12.2 | 7.2 to 8.4 | 7.3 to 7.6 | 2 of 3 |
| `counter_add_own_object` | 16 | 1,660 to 2,195 | 1,881 to 1,970 | 10.7 to 11.7 | 10.8 to 12.9 | 6.9 to 9.3 | 7.8 to 8.1 | 2 of 3 |
| `counter_add_own_object` | 64 | 7,177 to 7,882 | 7,369 to 7,503 | 11.3 to 12.7 | 10.3 to 12.3 | 7.9 to 8.8 | 8.3 to 8.5 | 2 of 3 |
| `dict_put` | 1 | 185 to 200 | 181 to 192 | 7.2 to 8.9 | 7.6 to 8.2 | 4.7 to 5.0 | 4.8 to 5.1 | 0 of 3 |
| `dict_put` | 4 | 492 to 500 | 421 to 506 | 10.3 to 11.9 | 9.5 to 11.3 | 7.6 to 7.7 | 7.5 to 9.1 | 1 of 3 |
| `dict_put` | 8 | 930 to 994 | 925 to 1,021 | 10.8 to 12.1 | 10.3 to 11.0 | 7.6 to 8.2 | 7.4 to 8.2 | 2 of 3 |
| `dict_put` | 16 | 1,810 to 1,900 | 1,836 to 1,955 | 10.4 to 12.5 | 11.4 to 12.5 | 7.8 to 8.2 | 7.6 to 8.1 | 2 of 3 |
| `dict_put` | 64 | 6,450 to 6,669 | 6,399 to 7,000 | 13.1 to 14.6 | 13.2 to 14.7 | 8.6 to 8.8 | 8.0 to 8.9 | 2 of 3 |
| `queue_put` | 1 | 188 to 227 | 188 to 200 | 6.9 to 7.7 | 7.6 to 8.0 | 4.2 to 4.9 | 4.7 to 5.0 | 2 of 3 |
| `queue_put` | 4 | 499 to 512 | 453 to 504 | 9.9 to 11.1 | 10.5 to 11.3 | 7.5 to 7.6 | 7.5 to 8.4 | 0 of 3 |
| `queue_put` | 8 | 959 to 1,011 | 884 to 1,039 | 10.8 to 11.0 | 10.4 to 12.1 | 7.5 to 8.0 | 7.3 to 8.6 | 1 of 3 |
| `queue_put` | 16 | 1,848 to 1,990 | 1,895 to 2,034 | 11.1 to 12.4 | 10.8 to 12.6 | 7.4 to 8.1 | 7.3 to 7.9 | 1 of 3 |
| `queue_put` | 64 | 6,596 to 7,046 | 6,468 to 6,710 | 12.4 to 13.9 | 13.0 to 15.2 | 8.0 to 8.7 | 8.4 to 8.8 | 1 of 3 |
| `queue_get_ack` | 1 | 141 to 156 | 147 to 155 | 9.1 to 9.6 | 9.3 to 9.4 | 4.7 to 5.1 | 4.9 to 5.0 | 2 of 3 |
| `queue_get_ack` | 4 | 390 to 435 | 412 to 435 | 15.1 to 15.8 | 13.9 to 15.3 | 6.3 to 6.7 | 5.9 to 6.6 | 2 of 3 |
| `queue_get_ack` | 8 | 761 to 791 | 683 to 851 | 15.5 to 17.2 | 14.4 to 15.9 | 6.9 to 7.0 | 6.3 to 7.2 | 2 of 3 |
| `queue_get_ack` | 16 | 1,457 to 1,513 | 1,372 to 1,456 | 16.0 to 17.0 | 16.8 to 19.1 | 6.6 to 6.8 | 6.5 to 7.0 | 0 of 3 * |
| `queue_get_ack` | 64 | 4,199 to 4,461 | 4,274 to 4,631 | 20.6 to 22.8 | 19.6 to 24.0 | 6.7 to 7.2 | 6.8 to 7.2 | 3 of 3 |
| `queue_get_one_call` | 1 | 189 to 201 | 196 to 198 | 7.3 to 8.1 | 6.5 to 7.9 | 4.7 to 4.9 | 4.7 to 4.8 | 2 of 3 |
| `queue_get_one_call` | 4 | 496 to 563 | 540 to 553 | 9.7 to 11.3 | 9.6 to 10.6 | 6.7 to 7.7 | 6.9 to 7.0 | 2 of 3 |
| `queue_get_one_call` | 8 | 875 to 1,074 | 1,005 to 1,072 | 10.0 to 11.1 | 10.0 to 12.0 | 7.0 to 8.7 | 7.1 to 7.5 | 2 of 3 |
| `queue_get_one_call` | 16 | 2,000 to 2,074 | 1,946 to 2,158 | 10.2 to 11.3 | 10.2 to 11.4 | 7.2 to 7.4 | 6.9 to 7.6 | 1 of 3 |
| `queue_get_one_call` | 64 | 7,259 to 7,611 | 7,242 to 7,451 | 11.5 to 12.6 | 12.0 to 13.1 | 7.2 to 7.7 | 7.5 to 7.7 | 1 of 3 |

What this shows:

- **No difference is established.** The ranges overlap on 27 of 30 rows. The three that do not point both ways: the head is ahead on `counter_add` at 8 clients and `counter_add_own_object` at 1, and behind on `queue_get_ack` at 16 (1,372 to 1,456 against 1,457 to 1,513, about 4%). Over all rows the head had the higher ops/s in 52 of 90 pairs. On this host one binary's rows move by more than that from round to round (`counter_add_own_object` at 16 clients on the base: 1,660 to 2,195).
- No write timed out in any run (`errors=0` in all 180 rows), so nothing was parked: this measures the path every acknowledged write takes, not the parked one.

What it does not show: the cost of a parked write (the comparison of resolvers at 64 parked queues is a scratch test reported on #2035, and the fleet trials are the orchestrator's on #1991), anything across machines, arm64, or a quiet host.

Decided: nothing is traded away on the acknowledged path that this host can show, so the fix for #1991 does not wait on a performance question.

> *Raw output, three alternated rounds (`base` `c33c5118`, `head` `1ad6ff78`): trimmed in #2910 (199 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## One object, many clients: the seventh round of #2035 and the export boundary (#2344)

The change this measures: the seventh fix round of #2035 (three commits on `4d854a8e`). On the acknowledged path it adds, for every durable write, one branch per drained slot (was this write parked?), and for a queue get also one flag carried through the selection and the wait and one read of the pending count under the gate. The count of parked applies, the snapshot's two checks and the regional round's two reads per object are off this path. The ruling on #2344 asks that the normal path be measured.

- **Command**: `cargo bench -p rvisor-infra-data --bench shared_object`, and for the two get workloads alone `cargo bench -p rvisor-infra-data --bench shared_object -- --ops queue_get_ack,queue_get_one_call`
- **`head`**: `23b4fce4`. **`base`**: `4d854a8e`, the sixth round, three commits earlier on the branch. Each binary was built once from its own tree in one build directory; the bench file is the same in both.
- **Toolchain & profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--bench` (release).
- **Machine**: shared AWS Linux `x86_64` host (`Linux 7.0.0-1017-aws`, `Intel(R) Xeon(R) 6975P-C`, 96 logical CPUs), three members on loopback, each with its log on the host's disk. Other builds and tests ran on the host throughout; the 1-minute load average is recorded with each run below (8.4 to 39.1).
- **Three sittings, all reported.** (1) Three alternated rounds, base first in each: the base's third run stopped in the bench's own preload of the queue (`Timeout`: the bench's cluster lost its leader), so that sitting has 20 complete rows and is not the table. (2) The same again, complete: the first table. (3) Because the rows that differed in (2) are the get's, the two get workloads alone, six rounds, the order of the two binaries swapped each round: the second table.

Ranges are over the rounds of a sitting. `commit` is per durable write on the leader. `head ahead` counts the rounds in which the head's ops/s was the higher of the pair; `*` marks a row whose two ranges do not overlap.

**Second sitting, every row, three rounds, base first in each round:**

| row | clients | ops/s, base | ops/s, head | client p99 ms, base | client p99 ms, head | commit ms, base | commit ms, head | head ahead |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `counter_add` | 1 | 678 to 773 | 755 to 828 | 3.7 to 4.0 | 3.5 to 4.0 | 1.2 to 1.4 | 1.1 to 1.2 | 3 of 3 |
| `counter_add` | 4 | 2,043 to 2,092 | 1,902 to 2,198 | 3.7 to 4.3 | 3.1 to 11.0 | 1.8 to 1.8 | 1.6 to 1.9 | 2 of 3 |
| `counter_add` | 8 | 3,985 to 4,274 | 4,001 to 4,095 | 3.9 to 4.8 | 4.4 to 5.3 | 1.7 to 1.8 | 1.8 to 1.8 | 1 of 3 |
| `counter_add` | 16 | 8,061 to 8,421 | 8,123 to 8,729 | 4.1 to 4.6 | 2.6 to 4.9 | 1.7 to 1.8 | 1.7 to 1.8 | 2 of 3 |
| `counter_add` | 64 | 27,210 to 30,103 | 27,888 to 30,667 | 4.7 to 6.5 | 5.6 to 9.9 | 1.7 to 1.8 | 1.7 to 1.9 | 2 of 3 |
| `counter_add_own_object` | 1 | 681 to 837 | 680 to 844 | 3.1 to 4.4 | 2.0 to 3.8 | 1.1 to 1.4 | 1.1 to 1.4 | 1 of 3 |
| `counter_add_own_object` | 4 | 2,070 to 2,225 | 1,651 to 2,234 | 3.3 to 4.7 | 2.4 to 28.3 | 1.7 to 1.8 | 1.6 to 2.3 | 1 of 3 |
| `counter_add_own_object` | 8 | 4,099 to 4,376 | 896 to 4,473 | 3.3 to 4.4 | 2.5 to 36.8 | 1.7 to 1.8 | 1.6 to 8.8 | 1 of 3 |
| `counter_add_own_object` | 16 | 8,134 to 8,563 | 7,631 to 9,427 | 3.5 to 4.4 | 2.6 to 10.4 | 1.7 to 1.8 | 1.6 to 2.0 | 2 of 3 |
| `counter_add_own_object` | 64 | 29,678 to 33,000 | 24,900 to 33,891 | 4.2 to 6.4 | 3.1 to 19.9 | 1.9 to 2.1 | 1.8 to 2.5 | 1 of 3 |
| `dict_put` | 1 | 721 to 799 | 391 to 824 | 2.2 to 4.9 | 2.0 to 4.4 | 1.2 to 1.3 | 1.1 to 2.4 | 1 of 3 |
| `dict_put` | 4 | 2,080 to 2,188 | 1,275 to 2,196 | 2.6 to 4.3 | 2.6 to 5.7 | 1.6 to 1.8 | 1.6 to 2.9 | 1 of 3 |
| `dict_put` | 8 | 4,132 to 4,283 | 1,781 to 4,449 | 2.7 to 4.5 | 2.6 to 27.9 | 1.6 to 1.8 | 1.6 to 4.3 | 2 of 3 |
| `dict_put` | 16 | 7,767 to 8,414 | 6,771 to 8,419 | 2.8 to 5.7 | 2.8 to 5.0 | 1.6 to 1.8 | 1.6 to 2.1 | 1 of 3 |
| `dict_put` | 64 | 24,741 to 29,982 | 19,016 to 28,485 | 6.5 to 9.6 | 6.2 to 10.8 | 1.8 to 2.0 | 1.7 to 2.8 | 0 of 3 |
| `queue_put` | 1 | 669 to 817 | 544 to 828 | 2.3 to 4.4 | 1.9 to 4.0 | 1.1 to 1.4 | 1.2 to 1.7 | 1 of 3 |
| `queue_put` | 4 | 2,026 to 2,212 | 1,666 to 2,196 | 2.4 to 4.6 | 2.6 to 5.0 | 1.7 to 1.8 | 1.6 to 2.2 | 1 of 3 |
| `queue_put` | 8 | 4,036 to 4,369 | 3,482 to 4,320 | 3.2 to 4.9 | 2.6 to 5.2 | 1.7 to 1.8 | 1.6 to 2.2 | 1 of 3 |
| `queue_put` | 16 | 3,357 to 8,605 | 7,961 to 8,506 | 2.8 to 54.7 | 2.7 to 4.5 | 1.7 to 4.6 | 1.6 to 1.8 | 2 of 3 |
| `queue_put` | 64 | 8,422 to 28,188 | 27,818 to 28,874 | 8.0 to 59.9 | 6.1 to 7.0 | 1.8 to 7.1 | 1.7 to 1.9 | 3 of 3 |
| `queue_get_ack` | 1 | 603 to 716 | 624 to 676 | 2.9 to 4.8 | 4.0 to 4.5 | 1.1 to 1.3 | 1.2 to 1.2 | 1 of 3 |
| `queue_get_ack` | 4 | 1,476 to 1,743 | 1,078 to 1,552 | 5.3 to 6.3 | 6.8 to 7.4 | 1.4 to 1.5 | 1.5 to 2.1 | 0 of 3 |
| `queue_get_ack` | 8 | 2,696 to 2,766 | 1,938 to 2,674 | 4.7 to 6.1 | 7.8 to 8.7 | 1.5 to 1.6 | 1.6 to 2.1 | 0 of 3 * |
| `queue_get_ack` | 16 | 5,296 to 5,794 | 4,130 to 5,229 | 4.8 to 8.4 | 5.6 to 7.8 | 1.6 to 1.8 | 1.6 to 2.0 | 0 of 3 * |
| `queue_get_ack` | 64 | 17,140 to 17,558 | 14,594 to 17,040 | 6.8 to 11.0 | 5.9 to 9.6 | 1.5 to 1.6 | 1.5 to 1.9 | 0 of 3 * |
| `queue_get_one_call` | 1 | 773 to 873 | 664 to 803 | 1.8 to 3.7 | 2.3 to 4.0 | 1.1 to 1.2 | 1.2 to 1.4 | 1 of 3 |
| `queue_get_one_call` | 4 | 2,021 to 2,309 | 1,847 to 2,211 | 2.5 to 5.5 | 2.4 to 5.5 | 1.6 to 1.9 | 1.7 to 2.0 | 1 of 3 |
| `queue_get_one_call` | 8 | 4,273 to 4,334 | 4,012 to 4,405 | 2.7 to 4.0 | 2.5 to 4.6 | 1.6 to 1.7 | 1.6 to 1.8 | 1 of 3 |
| `queue_get_one_call` | 16 | 7,988 to 8,637 | 2,251 to 8,542 | 2.6 to 4.5 | 2.9 to 28.7 | 1.7 to 1.8 | 1.6 to 6.8 | 1 of 3 |
| `queue_get_one_call` | 64 | 23,912 to 26,490 | 27,012 to 28,575 | 6.7 to 10.0 | 5.5 to 6.4 | 1.8 to 2.0 | 1.7 to 1.8 | 3 of 3 * |

**Third sitting, the two get workloads, six rounds, order swapped each round:**

| row | clients | ops/s, base | ops/s, head | client p99 ms, base | client p99 ms, head | commit ms, base | commit ms, head | head ahead |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `queue_get_ack` | 1 | 289 to 701 | 648 to 732 | 3.1 to 23.4 | 3.0 to 4.7 | 1.1 to 3.0 | 1.1 to 1.2 | 2 of 6 |
| `queue_get_ack` | 4 | 1,413 to 1,973 | 1,558 to 1,834 | 4.5 to 7.9 | 4.6 to 8.1 | 1.3 to 1.7 | 1.3 to 1.6 | 3 of 6 |
| `queue_get_ack` | 8 | 2,368 to 2,955 | 1,950 to 3,065 | 5.8 to 25.9 | 4.9 to 31.2 | 1.5 to 1.9 | 1.5 to 2.3 | 4 of 6 |
| `queue_get_ack` | 16 | 4,553 to 5,459 | 4,062 to 5,490 | 5.1 to 14.8 | 5.4 to 10.4 | 1.6 to 1.9 | 1.6 to 2.1 | 4 of 6 |
| `queue_get_ack` | 64 | 7,075 to 16,076 | 11,047 to 16,406 | 9.1 to 57.2 | 7.5 to 13.9 | 1.6 to 4.7 | 1.7 to 2.5 | 4 of 6 |
| `queue_get_one_call` | 1 | 421 to 819 | 243 to 821 | 2.9 to 6.3 | 2.7 to 23.6 | 1.2 to 2.2 | 1.2 to 4.0 | 4 of 6 |
| `queue_get_one_call` | 4 | 1,416 to 2,144 | 1,775 to 2,145 | 4.1 to 7.9 | 3.9 to 5.7 | 1.7 to 2.6 | 1.7 to 2.1 | 4 of 6 |
| `queue_get_one_call` | 8 | 4,078 to 4,333 | 3,262 to 4,350 | 2.7 to 4.7 | 2.7 to 32.1 | 1.7 to 1.8 | 1.7 to 2.3 | 2 of 6 |
| `queue_get_one_call` | 16 | 8,373 to 8,671 | 6,448 to 8,641 | 2.6 to 4.9 | 2.6 to 14.2 | 1.6 to 1.7 | 1.6 to 2.3 | 1 of 6 |
| `queue_get_one_call` | 64 | 26,643 to 31,348 | 26,339 to 31,346 | 6.0 to 14.1 | 4.6 to 9.2 | 1.7 to 1.9 | 1.7 to 2.0 | 4 of 6 |

What this shows:

- **No difference is established.** In the second sitting the ranges overlap on 26 of 30 rows. The four that do not: `queue_get_ack` at 8, 16 and 64 clients, where the head is behind (at 16: 4,130 to 5,229 against 5,296 to 5,794), and `queue_get_one_call` at 64, where it is ahead. The get is the path this round changes, so those rows were run again alone with the order swapped each round: the ranges overlap on all ten rows, and the head had the higher ops/s in 32 of 60 pairs (4 of 6 on each of the three `queue_get_ack` rows that had differed).
- The first sitting's 20 complete rows had two with ranges apart, both with the head behind (`dict_put` at 8 clients, `queue_put` at 16); neither is apart in the second sitting.
- In the two sittings where the base ran first in every round the head had the higher ops/s in 25 of 60 and 37 of 90 pairs; with the order swapped, 32 of 60. The swapped order was run for the get workloads only.
- One binary's rows move by more than any of these gaps from round to round on this host (`counter_add_own_object` at 8 clients on the head in the second sitting: 896 to 4,473).
- No write timed out in any counted interval (`errors=0` in all 470 rows), so nothing was parked while a row was being measured: the rows measure the path every acknowledged write takes. The bench discards each row's warm-up and starts its error count after it, so a timeout in a warm-up would not show here.

What it does not show: the cost of a parked write's apply (two atomic updates and a weak-reference upgrade), of a refused or successful snapshot (the registry's mutex twice), or of the regional round's two reads per object, none of which this benchmark runs; anything across machines, arm64, or a quiet host.

Decided: the seventh round does not wait on a performance question. Nothing this host can resolve is traded away on the acknowledged path.

> *Raw output, second sitting (`base` `4d854a8e`, `head` `23b4fce4`): trimmed in #2910 (199 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw output, third sitting (the two get workloads, order swapped each round): trimmed in #2910 (157 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

> *Raw output, first sitting (the base's third run stopped in the preload): trimmed in #2910 (193 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## Local-WAL burst admission under the gate (#2159)

What the change to the single-node durable burst path costs a burst on one counter: the admission check moves from prepare to under the object's gate, and a burst that owns slots tries a gate before it blocks on it.

- **Command**, run in each tree: `RVRP_BENCH_CASE='P=16 fdatasync' RVRP_BENCH_TRIALS=1 cargo bench -p rvisor-infra-data --bench rvrp -- rvdt_vs_rvrp_same_run`. Sixteen connections each send sixteen pipelined durable adds per round to one counter on a group-commit WAL. The RVDT clients connect directly to the data server. Both RVRP rows connect directly to an in-process `DataRpcServer`, and `RVRP-worker` selects that server's connection worker.
- **Commits**: base `895b75a5` (#2035's head) and this change `b63e4f87` (the third round, which sends each frame of a counter run without headroom through ordinary dispatch, on the merge of that base), each built in its own directory on the same machine, invoked alternately (base, head, three times). The build copies carry no Git metadata, so the benchmark prints `commit: unknown`.
- **Toolchain and profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, Cargo's bench profile.
- **Machine**: shared x86_64 Linux 7.0 host, Intel Xeon 6975P-C, 96 logical CPUs, load average 13 to 17 from other builds and tests during the runs (the figure before each invocation is in the output).

| transport | base, three runs (ops/s) | this change, three runs (ops/s) |
|---|---|---|
| RVDT | 45,426 / 48,309 / 46,578 | 47,404 / 46,210 / 45,575 |
| RVRP | 47,990 / 43,387 / 45,259 | 49,384 / 40,433 / 44,659 |
| RVRP-worker | 35,328 / 39,434 / 41,301 | 38,151 / 36,846 / 39,923 |

**Decided**: nothing about throughput. The two ranges overlap for every transport and the spread within each tree is wider than any gap between them, on a host that was busy. The change is made for correctness (the logged record is what was applied; no wait on a gate while owning a slot) and its cost is counted from the source in #2159's pull request: per run of counter adds, one read of the counter under the gate where there was one per frame before it, and one atomic load.

> *(Raw output block trimmed in #2910 — 54 lines omitted; settled summary/headline numbers are preserved in this section and full raw logs remain in git history.)*

## A durable counter write refused after its record is logged answers `Timeout` (#2277)

What the change costs the durable add: on a local log, the result of the apply passes through one function (`ObjectEntry::logged_counter_error`) that returns it unchanged unless it is a refusal on a counter that is not durable by default. The workload below is the path it is on: a counter created with the default `durable_default = false`, a group-commit WAL, every add flagged durable.

- **Command**, run for each tree: `RVRP_BENCH_CASE='P=16 fdatasync' RVRP_BENCH_TRIALS=1 cargo bench -p rvisor-infra-data --bench rvrp -- rvdt_vs_rvrp_same_run`. Sixteen connections each send sixteen pipelined durable adds per round to one counter.
- **Commits**: base `f5aa19db` and this change `227a7dac`. The two differ outside tests and documents only in `src/service.rs`; one build directory held `227a7dac`, and for the base runs that one file was replaced by `f5aa19db`'s (the commit's diff applied in reverse, then restored and compared). Eight invocations, alternated with the order swapped each round: this change, base, base, this change, this change, base, base, this change.
- **Toolchain and profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, Cargo's bench profile.
- **Machine**: shared x86_64 Linux 7.0 host, Intel Xeon Platinum 8488C, 64 logical CPUs. No other build or test of the data lead's ran on it during the sitting; the load average from other users rose from 4.4 to 9.1 (the figure before each invocation is in the output).

| transport | base, four runs (ops/s) | this change, four runs (ops/s) |
|---|---|---|
| RVDT | 33,244 / 33,231 / 32,784 / 34,169 | 34,170 / 29,487 / 33,103 / 32,700 |
| RVRP | 33,123 / 34,340 / 33,772 / 36,156 | 36,157 / 30,380 / 33,093 / 31,985 |
| RVRP-worker | 30,158 / 28,753 / 31,708 / 29,620 | 31,719 / 27,640 / 28,240 / 30,205 |

**Decided**: nothing about throughput. For every transport the two ranges overlap and the spread within a tree (RVDT: 1,385 ops/s on the base, 4,683 on this change, whose second round was the slowest invocation of the sitting on all three transports) is wider than the gap between the medians. The change is made for correctness (#2277); from the source, the acknowledged add gains a `map_err` that an `Ok` passes through. `shared_object`'s counter rows were not run: they use a replicated log and counters durable by default, where the function returns its argument on every path.

> *(Raw output block trimmed in #2910 — 64 lines omitted; settled summary/headline numbers are preserved in this section and full raw logs remain in git history.)*

## The first read after a handoff (`job_grant`, #1606)

### Command

```bash
cargo bench -p rvisor-infra-data --bench job_grant
```

The benchmark of the two sections above with one more part. A request under a grant now waits, the first time it reaches an object after its job's fence rose on the node, until every record the log took for that object before the raise has been applied (the object's gate is taken and released, and the object's apply queue is waited on); the object then remembers the raise's log index, and later requests load one atomic and compare. Part **(f)** measures that in process (`DataService::dispatch_frame_for_caller`, `CounterGet`), 50 handoffs a round, each a higher placement epoch of one job presented with `verify_grant`:

- **Counters nobody writes**, on a log kept in memory: a grant names 64 counters. After each raise the new placement reads all 64 three times over; a round's value is the mean for one read of the first pass, of the second and of the third. A fourth row is the same pass by a caller with no grant, made before the raise on one handoff and after the three passes on the next.
- **A counter being written**, on a local log that syncs every commit (`WalFdatasyncGroupCommit`, in a fresh directory under the system's temporary directory): one thread keeps a durable `CounterAdd` in flight on one counter throughout. After each raise exactly one read is timed, the first the new placement makes: of the written counter on one handoff, of a counter nobody writes on the next, so both rows are measured in the same position, straight after a raise that slept in `fdatasync`. A round's value is the mean of its 25 such reads. The third row is the writer's own mean time for an add in the same round.

Each row is the median of 30 rounds with the fastest and the slowest. In (f) the variants cannot rotate (a first read is first), which is why the second half alternates which counter takes the first position.

### Environment

- **Commit**: `30709a44` (the tree the three invocations below ran at, but for one sentence of `WIRE_PROTOCOL.md`; this record is the commit after it).
- **Toolchain and profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--bench` (the optimised `release` profile).
- **Machine**: shared AWS Linux `x86_64` host (`Linux 7.0.0-1017-aws`, `Intel(R) Xeon(R) 6975P-C`, 96 logical CPUs, 743 GiB of memory), load average 10 to 19 while it ran. The log of the second half of (f) is on the host's root volume, ext4 on a non-rotational cloud volume. The host is shared, so the command was run three times back to back and all three outputs are below.

### Decided

1. **The check is made on the read side, on the object, and not by making a raise wait for the job's writes in flight.** On an object nobody is writing, a placement's first read costs 19 to 20 ns more than its second (160.2, 158.8 and 160.8 ns at the median against 140.4, 138.8 and 141.7 ns; the ranges of the rounds do not overlap in any run), once for each object a placement reaches. The second and third reads differ by 0.4 to 1.6 ns, inside the spread of their rounds, so what remains on later reads (one load and a compare) is not measurable here. A caller with no grant takes neither (48.5 to 50.2 ns). The 90 ns between it and a read under a grant is, from the source, the per-request work of a grant that the sections above measure in parts (the clock read, the search of a 64-entry grant, the look at the fence), not this change.
2. **On the object being written, the first read after a raise is not measurably slower than the same read of an idle object in the same position**: 3.3, 3.6 and 3.8 µs against 2.8, 3.3 and 3.4 µs at the median, with rounds from 0.6 to 4.7 µs for both, so the spread is several times the gap and the gap is not decided. What is decided is the scale: a wait, when there is one, is under a few microseconds against 3.2 to 4.1 ms for the durable add it waits behind. That is what the mechanism predicts: the raise is itself a commit on the same log, so a record ordered before it has synced by the time the raise returns, and the read waits only for the writer's thread to wake and apply.
3. **A caller without a grant pays nothing, and a raise only stores its log index.** A write under a grant goes through the same object lookup as a read, so it makes the same look.

### Not measured

- **The alternative, a raise that waits for the job's writes in flight.** It was not built: it puts a count on every write under a grant and makes a raise wait as long as the slowest commit the old placement has in flight. With the read-side check at 20 ns once an object and no measurable wait, I did not build it to compare.
- **How many of the timed first reads found a record still to be applied.** The benchmark does not count them; the two tests that stop a writer between its commit and its apply (`tests/region_blackout.rs`) show the wait happens and ends.
- **A replicated log.** There a write holds its object's gate from before its proposal until it has applied, so a placement's first read of an object waits for whatever write is in flight on it, up to one quorum commit, whether or not that write was ordered before the raise. The test covers it on three voters; no number was taken. #2007 shortens the gate there and makes every linearizable read wait for the applies in flight on its object, which covers this case by itself.
- **The same over mTLS.** A first version timed `DictGet` over a loopback connection; a request there takes about 36 µs and the reads after a raise that slept in `fdatasync` got faster by position whichever object they read, so it could not show a 20 ns difference and was replaced before this record.
- **arm64**, a host that is not shared.

> *Raw output: trimmed in #2910 (99 raw log lines omitted; settled summary/headline numbers are preserved above and full raw logs remain in git history).*

## Enforce `DataService::start_serving` handoff on direct dispatch and `DataRpcHandler::new` (#2416)

What the change puts on the dispatch hot path: one `AtomicBool::load(Ordering::Acquire)` (`serving_ready`, stored next to the read-mostly `shutdown` and `any_durable_default` flags) at the top of `DataService::dispatch_frame_for_caller` (and `dispatch_durable_burst` / `try_ring_fetch_or_park`), with a `#[cold] #[inline(never)]` error path. `DataRpcHandler::new` runs `start_serving()?` once at construction time.

- **Command**, run for each tree: `cargo bench -p rvisor-infra-data --bench shared_object`.
- **Commits**: base `e273043a5` and this change `d0f1a4581` (before this `BENCHMARKS.md` update). Four invocations, alternated in ABBA order: base round 1, this change round 1, this change round 2, base round 2.
- **Toolchain and profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, Cargo's `bench` profile (`--release` / optimized).
- **Machine**: shared x86_64 Linux 6.18.58.1-microsoft-standard-WSL2 host, AMD Ryzen 9 9950X3D 16-Core Processor, 32 logical CPUs. Load average before each invocation is recorded in the raw output below.

Summary (`clients=1` `rest_us` and `clients=64` `ops/s`, two runs each):

| workload | base `c=1` `rest_us` | this change `c=1` `rest_us` | base `c=64` `ops/s` | this change `c=64` `ops/s` |
|---|---|---|---|---|
| `counter_add` | 121 / 131 | 115 / 114 | 10,160 / 12,328 | 16,419 / 17,316 |
| `counter_add_own_object` | 113 / 120 | 123 / 120 | 25,087 / 18,811 | 12,868 / 24,650 |
| `dict_put` | 128 / 159 | 131 / 115 | 10,960 / 12,879 | 13,602 / 13,378 |
| `queue_put` | 154 / 163 | 119 / 120 | 10,465 / 13,580 | 17,513 / 11,222 |
| `queue_get_ack` | 615 / 602 | 586 / 610 | 5,701 / 6,421 | 5,067 / 6,067 |
| `queue_get_one_call` | 165 / 118 | 164 / 154 | 16,841 / 16,412 | 16,441 / 17,341 |

**Decided**: keep the `serving_ready: AtomicBool` guard in `dispatch_frame_for_caller`, `dispatch_durable_burst`, and `try_ring_fetch_or_park`. Across all six workloads, the two runs overlap within the shared host's run-to-run spread and show no measurable cost from the single read-mostly `Acquire` load (on x86-64, a plain load from the same cache line as `shutdown` and `any_durable_default`).

> *(Raw output block trimmed in #2910 — 135 lines omitted; settled summary/headline numbers are preserved in this section and full raw logs remain in git history.)*


## Per-object durable apply boundary for snapshots and cross-region exports (#2301)

What the change puts on the durable apply hot path: one per-object `AtomicU64` (`DurableApplyQueue::apply_state`, storing active applies in the low 32 bits and started applies in the high 32 bits) incremented (`fetch_add(APPLY_STARTED | 1, Ordering::AcqRel)`) on entry to `DurableApplyQueue::apply` and decremented (`fetch_sub(1, Ordering::AcqRel)`) on normal return (not in a drop guard, so an unwinding apply stays visible until `apply_or_abort` aborts). Snapshot capture and cross-region delta collection check `entry.pending_applies.apply_mark()` before and after reading each object's state, with no shared global atomic touched on foreground applies.

- **Command**, run for each tree: `cargo bench -p rvisor-infra-data --bench shared_object`.
- **Commits**: base `25f1cf313` and this change `2c8d1c49e` (before this `BENCHMARKS.md` update). Four invocations, alternated in ABBA order: base round 1, this change round 1, this change round 2, base round 2.
- **Toolchain and profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, Cargo's `bench` profile (`--release` / optimized).
- **Machine**: shared x86_64 Linux 6.18.58.1-microsoft-standard-WSL2 host, AMD Ryzen 9 9950X3D 16-Core Processor, 32 logical CPUs. Load average before each invocation is recorded in the raw output below.

Summary (`clients=1` `rest_us` and `clients=64` `ops/s`, two runs each):

| workload | base `c=1` `rest_us` | this change `c=1` `rest_us` | base `c=64` `ops/s` | this change `c=64` `ops/s` |
|---|---|---|---|---|
| `counter_add` | 123 / 141 | 115 / 109 | 9,186 / 17,077 | 18,313 / 19,994 |
| `counter_add_own_object` | 122 / 124 | 120 / 107 | 20,532 / 27,771 | 26,421 / 30,274 |
| `dict_put` | 126 / 128 | 141 / 114 | 12,866 / 17,145 | 8,994 / 17,431 |
| `queue_put` | 126 / 121 | 124 / 114 | 12,459 / 14,466 | 12,416 / 18,951 |
| `queue_get_ack` | 651 / 501 | 604 / 490 | 6,197 / 6,022 | 6,047 / 6,547 |
| `queue_get_one_call` | 123 / 118 | 124 / 107 | 17,276 / 17,501 | 19,443 / 18,092 |

**Decided**: keep the per-object `apply_state: AtomicU64` bracket in `DurableApplyQueue::apply` and the per-object `apply_mark()` checks in `capture_snapshot_state` and `sync_cross_region_once`. Across all six workloads (including `counter_add_own_object` at 64 concurrent clients), the two runs overlap within the shared host's run-to-run spread and show no measurable cost from the per-object atomic bracket.

> *(Raw output block trimmed in #2910 — 135 lines omitted; settled summary/headline numbers are preserved in this section and full raw logs remain in git history.)*
