# Data Swath (`docs/swaths/data.md`)

**Owned crates:** `rvisor-lease`, `rvisor-infra-data`, `rvisor-worker-data`, `rvisor-warden-data` (all `#![forbid(unsafe_code)]`, no external Rust dependencies on `main`).  
**Where things stand and what is next:** `docs/roadmap/data.md`. This file is the handbook: what exists, how to use it, what was measured.  
**Coordinated cross-swath surfaces:**
- `devex`: Python SDK data primitives (`python/src/rvisor/{data,data_client,sdk,errors}.py`, `DrainingError` in PR #570; `QueueStatsV2` & `file:///run/rvisor/data` in PR #631), `rvisor local up` launching `rvisor-infra-data` (`crates/rvisor/src/local.rs`), `e2e/run_e2e.py --tier data`, and unified binary framing (`crates/rvisor-rpc`, PR #185 & #425).
- `storage`: `rvisor-ring` shared-memory fast path, `rvisor-blob` >64 KiB large-value spilling (`DataService::live_blob_roots()` + `BlobRoots` `0x000A` / `DataBlobRootSource`, PR #460; atomic `LocalDirStore` delete PR #572; registry wiring PR #586), and lease evaluation on `rvisor-infra-volume` (Issue #110, PR #178).
- `control`: `rvisor-worker --personality data` (PR #182), `rvisor_infra_log::raft` as the only regional replication path (PRs #248, #296, #329; control PR #434 merged, adopted in PR #658), `QueueStats` / `QueueStatsV2` (`0x0206`, PR #421; autoscaler PR #611) as the function-pool signal for `rvisor-infra-autoscaler`, and the `bare` supervised-process runtime (PR #327, merged) under which `rvisor-infra-data` replicas are meant to run.
- `kernel`: the guest data file `/run/rvisor/data` (`rvisor_warden_data::DataFile`, PR #285, enqueued) wired into `rvisor-warden` via `GuestFs::add_custom_node` (PR #596, stacked on #285; issue #300).

---

## Status & Merged PRs on `main`

| PR | Scope | Status | Verification |
|---|---|---|---|
| **#108** (`[contract]`) | Swath registration in root `AGENTS.md`, `[workspace.dependencies]`, 4 `#![forbid(unsafe_code)]` crate skeletons | **Merged** | CI green |
| **#132** (`[data]`) | `crates/rvisor-lease` — generalized `LeaseEngine`, `Clock`/`ManualClock`, `FencingToken`, `Exclusive`/`Reentrant`/`Shared` modes, token-fenced recall progress, leader-change grace, `RVLC`/`RVLS` codecs, `VolumeLeaseAdapter`, `BENCHMARKS.md` | **Merged** | 28/28 tests, independent critic `APPROVE`, 2/2 CI green |
| **#136** (`[data]`) | `crates/rvisor-worker-data` + `crates/rvisor-warden-data` — direct single-reader `ShmRing` Queue, competing multi-reader broker, `WorkerDataDaemon` (`run_data_relay_main`), `WardenDataClient` (`RingPair`), `LeaseGuardian`, `DataSessionSnapshot`, `BENCHMARKS.md` | **Merged** | 44/44 tests, independent critic `APPROVE`, 2/2 CI green |
| **#144** (`[data]` -> `devex`) | Pure-Python stdlib binary `RVDT` v1 client (`data_client.py`), `rvisor.{Ring,Queue,Dict,Counter,Lock,RLock,RWLock,Future}`, `App.run()` ephemeral tracking, `rvisor local up` integration, `e2e/run_e2e.py --tier data` | **Merged** | 36/36 Python tests + 7/7 live data E2E, critic `APPROVE`, 2/2 CI green |
| **#168** (`[devex]`) | Allow 3 or 4 real daemons in `local_stack_sigterm.rs` when `rvisor-infra-data` is built | **Merged** | 3/3 `local_stack_sigterm` tests, CI green |
| **#138** (`[data]`) | `crates/rvisor-infra-data` — all 7 primitives (`Ring`, `Queue`, `Dict`, `Counter`, `Lock`/`RLock`/`RWLock`, `Future`), `RVDT` v1 binary protocol (`WIRE_PROTOCOL.md`), group-commit `fdatasync` WAL, `rvisor-blob` spilling, 3-node regional quorum replication, 2-region CRDT (`regional`) & forwarding (`global` + `stale_ok`), standalone binary, `BENCHMARKS.md` | **Merged** | 32/32 tests + 20/20 replication stress + 18/18 live `cargo xtask e2e`, critic `APPROVE`, 2/2 CI green |
| **#182** (`[contract]`, `control`) | `rvisor-worker --personality data` dispatching to `rvisor_worker_data::run_data_relay_main` | **Merged** | Data swath `+1`, 2/2 CI green |
| **#185** (`[contract]`, `devex`) | Shared-tier `crates/rvisor-rpc` unifying `RVRP` v2 (16 B header) + `RVDT` opcodes/flags/status codes | **Merged** | Data swath reviewed & `+1` on wire contract (the runtime hooks followed in PR #231) |
| **#248** (`[data]`) | Wave 3: locks on `rvisor_lease::LeaseEngine`, `rvisor_infra_log::raft` binding (`src/raft_log.rs`), pipelined durable bursts sharing one `fdatasync`, disk-backed WAL, slice-by-16 CRC32C, Valkey 7.2 / NATS 2.10 comparator suite (`tests/comparator_bench.rs`, `COMPARATOR_BENCHMARKS.md`) | **Merged** | non-author review, CI green |
| **#296** (`[data]`) | Raft mode in the binary (`--node-id`, `--raft-listen`, `--raft-addr-file`, `--raft-peer`), 3-process leader-kill failover test; the hand-rolled `ReplicateLogBatch` replication removed | **Merged** | non-author review, CI green |
| **#329** (`[data]`) | Sessions replicated through Raft, answers from local state confirmed by ReadIndex, WAL format v2 | **Merged** | non-author review, CI green |
| **#315** (`[data]`) | `RVRP` v2 experiment (`src/rpc.rs`, `tests/rvrp_bench.rs`); decision to keep serving `RVDT` v1 | **Merged** | non-author review, CI green |
| **#337** (`[data]`) | Rented NVMe comparator run recorded (`COMPARATOR_BENCHMARKS.md`, "Rented NVMe run") | **Merged** | docs only |
| **#461** (`[data]`) | Leader/follower WAL group commit (interim; see `docs/roadmap/data.md` open decision 1) and `DictPut` clone removal | **Merged** | non-author review, CI green |
| **#421** (`[data]`) | `QueueStatsV2` (`0x0206`) exposing `oldest_queued_age_ms` with zero extra per-message memory | **Merged** | non-author review, CI green |
| **#496** (`[data]`) | Test-flake hardening under high host load in `rvisor-infra-data` | **Merged** | non-author review, CI green |
| **#460** (`[contract][data]`) | Spilled blobs as registry GC roots (`BlobRoots` `0x000A`, `DataBlobRootSource`, `tests/registry_gc.rs`) | **Merged** | non-author review, CI green |
| **#512** (`[data]`) | RVRP flush-hook re-measurement after PR #425 (stay on `RVDT` v1) | **Merged** | non-author review, CI green |

Open pull requests and branches are listed in `docs/roadmap/data.md`, "In Flight".

---

## Crate Map & Contracts Other Swaths Can Rely On

| Crate | Tier | Stability & Interfaces |
|---|---|---|
| `rvisor-lease` | Shared | `LeaseEngine`, `Clock`/`SystemClock`/`ManualClock`, `FencingToken`, `LeaseMode::{Exclusive, Reentrant, Shared}`, `AcquireOutcome`, `LeaseCheckOk` / `LeaseCheckError::{Expired, Taken, NotHeld}`, two-part recall/progress/pause timers, `on_leader_change`, canonical `RVLC`/`RVLS` codecs, `VolumeLeaseAdapter`. |
| `rvisor-infra-data` | Infra | Standalone binary `rvisor-infra-data --listen <tcp\|unix://...> --state-dir <dir> --addr-file <path> --durability <memory\|buffered\|fdatasync> [--region <name>] [--node-id <id> --raft-listen <addr> [--raft-addr-file <path>] --raft-peer <id>=<raft>[,<client>]...] [--remote-region <name=addr>]`. With `--node-id` it is one member of a Raft group (tested with three; every mutation goes through `rvisor_infra_log::raft`; linearizable reads pay one ReadIndex round, `FLAG_STALE_OK` reads answer locally; sound leader leases in PR #658). A node that is not the leader answers `NotLeader` with a leader hint (`WIRE_PROTOCOL.md` section 6); the shipped clients surface that (`DataError::NotLeader`, Python `NotLeaderError(leader_addr)`) and do not reconnect by themselves, so the caller does. Exposes `QueueStatsV2` (`0x0206`, `oldest_queued_age_ms`) and `BlobRoots` (`0x000A`) / `DataBlobRootSource` for `rvisor-infra-registry` GC pinning of >64 KiB spilled blobs. Speaks `RVDT` v1 (`WIRE_PROTOCOL.md`) on TCP and Unix sockets. Bounded SIGTERM drain (`--shutdown-timeout-ms`, `Draining` stream-0 notice) is enqueued in PR #412. |
| `rvisor-worker-data` | Worker | `run_data_relay_main(&[String])` (wired into `rvisor-worker --personality data` via PR #182), `WorkerDataDaemon`, `LocalShmQueueProducer`/`LocalShmQueueConsumer` over `rvisor_ring::ShmRing`, `LocalMultiReaderQueue`, `LocalRing`. Zero dependency on `rvisor-infra-data`. |
| `rvisor-warden-data` | Warden | `WardenDataClient` over `rvisor_ring::RingPair`, `LeaseGuardian` (monotonic local expiry guard for stopping guest before distributed lease expiry), `DataSessionSnapshot` (strips 100% of leases and queue claims on snapshot/clone so restored sandboxes cannot split-brain). Zero dependency on `rvisor-infra-data`. |
| Python SDK (`devex`) | SDK | `rvisor.{Ring, Queue, Dict, Counter, Lock, RLock, RWLock, Future}`, `App.run()` ephemeral session lifecycle & automatic reaping, `RVISOR_DATA_URL` env var (`tcp://...`, `host:port`, `unix:///...`). Pure Python 3.10+ stdlib binary client (zero JSON, zero wheels). |

---

## Settled Decisions & Measured Numbers

All benchmarks below ran in `--release` (`opt-level = 3`) on `rustc 1.100.0 (0ef1bc386 2026-11-09)`, AMD Ryzen 9 9950X3D (16 cores / 32 threads, `x86_64`), 78 GiB RAM, Ubuntu 24.04 on WSL2 (`Linux 6.18.58.1-microsoft-standard-WSL2`). Link to each crate's `BENCHMARKS.md` for full raw output and exact commands.

### 1. Generalized Lease Engine (`rvisor-lease` vs `rvisor-infra-volume`)
- **Measured (`crates/rvisor-lease/BENCHMARKS.md`, commit `0b70e0a`, 3 rounds):**
  - Uncontended `acquire + check + renew + release`: **36.23 M ops/s** (9.06 M cycles/s, p50 **130 ns**) at 1 resource; **33.61 M ops/s** (8.40 M cycles/s, p50 **131 ns**) at 10,000 resources.
  - `RLock` nested (depth=8): **42.11 M ops/s** (`42.09–42.27 M/s`).
  - `RWLock` 16 concurrent readers: **12.61 M ops/s** (`12.56–12.67 M/s`).
  - WAL `encode + decode + apply`: **9.67 M cmds/s**; 10k-lease snapshot (`1,018.6 KiB`): encode **0.16 ms**, decode **1.29 ms**.
  - Indexing decision: per-instance randomized `FastMap` + dense `Vec` + `ActiveHolders::Single`/`Multi` + lazy deduplicating `BinaryHeap` beat `BTreeMap + BTreeSet` by **2.56×** and `StdHashMap + BTreeSet` by **1.85×** at 10k resources (and **2.14×** faster 10k bulk `tick()` reap: 0.49 ms vs 1.05 ms).
- **Cross-swath adoption decision (Issue #110):**
  - `storage` benchmarked `rvisor-lease` against `rvisor-infra-volume`'s native integer-keyed state machine in PR #178 (`crates/rvisor-infra-volume/BENCHMARKS.md`, `e1a10b3`): native + recall heap achieved **47.9 ns/cycle** vs 617.9 ns (`VolumeLeaseAdapter`) / 96.2 ns (raw `LeaseEngine`), and kept the native integer-keyed machine (adopting a recall-only binary heap for a 10.07× W3 / 18.5× RPC speedup).
  - `data` adopts `rvisor_lease::LeaseEngine` inside `rvisor-infra-data` (Wave 3, `632cc57`), where string/object-keyed `Lock`/`RLock`/`RWLock` semantics match directly and eliminate duplicated state-machine code.
- **Note on `RWLock`:** Implemented in `rvisor-lease` (12.61 M ops/s @ 16 readers), `rvisor-infra-data`, and the Python SDK as a direct by-product of supporting shared/exclusive leases alongside `Lock` and `RLock`; keep documented as an extension alongside the core 7 primitives (`Ring`, `Queue`, `Dict`, `Counter`, `Lock`, `RLock`, `Future`).

### 2. Local Shared-Memory Fast Path (`rvisor-worker-data` & `rvisor-warden-data`)
- **Measured (`crates/rvisor-worker-data/BENCHMARKS.md`, commit `bc153c7`, 3 back-to-back runs):**
  - **Direct single-reader `ShmRing` Queue (`batch=64`):**
    - `64 B`: **144.70–147.52 M msgs/s** (8.62–8.79 GiB/s) — **45.7×–46.2× faster** than competing multi-reader broker (`3.15–3.19 M msgs/s`).
    - `256 B`: **78.67–82.58 M msgs/s** (18.76–19.69 GiB/s) — **30.1×–32.8× faster**.
    - `1 KiB`: **26.03–27.67 M msgs/s** (24.83–26.39 GiB/s) — **17.5×–18.4× faster**.
    - `4 KiB`: **7.10–7.41 M msgs/s** (27.07–28.25 GiB/s) — **4.5×–5.4× faster**.
  - **Cross-process `WardenDataClient` <-> `rvisor-worker-data` (`SCM_RIGHTS` + `rvisor_ring::RingPair`):**
    - `Ping` RTT: **240 ns p50 / 290–381 ns p99** (**3.10–3.21 M RPCs/s**).
    - Bounded `Ring` (`64 B, batch=256`, append+fetch): **43.55–44.46 M msgs/s** (2.94–2.96 µs / 2.60–2.63 µs p50).
    - Bounded `Ring` (`1 KiB, batch=256`): **3.89–8.77 M msgs/s** (3.71–8.36 GiB/s); (`4 KiB, batch=64`): **1.81–2.07 M msgs/s** (6.89–7.89 GiB/s).
  - **`LeaseGuardian` local check latency (1–64 active leases):** `any_breached_at` **7.66–7.85 ns/op**, `poll_deadlines_at` **9.48–9.74 ns/op**, `check_local` (including `Instant::now()`) **36.45–37.12 ns/op**.
  - **Decision:** Keep all `unsafe` shared-memory ring code inside `rvisor-ring`; both `rvisor-worker-data` and `rvisor-warden-data` stay `#![forbid(unsafe_code)]` while exceeding the 1M msgs/s target by 43×–147× locally.

### 3. Network Data Service (`rvisor-infra-data`, TCP Loopback)
- **Internal scoreboard (`crates/rvisor-infra-data/BENCHMARKS.md`, commit `f387bf0`, 3 runs):**
  - `Ring` append (`durable=false`, `64 B, B=1024, pipe=8`): **18.99–19.36 M msgs/s** (`1,158.9–1,181.7 MiB/s`; >18× target); fetch: **13.75–13.94 M msgs/s**.
  - `Ring` append (`1 KiB, B=256, pipe=8`): **1.72–1.75 M msgs/s** (`1,683.7–1,713.7 MiB/s`); fetch: **1.68–1.73 M msgs/s**.
  - `Queue` (`64 B, B=256`): single-reader fast path **1.43–1.46 M msgs/s** vs multi-reader + explicit ack **911–934 k msgs/s** (**1.56×–1.60×** faster).
  - `Counter` durable `WAL fdatasync` (16-thread group-commit): **4,186–5,039 ops/s** vs 1-thread **843–876 ops/s** (**4.78×–5.79×** coalescing speedup).

### 4. External Comparators (`valkey-server 7.2.14` & `nats-server 2.10.7`)
`crates/rvisor-infra-data/COMPARATOR_BENCHMARKS.md` is the source: `cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1`, separate OS server processes over loopback TCP, same run, 3 trials.

**Durable writes on a real disk** (rented x86-64 machine, 4 vCPUs, local NVMe, at `fbdce1a`; 3-trial min–max, from "Rented NVMe run"):

| Workload (`fdatasync` against Valkey `appendfsync=always`) | `rvisor-infra-data` | Valkey 7.2 | Reading |
|---|---:|---:|---|
| `DictPut` 64 B, 1 client, P=1 | 6,279–6,460 ops/s | 6,737–6,985 | Valkey ahead by 4–11% |
| `CounterAdd` 1 client, P=1 | 6,210–6,524 ops/s | 6,984–7,192 | Valkey ahead by 7–16% |
| `Lock` 1 client | 2,781–2,973 cyc/s | 3,056–3,152 | Valkey ahead by 3–13% |
| `CounterAdd` 16 clients, P=1 | 56,913–62,003 ops/s | 52,657–54,601 | rvisor ahead by 4–18% |
| `CounterAdd` 16 clients, P=16 | 561,112–630,218 ops/s | 419,915–450,745 | rvisor ahead by 1.24–1.50x |
| `Lock` 16 clients | 22,762–25,014 cyc/s | 16,745–16,861 | rvisor ahead by 1.35–1.49x |
| `DictPut` 64 B, 16 clients, B=64 | 1,270,666–1,290,056 keys/s | 1,351,801–1,401,061 (`MSET`) | Valkey ahead by 5–10% |

Durable `Ring` appends on that machine were 14–305x NATS JetStream file storage with `sync_interval=always`, row by row. The single-client and 64-key-batch gaps are being worked on (roadmap step 3).

Memory and buffered-WAL rows (WSL2 development host, at `222bcdf`) are in the same file: multi-connection in-memory `Dict`/`Counter`/`BoundedCounter` run 1.21×–5.70× Valkey, `Ring` 2.12×–6.47× NATS JetStream memory storage. Read the cells there, with the spreads; durable rows from that host are dominated by its virtual disk on both sides.

### 5. Regional Replication and Reads (Raft)
Source: `crates/rvisor-infra-data/BENCHMARKS.md`, sections "Regional Replication", "Raft Leader Reads" (WSL2 host, loaded; loopback).
- Raft against the removed hand-rolled quorum path, same run at `7aab07c`, 16 clients: durable `CounterAdd` 1,485–2,425 against 149–256 ops/s; `RingAppend` 360–2,120 against 61–244 ops/s. At 1 client the spreads overlap.
- A linearizable read in Raft mode currently pays one ReadIndex round on `main`: 24,650–25,839 ops/s at 16 clients against 196k–580k for a leader-local read, which is unsound for a deposed leader and is kept only behind `FLAG_STALE_OK`. Sharing one round among concurrent reads measured slower (11,006–16,590 ops/s) and was removed. Control PR #434 (merged) added a sound leader lease in `rvisor-infra-log`; our adoption is ready in PR #658 (4.5×–27.8× over ReadIndex in same-run WSL2 measurements).
- Not measured yet: three real machines (PR #367 holds the harness and the request).

### 6. Wire Protocol (`RVDT` v1 served; `RVRP` v2 measured, not adopted)
- The binary and every client (`DataClient`, `python/src/rvisor/data_client.py`) speak `RVDT` v1 (`WIRE_PROTOCOL.md`).
- `rvisor-rpc`'s `RvrpServer` was re-measured after PR #425's flush hook (PR #512, `BENCHMARKS.md`): parked durable bursts now commit in the flush hook, but long-poll wakes still leaned behind in 28/36 same-trial pairs and no row was shown level; decision stays on `RVDT` v1. (Follow-up PR #635 adds `AsyncRingWaiter` and 64–1,024 connection scaling benchmarks showing `RvrpServer` spawns `N+2` OS threads and stays 4–14% behind `RVDT`.)
- Until `RVRP` is level or its auth/TLS trade is explicitly prioritized, `python/src/rvisor/data.py` stays on `RVDT`.

---

## Not Verified

- Multi-host replication over real NICs and disks (harness enqueued in PR #367; rented 4-VM run next). Every replication number above is loopback on one host.
- Cross-region sync over a WAN (tested over loopback TCP and Unix sockets).
- Any `arm64` benchmark (`arm64` unit and integration tests run on the `Linux (arm64)` CI runner).
- A guest using data primitives under the `rvisor-warden` binary (PR #285 enqueued; `rvisor-warden --data-socket` in PR #596, stacked on #285; issue #300).
- `rvisor-infra-data` supervised as a `bare` job under `rvisor-worker` (`JobRuntime::Bare` merged in PR #327; bounded SIGTERM PR #412 enqueued; 3-node rolling-restart test next).
- Durable numbers on the WSL2 host are dominated by its virtual disk (about 1.0–1.5 ms per `fdatasync`); only the "Rented NVMe run" rows speak for a real disk.
