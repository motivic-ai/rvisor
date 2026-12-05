# `rvisor-infra-data` Benchmarks

> **Benchmark commands changed in #1836 (#1451).** Records made before it keep the exact
> `cargo test --release ... -- --ignored` commands they were run with. Every benchmark in this crate
> is now a `[[bench]]` (`harness = false`) target under `benches/`, invoked with
> `cargo bench -p rvisor-infra-data --bench <target> [-- <case>]` (omitting `<case>` runs the cases
> that need nothing outside the local machine and fit its soft file descriptor limit, and prints
> `SKIP <case>: <reason>` for the others; a case named explicitly always runs).
>
> `cargo bench` builds with the `bench` profile (Cargo defaults: `opt-level = 3`, `debug = false`,
> `debug-assertions = false`, `overflow-checks = false`, `lto = false`, `codegen-units = 16`,
> `panic = "unwind"`).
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
>
> **Consolidated in #2910.** Every settled decision preserves its exact command, commit SHA,
> toolchain/profile, machine hardware, summary table, and headline numbers. Superseded intermediate
> sweeps and bulky per-trial raw stdout logs were collapsed (full verbatim logs remain in git history).
> See also [COMPARATOR_BENCHMARKS.md](COMPARATOR_BENCHMARKS.md) and [MULTIHOST.md](MULTIHOST.md).

---

## Baseline Loopback Scoreboard (`benches/loopback.rs`)

- **Command:** `cargo test --release -p rvisor-infra-data --test bench -- --ignored --nocapture --test-threads=1` (now `cargo bench -p rvisor-infra-data --bench loopback -- bench_tcp_loopback_scoreboard`)
- **Commit:** `222bcdfa7e2574645fad32706144f04cc676b11d`
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` (`opt-level = 3`)
- **Machine:** AMD Ryzen 9 9950X3D (16C/32T, x86_64, 96 MiB L3), 78 GiB RAM, Linux `6.18.58.1-microsoft-standard-WSL2` (shared host)

| Benchmark (3 back-to-back runs over `127.0.0.1`) | Min | Max | Notes |
|---|---:|---:|---|
| Ring append (`durable=false`, 64 B, B=1024, pipe=8) | 17,072,725 msgs/s | 18,230,646 msgs/s | 1,042.0–1,112.7 MiB/s (>17× 1M target) |
| Ring fetch (`durable=false`, 64 B) | 11,584,070 msgs/s | 13,466,804 msgs/s | 2,097,152 msgs fetched per run |
| Ring append (`durable=false`, 1024 B, B=256, pipe=8) | 1,588,822 msgs/s | 1,742,817 msgs/s | 1,551.6–1,702.0 MiB/s |
| Ring fetch (`durable=false`, 1024 B) | 1,442,715 msgs/s | 1,660,511 msgs/s | 2,097,152 msgs fetched per run |
| Ring append (`LocalWalDataLog` buffered, 64 B, B=1024, pipe=8) | 4,098,176 msgs/s | 4,321,368 msgs/s | 250.1–263.8 MiB/s |
| Ring append (`LocalWalDataLog` fdatasync, 64 B, B=1024, pipe=8) | 382,300 msgs/s | 674,316 msgs/s | WSL2 VHDX `fdatasync` |
| Queue multi-reader put+get+ack (64 B, B=256) | 1,575,921 msgs/s | 1,750,836 msgs/s | 128,000 msgs |
| Queue single-reader fast path put+get (64 B, B=256) | 2,175,913 msgs/s | 2,616,581 msgs/s | 1.38×–1.49× multi-reader |
| Dict batched put (64 B, B=64) | 2,331,148 keys/s | 2,709,224 keys/s | 64,000 keys |
| Dict batched get (64 B, B=64) | 3,872,882 keys/s | 4,292,005 keys/s | 64,000 keys |
| Counter add (pipelined=16, 16 threads) | 1,039,553 ops/s | 1,184,361 ops/s | 655,360 ops |
| Lock acquire+check+release (1 thread) | 10,855 cycles/s | 11,468 cycles/s | 5,000 cycles (15,000 RPCs) |
| Future create+resolve+await (1 thread) | 16,668 cycles/s | 17,678 cycles/s | 2,000 cycles |
| Future fan-out (16 concurrent waiters) | 9,500 wakes/s | 10,418 wakes/s | 1,600 wakes |
| Ring long-poll wake latency (p50 / p99) | 50.9 / 111.7 µs | 54.0 / 121.3 µs | 1,000 producer→consumer wakes |

- **Decisions verified:** single-reader queue fast path (`1.38×–1.49×` MR), batched/pipelined ring & dict framing (`>17M msgs/s` ring, `3.87–4.29M keys/s` dict get), `LockFreeCell`/`AtomicI64` counter (`>1.0M ops/s`), `Condvar` long-poll wake (`~51–54 µs` p50).
- **Not verified here:** bare-metal NVMe `fdatasync`, multi-host network latency, arm64 Linux.

---

## `RVDT` v1 vs `RVRP` v2 (`rvisor_rpc::RvrpServer`) — Roadmap Decision 4

**Decision: stay on `RVDT` v1; keep the direct `AsyncRingWaiter` optimization in `src/rpc.rs` (tested by `tests/rvrp.rs`).**

- **Historical progression (consolidated):**
  - Initial comparison (`794bc906`, PR #248/#231, 12 trials): `RvrpServer` trailed `RVDT` 12/12 on long-poll `RingFetch` wake (median 0.84–0.86×) and 11/12 on `CounterAdd 16c P=16` durable (median 0.83–0.85×) because parked calls paid two cross-thread hops and lacked the parked-durable flush hook.
  - After parked-durable flush hook (`6164b65`, PR #425/#512, 12–36 trials): durable rows became undecided vs `RVDT` (spread 0.41–1.91×), while long-poll wake remained behind (28/36 trials, median 0.63–0.82×).
- **Settled measurement — 64–1024 Connection Scaling & `AsyncRingWaiter` (`641d4cdcd26e0cd2d242e638e3878c7410236602`):**
  - **Commands:**
    ```sh
    ulimit -n 16384
    RVRP_BENCH_TRIALS=4 cargo test --release -p rvisor-infra-data --test rvrp_bench rvdt_vs_rvrp_fanout_scaling -- --ignored --nocapture --test-threads=1
    cargo test --release -p rvisor-infra-data --test rvrp_bench rvdt_vs_rvrp_longpoll_stages -- --ignored --nocapture --test-threads=1
    RVRP_BENCH_CASE=RingFetch RVRP_BENCH_TRIALS=6 cargo test --release -p rvisor-infra-data --test rvrp_bench rvdt_vs_rvrp_same_run -- --ignored --nocapture --test-threads=1
    ```
    (Now `cargo bench -p rvisor-infra-data --bench rvrp --features bench`.)
  - **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` test profile.
  - **Machine:** x86-64 AMD Ryzen 9 9950X3D 16C/32T, 78 GiB RAM, Ubuntu 24.04 WSL2 (`6.18.58.1-microsoft-standard-WSL2`), shared host (1-min load 9.67–12.40).

| Connections (4 trials each, alternating) | `RVDT` ops/s (p50 µs) | `RVRP` ops/s (p50 µs) | `RVRP / RVDT` (ahead) | `RVDT` RSS delta / peak | `RVRP` RSS delta / peak | Threads delta (`RVDT` / `RVRP`) |
|---:|---|---|---|---:|---:|---:|
| 64 | 132,224–134,243 (115.4–116.3) | 115,006–122,978 (126.3–128.9) | 0.86–0.93, med **0.91** (0/4) | +15.8–45.1 / 60–90 MiB | +9.6–43.5 / 60–90 MiB | +66 / +66 |
| 256 | 127,935–133,395 (117.7–122.9) | 112,262–118,522 (131.6–138.9) | 0.87–0.91, med **0.89** (0/4) | +60.6–63.4 / 150–153 MiB | +39.0–41.3 / 129–131 MiB | +258 / +258 |
| 1024 | 117,976–126,648 (124.2–134.9) | 103,727–107,077 (142.3–149.1) | 0.83–0.88, med **0.86** (0/4) | +246.0–249.0 / 291–293 MiB | +159.1–161.1 / 204–206 MiB | +1026 / +1026 |

- **Why `RVDT` stays:** Both runtimes spawn `N + 2` OS threads (`RvrpServer` uses 3 fds/conn vs `RVDT`'s 2), and `RVDT` wins 12/12 fanout trials (0.86–0.91×). `AsyncRingWaiter` eliminated the 32.4 µs worker-hop on `RingFetch` (`RVRP` vs `RVRP-wk-fetch` 12/12, raising `RVRP / RVDT` from 0.83–0.86× to 0.95–0.96×), leaving an irreducible ~4–5% (~5–10 µs) `RvrpServer` `epoll_wait`/`eventfd` overhead. Not verified: bare-metal Linux, arm64, TLS, >1024 connections.

---

## Regional Replication: Hand-Rolled vs Raft & Multi-Host NVMe vs NATS JetStream R3

### Hand-Rolled `ReplicateLogBatch` vs Raft (decided: Raft)

- **Command:** `cargo test --release -p rvisor-infra-data --test replication_bench -- --ignored --nocapture --test-threads=1` (at `7aab07c84c1499ac1d831f2180fd9885a1f7a4e8`, `refs/pull/296/head`)
- **Toolchain / Machine:** `rustc 1.100.0`, `--release`, AMD Ryzen 9 9950X3D 16C/32T, WSL2 VHDX `fdatasync`, shared host (load 56–105).

| op (3 trials, 3-node loopback `fdatasync`) | clients | HandRolled ops/s (p50 µs) | Raft ops/s (p50 µs) |
|---|---:|---:|---:|
| `CounterAdd` | 1 | 169–236 (3,194–5,198) | 4–254 (2,668–136,644) |
| `CounterAdd` | 16 | 149–256 (49,237–74,011) | **1,485–2,425** (5,465–8,522) |
| `RingAppend` (64 B) | 1 | 69–230 (3,505–8,057) | 207–351 (2,427–4,072) |
| `RingAppend` (64 B) | 16 | 61–244 (35,295–101,788) | **360–2,120** (5,771–6,696) |

- **Decision:** Hand-rolled `--peer` / `QuorumReplicator` removed; Raft wins 16-client durable throughput outside the spread (≥5.8× on `CounterAdd`) via group commit and provides leader election/failover.

### Multi-Host NVMe Run (Phase 2.6, Issue #972): 3-Node Raft vs NATS JetStream R3 + Sound Leader Leases

- **Historical precursors (consolidated):**
  - Loopback baseline (`multihost_local` on WSL2 VHDX, 4 trials): verified harness parity before AWS runs.
  - First AWS NVMe run (Issue `#710`, commit `b091ee22`, pre-`#709` heartbeat fix & pre-`#658` leases): beat NATS on writes, but `RingAppend 1024 B B=64 16c` hit 816 redirects / 96 unknown / 2,569 MiB peak RSS and `DictGet 16c` paid full `ReadIndex` (`37.6–38.3k ops/s` local).
- **Settled AWS NVMe Run (Issue `#972`):**
  - **Command:** [MULTIHOST.md](MULTIHOST.md) harness (`multihost_node` on nodes 1–3, `multihost_driver` on machine 4, `multihost_local` on node 1) + single-NVMe `raft_rss_bench` and `shutdown`.
  - **Commit:** `37be950fd55cf98810831fa7669e74081932d4ad` (`origin/main`; includes `#935` chunked `InstallSnapshot`, `#918` RSS pre-check, `#658` sound leader leases, `#709` heartbeat retry fix, `#690` SIGTERM transfer; predates `#999` >32 MiB chunked compaction).
  - **Toolchain / comparator:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`, `nats-server v2.10.7` (`sync_interval=always`, `num_replicas=3`).
  - **Machines (AWS `us-east-1c`):** 3× `i4i.large` (2 vCPU Xeon 8375C, 16 GiB RAM, 435.9 GiB local NVMe `ext4 noatime`), driver `c7i.xlarge` (4 vCPU Xeon 8488C, 8 GiB RAM, driver→node RTT p50 422–757 µs), companion single-NVMe `i4i.xlarge` (4 vCPU, 32 GiB RAM, 872.6 GiB local NVMe), Linux `7.0.0-1018-aws`.
  - **Settled findings (4 distributed trials, `failures=0`, `redirects=0`, `unknown=0` on every cell):**
    - **`RingAppend 1024 B B=64 16c`:** **`259,367–272,206 msgs/s`** (`p50 3.66–3.87 ms`, `p99 6.10–6.32 ms`), **`41.9–46.5×`** NATS JetStream R3 (`5,855–6,194 msgs/s`). (`peak_rss_mib=3595` occurred because `37be950f` predated `#999` >32 MiB chunked compaction; `raft_rss_bench` on single NVMe held `0.0 MiB` HWM-RSS overshoot at `90.8–91.6 MiB/s`, `p99 11.42–11.60 ms`.)
    - **`RingAppend 64 B B=64 16c`:** **`794,674–824,126 msgs/s`**, **`120.2–131.9×`** NATS (`6,250–6,609 msgs/s`).
    - **Sound leader leases (`#658`):** Linearizable `DictGet 64 B 16c` reached **`48,012–77,145 ops/s`** (`p50 198–337 µs`), matching `DictGetStale` (`48,347–78,068 ops/s`) and beating NATS `DictGetStale` (`33,644–45,138 ops/s`) by **`1.4–1.7×`** (up to `2.3×` on local-AZ leader). On `multihost_local`, linearizable `DictGet 16c` reached **`106,459–107,346 ops/s`** vs `37.6–38.3k` under pre-lease `ReadIndex` (**2.8×** faster).
    - **Failover & SIGTERM transfer (`#690`):** Distributed leader-kill failover (5/5 trials): **`137.88–209.86 ms`** (`losses=0`, `duplicates=0`). Single-NVMe `shutdown`: graceful `SIGTERM` gap **`16.9–27.3 ms`** (`0` unknown) vs `SIGKILL` **`140.2–237.2 ms`** (`4` unknown).

---

## Raft Leader Reads: ReadIndex, Coalescing, and Sound Leader Leases

- **Command:** `cargo test --release -p rvisor-infra-data --test replication_bench -- --ignored --nocapture --test-threads=1` (now `cargo bench -p rvisor-infra-data --bench replication`)
- **Toolchain / Machine:** `rustc 1.100.0`, `--release`, AMD Ryzen 9 9950X3D 16C/32T, WSL2 (`6.18.58.1-microsoft-standard-WSL2`), 3-node loopback `fdatasync`.

1. **ReadIndex vs Leader-Local (`41c1f3627077224abb31e26ee0759e3abdd7a3f5`, decided: linearizable reads unless `FLAG_STALE_OK`):**
   - `CounterGet` (ReadIndex): 1c `2,396–2,579 ops/s` (`p50 374–442 µs`), 16c `25,907–29,305 ops/s` (`p50 541–619 µs`).
   - `CounterGetStale` (`FLAG_STALE_OK`): 1c `9,908–11,707 ops/s` (`p50 83–99 µs`), 16c `268,670–721,276 ops/s` (`p50 16–30 µs`).
   - Correctness decision: leader-local reads are unsound without a clock-bounded lease; non-stale reads require quorum verification (`FLAG_STALE_OK` opts into stale reads).
2. **Coalesced vs Per-Read ReadIndex (`7eed393eca8fdb2cfc2d66d642de548420ed86b1`, PR `#329`, decided: per-read, coalescer removed):**
   - At 16c, coalesced `CounterGet` lost outside the spread (`11,006–16,590 ops/s`, `p50 720–1,453 µs`) vs uncoalesced `24,650–25,839 ops/s` (`p50 561–637 µs`) because waiting for the next batch serialized overlapping rounds.
3. **Sound Leader Leases vs ReadIndex (`data-leader-lease`, PR `#658`, decided: sound leader leases enabled by default):**
   - Command: `cargo test --release -p rvisor-infra-data --test replication_bench bench_3node_raft_leader_reads_lease_vs_read_index -- --ignored --nocapture --test-threads=1` (3 trials, alternating order).
   - At 1c: Lease `12,188–17,120 ops/s` (`p50 54–76 µs`) vs ReadIndex `2,226–3,267 ops/s` (`p50 289–436 µs`), **5.2×–5.6×** faster.
   - At 16c: Lease **`205,274–230,906 ops/s`** (`p50 61–74 µs`) vs ReadIndex `21,781–27,484 ops/s` (`p50 550–713 µs`), **8.4×–9.4×** faster, matching `FLAG_STALE_OK` (`215,969–238,574 ops/s`, `p50 56–70 µs`) while preserving linearizability via monotonic lease expiry before any follower can start an election.

---

## Raft Heavy-Write RSS & `MAX_SNAPSHOT_BYTES` Compaction Pre-Check (Phase 2 P2.6 / Issue #710)

- **Command:** `cargo test --release -p rvisor-infra-data --test raft_rss_bench -- --ignored --nocapture --test-threads=1` (now `cargo bench -p rvisor-infra-data --bench raft_rss`)
- **Commits:** `743af6d1` (`origin/main`, before) vs `data-raft-rss-compaction` (PR `#918`, after: `estimated_snapshot_bytes()` pre-check, 2 s / 5 s oversized backoff, adaptive compaction threshold, single-buffer `encode_snapshot()`, `StoredValue::SharedSlice`).
- **Toolchain / Machine:** `rustc 1.100.0`, `--release`, AMD Ryzen 9 9950X3D 16C/32T, WSL2 (`6.18.58.1-microsoft-standard-WSL2`), 3-node loopback `fdatasync`, 1 GiB ring budget, 5 s × 3 trials.

| Metric (min–max across 3 trials) | Before (`743af6d1`) | After (`data-raft-rss-compaction`) | Delta |
|---|---:|---:|---:|
| Throughput (`MiB/s`) | 20.5–21.5 | **23.1–23.9** | **+11–13%** |
| Batch p99 latency (`ms`) | 78.6–127.6 | **58.2–96.0** | **-25%** |
| Redirects / Errors | 0 / 0 | 0 / 0 | — |
| Peak `VmHWM` (`MiB`) | 513.5–536.2 | **387.0–400.7** | **-131 MiB (-25%)** |
| Peak `VmRSS` (`MiB`) | 374.1–394.1 | 387.0–400.7 | `VmHWM - VmRSS`: `139–142 MiB` → **`0.0 MiB`** |

- **Decision:** Adopted. Pre-checking `estimated_snapshot_bytes()` eliminated transient ~140 MiB `VmHWM` spikes from failed oversized snapshot allocations and improved throughput by 11–13%. (Verified on AWS NVMe in `#972` above: `0.0 MiB` overshoot at `90.8–91.6 MiB/s`.)

---

## Raft Leader Stop: SIGTERM vs SIGKILL & Planned Leadership Transfer

- **Command:** `RVISOR_DATA_SHUTDOWN_TRIALS=5 timeout 300 cargo test --release -p rvisor-infra-data --test shutdown bench_leader_sigterm_vs_sigkill_gap -- --ignored --nocapture --test-threads=1` (now `cargo bench -p rvisor-infra-data --bench shutdown`)
- **Commit / Base:** `data-raft-transfer` (on top of `2e7d7f4a` = PR `#412` + control PR `#657`). Prior pre-transfer commits (`e514ce7`, `3fb7e75`, `61ed502`) achieved `0` unknown outcomes on `SIGTERM` vs `4` on `SIGKILL` (4 clients), but `gap_ms` stayed bounded by election timeout (`144–280 ms`).
- **Toolchain / Machine:** `rustc 1.100.0`, `--release`, AMD Ryzen 9 9950X3D 16C/32T, WSL2 VHDX `fdatasync`, 1-min load `5.99`.

| Leader gets (5 trials each, same run) | `gap_ms` | `failover_ms` | `max_silence_ms` | Unknown (stopped / other) | Redirects |
|---|---:|---:|---:|---:|---:|
| `SIGTERM` (with Raft §3.10 transfer) | **10.0–19.8** | **21.9–27.1** | 16.1–45.5 | **0** / 0 | **8–14** |
| `SIGKILL` (no transfer) | 137.0–182.4 | 135.5–182.5 | 137.0–182.4 | 4 / 0 | 96–132 |
| Nothing (control) | — | — | 7.6–204.2 | 0 / 0 | 0 |

- **Decision:** Adopted `RaftDataLog::transfer_leadership` via `TimeoutNow` before `raft_log.shutdown()`, cutting planned failover gap by ~9–14× (`10–20 ms` vs `137–182 ms`), redirect churn by ~10×, with `0` unknown/lost/duplicated writes (confirmed on AWS NVMe in `#972`: `16.9–27.3 ms` vs `140.2–237.2 ms`).

---

## WAL Group Commit: 5-Committer NVMe Run (Issue #972; decided: `Patient`)

- **Historical precursors (consolidated):** Early 2-committer runs (`00f8b00` on tmpfs/WSL2, and rented NVMe in `#473`) showed `Leader` ahead at 1 client and `Thread` ahead at 16 clients; commit-counter profiling showed `Leader` lost at 16c because followers missed the batch window while the leader returned directly to `fdatasync`. Five candidates (`Patient`, `Leader`, `Hybrid`, `Relay`, `Thread`) were added (`PR #558`) for a decisive NVMe run.
- **Settled NVMe Run (Issue `#972`):**
  - **Command:** 6 rotated trials (`RVISOR_BENCH_TRIAL=0..=5`) of `cargo test --release -p rvisor-infra-data --test comparator_bench bench_5_durable_writes -- --ignored --nocapture --test-threads=1` (now `cargo bench -p rvisor-infra-data --bench comparator -- bench_5_durable_writes`).
  - **Commit:** `37be950fd55cf98810831fa7669e74081932d4ad` (`origin/main`).
  - **Toolchain / Comparator:** `rustc 1.100.0`, `--release`, `valkey-server 7.2.14` (`appendfsync=always`).
  - **Machine:** 1× AWS `i4i.xlarge` Spot (`us-east-1c`), 4 vCPU Xeon 8375C, 32 GiB RAM, 872.6 GiB local NVMe (`ext4 noatime`), Linux `7.0.0-1018-aws`.

| Workload (6 rotated trials, median) | `Patient` (adopted) | `Leader` | `Hybrid` | `Relay` | `Thread` | Valkey (`always`) |
|---|---:|---:|---:|---:|---:|---:|
| `CounterAdd 1c P=1` (ops/s) | **7,474** | 7,434 | 7,364 | 7,513 | 6,474 | 7,210 |
| `CounterAdd 1c P=16` (ops/s) | **110,090** | 110,111 | 112,950 | 110,047 | 100,066 | 99,438 |
| `DictPut 1c P=1` (ops/s) | **7,316** | 7,243 | 7,166 | 7,374 | 6,482 | 7,141 |
| `DictPut 1c B=64` (keys/s) | **325,739** | 320,536 | 325,136 | 324,056 | 296,136 | 306,526 |
| `Lock 1c` (cyc/s) | **3,384** | 3,384 | 3,378 | 3,378 | 3,086 | 3,236 |
| `CounterAdd 4c P=1` (ops/s) | **23,138** | 23,068 | 22,855 | 22,930 | 21,475 | 17,462 |
| `Lock 4c` (cyc/s) | **10,560** | 10,598 | 10,458 | 10,449 | 9,792 | 5,193 |
| `CounterAdd 16c P=16` (ops/s) | **628,946** | 594,929 | 623,522 | 619,179 | 624,150 | 459,996 |
| `DictPut 16c P=1` (ops/s) | **49,016** | 44,447 | 49,391 | 48,187 | 49,224 | 21,899 |

- **Decision (settles Open Decision 1):** **Adopt `Patient` as the sole WAL committer** and delete `Leader`, `Relay`, `Hybrid`, and `Thread`. `Patient` ties the best at 1c/4c (+8–15% over `Thread`), matches `Hybrid`/`Thread` at 16c (beating `Leader` by +6–10%), and beats Valkey `appendfsync=always` across every row (`1.03×–2.24×`).

---

## WAL Checksum: Slice-by-16 vs `crc32c` Crate (Issue #972; decided: adopt `crc32c`)

- **Command:** `cargo bench -p rvisor-infra-data --features crc-bench --bench crc32c` (after an earlier noisy-host WSL2 run was inconclusive).
- **Commit:** `37be950fd55cf98810831fa7669e74081932d4ad` (`origin/main`, includes PR `#492`).
- **Toolchain / Machine:** `rustc 1.100.0`, `--release` bench profile, 1× AWS `i4i.xlarge` Spot (Xeon 8375C, SSE4.2 `crc32`), Linux `7.0.0-1018-aws`.
- **Decision (settles Open Decision 3):** **Adopt `crc32c` unconditionally** and delete the pure-Rust slice-by-16 fallback. Every buffered-WAL `RingAppend` row separated cleanly outside the 3-trial spread:
  - **4 KiB, `B=1024`:** `crc32c` **`230,922–240,897`** vs slice-by-16 `162,569–173,103 msgs/s` (**+38–42%**, batch p50 `4.24–4.44 ms` vs `5.89–6.25 ms`).
  - **1 KiB, `B=1024`:** `crc32c` **`1,175,097–1,199,208`** vs slice-by-16 `750,622–808,953 msgs/s` (**+47–56%**, batch p50 `970–975 µs` vs `1,353–1,450 µs`).
  - **64 B, `B=1024`:** `crc32c` **`7,584,255–7,670,315`** vs slice-by-16 `6,261,746–6,273,112 msgs/s` (**+21–22%**, batch p50 `129.8–131.0 µs` vs `158.5–159.3 µs`).
  - **Micro-benchmark (x86-64 SSE4.2):** `6.41–25.84 GB/s` vs `2.56–2.59 GB/s` (**2.5×–10.1×**).

---

## Single Raft Group vs Sharded Multi-Raft on Real NVMe (Issue #972; decided: single Raft group)

- **Command:** `ulimit -n 16384 && cargo test --release -p rvisor-infra-data --test multiraft_bench bench_multiraft_1_vs_16_shards_durable -- --ignored --nocapture --test-threads=1` (now `cargo bench -p rvisor-infra-data --bench multiraft`).
- **Commit:** `37be950fd55cf98810831fa7669e74081932d4ad` (`origin/main`, PR `#644`; an earlier WSL2 VHDX run at `7dc3e1b7` showed serialized virtual-disk flushes masking the group-commit advantage while confirming ~25 threads/shard).
- **Toolchain / Machine:** `rustc 1.100.0`, `--release`, 1× AWS `i4i.xlarge` Spot (local NVMe `ext4 noatime`), Linux `7.0.0-1018-aws`.
- **Decision (settles Open Decision 4 / P2.8):** **Keep a single Raft group per region; do not add Multi-Raft sharding.** On real NVMe (4 trials), 1 shard beats 16 shards by **2.5×–2.8×** with **15× fewer OS threads** (`27` vs `402–404`):
  - **`DictPut 16c P=1 durable`:** 1 shard **`28,611–29,255 ops/s`** (`p50 523–531 µs`) vs 16 shards `11,429–11,475 ops/s` (`p50 1,382–1,390 µs`, ratio `0.39–0.40×`).
  - **`CounterAdd 16c P=1 durable`:** 1 shard **`33,224–33,664 ops/s`** (`p50 467–473 µs`) vs 16 shards `12,021–12,143 ops/s` (`p50 1,315–1,329 µs`, ratio `0.36×`).

---

## `RVDT` v1 & 3-Node Raft Plaintext vs Full mTLS 1.3 (`rvisor-infra-svid`)

### Standalone `RVDT` Plaintext vs mTLS 1.3 (Phase 2 Step 4)

- **Command:** `ulimit -n 16384 && timeout 300 cargo test --release -p rvisor-infra-data --test mtls_bench -- --ignored --nocapture --test-threads=1` (now `cargo bench -p rvisor-infra-data --bench mtls`)
- **Commit:** `data-p24-mtls-svid` (stacked on `61b3782c` / PR `#921`).
- **Toolchain / Machine:** `rustc 1.100.0`, `--release`, AMD Ryzen 9 9950X3D 16C/32T, WSL2 (`6.18.58.1-microsoft-standard-WSL2`), 1-min load `7.95`.

| Workload (3 trials, alternating `Plain` / `mTLS1.3`) | `Plain` min–max | `mTLS1.3` min–max | `mTLS1.3 / Plain` (median) |
|---|---:|---:|---|
| `DictGet 64B 1c P=1 mem` (ops/s) | 12,750–49,211 | 11,687–37,672 | 0.77–1.18 (med **0.92**) |
| `DictGet 64B 1c P=16 mem` (ops/s) | 171,166–197,056 | 148,931–178,689 | 0.87–0.91 (med **0.87**) |
| `DictGet 64B 16c P=16 mem` (ops/s) | 2,108,661–2,153,598 | 1,916,971–2,392,086 | 0.89–1.12 (med **0.93**) |
| `CounterAdd 16c P=16 mem` (ops/s) | 2,055,712–2,246,727 | 1,846,012–2,139,298 | 0.90–0.95 (med **0.90**) |
| `RingAppend 1024B 1c B=64 mem` (msgs/s) | 600,050–817,985 | 482,335–530,001 | 0.65–0.80 (med **0.80**) |
| Connection scaling 256c / 1024c `DictGet` | 133k–155k / 131k–148k | 118k–140k / 103k–132k | med **0.92** / **0.90** (+30–50 KiB RSS/conn, +0.4–1.0 ms handshake) |

- **Decision:** Stay on `RVDT` v1 with single-owner `BufferedConn` (no `try_clone()`, halving server socket fds to 1 fd/conn). mTLS 1.3 + Ed25519 X.509-SVID costs ~7–14% on small/pipelined RPCs and ~20% on AEAD-heavy 64 KiB batches.

### 3-Node Raft Plaintext vs Full mTLS 1.3 (Phase 3 / Issue #1180)

- **Command:** `cargo test --release -p rvisor-infra-data --test raft_peer_mtls bench_raft_3node_plaintext_vs_full_mtls -- --ignored --nocapture --test-threads=1` (now `cargo bench -p rvisor-infra-data --bench raft_peer_mtls`)
- **Commit:** `845b58c8` (`data-raft-peer-mtls`, 3 rotated trials).
- **Toolchain / Machine:** `rustc 1.100.0`, `--release`, AMD Ryzen 9 9950X3D 16C/32T, WSL2 (`6.18.58.1-microsoft-standard-WSL2`), 1-min load `4.90`.

| Workload (3-node Raft, `fdatasync` + sound leader leases) | Plaintext median [min–max] | Full mTLS median [min–max] | `mTLS / Plain` |
|---|---:|---:|---:|
| `CounterAdd 16c durable` (ops/s) | 1,353 [1,303–1,488] | 1,334 [1,323–1,355] | **0.98×** |
| `RingAppend 1024B B=64 16c` (msgs/s) | 85,180 [79,156–89,031] | 84,837 [81,039–93,865] | **1.00×** |
| `DictGet 64B 16c` (linearizable lease, ops/s) | 124,063 [118,935–147,540] | 115,321 [95,627–133,310] | **0.93×** |
| `DictGetStale 64B 16c` (ops/s) | 131,800 [124,492–135,033] | 119,211 [106,690–125,088] | **0.90×** |

- **Decision:** Keep `DataRaftPeerMtlsConfig` mandatory on internal Raft links; durable Raft writes are dominated by `fdatasync` (0.98–1.00× plaintext) and lease reads remain ~0.90–0.93×.

---

## Queue Benchmarks (`QueueStatsV2`, Max Wait, Follower Cleanup, and `QueuePeek`)

### `QueueStatsV2` Put Stamp, Max Wait (#1384), and Follower Cleanup (#1584)

- **`QueueStatsV2` put stamp (`1a598e1c` vs `40b008ac`):** Storing low-32-bit `Clock::now_ms` in existing 4-byte `QueueEntry` padding (`size_of::<QueueEntry>() == 64` unchanged) showed no measurable regression over `benches/loopback.rs` (`bench_tcp_loopback_scoreboard`).
- **Queue message maximum wait (`#1384`, `bench_queue_max_wait`, `rustc 1.100.0`, `--release`, Xeon 8488C 64 vCPU Linux `7.0.0-1014-aws`):**
  - Unused path: ~1.5% cost on multi-reader row, within spread on single-reader; accepted.
  - Used path (9 runs, 64 B, B=256): unexpired waits SR `~2.7–2.9M msgs/s`, MR `~1.7–1.9M msgs/s`; 75%-expiring deep drain `~2.6–3.4M msgs/s`; accepted.
- **Follower queue counts & deposed-leader `in_flight` replay cleanup (`#1584`, `benches/loopback.rs`, 3 alternating runs, Xeon 8488C):** Ranges overlapped completely with parent on all queue rows (no measurable regression); accepted.

### `QueuePeek` (`0x0207`) at 1,000,000 Messages (`benches/queue_peek.rs`)

- **Command:** `cargo bench -p rvisor-infra-data --bench queue_peek` (unpeeked cost measured with `cargo bench -p rvisor-infra-data --bench loopback`; `benches/mtls.rs` has no queue rows).
- **Commits:** `main` base `6d7595a6` / `31d84c74`; rejected dual-index A `5c8d90eb`; final in-flight-index-only `2b83ba9f`; post-review `17f2e9e3`.
- **Toolchain / Machine:** `rustc 1.100.0`, `bench`/`release` profile, AWS x86-64 Linux `7.0.0-1014-aws`, Intel Xeon Platinum 8488C (32C/64T, 247 GiB RAM, shared host, 1-min load 6.17–13.07).

| Scenario (3 full runs, `2b83ba9f` / post-review `17f2e9e3`) | Spread (min–max) | Notes |
|---|---|---|
| `mr_waiting` / `sr_waiting` idle p50 (warm) | 52.7–56.0 µs | vs 4.0–5.9 ms naive `VecDeque` 1M pass |
| `mr_inflight` (100k in flight) first page (index build) | 4.4–5.3 ms | one-time on-demand `BTreeMap` build |
| `mr_inflight` idle p50 (warm) | 52.7–55.7 µs | vs 0.74–0.90 ms unindexed `HashMap` 100k model (11–22 ms at 1M) |
| `inflight` 4P+4C + continuous viewer `tput_ratio` | 0.75×–0.87× | viewer 8,000–12,600 pages/s (`p50 58–61 µs`) |
| `mr` / `sr` / `redel` 4P+4C + continuous viewer `tput_ratio` | 0.83×–0.91× | 10k redelivered front drains in 163–183 ms |
| `mr_redelivered` (10k ordered front) warm p50 | 62.6–64.9 µs | ~10 µs over indexed A (`34.5–53.2 µs`), no index build (`0.08–0.10 ms`) |
| `mr_shuf_100000` (100k shuffled front) p50 | 525.9–816.9 µs | direct bounded-heap pass worst case |

- **Decision:** **Keep on-demand `in_flight_by_seq` index (threshold 256, 30 s idle drop) and direct bounded-heap pass for the redelivered front (no front index).** Rejecting the front index avoids per-removal/compaction maintenance for ~10 µs savings; keeping the in-flight index avoids 0.74–22 ms lock holds under `HashMap` scans. Unpeeked queue cost vs `main` leaned 1–4% lower within shared-host spread (interim `Box<QueueObject>`, tracked for quiet-host re-measurement in `#1832`). Not verified: spilled blobs (>64 KiB), Raft `ReadIndex`, WAL `fdatasync`, TLS.

---

## `DictScan` (`0x0309`) Lazy Ordered Key Index (`benches/dict_scan.rs`, #1580)

- **Command:** `cargo bench -p rvisor-infra-data --bench dict_scan`
- **Commits:** full-pass `b9c1be13` vs lazy ordered key index `0c3d0bf0` (2 alternating pairs + 3 standalone runs + 1 post-review verification run).
- **Toolchain / Machine:** `rustc 1.100.0`, `bench` profile, AWS x86-64 Linux `7.0.0-1014-aws`, Intel Xeon Platinum 8488C (64 logical CPUs, shared host).

| Scenario (1,000,000 keys) | Full-pass (`b9c1be13`) | Lazy index (`0c3d0bf0`) |
|---|---|---|
| `scan_no_writers` p50 (start / mid / end) | 48.7–67.5 ms | **0.08–0.41 ms** (first page build 194–427 ms) |
| `scan_with_writers` p50 | 49.2–67.5 ms | **0.08–0.09 ms** (first page 250–265 ms, writer stall 45–50 ms once) |
| `writers_no_viewer` throughput | 140,033–142,726 ops/s | 144,296–153,892 ops/s |
| `writers_with_1_viewer` throughput (p99) | 54–83 ops/s (267–268 ms) | **51,584–76,961 ops/s** (0.47–0.68 ms) |
| Overwrite with warm index / insert new key (unbatched) | 1.00× | 0.97–1.02× / 0.85–0.90× (bulk load 1.68–1.91× wall time) |
| In-process model: `BTreeMap`-only point get / overwrite | 92.5–97.6 ns / 109–115 ns (`HashMap`) | 923–944 ns / 892–923 ns (`BTreeMap`-only, **rejected**) |

- **Decision:** **Adopted on-demand ordered key index built on first scan and dropped after 60 s idle.** Full-pass scan starves writers (54–83 ops/s); always-ordered `BTreeMap` adds ~9× point-lookup/overwrite cost to unbrowsed dicts. Not verified: Raft, durable WAL, spilled values, arm64.

---

## `OpenObject` / `ObjectScan` and Ordered `CatalogState.by_name` (`benches/object_scan.rs`)

- **Command:** `cargo bench -p rvisor-infra-data --bench object_scan`
- **Commits:** `main` base vs `07ffef4f` (3 alternating `--only-create-or-open` pairs + 3 full runs) and post-review `944a276a` (3 full runs).
- **Toolchain / Machine:** `rustc 1.100.0`, `bench` profile, AWS x86-64 Linux `7.0.0-1014-aws`, Intel Xeon Platinum 8488C (64 logical CPUs, shared host).

| Scenario (`944a276a`, 3 runs) | Result (min–max) | Notes |
|---|---|---|
| `CreateOrOpenObject` existing (4t, 1M objects, `new / base`) | 0.910–1.114× | in-process model +158–198 ns (<1% of 25 µs RPC) |
| `ObjectScan` 500k-object namespace p50 (mid / end) | **37–50 µs** | vs `ListObjects` **483–543 ms** |
| Churn, 10,000 objects, no viewer vs 1 viewer | 123.6–141.9k vs 97.5–114.8k ops/s | `viewer / no viewer` **0.69–0.90×** (p99 49–153 µs → 309–368 µs; 65 µs at lower load) |
| Churn, 1,000,000 objects, no viewer vs 1 viewer | 35.3–52.9k vs 23.5–27.6k ops/s | `max` 41–45 ms due to full-catalog reaper pass (`105–115 ms`, resolved in `#1802` below) |

- **Decision:** **Adopted `HashMap<String, BTreeMap<String, ObjectId>>` for `CatalogState.by_name`** (rejecting a single `BTreeMap<(String, String), ObjectId>`, which cost 855–941 ns vs 592–653 ns per lookup in-process).

---

## Active-Object Reaper Registry (`benches/reaper.rs`, #1802)

- **Commands:** `cargo bench -p rvisor-infra-data --bench reaper` and `cargo bench -p rvisor-infra-data --bench object_scan`
- **Commits:** `main` (`557849b8`) vs post-review `e8adae95` (3 alternated rounds, 1-min load 7.67–9.43).
- **Toolchain / Machine:** `rustc 1.100.0`, `bench` profile, AWS x86-64 Linux `7.0.0-1014-aws`, Intel Xeon Platinum 8488C (64 logical CPUs, shared host).

| Row (3 alternated rounds, `e8adae95` vs `557849b8`) | `main` median (range) | `this change` median (range) | Speedup |
|---|---:|---:|---:|
| Tick, 10,000 idle objects | 0.3014 ms (0.297–0.329) | **0.0001 ms** (0.0001–0.0001) | ~3,000× |
| Tick, 1,000,000 idle objects | 102.15 ms (101.30–106.44) | **0.0001 ms** (0.0001–0.0001) | ~1,000,000× |
| Tick, 1,000,000 objects, 1,000 active | 111.55 ms (104.37–118.99) | **0.0219 ms** (0.0215–0.0248) | ~5,094× |
| Tick, 1,000,000 objects, 100,000 active | 117.69 ms (116.61–121.35) | **7.40 ms** (6.98–7.67) | ~15.9× |
| Create+delete churn, 1,000,000 objects, 4 threads | 44,199 ops/s (`max` 42.4–42.8 ms) | **145,286 ops/s** (`max` 5.43–5.53 ms) | **3.29×** (p99 41.5–45.6 µs) |
| Queue get+ack / Lock acquire+release (1t) | 20,999 / 21,078 ops/s | 21,474 / 21,671 ops/s | within spread (no hot-path regression) |

- **Decision:** **Adopted per-entry active-object reaper registry with three-state registration flag and no periodic full-catalog scan.** Eliminates the 100+ ms `catalog.read()` hold at 1M objects, lifting 4-thread churn 3.3× and dropping max pause from 42.8 ms to 5.5 ms.

---

## One Object, Many Clients: Pipelined Durable Writes (`benches/shared_object.rs`)

All entries below run `cargo bench -p rvisor-infra-data --bench shared_object` (`rustc 1.100.0`, `bench` profile).

1. **Release per-object gate once a write has its place in the log (`#1941`, AWS Xeon 8488C 64 vCPU, 3-node loopback Raft on disk):**
   - Baseline diagnosis in `src/service/mod.rs` showed holding the object gate through commit+apply serialized writers on one object into separate commits (`~180 ops/s` regardless of client count).
   - **Decision:** Hold the gate only until the write is enqueued in the log, then apply in log order via `DurableApplyQueue`. Concurrent writers on one object now group-commit together (`counter_add` 64c jumped from `~180` to **`7,253–7,546 ops/s`**).
2. **Timed-out durable write keeps its apply slot (`#1991`, `1ad6ff78` vs `c33c5118`, 3 alternated rounds, AWS Xeon 8488C, load 6.7–9.0):**
   - `counter_add` 64c: `7,392–7,476` vs base `7,253–7,546 ops/s` (p99 `11.3–12.2 ms` vs `12.5–12.9 ms`).
   - **Decision:** Keep `PendingProposal::wait_or_keep` + reaper polling for timed-out proposals; zero measurable cost on acknowledged writes.
3. **Round-7 pipelining & export boundary (`#2035` / `#2344`), Local-WAL burst admission (`#2159`), and `Timeout` on post-log counter refusal (`#2277`, `227a7dac` vs `f5aa19db` in `src/service/mod.rs`):**
   - Each change was verified via alternating ABBA runs of `shared_object`; all ranges overlapped within shared-host spread with zero throughput or tail-latency regression.
4. **`DataService::start_serving` handoff guard (`#2416`, `d0f1a4581` vs `e273043a5`, ABBA 4 runs, Ryzen 9 9950X3D WSL2):**
   - `serving_ready: AtomicBool` (`Acquire` load on same cache line as `shutdown`) showed no measurable cost across all 6 workloads (`counter_add` 64c `16,419–17,316` vs base `10,160–12,328 ops/s`; `c=1` `rest_us` `114–115` vs `121–131 µs`). **Decision:** Keep guard in `dispatch_frame_for_caller`, `dispatch_durable_burst`, and `try_ring_fetch_or_park`.
5. **Per-object durable apply boundary (`#2301`, `2c8d1c49e` vs `25f1cf313`, ABBA 4 runs, Ryzen 9 9950X3D WSL2):**
   - Per-object `DurableApplyQueue::apply_state: AtomicU64` bracket (`fetch_add`/`fetch_sub`) showed no measurable cost across all 6 workloads (`counter_add_own_object` 64c `26,421–30,274` vs base `20,532–27,771 ops/s`; `c=1` `rest_us` `107–120` vs `122–124 µs`). **Decision:** Keep per-object `apply_state` bracket for snapshot capture and cross-region delta collection.

---

## Job Grant, Fence, and Handoff Costs (`benches/job_grant.rs`, #1606)

- **Command:** `cargo bench -p rvisor-infra-data --bench job_grant` (`rustc 1.100.0`, `bench` profile, 3 back-to-back runs of 30 rotating rounds per measurement).
- **Machines:** AWS x86-64 Linux `7.0.0-1014-aws` (Xeon 8488C, 64 vCPU, 248 GiB RAM) for grant/fence; Ryzen 9 9950X3D (32 vCPU, WSL2) for WAL handoff (`2a8b147d7`); AWS Linux `7.0.0-1017-aws` (Xeon 6975P-C, 96 vCPU, 743 GiB RAM) for first-read-after-handoff (`30709a44`).

| Measurement (commit) | Headline Result (3-run median) | Decision |
|---|---|---|
| Grant check + clock read per request | +3 ns (1 entry) to +23 ns (64 entries) on top of 35 ns clock read (**38–59 ns** total); invisible over 25 µs loopback wire | Check grant + clock on every request; reuse 4-byte handle on shared connection (`GrantPresent` 65–75 µs vs new mTLS conn 5.1 ms) |
| Per-request job fence check (`d1348139`) | **+0.7–0.8 ns** (`38.4 ns` vs `37.6–37.7 ns`) | Compare every granted request against job's fence |
| Durable fence raise on first `GrantPresent` (`d1348139`) | **4.3–4.4 ms** (matches durable `DictPut` 4.1–4.3 ms; repeat presentation 0.12 ms, 0 commits) | Commit fence raises durably to survive restarts and leader changes |
| WAL handoff lock & equal-pair Raft admission (`2a8b147d7`) | `RingAppend` lock overhead below loopback mTLS jitter; equal-pair Raft `GrantPresent` 169.5–263.8 µs | Keep `order_job_write` fence check at WAL handoff |
| First read after handoff (`30709a44`) | **+19–20 ns** on first read per object (`159–161 ns` vs `139–142 ns` on 2nd/3rd); written vs idle counter after `fdatasync` raise: 3.3–3.8 µs vs 2.8–3.4 µs (overlapping) | Enforce handoff visibility on the read side (verified by `tests/region_blackout/`), avoiding write-side wait on raises |

- **Not measured:** arm64, unshared dedicated host, multi-voter Raft quorum latency for `(e)`, real cross-host network RTT.

---

## Batched Atomic Heartbeat Quota Debit (`benches/quota_debit.rs`, #2903)

- **Command:** `cargo bench -p rvisor-infra-data --bench quota_debit`
- **Commit:** `b282d368b` (`rustc 1.100.0`, `bench` profile, `opt-level = 3`, single-node loopback TCP).
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86-64, 78 GiB RAM, WSL2 Linux).

```text
mode           | clients | batch |  rpc_ops/s |      debits/s |   p50_us |   p99_us
-------------------------------------------------------------------------------
in-memory      |       1 |     1 |      11350 |         11350 |       80 |      143
in-memory      |       1 |    16 |       9978 |        159650 |       91 |      161
in-memory      |       1 |    64 |       7508 |        480522 |      112 |      264
in-memory      |       8 |     1 |      73884 |         73884 |      101 |      168
in-memory      |       8 |    16 |      35142 |        562264 |      142 |      807
in-memory      |       8 |    64 |      14649 |        937533 |      530 |     2031
wal-buffered   |       1 |     1 |      10976 |         10976 |       84 |      143
wal-buffered   |       1 |    16 |       9692 |        155072 |       94 |      172
wal-buffered   |       1 |    64 |       6948 |        444686 |      123 |      252
wal-buffered   |       8 |     1 |      52467 |         52467 |      121 |      422
wal-buffered   |       8 |    16 |      27243 |        435889 |      150 |     1249
wal-buffered   |       8 |    64 |      12371 |        791724 |      575 |     2375
wal-fdatasync  |       1 |     1 |        887 |           887 |     1106 |     1292
wal-fdatasync  |       1 |    16 |        835 |         13359 |     1099 |     1650
wal-fdatasync  |       1 |    64 |        748 |         47880 |     1194 |     1801
wal-fdatasync  |       8 |     1 |        928 |           928 |     8479 |     9758
wal-fdatasync  |       8 |    16 |        949 |         15179 |     8292 |     9124
wal-fdatasync  |       8 |    64 |        843 |         53926 |     9303 |    10118
```

- **Takeaway:** Batching worker heartbeat tenant debits (`B=64`) into one `Opcode::DictDebit` (`0x030B`) RPC scales durable `fdatasync` throughput from `887` to **`47,880–53,926 debits/s`** (`54×–61×` per `fdatasync`), while `wal-buffered` reaches **`791,724 debits/s`** and `in-memory` reaches **`937,533 debits/s`**.
- **Not measured:** 3-node multi-host Raft quorum `fdatasync` latency, bare-metal NVMe, and arm64.

---

## Cross-Region `DataGrant` Forwarding (`benches/cross_region_grant.rs`, #2116, #1606)

- **Command:** `cargo bench -p rvisor-infra-data --bench cross_region_grant`
- **Commit:** `d790773d1` (`rustc 1.100.0`, `bench` profile, `opt-level = 3`, 20 rotating rounds over loopback mTLS).
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86-64, WSL2 Linux `6.18.58.1-microsoft-standard-WSL2`).

```text
cross_region_grant: 20 rounds; each row is median [min to max] over loopback mTLS
(a) non-durable CounterAdd & DictPut over loopback mTLS (1000 ops/round, durable=false)
  -- CounterAdd --
  local ungranted (api -> home)                       93.0 us  [23.3 to 109.7]  +0.0% vs row 1
  local granted (worker -> home)                      91.3 us  [25.6 to 97.5]  -1.9% vs row 1
  cross-region ungranted (api -> proxy -> home)      195.1 us  [150.3 to 212.8]  +109.7% vs row 1
  cross-region granted cached                        199.4 us  [182.1 to 236.8]  +114.3% vs row 1
  cross-region granted raw/uncached                  332.5 us  [301.6 to 482.6]  +257.4% vs row 1
  -- DictPut (64B value) --
  local ungranted (api -> home)                       92.9 us  [39.6 to 102.0]  +0.0% vs row 1
  local granted (worker -> home)                      94.0 us  [33.0 to 109.0]  +1.2% vs row 1
  cross-region ungranted (api -> proxy -> home)      192.6 us  [181.4 to 566.1]  +107.3% vs row 1
  cross-region granted cached                        195.7 us  [101.5 to 266.6]  +110.7% vs row 1
  cross-region granted raw/uncached                  320.9 us  [306.8 to 413.5]  +245.5% vs row 1
(b) durable CounterAdd & DictPut (synced local WAL) over loopback mTLS (50 ops/round, durable=true)
  -- CounterAdd --
  local ungranted (api -> home)                     1329.7 us  [1201.3 to 2004.7]  +0.0% vs row 1
  local granted (worker -> home)                    1364.5 us  [1191.9 to 1956.3]  +2.6% vs row 1
  cross-region ungranted (api -> proxy -> home)     1438.2 us  [1372.6 to 7368.7]  +8.2% vs row 1
  cross-region granted cached                       1443.2 us  [1272.5 to 1931.1]  +8.5% vs row 1
  cross-region granted raw/uncached                 1576.9 us  [1429.3 to 1828.8]  +18.6% vs row 1
  -- DictPut (64B value) --
  local ungranted (api -> home)                     1610.7 us  [1192.8 to 5124.3]  +0.0% vs row 1
  local granted (worker -> home)                    1811.0 us  [1183.1 to 4393.7]  +12.4% vs row 1
  cross-region ungranted (api -> proxy -> home)     1683.1 us  [1330.0 to 28419.9]  +4.5% vs row 1
  cross-region granted cached                       1861.1 us  [1340.6 to 4743.3]  +15.5% vs row 1
  cross-region granted raw/uncached                 1920.3 us  [1456.9 to 6454.4]  +19.2% vs row 1
(c) first-presentation cost across regions (synced local WAL on home, 30 ops/round)
  steady-state cached forwarded durable CounterAdd    1564.5 us  [1284.5 to 3907.2]  +0.0% vs row 1
  first-present + home fence raise + durable CounterAdd    3073.8 us  [2573.3 to 8286.7]  +96.5% vs row 1
```

- **Decision:** Keep per-connection cached handle forwarding via `Opcode::GrantPresentForwarded` (`0x000F`) + 4-byte `FLAG_GRANT` trailer on `PersistentRpcConn`. In steady state, cached cross-region grant forwarding adds only **3.1–4.3 µs (+1.6–2.2%)** on non-durable mutations and **5.0 µs (+0.3%)** on durable `CounterAdd` over ungranted cross-region forwarding (within loopback mTLS jitter), while saving **125–134 µs per request** (~40% total loopback RTT) compared to re-presenting and re-verifying raw signed grant bytes on every forwarded RPC. First presentation per job placement pays one additional home WAL `fdatasync` for `WAL_CMD_FENCE_RAISE` (`3.07 ms` vs `1.56 ms`).
- **Not measured:** Real WAN inter-region RTT, 3-node multi-host Raft quorum `fdatasync` latency, bare-metal NVMe, and arm64.
