# Data Swath (`docs/swaths/data.md`)

**Owned crates:** `rvisor-lease`, `rvisor-infra-data`, `rvisor-worker-data`, `rvisor-warden-data` (all `#![forbid(unsafe_code)]`, zero non-workspace Rust dependencies in default builds; `rvisor-infra-data` carries optional `crc32c` gated behind `--features crc-bench` for benchmarking only).  
**Where things stand and what is next:** `docs/roadmap/data.md`. This file is the handbook: what exists on `main`, how to use it, and what was measured.  
**Coordinated cross-swath surfaces (all merged on `main` unless noted):**
- `devex`: Python SDK data primitives (`python/src/rvisor/{data,data_client,sdk,errors}.py`), `DrainingError` (PR #570), `QueueStatsV2` (`0x0206`) & `file:///run/rvisor/data` char-device transport with `S_ISCHR` auto-default (PR #631), `rvisor local up` launching `rvisor-infra-data` (`crates/rvisor/src/local.rs`, PR #144 & #168), `e2e/run_e2e.py --tier data`, and unified binary framing (`crates/rvisor-rpc`, PR #185 & #425).
- `storage`: `rvisor-ring` shared-memory fast path, `rvisor-blob` >64 KiB large-value spilling (`DataService::live_blob_roots()` + `BlobRoots` `0x000A` / `DataBlobRootSource`, PR #460; atomic `LocalDirStore` delete PR #572; `rvisor-infra-registry` `DataServiceLiveRootSource` + `--data-addr` PR #586), and lease evaluation on `rvisor-infra-volume` (Issue #110, PR #178).
- `control`: `rvisor-worker --personality data` (PR #182), `rvisor_infra_log::raft` as the only regional replication path (PRs #248, #296, #329; control PR #434 & #709 merged, sound leader leases adopted in PR #658; automatic compaction in PR #613; live region evacuation in PR #637), `QueueStats` / `QueueStatsV2` (`0x0206`, PR #421; `PoolAutoscaler` `QueueSignalPoller` PR #611), and `JobRuntime::Bare` (PR #327).
- `kernel`: the guest data file `/run/rvisor/data` (`rvisor_warden_data::DataFile`, PR #285; `DataScope` isolation, PR #606) wired into `rvisor-warden` via `GuestFs::add_custom_node` (`--data-socket`, open `[contract][data][kernel]` PR #596; issue #300).

---

## Status & Merged PRs on `main`

| PR | Scope | Status | Verification |
|---|---|---|---|
| **#108** (`[contract]`) | Swath registration in root `AGENTS.md`, `[workspace.dependencies]`, 4 `#![forbid(unsafe_code)]` crate skeletons | **Merged** | CI green |
| **#132** (`[data]`) | `crates/rvisor-lease` — generalized `LeaseEngine`, `Clock`/`ManualClock`, `FencingToken`, `Exclusive`/`Reentrant`/`Shared` modes, token-fenced recall progress, leader-change grace, `RVLC`/`RVLS` codecs, `VolumeLeaseAdapter`, `BENCHMARKS.md` | **Merged** | 28/28 tests, critic `APPROVE`, 2/2 CI green |
| **#136** (`[data]`) | `crates/rvisor-worker-data` + `crates/rvisor-warden-data` — direct single-reader `ShmRing` Queue, competing multi-reader broker, `WorkerDataDaemon` (`run_data_relay_main`), `WardenDataClient` (`RingPair`), `LeaseGuardian`, `DataSessionSnapshot`, `BENCHMARKS.md` | **Merged** | 44/44 tests, critic `APPROVE`, 2/2 CI green |
| **#144** / **#168** (`devex`) | Pure-Python stdlib binary `RVDT` v1 client (`data_client.py`), `rvisor.{Ring,Queue,Dict,Counter,Lock,RLock,RWLock,Future}`, `App.run()` ephemeral tracking, `rvisor local up` integration, `e2e/run_e2e.py --tier data` | **Merged** | Python tests + live data E2E, 2/2 CI green |
| **#138** (`[data]`) | `crates/rvisor-infra-data` — all 7 primitives (`Ring`, `Queue`, `Dict`, `Counter`, `Lock`/`RLock`/`RWLock`, `Future`), `RVDT` v1 binary protocol (`WIRE_PROTOCOL.md`), group-commit `fdatasync` WAL, `rvisor-blob` spilling, 2-region CRDT (`regional`) & forwarding (`global` + `stale_ok`), standalone binary, `BENCHMARKS.md` | **Merged** | 32/32 tests + replication stress + live E2E, critic `APPROVE`, 2/2 CI green |
| **#182** (`[contract]`, `control`) | `rvisor-worker --personality data` dispatching to `rvisor_worker_data::run_data_relay_main` | **Merged** | Data swath `+1`, 2/2 CI green |
| **#185** / **#425** (`[contract]`, `devex`) | Shared-tier `crates/rvisor-rpc` unifying `RVRP` v2 (16 B header) + `RVDT` opcodes/flags/status codes + parked-durable flush hook | **Merged** | Data swath reviewed & `+1`, 2/2 CI green |
| **#248** (`[data]`) | Wave 3: locks on `rvisor_lease::LeaseEngine`, `rvisor_infra_log::raft` binding (`src/raft_log.rs`), pipelined durable bursts sharing one `fdatasync`, disk-backed WAL, slice-by-16 CRC32C, Valkey 7.2 / NATS 2.10 comparator suite (`tests/comparator_bench.rs`, `COMPARATOR_BENCHMARKS.md`) | **Merged** | non-author review, 2/2 CI green |
| **#296** (`[data]`) | Raft mode in the binary (`--node-id`, `--raft-listen`, `--raft-addr-file`, `--raft-peer`), 3-process leader-kill failover test; hand-rolled `ReplicateLogBatch` removed | **Merged** | non-author review, 2/2 CI green |
| **#329** (`[data]`) | Sessions replicated through Raft, answers from local state confirmed by ReadIndex, WAL format v2 | **Merged** | non-author review, 2/2 CI green |
| **#315** (`[data]`) | `RVRP` v2 experiment (`src/rpc.rs`, `tests/rvrp_bench.rs`); decision to keep serving `RVDT` v1 | **Merged** | non-author review, 2/2 CI green |
| **#337** (`[data]`) | Rented NVMe comparator run recorded (`COMPARATOR_BENCHMARKS.md`, "Rented NVMe run", issue #255) | **Merged** | docs only |
| **#461** (`[data]`) | Leader/follower WAL group commit (interim; see `docs/roadmap/data.md` Open Decision 1) and `DictPut` clone removal | **Merged** | non-author review, 2/2 CI green |
| **#421** (`[data]`) | `QueueStatsV2` (`0x0206`) exposing `oldest_queued_age_ms` with zero extra per-message memory | **Merged** | non-author review, 2/2 CI green |
| **#496** (`[data]`) | Test-flake hardening under high host load in `rvisor-infra-data` | **Merged** | non-author review, 2/2 CI green |
| **#460** (`[contract][data]`) | Spilled blobs as registry GC roots (`BlobRoots` `0x000A`, `DataBlobRootSource`, `tests/registry_gc.rs`) | **Merged** | non-author review, 2/2 CI green |
| **#512** (`[data]`) | RVRP flush-hook re-measurement after PR #425 (stay on `RVDT` v1) | **Merged** | non-author review, 2/2 CI green |
| **#613** (`[data]`) | Automatic Raft log compaction (`--raft-compact-bytes`, reaper on leaders and followers) | **Merged** | non-author review, 2/2 CI green |
| **#367** (`[data]`) | Multi-host harness: 3-node Raft vs NATS JetStream R3 (`MULTIHOST.md`, `tests/multihost.rs`) | **Merged** | non-author review, 2/2 CI green |
| **#285** (`[data]`) | Guest data file `/run/rvisor/data` (`DataFile`) and 3-column guest benchmark (`guest_data_3col`) | **Merged** | non-author review, 2/2 CI green |
| **#637** (`[data]`) | Live full-cluster region evacuation (`{1,2,3} -> {4,5,6}`) & monotonic fencing tests (M11) | **Merged** | non-author review, 2/2 CI green |
| **#585** (`[data]`) | Failed WAL sync: truncate back to last synced length or poison and report `OutcomeUnknown` | **Merged** | non-author review, 2/2 CI green |
| **#606** (`[data]`) | `DataScope` namespace pinning, guest opcode allowlist & per-sandbox `object_id`/`session_id` isolation | **Merged** | non-author review, 2/2 CI green |
| **#644** (`[data]`) | Multi-Raft 1 vs 16 sharded groups durable benchmark (`tests/multiraft_bench.rs`, Open Decision 5) | **Merged** | non-author review, 2/2 CI green |
| **#658** (`[data]`) | Raft `OutcomeUnknown` clean redirects + sound leader leases enabled by default (`4.51×–27.80×` over ReadIndex, adopting control PR #434) | **Merged** | non-author review, 2/2 CI green |
| **#635** (`[data]`) | `RVDT` vs `RVRP` 64–1,024 connection scaling + long-poll wake diagnosis + `AsyncRingWaiter` (`notify->woke` `32.4 µs -> 0.1 µs`) | **Merged** | non-author review, 2/2 CI green |
| **#492** (`[data]`) | CRC32C on the WAL path, slice-by-16 vs `crc32c` crate (`--features crc-bench`) | **Merged** | non-author review, 2/2 CI green |
| **#504** (`[data]`) | Rented NVMe WAL group-commit run (Closes #473) recorded in `BENCHMARKS.md` | **Merged** | non-author review, 2/2 CI green |
| **#586** / **#611** / **#631** / **#709** | Cross-swath integrations: registry `--data-addr` GC root source (`storage`), autoscaler `QueueSignalPoller` (`control`), Python `QueueStatsV2` + `file:///run/rvisor/data` (`devex`), Raft heartbeat retry fix (`control`) | **Merged** | 2/2 CI green |

Open pull requests currently draining in the backlog (`#412`, `#558`, `#596`, `#632`, `#646`, `#664`, `#670`, `#690`) are tracked in `docs/roadmap/data.md`, Section 2.

---

## Crate Map & Contracts Other Swaths Can Rely On

| Crate | Tier | Stability & Interfaces |
|---|---|---|
| `rvisor-lease` | Shared | `LeaseEngine`, `Clock`/`SystemClock`/`ManualClock`, `FencingToken`, `LeaseMode::{Exclusive, Reentrant, Shared}`, `AcquireOutcome`, `LeaseCheckOk` / `LeaseCheckError::{Expired, Taken, NotHeld}`, two-part recall/progress/pause timers, `on_leader_change`, canonical `RVLC`/`RVLS` codecs, `VolumeLeaseAdapter`. |
| `rvisor-infra-data` | Infra | Standalone binary `rvisor-infra-data --listen <tcp\|unix://...> --state-dir <dir> --addr-file <path> --durability <memory\|buffered\|fdatasync> [--region <name>] [--node-id <id> --raft-listen <addr> [--raft-addr-file <path>] --raft-peer <id>=<raft>[,<client>]...] [--raft-compact-bytes <bytes>] [--remote-region <name=addr>]`. With `--node-id` it runs as a Raft group member (`rvisor_infra_log::raft`; linearizable reads use sound leader leases by default with automatic `ReadIndex` fallback, `FLAG_STALE_OK` answers locally; `--raft-compact-bytes` compacts replicated logs on leaders and followers). Non-leaders answer `NotLeader` with a leader hint (`WIRE_PROTOCOL.md` section 6). Exposes `QueueStatsV2` (`0x0206`, `oldest_queued_age_ms`) for `rvisor-infra-autoscaler` and `BlobRoots` (`0x000A`) / `DataBlobRootSource` for `rvisor-infra-registry` GC pinning of >64 KiB spilled blobs. Speaks `RVDT` v1 (`WIRE_PROTOCOL.md`) on TCP and Unix sockets. |
| `rvisor-worker-data` | Worker | `run_data_relay_main(&[String])` (wired into `rvisor-worker --personality data` via PR #182), `WorkerDataDaemon`, `LocalShmQueueProducer`/`LocalShmQueueConsumer` over `rvisor_ring::ShmRing`, `LocalMultiReaderQueue`, `LocalRing`. Zero dependency on `rvisor-infra-data`. |
| `rvisor-warden-data` | Warden | `DataFile` (guest `/run/rvisor/data` character device, PR #285), `DataScope` (namespace pinning, guest opcode allowlist, per-sandbox `object_id`/`session_id` isolation, PR #606), `WardenDataClient` over `rvisor_ring::RingPair`, `LeaseGuardian` (monotonic local expiry guard for stopping guest before distributed lease expiry), `DataSessionSnapshot` (strips 100% of leases and queue claims on snapshot/clone so restored sandboxes cannot split-brain). Zero dependency on `rvisor-infra-data`. |
| Python SDK (`devex`) | SDK | `rvisor.{Ring, Queue, Dict, Counter, Lock, RLock, RWLock, Future}`, `App.run()` ephemeral session lifecycle & automatic reaping, `QueueStatsV2`, `DrainingError`, `RVISOR_DATA_URL` env var (`tcp://...`, `host:port`, `unix:///...`, `file:///run/rvisor/data` with `S_ISCHR` auto-default). Pure Python 3.10+ stdlib binary client (zero JSON, zero wheels). |

---

## Settled Decisions & Measured Numbers

Local benchmarks below ran in `--release` (`opt-level = 3`) on `rustc 1.100.0 (0ef1bc386 2026-11-09)`, AMD Ryzen 9 9950X3D (16 cores / 32 threads, `x86_64`), 78 GiB RAM, Ubuntu 24.04 on WSL2 (`Linux 6.18.58.1-microsoft-standard-WSL2`). Rented AWS NVMe runs are labelled explicitly with their instance types and commits. Link to each crate's `BENCHMARKS.md` for full raw output and exact commands.

### 1. Generalized Lease Engine (`rvisor-lease` vs `rvisor-infra-volume`)
- **Measured (`crates/rvisor-lease/BENCHMARKS.md`, commit `0b70e0a`, 3 rounds):**
  - Uncontended `acquire + check + renew + release`: **36.23 M ops/s** (9.06 M cycles/s, p50 **130 ns**) at 1 resource; **33.61 M ops/s** (8.40 M cycles/s, p50 **131 ns**) at 10,000 resources.
  - `RLock` nested (depth=8): **42.11 M ops/s** (`42.09–42.27 M/s`); `RWLock` 16 concurrent readers: **12.61 M ops/s** (`12.56–12.67 M/s`).
  - WAL `encode + decode + apply`: **9.67 M cmds/s**; 10k-lease snapshot (`1,018.6 KiB`): encode **0.16 ms**, decode **1.29 ms**.
  - Indexing decision: per-instance randomized `FastMap` + dense `Vec` + `ActiveHolders::Single`/`Multi` + lazy deduplicating `BinaryHeap` beat `BTreeMap + BTreeSet` by **2.56×** and `StdHashMap + BTreeSet` by **1.85×** at 10k resources.
- **Cross-swath adoption decision (Issue #110):** `storage` kept `rvisor-infra-volume`'s native integer-keyed machine (`47.9 ns/cycle` with recall heap, PR #178); `data` adopted `rvisor_lease::LeaseEngine` inside `rvisor-infra-data` (PR #248, -106 net LOC).

### 2. Local Shared-Memory Fast Path (`rvisor-worker-data` & `rvisor-warden-data`)
- **Measured (`crates/rvisor-worker-data/BENCHMARKS.md`, commit `bc153c7`, 3 back-to-back runs):**
  - **Direct single-reader `ShmRing` Queue (`batch=64`):** `64 B` **144.70–147.52 M msgs/s** (45.7×–46.2× competing broker), `1 KiB` **26.03–27.67 M msgs/s** (24.83–26.39 GiB/s), `4 KiB` **7.10–7.41 M msgs/s** (27.07–28.25 GiB/s).
  - **Cross-process `WardenDataClient` <-> `rvisor-worker-data` (`SCM_RIGHTS` + `rvisor_ring::RingPair`):** `Ping` RTT **240 ns p50 / 290–381 ns p99** (**3.10–3.21 M RPCs/s**); bounded `Ring` (`64 B, batch=256`) **43.55–44.46 M msgs/s**.
  - **`LeaseGuardian` local check latency:** `any_breached_at` **7.66–7.85 ns/op**, `poll_deadlines_at` **9.48–9.74 ns/op**, `check_local` **36.45–37.12 ns/op**.
  - **Decision:** Keep all `unsafe` shared-memory ring code inside `rvisor-ring`; both `rvisor-worker-data` and `rvisor-warden-data` stay `#![forbid(unsafe_code)]`.

### 3. Single-Node Network Data Service & External Comparators (`valkey-server 7.2.14` & `nats-server 2.10.7`)
- **Internal scoreboard (`crates/rvisor-infra-data/BENCHMARKS.md`, `f387bf0`, loopback TCP):** `Ring` append (`durable=false`, `64 B, B=1024, pipe=8`) **18.99–19.36 M msgs/s** (`1,158.9–1,181.7 MiB/s`); `Queue` single-reader fast path **1.43–1.46 M msgs/s** vs multi-reader+ack **911–934 k msgs/s** (1.56×–1.60×).
- **Single-node durable writes on real NVMe** (rented x86-64 machine, 4 vCPUs, local NVMe, `fbdce1a` in `COMPARATOR_BENCHMARKS.md` "Rented NVMe run", plus leader/follower vs committer-thread re-run in `BENCHMARKS.md` PR #504 / issue #473):
  - At `fbdce1a` (committer thread): `CounterAdd 16c P=16` **561k–630k ops/s** (1.24–1.50× Valkey `appendfsync=always`), `Lock 16c` **22.8k–25.0k cyc/s** (1.35–1.49× Valkey), durable `Ring` **14–305×** NATS JS File `sync_interval=always`, while 1-client rows were 3–16% behind Valkey.
  - At `00f8b00` (issue #473 / PR #504): leader/follower beat committer thread by 7–14% at 1 client (matching/leading Valkey) and trailed by 3–14% at 16 clients. All 5 hybrid candidates are benchmarked in PR #558 (Open Decision 1).
- **In-memory & buffered WAL (WSL2, `222bcdf`):** multi-connection in-memory `Dict`/`Counter`/`BoundedCounter` run **1.21×–5.70×** Valkey; `Ring` **2.12×–6.47×** NATS JetStream memory.

### 4. Multi-Host 3-Node Raft vs NATS JetStream R3 on Real AWS NVMe (Issue #710)
Source: `crates/rvisor-infra-data/BENCHMARKS.md`, "Multi-Host NVMe Run: 3-Node Raft vs NATS JetStream R3 (Issue #710)", commit `b091ee22` (includes `#613` default 64 MiB `--raft-compact-bytes` and control `#434`; predates control `#709` and `#658` sound leader leases), 3× `i4i.large` spot (2 vCPU, 16 GiB, Xeon 8375C, `ext4 noatime` NVMe) + 1× `c7i.xlarge` driver (`us-east-1c`), `nats-server v2.10.7` (`sync_interval=always`), 4 distributed trials × 5 s, `failures=0`:

| Workload (`fdatasync` / `sync_interval=always`) | `rvisor-infra-data` (Raft) | NATS JetStream R3 | Reading |
|---|---:|---:|---|
| `RingAppend` 64 B, `B=1`, 1 client | 1,032–1,393 msgs/s | 943–1,289 msgs/s | spreads overlap |
| `RingAppend` 64 B, `B=1`, 16 clients | 15,530–18,414 msgs/s | 5,882–6,084 msgs/s | **rvisor 2.55–3.13×** |
| `RingAppend` 64 B, `B=64`, 1 client | 52,847–78,966 msgs/s | 7,426–7,485 msgs/s | **rvisor 7.06–10.63×** |
| `RingAppend` 64 B, `B=64`, 16 clients | 460,194–498,125 msgs/s | 6,395–6,504 msgs/s | **rvisor 70.8–77.9×** (p50 `1.34–1.37 ms` vs `157.5–160.7 ms`) |
| `RingAppend` 1024 B, `B=1`, 1 client | 1,116–1,308 msgs/s | 1,002–1,287 msgs/s | spreads overlap |
| `RingAppend` 1024 B, `B=1`, 16 clients | 12,637–14,129 msgs/s | 5,236–5,390 msgs/s | **rvisor 2.34–2.70×** |
| `RingAppend` 1024 B, `B=64`, 1 client | 25,954–31,121 msgs/s | 6,277–6,550 msgs/s | **rvisor 3.96–4.96×** |
| `RingAppend` 1024 B, `B=64`, 16 clients | 55,198–70,229 msgs/s | 5,731–5,834 msgs/s | **rvisor 9.46–12.25×** (`2,569 MiB` peak RSS with `#613` active, `816` redirects pre-`#709`; Phase 2 P2.6(1)) |
| `DictGetStale` 64 B, 16 clients | 48,847–69,194 ops/s | 31,831–40,808 ops/s | **rvisor 1.20–2.17×** |
| `DictGetReplica` 64 B, 16 clients | 53,147–57,871 ops/s | 28,761–33,202 ops/s | **rvisor 1.60–2.01×** |
| **Leader-kill failover** (5 trials, 4 writers) | **131.88–212.57 ms** | — | `max_ack_gap_ms` `131.94–213.20 ms`; **0 losses, 0 duplicates, 0 errors** |

- **Sound leader leases on `main` (PR #658, `af27095`, WSL2 5 trials alternating order):** enabled by default on linearizable Raft reads, beating per-read `ReadIndex` by **4.51×–7.33×** (1c `DictGet`), **5.19×–27.30×** (16c `DictGet`), and **5.07×–27.80×** (16c `CounterGet`) with 0 errors.

### 5. Wire Protocol (`RVDT` v1 served; `RVRP` v2 measured, not adopted)
- The binary and all shipped clients (`DataClient`, `python/src/rvisor/data_client.py`) speak `RVDT` v1 (`WIRE_PROTOCOL.md`).
- Even with PR #425's flush hook (PR #512) and PR #635's `AsyncRingWaiter` (`notify->woke` `32.4 µs -> 0.1 µs`), `RvrpServer` spawns `N+2` OS threads and stays behind `RVDT` in 12/12 same-trial pairs across 64–1,024 connections (`RVRP/RVDT` median `0.91`/`0.89`/`0.86`, ~86 MiB lower RSS at 1,024 conns). Decision stays on `RVDT` v1.

---

## Not Verified

- Re-running the 4-VM AWS NVMe `MULTIHOST.md` suite on `main` *after* control `#709` (Raft heartbeat retry starvation fix), `#658` (sound leader leases), and diagnosing the `2,569 MiB` peak RSS on `RingAppend 1024 B B=64 16c` (tracked in `docs/roadmap/data.md` P2.6(1)).
- Single-NVMe 5-committer WAL comparison (`#558`, Open Decision 1) and quiet-machine `guest_data_3col` (`runsc` + musl), `crc32c` end-to-end (`#492`), and 3-disk `multiraft_bench` (`#644`) runs (P2.6(2)–(3)).
- Cross-region sync over a real WAN (tested over loopback TCP and Unix sockets).
- Any `arm64` benchmark (`arm64` unit and integration tests run on the Blacksmith `Linux (arm64)` CI runner).
- Real Ubuntu guest Python SDK execution over `/run/rvisor/data` (`#596` open; `#356` + P2.2/P2.3).
- `rvisor-infra-data` supervised as a `bare` Raft cluster under `rvisor-worker` (`#412` open; `#664` stacked on `#412`).
- Internal mTLS 1.3 (`rvisor-infra-svid` C9) overhead on `rvisor-infra-data` links (P2.4).
