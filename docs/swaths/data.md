# Data Swath (`docs/swaths/data.md`)

**Owned crates:** `rvisor-lease`, `rvisor-infra-data`, `rvisor-worker-data`, `rvisor-warden-data` (all `#![forbid(unsafe_code)]`, zero new external Rust dependencies).  
**Coordinated cross-swath surfaces:**
- `devex`: Python SDK data primitives (`python/src/rvisor/{data,data_client,sdk,errors}.py`), `rvisor local up` launching `rvisor-infra-data` (`crates/rvisor/src/local.rs`), `e2e/run_e2e.py --tier data`, and unified binary framing (`crates/rvisor-rpc`, PR #185).
- `storage`: `rvisor-ring` shared-memory fast path, `rvisor-blob` >64 KiB large-value spilling (`DataService::live_blob_roots()`), and lease evaluation on `rvisor-infra-volume` (Issue #110, PR #178).
- `control`: `rvisor-worker --personality data` (PR #182), `rvisor-infra-log::raft` Multi-Raft binding (Issue #113, Wave 3), and future `bare` supervised-process runtime (`runtime` byte reserved in `rvisor-protocol`).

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
| **#185** (`[contract]`, `devex`) | Shared-tier `crates/rvisor-rpc` unifying `RVRP` v2 (16 B header) + `RVDT` opcodes/flags/status codes | **Merged** | Data swath reviewed & `+1` on wire contract (5 additive runtime follow-ups tracked below) |

### In Flight (Wave 3)
- **Draft PR #174 (`data-bench-comparators`):** Committed `#![forbid(unsafe_code)]`, zero-new-dep comparator harness (`crates/rvisor-infra-data/tests/comparator_bench.rs` + `COMPARATOR_BENCHMARKS.md`) measuring separate OS processes over TCP loopback against `valkey-server 7.2.14` and `nats-server 2.10.7` (3 trials, `--release`). Will be superseded by Wave 3 PR below.
- **Branch `data-wave3-lease-raft-hillclimb`:**
  1. Refactor `rvisor-infra-data/src/lock.rs` onto `rvisor_lease::LeaseEngine` (completed in `632cc57`, removing ~106 net LOC of duplicated lock logic; 28/28 integration tests green).
  2. Bind `rvisor-infra-data` onto `rvisor_infra_log::raft::{RaftNode, ReplicatedLog, StateMachine}` with a 3-node Multi-Raft failover + `InstallSnapshot` catch-up integration test.
  3. Hill-climb the two measured Valkey 7.2 `appendfsync=always` durable gaps (`CounterAdd 16c P=16` pipelined `WAL fdatasync` burst coalescing and `16c P=1` adaptive group-commit coalescing) plus slice-by-8 pure-Rust CRC32C, then re-run 3 comparator trials and record before/after deltas.

---

## Crate Map & Contracts Other Swaths Can Rely On

| Crate | Tier | Stability & Interfaces |
|---|---|---|
| `rvisor-lease` | Shared | `LeaseEngine`, `Clock`/`SystemClock`/`ManualClock`, `FencingToken`, `LeaseMode::{Exclusive, Reentrant, Shared}`, `AcquireOutcome`, `LeaseCheckOk` / `LeaseCheckError::{Expired, Taken, NotHeld}`, two-part recall/progress/pause timers, `on_leader_change`, canonical `RVLC`/`RVLS` codecs, `VolumeLeaseAdapter`. |
| `rvisor-infra-data` | Infra | Standalone binary `rvisor-infra-data --listen <tcp\|unix://...> --state-dir <dir> --addr-file <path> --durability <memory\|buffered\|fdatasync> [--region <name>] [--node-id <id> --raft-listen <addr> --raft-peer <id>=<raft>[,<client>]...] [--remote-region <name=addr>]`. Exposes `DataService::live_blob_roots()` for `rvisor-infra-registry` GC pinning of >64 KiB spilled blobs. Speaks `RVDT` v1 (`WIRE_PROTOCOL.md`) on TCP and Unix sockets. |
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

### 4. Baseline External Comparators (`valkey-server 7.2.14` & `nats-server 2.10.7`, Draft PR #174)
Measured in the same run on the same machine over loopback TCP with separate OS server processes (commit `5ac67e1`, 3 trials, `--release`; Wave 3 hill-climbing results will update these cells once merged):

| Workload | `rvisor-infra-data` (3-trial spread) | Comparator (3-trial spread) | Median Ratio |
|---|---:|---:|---:|
| `DictGet` (`64 B, 16c, B=64`, mem) | **8.05–8.37 M keys/s** | Valkey 7.2 `MGET`: 1.87–1.90 M keys/s | **4.38×** |
| `DictPut`/`DictGet` (`64 B, 16c, P=1`, mem) | **143–151 k ops/s** | Valkey 7.2: 32–35 k ops/s | **4.36×–4.59×** |
| `CounterAdd` (`16c, P=16`, mem) | **2.16–2.95 M ops/s** | Valkey 7.2 `INCRBY`: 430–500 k ops/s | **4.94×** |
| `BoundedCounter` (`16c, P=1`, mem) | **145–372 k ops/s** | Valkey 7.2 Lua `EVAL`: 29–31 k ops/s | **6.51×** |
| `Lock` acq+chk+rel (`16c`, mem / WAL buf) | **48.0–88.7 k** / **38.6–55.9 k cyc/s** | Valkey 7.2 (`appendonly=no`): 10.4–10.8 k cyc/s | **4.66× / 3.65×** |
| `Ring` append (`64 B, B=1024`, 1 batch/RTT) | **5.74–5.94 M msgs/s** (up to **20.8 M** @ `pipe=8`) | NATS Core: 2.71–3.08 M / NATS JS Mem: 875–965 k | **1.99× / 6.13×** |
| `Ring` append durable `fdatasync` (`64 B, B=1024`) | **439–664 k msgs/s** | NATS JS File (`sync=always`): 780–883 msgs/s | **736×** |
| `Ring` fetch (`64 B, B=1024`, mem) | **7.16–7.31 M msgs/s** | NATS JS Mem pull: 1.34–1.48 M msgs/s | **5.13×** |
| `Queue` 1-reader `single_reader` (`64 B, B=256`, e2e) | **987 k–1.00 M msgs/s** | NATS JS Limits: 305–334 k / WorkQueue: 202–213 k | **3.04× / 4.76×** |
| `Queue` 4 competing + ack (`64 B, B=256`, e2e) | **1.07–1.16 M msgs/s** | NATS JS WorkQueue 4r: 207–237 k msgs/s | **5.35×** |
| **Gap #1 (Wave 3 target):** `CounterAdd` (`16c, P=16`, `fdatasync`) | 3.3–5.5 k ops/s | Valkey 7.2 `appendfsync=always`: **100.9–129.0 k ops/s** | `0.04×` (per-frame sync) |
| **Gap #2 (Wave 3 target):** `DictPut`/`CounterAdd`/`Lock` (`16c, P=1`, `fdatasync`) | 5.7–6.0 k ops/s / 4.9–5.6 k ops/s / 2.2–3.0 k cyc/s | Valkey `appendfsync=always`: 8.3–9.4 k ops/s / 8.7–9.4 k ops/s / 3.2–3.4 k cyc/s | `0.55×–0.85×` |
| **Gap #3 (Wave 3 target):** `Ring` append WAL buf (`4 KiB, B=1024`) | 110.5–122.1 k msgs/s | NATS JS File (`sync=2m`): 176.9–201.7 k msgs/s | `0.60×` (byte CRC32C) |

### 5. Unified Binary Protocol (`rvisor-rpc` / `RVRP` v2 vs `RVDT` v1, PR #185)
- `rvisor-rpc` merged to `main` (PR #185) with a 16-byte LE `FrameHeader` (`32 B/RPC` round-trip vs `RVDT` v1's `48 B/RPC`, `-16 B / -33%`), `data_method_id = 0x1000 | opcode`, `FLAG_DURABLE`/`FLAG_STALE_OK`/`FLAG_NO_META`/`FLAG_HAS_DETAILS`, and unified `StatusCode` `256..=266` covering all 11 data-domain error codes.
- **Migration plan:** Wire framing is approved as-is. Before cutting `rvisor-infra-data` and `python/src/rvisor/data_client.py` from `RVDT` v1 over to `RvrpServer`/`ClientConn`, 5 additive (non-wire-breaking) runtime hooks are tracked with `devex` (posted on PR #185):
  1. Unix domain socket (`unix://`) support in `RvrpServer`, `ClientConn`, `SyncClientConn`, and `rvrpc_runtime.py`.
  2. Zero-alloc unary reply buffer (`handle_unary_into`) + hoisting connection state locks out of the per-frame `parse_server_frames` loop.
  3. End-of-read-chunk batch/flush hook so pipelined `FLAG_DURABLE` frames coalesce into one `fdatasync`.
  4. Non-thread-spawning long-poll parking for `RingFetch`/`QueueGet`/`LockAcquire`/`FutureAwait`/`FutureSubscribe` (fast path stays inline without stalling `CANCEL`/`PING` when `wait_ms > 0` actually blocks).
  5. Optional `max_connections` cap on `RvrpServerConfig` + larger/adaptive `MAX_READ_BYTES_PER_TICK` for 4–16 MiB data batches.

---

## Not Verified on This Host & Open Questions

- **Not verified here:**
  - Bare-metal Linux NVMe `fdatasync` latency (WSL2 virtualized VHDX adds ~1.15 ms baseline `fdatasync` jitter).
  - Real multi-node cross-AZ / cross-region WAN replication and CRDT sync over physical NICs (tested over local loopback TCP and Unix sockets).
  - Bare-metal `aarch64` benchmarks (`arm64` unit/integration tests are verified on GitHub Actions `Linux (arm64)` CI runners).
  - Live supervision under a future `bare` supervised-process `JobRuntime` (`runtime` byte reserved in `rvisor-protocol`; `rvisor-infra-data` currently runs as a static binary launched by `rvisor local up` and tested directly).
- **Open questions / next steps:**
  1. Finish Wave 3 (`data-wave3-lease-raft-hillclimb`): merge `rvisor_lease::LeaseEngine` refactor, `rvisor_infra_log::raft` 3-node Multi-Raft binding, pipelined `WAL fdatasync` burst coalescing + adaptive group-commit + slice-by-8 CRC32C, and re-measure against Valkey 7.2 and NATS 2.10.
  2. Coordinate with `devex` on the 5 additive `rvisor-rpc` runtime hooks so `rvisor-infra-data` and `python/src/rvisor/data_client.py` cut over to unified `RVRP` v2 framing with zero throughput regression.
  3. Coordinate with `control` when a `bare` supervised-process `JobRuntime` lands so `rvisor-infra-data` nodes are scheduled and supervised as non-reclaimable bare jobs.
