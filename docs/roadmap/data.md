# Data Swath — Roadmap (Phase 2)

**Owned crates:** `rvisor-lease` (shared), `rvisor-infra-data` (infra), `rvisor-worker-data` (worker), `rvisor-warden-data` (warden). All four carry `#![forbid(unsafe_code)]` with zero external Rust dependencies beyond workspace crates (`rvisor-protocol`, `rvisor-blob`, `rvisor-ring`, `rvisor-infra-log`, `rvisor-rpc`; `rvisor-infra-data` carries optional `crc32c` gated behind `--features crc-bench` for benchmarking only).  
**Related docs on `main`:** `docs/swaths/data.md`, `crates/rvisor-infra-data/WIRE_PROTOCOL.md`, `crates/rvisor-infra-data/MULTIHOST.md`, `crates/rvisor-lease/BENCHMARKS.md`, `crates/rvisor-worker-data/BENCHMARKS.md`, `crates/rvisor-infra-data/BENCHMARKS.md`, `crates/rvisor-infra-data/COMPARATOR_BENCHMARKS.md`.  
**Host verification note:** Local development runs below were executed on `x86_64`, AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, Ubuntu 24.04 on WSL2 (`Linux 6.18.58.1-microsoft-standard-WSL2`), `rustc 1.100.0 (0ef1bc386 2026-11-09)`, Python `3.12.3`. Real-hardware NVMe runs were executed on rented AWS EC2 instances by the orchestrator (issues `#255`, `#473`, `#710`). `arm64` unit/integration tests are verified only via Blacksmith `Linux (arm64)` CI runners (no local `arm64` benchmarks).

---

## 1. State on `main`

### Core crates & Phase 1 primitives
- **Swath registration & crate scaffolding (PR #108):** 4 `#![forbid(unsafe_code)]` crates wired into workspace `Cargo.toml` and root `AGENTS.md`.
- **`rvisor-lease` — generalized lease/lock engine (PR #132):** `LeaseEngine`, `Clock`/`SystemClock`/`ManualClock`, monotonic `FencingToken`, `LeaseMode::{Exclusive, Reentrant, Shared}`, `LeaseCheckOk`/`LeaseCheckError::{Expired, Taken, NotHeld}`, token-fenced recall progress, leader-change grace, `RVLC`/`RVLS` binary WAL/snapshot codecs, `VolumeLeaseAdapter`.
  - Benchmarks (`0b70e0a`, `crates/rvisor-lease/BENCHMARKS.md`): `36.23 M ops/s` (`p50 130 ns`) at 1 resource; `33.61 M ops/s` at 10k resources; `RLock` depth=8 `42.11 M ops/s`; `RWLock` 16 readers `12.61 M ops/s`; WAL codec+apply `9.67 M cmds/s`.
- **`rvisor-worker-data` & `rvisor-warden-data` — local shared-memory fast path & lease guardian (PR #136, #182, #285, #606):**
  - Direct single-reader `ShmRing` Queue (`144.70–147.52 M msgs/s` 64 B, 45.7–46.2× competing broker), competing multi-reader broker (`LocalMultiReaderQueue`), `LocalRing`, `WorkerDataDaemon` + `run_data_relay_main` (`rvisor-worker --personality data`, PR #182), `WardenDataClient` over `SCM_RIGHTS` + `rvisor_ring::RingPair` (`240 ns` p50 `Ping` RTT, `43.55–44.46 M msgs/s` 64 B), `LeaseGuardian` (`7.66–7.85 ns/op`), `DataSessionSnapshot`.
  - **PR #285 (`data-guest-3col`):** Guest data character device `/run/rvisor/data` (`DataFile`) and 3-column guest benchmark (`cargo bench -p rvisor-warden-data --bench guest_data_3col`).
  - **PR #606 (`data-warden-scoped`):** `DataScope` namespace pinning, guest opcode allowlist, per-sandbox `object_id`/`session_id` isolation, bounded streaming, frame-boundary local replies.
- **`rvisor-infra-data` — replicated data primitives service & binary (PR #138, #248, #296, #329, #315, #337, #421, #460, #461, #492, #496, #504, #512, #585, #613, #635, #637, #644, #658, #367):**
  - All 7 primitives (`Ring`, `Queue` with `single_reader` fast path + multi-reader visibility/ack/nack + `QueueStatsV2` `0x0206` oldest queued age in PR #421, `Dict` with `DictCas`/`DictTx`, `Counter` with global bounds/CAS, `Lock`/`RLock`/`RWLock` on `rvisor-lease`, `Future` with read/write capabilities & fanout), named vs session-ephemeral catalog, `rvisor-blob` >64 KiB spilling + `BlobRoots` (`0x000A`) / `DataBlobRootSource` (PR #460).
  - Raft regional replication (`rvisor_infra_log::raft`, PR #248/#296/#329): `--node-id`, `--raft-listen`, `--raft-addr-file`, `--raft-peer`, `--raft-compact-bytes` automatic log compaction on leaders and followers (PR #613), live full-cluster region evacuation `{1,2,3} -> {4,5,6}` with monotonic fencing (PR #637), and **sound leader leases enabled by default** (`4.51×–27.80×` faster than per-read `ReadIndex` in same-run WSL2 measurements, PR #658, adopting control PR #434).
  - Durability & WAL hardening: leader/follower WAL group commit (PR #461; rented NVMe comparison vs committer thread recorded in PR #504 / issue #473), failed WAL sync truncate-or-`OutcomeUnknown` semantics (PR #585), slice-by-16 vs `crc32c` crate benchmark (`--features crc-bench`, PR #492).
  - Wire protocol & benchmarks: stays on `RVDT` v1 (`WIRE_PROTOCOL.md`); `RVRP` v2 measured with flush hook (PR #512) and 64–1,024 connection scaling + `AsyncRingWaiter` (`notify->woke` `32.4 µs -> 0.1 µs`, PR #635). Multi-Raft 1-vs-16 shard benchmark harness (`tests/multiraft_bench.rs`, PR #644). Multi-host 3-node Raft vs NATS JetStream R3 harness (`MULTIHOST.md`, PR #367) + **4-VM AWS NVMe hardware run (issue #710)** recorded verbatim in `crates/rvisor-infra-data/BENCHMARKS.md`.
- **Cross-swath integrations merged on `main`:**
  - `devex`: Python SDK data primitives + `rvisor local up` + `e2e/run_e2e.py --tier data` (PR #144, #168), Python `DrainingError` (PR #570), Python `QueueStatsV2` (`0x0206`) & `file:///run/rvisor/data` character-device transport with `S_ISCHR` auto-default (PR #631).
  - `control`: `rvisor-worker --personality data` (PR #182), `JobRuntime::Bare` (PR #327), Raft follow-ups & sound leader leases (PR #434), `PoolAutoscaler` `QueueSignalPoller` reading `QueueStatsV2` (PR #611), Raft heartbeat retry starvation fix (PR #709).
  - `storage`: atomic `LocalDirStore` conditional delete (PR #572), `rvisor-infra-registry` `DataServiceLiveRootSource` + `--data-addr` GC pinning for spilled data blobs (PR #586).

---

## 2. In Flight — Backlog Drain (Hard Priority Before New Phase 2 Code)

Per owner direction (issues `#792` and `#826`), **all existing open data PRs must be merged, queued in Trunk, or closed before any new Phase 2 implementation begins.** Every PR below is already independently reviewed (`APPROVE`).

| # | PR / branch | Kind | Base | State |
|---|---|---|---|---|
| 1 | **#412** `data-graceful-term` | `[data]` READY | `main` | Conflicts resolved against `main` + pushed (`ea8ab2c3`); Blacksmith CI running; queue via `/trunk merge` once green |
| 2 | **#558** `data-commit-hybrid` | `[data]` READY | `main` | Conflicts resolved against `#504` + `#585` (`OutcomeUnknown` unified across all 5 committers) + pushed (`9616a49f`); Blacksmith CI running; queue via `/trunk merge` once green |
| 3 | **#596** `data-warden-file` | `[contract][data][kernel]` READY | `main` | Conflicts resolved against `#265` + pushed (`f231b799`); Blacksmith CI running; notify orchestrator for queueing once green |
| 4 | **#632** `data-warden-snapshot` | `[data]` READY | `main` | Rebased cleanly onto `main`, both Blacksmith CI legs green; **queued in Trunk Merge Queue** |
| 5 | **#646** `data-guest-guardian` | `[data]` DRAFT | `#632` | Stacked on `#632`; rebase onto `main` + verify + queue immediately after `#632` merges |
| 6 | **#664** `data-bare-raft` | `[contract][data]` DRAFT | `#412` | Stacked on `#412`; rebase onto `main` + verify + notify orchestrator immediately after `#412` merges |
| 7 | **#670** `data-guest-shm-bridge` | `[data]` DRAFT | `#646` | Stacked on `#646`; rebase onto `main` + verify + queue immediately after `#646` merges |
| 8 | **#690** `data-raft-transfer` | `[data]` DRAFT | `#412` + control `#657` | Stacked on `#412` + control `#657` (`RaftNode::transfer_leadership`, currently testing in Trunk); rebase onto `main` + verify + queue once both merge |

---

## 3. Phase 2 Roadmap — Next Steps, in Order

Aligned with the 2026-11-30 architecture decisions in `design-notes/{contracts,milestones,README}.md` and findings from the 4-VM AWS NVMe run (issue `#710`). **Do not start implementing P2.2+ until P2.1 is complete.**

### P2.1 — Complete existing open-PR backlog drain
- **Scope:** Land `#412`, `#558`, `#596`, `#632`, `#646`, `#664`, `#670`, `#690` (oldest/unblocked first, unstacking `#646 -> #670`, `#664`, `#690` as parents land on `main`).
- **Done when:** All 8 PRs are merged (or queued in Trunk / handed to orchestrator for `[contract]` PRs).

### P2.2 — Full in-sandbox warden integration (`rvisor-warden` M3/M8 + scoping + `LeaseGuardian` + guest `ShmRing`)
- **Why:** `#596`, `#606`, `#632`, `#646`, and `#670` deliver each building block (`GuestFs::add_custom_node` + `--data-socket`, `DataScope`, clone/handover `DataFile` hooks, `LeaseGuardian` automatic expiry stop, and `WorkerRelayDataFile`), but `rvisor-warden` itself still needs them wired together across its M3 clone/restore and M8 blue-green handover lifecycles.
- **Scope:**
  1. Add `--data-namespace` and `LeaseGuardian` enforcement to `rvisor-warden` so guest `/run/rvisor/data` handles are automatically namespace-pinned and stopped locally before distributed lease expiry.
  2. Wire `DataFile::detach_for_clone` / `clone_for_new_sandbox` into M3 clone restore and `DataSessionSnapshot::restore_handover` into M8 blue-green warden handover, with live tests proving sibling clones cannot inherit leases/connections and upgraded wardens preserve live locks/sessions.
  3. Wire `WorkerRelayDataFile` (`#670`) into `rvisor-warden` when `--data-worker-socket` (to `rvisor-worker --personality data`) is present, and add a live `rvisor-warden` column + same-worker `RingPair`/`ShmRing` column to `guest_data_3col` against `runsc` and native Linux.

### P2.3 — Real Ubuntu guest E2E with Python SDK over `/run/rvisor/data`
- **Why:** Devex PR `#631` (`file:///run/rvisor/data` with `S_ISCHR` auto-default) is on `main`. Once stock Ubuntu boots under `rvisor shell` (issue `#356`) and `#596`/`P2.2` land, a stock Python process inside a real Ubuntu sandbox can talk to `rvisor-infra-data` with zero network configuration.
- **Scope:** Add a live end-to-end test booting an Ubuntu guest running the Python SDK over `/run/rvisor/data` (covering `Ring`, `Queue`, `Dict`, `Counter`, `Lock`, ephemeral session cleanup on exit, and namespace isolation across two concurrent sandboxes), plus a 3-column Python scoreboard (native Linux, `runsc`, `rvisor`).

### P2.4 — Internal mTLS 1.3 (`rvisor-infra-svid`) on `rvisor-infra-data` links
- **Why:** `design-notes/milestones.md` C9 (`rvisor-infra-svid`) requires per-connection mTLS 1.3 X.509-SVID authentication and two-loop zero-downtime key rotation on all internal links and cross-region traffic.
- **Scope:**
  1. Integrate `rvisor-infra-svid` (once C9 exposes its Rust TLS acceptor/connector API) into `rvisor-infra-data`'s client TCP listener (`RVDT` v1), Raft peer transport, and cross-region sync links while keeping `#![forbid(unsafe_code)]`.
  2. Benchmark plaintext vs mTLS 1.3 throughput/latency across 1–16 clients and 64–1,024 connections in `BENCHMARKS.md`. Re-evaluate `RVDT` vs `RvrpServer` only if mTLS shifts the `RvrpServer` trade measured in PR `#635`.

### P2.5 — Multi-region cell isolation, region blackout fencing & epoch-fenced failover
- **Why:** `design-notes/contracts.md` Section 12 defines autonomous per-region cells (`JobId` region bits, `Healthy -> Degraded -> Blackout -> Recovering`) with epoch-fenced rescheduling of eligible `spot`/`batch` jobs into healthy peer regions in the same replication group so a recovered origin cell cannot split-brain resurrected jobs.
- **Scope:**
  1. Carry `(job_id, placement_epoch)` fencing on `rvisor-infra-data` sessions and leases so a rescheduled sandbox in a peer cell supersedes any stale session from a partitioned or recovering origin cell (matching the shared-volume rule in `contracts.md` Section 8).
  2. Add multi-region blackout & recovery fault-injection tests for both `regional` (CRDT delta sync convergence after partition heal) and `global` (home-region blackout -> explicit degraded/blackout status vs `FLAG_STALE_OK` read continuity, and clean failover after Raft membership move).

### P2.6 — Real-hardware NVMe verification runs (via orchestrator `#229`) & Raft heavy-write RSS/redirect diagnosis
- **Why:** Issue `#710` (commit `b091ee22`, which already included `#613` default 64 MiB `--raft-compact-bytes` and control `#434`, and predated control `#709` and `#658`) proved 3-node Raft beats NATS JetStream R3 by 2.34–77.9× on 16-client writes and 1.20–2.17× on 16-client stale/replica reads on real AWS NVMe and fails over in `131.88–212.57 ms` with zero loss/duplicates. It also surfaced two concrete findings on `RingAppend 1024 B B=64 16c`: **2,569 MiB peak RSS** (still unexplained even with `#613` active) and **816 redirects / 96 unknown / 218–362 ms p99** (hypothesis: pre-`#709` heartbeat retry starvation or heavy-batch fsync stalls causing leadership churn).
- **Scope (after `#558` + `#690` merge):**
  1. **Diagnose heavy-write RSS locally, then re-run 4-VM AWS NVMe `MULTIHOST.md` on `main`:** Profile `RingAppend 1024 B B=64 16c` to pinpoint why peak RSS reached 2,569 MiB with default 64 MiB `--raft-compact-bytes` active (e.g., in-memory Ring retention/allocation growth or compaction lag) and bound it if appropriate; then re-run `MULTIHOST.md` on `main` (which now adds control `#709` heartbeat retry starvation fix and `#658` sound leader leases) to measure real-network sound-lease linearizable reads vs `ReadIndex`, check whether `#709` eliminates the redirects/unknown, and confirm bounded RSS.
  2. **Single-NVMe 5-committer WAL run (`#558` `bench_5` rotated order):** Settle Open Decision 1 across `leader` / `patient` / `relay` / `hybrid` / `thread` against Valkey `appendfsync=always`, then adopt the winner as the sole WAL committer on `main` and delete losing candidates.
  3. **Quiet-machine runs:** `guest_data_3col` (with `runsc` + `x86_64-unknown-linux-musl`, settling Open Decision 2), `crc32c` end-to-end WAL row (`#492`, settling Open Decision 3), and 3-disk `multiraft_bench` 1-vs-16 shards (`#644`, settling Open Decision 5).

### P2.7 — `rvisor-worker` side-by-side upgrade (`U5`) + `rvisor-worker-data` restart continuity
- **Why:** `design-notes/contracts.md` Section 9 specifies side-by-side `rvisor-worker` upgrades (`AF_UNIX` `SCM_RIGHTS` listener handover + hardcoded per-job host directory re-attach).
- **Scope:** Verify and harden `WorkerDataDaemon` (`rvisor-worker --personality data`) and `WorkerRelayDataFile` across daemon restart and worker upgrade: re-connecting/re-registering active sandboxes without wedging open guest `/run/rvisor/data` handles or leaking `RingPair` shared memory.

### P2.8 — Multi-Raft sharding (`rvisor-infra-data`), conditional on P2.6(3) NVMe numbers
- **Why:** Per the Core Engineering Rule, do not add Multi-Raft routing/sharding complexity unless real NVMe measurements prove a disjoint speedup that justifies it.
- **Scope:** If P2.6(3)'s 3-disk NVMe run of `bench_multiraft_1_vs_16_shards_durable` shows a clear win outside the spread, implement key-hashed Multi-Raft groups (single Raft group default for small deployments, configurable `--raft-shards N`) in `rvisor-infra-data`; otherwise close Open Decision 5 in favor of single Raft group per region.

---

## 4. Decisions

### Made

1. **`rvisor-lease` internal indexing: per-instance randomized `FastMap` + dense `Vec` + `ActiveHolders::Single`/`Multi` + lazy deduplicating `BinaryHeap`.**
   - **Settled by:** `crates/rvisor-lease/BENCHMARKS.md` (`0b70e0a`): `8.32 M` vs `4.50 M` (`StdHash+BTreeSet`, 1.85×) vs `3.25 M` (`BTreeMap+BTreeSet`, 2.56×) cycles/s at 10k resources, and `0.49 ms` vs `1.05 ms` (2.14×) 10k bulk `tick()` reap.
   - **Reopen if:** Ordered lease-key range scans become required or adversarial HashDoS profiling reveals collisions.

2. **Lease engine sharing boundary: `rvisor-infra-data` adopts `rvisor_lease::LeaseEngine`; `rvisor-infra-volume` keeps its native integer-keyed state machine + recall heap.**
   - **Settled by:** `crates/rvisor-infra-volume/BENCHMARKS.md` (PR #178, `e1a10b3`): native + recall heap achieved `47.9 ns/cyc` vs `617.9 ns` (`VolumeLeaseAdapter`) / `96.2 ns` (raw `LeaseEngine`). `rvisor-infra-data` adopted `LeaseEngine` in Wave 3 (`632cc57`, -106 net LOC).
   - **Reopen if:** `rvisor-lease` adds a generic integer-keyed engine matching `47.9 ns/cyc` and `3–6 ns` hot checks without adapter sidecars.

3. **Keep all 4 data crates `#![forbid(unsafe_code)]` (encapsulating shared-memory `unsafe` in `rvisor-ring`) and use direct `ShmRing` for single-reader `Queue`.**
   - **Settled by:** `crates/rvisor-worker-data/BENCHMARKS.md` (`bc153c7`): single-reader `ShmRing` Queue (`batch=64`) reaches `144.70–147.52 M msgs/s` (64 B, 45.7–46.2× competing broker) and `27.07–28.25 GiB/s` (4 KiB); cross-process `RingPair` hits `43.55–44.46 M msgs/s` (64 B, `batch=256`) and `240 ns` p50 `Ping` RTT.
   - **Reopen if:** Multi-reader overwriting same-machine `Ring` requires >44 M msgs/s without relay mediation.

4. **Keep `RVDT` v1 as the served protocol; `RvrpServer` stays un-adopted.**
   - **Settled by:** `crates/rvisor-infra-data/BENCHMARKS.md` (PR #315 `794bc90`, PR #512 `68dd5580`, PR #635 `a6c18ddc`): even with PR #425's flush hook and PR #635's `AsyncRingWaiter` (`notify->woke` `32.4 µs -> 0.1 µs`), `RvrpServer` spawns `N+2` OS threads (not N-to-M) and loses 12/12 same-trial pairs across 64–1,024 connections (`RVRP/RVDT` median `0.91`/`0.89`/`0.86`, while saving ~86 MiB RSS at 1,024 connections).
   - **Reopen if:** `rvisor-rpc` replaces per-connection OS threads with a true N-to-M reactor, or mTLS 1.3 integration (P2.4) makes unified `RvrpServer` auth/TLS clearly simpler at equal throughput.

5. **Pipelined durable burst coalescing + disk-backed WAL without duplicate RAM clones + slice-by-16 pure-Rust CRC32C (Wave 3, PR #248; `OutcomeUnknown` hardening, PR #585).**
   - **Settled by:** `crates/rvisor-infra-data/COMPARATOR_BENCHMARKS.md` (`222bcdf`): `CounterAdd 16c P=16 WAL fdatasync` jumped **25.75×** (`127.0–158.4k` vs Valkey `106.9–119.9k`); `Lock 16c fdatasync` **1.47×** Valkey; `RingAppend 4 KiB B=256 WAL buf` **1.46×** NATS JS File.
   - **Reopened in part:** WAL group-commit scheduler (leader/follower vs committer thread vs hybrid) is Open Decision 1 (PR #558 + P2.6(2)).

6. **Multi-threaded per-connection server + per-object `RwLock` + zero-copy `Arc<Vec<u8>>` batch spans.**
   - **Settled by:** `crates/rvisor-infra-data/BENCHMARKS.md` (`f387bf0`, PR #635) and `COMPARATOR_BENCHMARKS.md` (`222bcdf`): multi-connection in-memory `Dict`/`Counter`/`BoundedCounter` run 1.21×–5.70× Valkey and beat `RvrpServer` 12/12 up to 1,024 connections.
   - **Reopen if:** >1,024 concurrent connections per node show thread-per-connection RSS/scheduler limits.

7. **Regional replication is `rvisor_infra_log::raft` only (confirmed on real AWS NVMe, issue #710).**
   - **Settled by:** `crates/rvisor-infra-data/BENCHMARKS.md` ("Regional Replication" at `7aab07c` and "Multi-Host NVMe Run: 3-Node Raft vs NATS JetStream R3 (Issue #710)" at `b091ee22`). On 3× `i4i.large` NVMe nodes + 1× `c7i.xlarge` driver (`us-east-1c`, 4 trials), 3-node Raft beats NATS JetStream R3 outside the spread on every multi-client write and read row (**2.34–3.13×** at `B=1 16c`, **9.46–12.25×** at `1024 B B=64 16c`, **70.8–77.9×** at `64 B B=64 16c`, **1.20–2.17×** stale/replica reads), with `131.88–212.57 ms` leader-kill failover and 0 losses / 0 duplicates / 0 errors.
   - **Follow-up:** P2.6(1) diagnoses why `1024 B B=64 16c` reached `2,569 MiB` RSS even with default 64 MiB `--raft-compact-bytes` (`#613`) active, and re-runs `MULTIHOST.md` on `main` to measure `#709` (heartbeat retry fix) and `#658` (sound leader leases) on real AWS NVMe.

8. **Linearizable Raft reads use sound leader leases by default, falling back to `ReadIndex` when a lease is absent/expired (PR #658; `FLAG_STALE_OK` keeps leader-local/replica reads).**
   - **Settled by:** `crates/rvisor-infra-data/BENCHMARKS.md` ("Raft Leader Reads: Sound Leader Lease vs ReadIndex", `af27095`, 5 trials alternating order on WSL2): sound leader leases beat per-read `ReadIndex` outside the spread by **4.51×–7.33×** (1c `DictGet`), **5.19×–27.30×** (16c `DictGet`), and **5.07×–27.80×** (16c `CounterGet`) with 0 errors.
   - **Follow-up:** Measure real-network sound-lease linearizable read latency on AWS in P2.6(1).

### Open

1. **Which WAL group commit: `leader`, `patient`, `relay`, `hybrid`, or `thread`.**
   - Issue #473 (PR #504) showed leader/follower 7–14% ahead at 1 client and 3–14% behind committer thread at 16 clients on real NVMe. PR #558 implements all 5 candidates + rotated `bench_5`.
   - **Settle by:** Landing PR #558 (P2.1) and running P2.6(2) on a single NVMe instance.
2. **In-sandbox guest data-primitive throughput (`rvisor` `DataFile` & `RingPair`/`ShmRing` vs `runsc` vs native Linux):**
   - **Settle by:** P2.6(3) quiet-machine run of `guest_data_3col` (PR #285 on `main`, extended with `rvisor-warden` and `WorkerRelayDataFile` in P2.2).
3. **Pure-Rust slice-by-16 CRC32C vs hardware SSE4.2 (`crc32c` crate) on `4 KiB B=1024` buffered WAL:**
   - PR #492 is on `main` (`--features crc-bench`); micro-benchmark shows hardware 2.2–15.6× ahead, while end-to-end overlapped under WSL2 host load.
   - **Settle by:** P2.6(3) quiet-machine run.
4. **Single Raft group per region vs sharded Multi-Raft groups (1 vs 16 shards) for `rvisor-infra-data`:**
   - PR #644 (`tests/multiraft_bench.rs`) is on `main`: 16 shards beat 1 shard by `1.12×–1.84×` on `DictPut 16c P=1 durable` on WSL2's shared VHDX (+400 threads, +3.7–7.8 MiB startup RSS).
   - **Settle by:** P2.6(3) run of `bench_multiraft_1_vs_16_shards_durable` on 3 NVMe hosts with independent disks, deciding P2.8.
5. **Product/SDK surface questions (`consistency='regional'|'global'` naming; whether `RWLock` is a permanent SDK commitment):**
   - **Settle by:** Owner confirmation (no engineering blocker).

---

## 5. Traps

1. **Shell command-line hazard — NEVER put backticks inside double-quoted strings (`gh ... --body "..."`):** Bash executes backticked tokens inside double quotes as command substitution. On Linux, `x86_64` is a real command (`setarch` alias) that with no arguments starts an interactive shell and hangs forever waiting on stdin. Always pass PR/issue/comment/commit bodies via `--body-file - <<'EOF'` (single-quoted heredoc delimiter) or `--body-file <path>`, and pass this rule to every subagent.
2. **Trunk Merge Queue & `BENCHMARKS.md` collision discipline:** Queue ready non-contract PRs with `gh pr comment <n> --repo motivic-ai/rvisor --body "/trunk merge"` (never `gh pr merge`, never `[skip ci]`). Never append multiple concurrent `rvisor-infra-data` PRs to the end of `BENCHMARKS.md`; splice each section topically beside related sections and verify balanced triple-backtick fences. Note that `gh pr edit --base main` does NOT trigger `pull_request` CI—push a commit/amend afterwards to trigger `pull_request.synchronize`.
3. **Always set timeouts and RAII cleanup on tests/benches/servers:** Wrap cargo test/bench/e2e runs with `timeout 180s` or `timeout 300s`. Every test must use unique temp dirs (PID + atomic counter, removed on `Drop`), ephemeral port `0` (`127.0.0.1:0`) or temp Unix sockets, and RAII `ChildGuard`s. Never run `pkill`/`killall` on this shared host.
4. **Host & comparator environment quirks (`x86_64` WSL2):**
   - `valkey-server 7.2.14` and `nats-server 2.10.7` are installed on the host (system services stopped/disabled); `comparator_bench` spawns ephemeral instances on port `0`.
   - WSL2 virtualized VHDX `fdatasync` adds ~1.0–1.5 ms baseline with occasional host-flush p99 spikes; dual-CCD AMD Ryzen 9 9950X3D scheduling can also cause multi-10% swings on cross-process shared-memory benchmarks. Always run >= 3 back-to-back trials with `--test-threads=1` and report min–max spread.
   - NATS JetStream rejects `ack_policy: "none"` on `workqueue` retention streams (`err_code 10098`), so 1-reader `Queue` benchmarks compare against both NATS JS `Limits` (`ack_policy=none`) and `WorkQueue` (`ack_policy=explicit`).
5. **Recurring critic findings across `data` PRs (check these first on every review):**
   - **Pipelined flush deadlock (B1):** Only skip `writer.flush()` when a *complete* next frame (header + full payload) is already in `BufReader::buffer()` (`has_complete_buffered_frame`). Flush buffered replies before any blocking/long-poll/durable wait.
   - **Pre-allocation frame bounds (B2):** Check `magic`, `payload_len <= MAX_DATA_FRAME_LEN`, and `count * min_elem_bytes <= remaining` *before* allocating buffers or resizing `Vec`s.
   - **WAL-before-mutate & `OutcomeUnknown` (B3/B4):** Persist and sync WAL records before mutating state or waking waiters; on sync failure either truncate back to `synced_len` cleanly or poison and report `OutcomeUnknown` (`DataError::Timeout`).
   - **Lease/expiry invariants:** Guard `BinaryHeap` against unbounded stale entries via deduplicating compaction; never resurrect an already-expired lease in `announce_pause`; make `on_leader_change` idempotent per term.
   - **Non-idempotent RPC retries:** Never retry `CounterAdd`, `RingAppend`, `QueuePut`, or `LockAcquire` after bytes were written to a peer socket.
   - **Test socket TOCTOU & Python client caching:** Wire mutual 2-region test peers via unique temp Unix sockets (never reserve-drop-rebind a TCP port). In `python/src/rvisor/data_client.py`, key cached clients by canonical URL (`tcp://host:port` vs `host:port`).
6. **Git squash-merge + doc accuracy traps:**
   - Do not delete remote branches whose commits are cited in `BENCHMARKS.md` (`data-guest-3col`, `data-rvrp-hook`, `data-raft-multihost`, `data-wave3-lease-raft-hillclimb`).
   - Always quote `MiB/s` verbatim from `BENCHMARKS.md` and verify exact exported type names against source before committing docs.
   - `Cargo.toml` emits a benign `unused workspace dependency rvisor-infra-data` warning (not a `clippy -D warnings` error); touching root `Cargo.toml` requires a `[contract]` PR.

---

## 6. Asked of Others

Open:
- **kernel, issue #300:** items 1 and 3 are on `main`; item 4 (vDSO) is platform PR #297; item 2 (`GuestFs::add_custom_node` + `--data-socket` in `rvisor-warden`) is implemented and rebased onto `main` in our `[contract][data][kernel]` PR **#596** (CI running; awaiting orchestrator queueing).
- **control, issue #426 / PR #657:** `RaftNode::transfer_leadership` is currently testing in Trunk Merge Queue (`#657`), unblocking our stacked PR **#690** (`data-raft-transfer`).
- **control/security (C9 `rvisor-infra-svid`):** mTLS 1.3 Rust acceptor/connector API needed for P2.4 (no blocking issue filed yet; will open `[to:control]` once P2.1 finishes and C9's crate lands).
- **The owner (open product questions):** the SDK word for cross-region consistency (`consistency='regional' | 'global'`), and whether `RWLock` stays a top-level SDK commitment.

Answered and closed:
- **control:** PR #327 (`JobRuntime::Bare`, merged); issue #301 / PR #434 (Raft follow-ups + sound leader lease, merged & adopted in PR #658); issue #577 (data ack); issue #538 / PR #611 (`QueueSignalPoller` reading `QueueStatsV2`, merged); issue #702 / PR #709 (Raft heartbeat retry starvation fix, merged).
- **devex:** issue #321 / PR #425 (`rvisor-rpc` flush hook, merged); issue #427 / PR #570 (Python `DrainingError`, merged); issues #616 & #618 / PR #631 (Python `QueueStatsV2` & `file:///run/rvisor/data` with `S_ISCHR` auto-default, merged).
- **storage:** PR #234 (`CompositeLiveRootSource`, merged); issue #484 / PR #572 (atomic `LocalDirStore` conditional delete, merged); issue #463 / PR #586 (`rvisor-infra-registry` `DataServiceLiveRootSource` + `--data-addr`, merged).

Hardware, through the orchestrator (issue #229; bare metal is not to be had):
1. **Done:** single-node NVMe comparator (issue `#255`, recorded in `COMPARATOR_BENCHMARKS.md`); single-node NVMe leader/follower vs committer thread (issue `#473`, recorded in PR `#504`); 4-VM AWS NVMe 3-node Raft vs NATS JetStream R3 (issue `#710`, recorded verbatim in `crates/rvisor-infra-data/BENCHMARKS.md`).
2. **Next (Phase 2 P2.6, after `#558` and `#690` merge):**
   - 4-VM AWS NVMe re-run of `MULTIHOST.md` on `main` (measuring `#709` heartbeat retry fix, `#658` sound leader leases, and any RSS fix from P2.6(1)).
   - Single-NVMe 5-committer rotated `bench_5` run (`#558`, Open Decision 1).
   - Quiet-machine runs for `guest_data_3col` (`runsc` + musl), `crc32c` end-to-end (`#492`), and 3-disk `multiraft_bench` (`#644`).
3. **Not available:** a bare-metal KVM host. Any KVM row on this host or a rented VM is nested and labelled so.
