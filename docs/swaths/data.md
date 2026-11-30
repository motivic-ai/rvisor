# Data Swath (`docs/swaths/data.md`)

**Owned crates:** `rvisor-lease`, `rvisor-infra-data`, `rvisor-worker-data`, `rvisor-warden-data` (all `#![forbid(unsafe_code)]`). `rvisor-lease` has zero non-workspace Rust dependencies; `rvisor-worker-data` and `rvisor-warden-data` depend on `mio`; `rvisor-infra-data` depends on `crc32c` (unconditional per PR `#1125`), `rustls`, `rustls-pki-types`, and Unix `signal-hook`.  
**Where things stand and what is next:** `docs/roadmap/data.md` (synced to `main` `808ed8ef`; Phase 2 complete). This file is the handbook: what exists on `main`, how to use it, and what was measured.  
**Coordinated cross-swath surfaces (all merged on `main`):**
- `devex`: Python SDK data primitives (`python/src/rvisor/{data,data_client,sdk,errors}.py`), `DrainingError` (PR #570), `QueueStatsV2` (`0x0206`) & `file:///run/rvisor/data` char-device transport with `S_ISCHR` auto-default (PR #631; verified live inside `rvisor-warden` in PR #1159), `rvisor local up` launching `rvisor-infra-data` (`crates/rvisor/src/local.rs`, PR #144 & #168; follow-up real-worker wiring tracked in `#1181`), `e2e/run_e2e.py --tier data`, and unified binary framing (`crates/rvisor-rpc`, PR #185 & #425).
- `storage`: `rvisor-ring` shared-memory fast path, `rvisor-blob` >64 KiB large-value spilling (`DataService::live_blob_roots()` + `Opcode::BlobRoots` `0x000A`, PR #460; atomic `LocalDirStore` delete PR #572; `rvisor-infra-registry` `DataServiceLiveRootSource` + `--data-addr` PR #586), and lease evaluation on `rvisor-infra-volume` (Issue #110, PR #178).
- `control`: `rvisor-worker --personality data` (PR #182), `rvisor_infra_log::raft` as the only regional replication path (PRs #248, #296, #329; control PR #434, #657, #709, #935 merged; sound leader leases in PR #658; automatic compaction in PR #613; live region evacuation in PR #637; graceful leadership transfer in PR #690; heavy-write RSS pre-check in PR #918; >32 MiB chunked `InstallSnapshot` in PR #999; off-loop async snapshots in PR #1137), `QueueStats` / `QueueStatsV2` (`0x0206`, PR #421; `PoolAutoscaler` `QueueSignalPoller` PR #611), `JobRuntime::Bare` (PR #327, 3-node bare-job Raft supervision in PR #664), and `rvisor-infra-svid` internal mTLS 1.3 (adopted in PR #964). Follow-up worker `--data-socket`/`--data-worker-socket`/`--data-namespace` forwarding and Raft peer mTLS hooks tracked in `#1180`.
- `kernel`: the guest data file `/run/rvisor/data` (`rvisor_warden_data::DataFile`, PR #285; `DataScope` isolation, PR #606; snapshot/clone detachment, PR #632; `LeaseGuardian` expiry stop, PR #646; `WorkerRelayDataFile` shm fast path, PR #670) wired into `rvisor-warden` via `GuestFs::add_custom_node` (`--data-socket`, PR #596 `c3df7f72`, closing `#300`; full `--data-namespace`, `--data-worker-socket`, `LeaseGuardian` expiry stop, M3 clone & M8 handover in PR #988 `9d728ce8`; live Ubuntu Python SDK E2E in PR #1159 `0085c25d`).

---

## Status & Merged PRs on `main` (`808ed8ef`)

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
| **#296** / **#329** (`[data]`) | Raft mode in the binary (`--node-id`, `--raft-listen`, `--raft-addr-file`, `--raft-peer`), 3-process leader-kill failover, sessions replicated through Raft, WAL format v2 | **Merged** | non-author review, 2/2 CI green |
| **#315** / **#512** / **#635** (`[data]`) | `RVRP` v2 evaluation, flush-hook re-measurement, 64–1,024 connection scaling + `AsyncRingWaiter` (`notify->woke` `32.4 µs -> 0.1 µs`); decision to keep serving `RVDT` v1 | **Merged** | non-author review, 2/2 CI green |
| **#337** / **#504** (`[data]`) | Rented NVMe comparator run (`#255`) and WAL group-commit NVMe run (`#473`) recorded | **Merged** | non-author review, 2/2 CI green |
| **#421** / **#460** / **#496** (`[data]`) | `QueueStatsV2` (`0x0206`), spilled blobs as registry GC roots (`DataService::live_blob_roots()` / `Opcode::BlobRoots` `0x000A`), test-flake hardening | **Merged** | non-author review, 2/2 CI green |
| **#461** / **#558** / **#585** (`[data]`) | WAL group-commit candidates (`leader`, `patient`, `relay`, `hybrid`, `thread` + rotated `bench_5`) and failed-sync truncate-or-`OutcomeUnknown` hardening | **Merged** | non-author review, 2/2 CI green |
| **#492** / **#644** / **#367** (`[data]`) | `crc32c` WAL benchmark (`--features crc-bench`), Multi-Raft 1-vs-16 shard benchmark (`tests/multiraft_bench.rs`), and 3-node Raft vs NATS JetStream R3 multi-host harness (`MULTIHOST.md`, `tests/multihost.rs`) | **Merged** | non-author review, 2/2 CI green |
| **#613** / **#637** / **#658** (`[data]`) | Automatic Raft log compaction (`--raft-compact-bytes`), live full-cluster region evacuation (`{1,2,3} -> {4,5,6}`), `OutcomeUnknown` redirects + sound leader leases enabled by default | **Merged** | non-author review, 2/2 CI green |
| **#285** / **#606** / **#632** / **#646** / **#670** (`[data]`) | Guest `/run/rvisor/data` (`DataFile` + `guest_data_3col`), `DataScope` isolation, snapshot/clone detachment & handover lock continuity, `LeaseGuardian` expiry stop, `WorkerRelayDataFile` `RingPair` shm fast path | **Merged** | non-author review, 2/2 CI green |
| **#412** / **#690** / **#664** (`[data]` / `[contract][data]`) | Bounded graceful `SIGTERM` drain, leadership transfer before stop (`16.9–27.3 ms` gap on NVMe), and 3-node `rvisor-infra-data` Raft cluster supervised as `bare` jobs under `rvisor-worker` | **Merged** | non-author review, 2/2 CI green |
| **#918** / **#1078** (`[data]`) | Heavy-write Raft RSS spike fix & `MAX_SNAPSHOT_BYTES` compaction pre-check (`#918`) + verbatim `#972` AWS NVMe & quiet-machine results in `BENCHMARKS.md` (`#1078`, P2.6) | **Merged** | non-author review, 2/2 CI green |
| **#923** (`[data]`) | Multi-region `(JobId, PlacementEpoch)` session/lease fencing & `RegionHealth` blackout/recovery tests (P2.5) | **Merged** | non-author review, 2/2 CI green |
| **#950** (`[data]`) | `WorkerDataDaemon` upgrade/restart continuity & `WorkerRelayDataFile` reconnect recovery (P2.7) | **Merged** | non-author review, 2/2 CI green |
| **#964** (`[data]`) | Internal mTLS 1.3 (`rustls` + `rvisor-infra-svid`) on `RVDT` client and cross-region links + single-owner `BufferedConn` (P2.4) | **Merged** | non-author review, 2/2 CI green |
| **#596** / **#988** (`[contract][data][kernel]`) | `GuestFs::add_custom_node` + `/run/rvisor/data` in `rvisor-warden` (`#596`, closes `#300`); full `--data-namespace`, `--data-worker-socket`, `LeaseGuardian` expiry stop, M3 clone & M8 blue-green handover + `WorkerRelay` benchmark column (`#988`, P2.2) | **Merged** | non-author review, 2/2 CI green |
| **#999** / **#1137** (`[data]`) | >32 MiB chunked Raft `InstallSnapshot` + `RVDS` v2 byte estimation (`#999`) and off-loop async Raft snapshots (`#993`) with zero-copy `StoredValue::Inline(Arc<[u8]>)` + `FrozenDataSnapshot` (`#1137`) | **Merged** | non-author review, 2/2 CI green |
| **#1125** (`[data]`) | Adopt `Patient` as the sole WAL committer (deleting `Leader`, `Relay`, `Hybrid`, `Thread`) and make `crc32c` unconditional per `#972` Decisions 9 & 11 (`-1,611` net LOC) | **Merged** | non-author review, 2/2 CI green |
| **#1159** (`[data]`) | Phase 2.3: Real stock-Ubuntu Python SDK E2E inside `rvisor-warden` over `/run/rvisor/data` (`ubuntu_python_e2e.rs`, direct + `WorkerDataDaemon` relay + namespace isolation) and 3-column (+ `worker-relay`) Python SDK scoreboard (`benches/python_data_3col.rs`) | **Merged** | non-author review, 2/2 CI green (`x86_64` & `arm64`) |
| **#586** / **#611** / **#631** / **#657** / **#709** / **#935** | Cross-swath integrations: registry `--data-addr` GC root source (`storage`), autoscaler `QueueSignalPoller` (`control`), Python `QueueStatsV2` + `file:///run/rvisor/data` (`devex`), `RaftNode::transfer_leadership` + heartbeat retry fix + chunked `InstallSnapshot` (`control`) | **Merged** | 2/2 CI green |

All Phase 2 items are merged on `main`; cross-swath Phase 3 follow-ups (`#1180`, `#1181`) are tracked in `docs/roadmap/data.md`, Sections 3 and 6.

---

## Crate Map & Contracts Other Swaths Can Rely On

| Crate | Tier | Stability & Interfaces |
|---|---|---|
| `rvisor-lease` | Shared | `LeaseEngine`, `Clock`/`SystemClock`/`ManualClock`, `FencingToken`, `LeaseMode::{Exclusive, Reentrant, Shared}`, `AcquireOutcome`, `LeaseCheckOk` / `LeaseCheckError::{Expired, Taken, NotHeld}`, two-part recall/progress/pause timers, `on_leader_change`, canonical `RVLC`/`RVLS` codecs, `VolumeLeaseAdapter`. |
| `rvisor-infra-data` | Infra | Standalone binary `rvisor-infra-data --listen <tcp\|unix://...> --state-dir <dir> --addr-file <path> --durability <memory\|buffered\|fdatasync> [--region <name>] [--node-id <id> --raft-listen <addr> [--raft-addr-file <path>] --raft-peer <id>=<raft>[,<client>]...] [--raft-compact-bytes <bytes>] [--remote-region <name=addr>]`. Uses sole `Patient` WAL committer + unconditional hardware `crc32c` (`#1125`). With `--node-id` it runs as a Raft group member (`rvisor_infra_log::raft`; linearizable reads use sound leader leases by default with automatic `ReadIndex` fallback, `FLAG_STALE_OK` answers locally; `--raft-compact-bytes` compacts replicated logs via >32 MiB chunked off-loop async snapshots using `FrozenDataSnapshot`, `#999`/`#1137`; `SIGTERM` transfers leadership and drains cleanly). Non-leaders answer `NotLeader` with a leader hint (`WIRE_PROTOCOL.md` section 6). Supports `(JobId, PlacementEpoch)` session/lease fencing (`RegionHealth` blackout/recovery), internal mTLS 1.3 (`tls` module + `rvisor-infra-svid`), `QueueStatsV2` (`0x0206`, `oldest_queued_age_ms`) for `rvisor-infra-autoscaler`, and `DataService::live_blob_roots()` / `Opcode::BlobRoots` (`0x000A`) for `rvisor-infra-registry` (`DataServiceLiveRootSource`) GC pinning of >64 KiB spilled blobs. Speaks `RVDT` v1 (`WIRE_PROTOCOL.md`) on TCP, mTLS 1.3, and Unix sockets. |
| `rvisor-worker-data` | Worker | `run_data_relay_main(&[String])` (wired into `rvisor-worker --personality data` via PR #182), `WorkerDataDaemon` (with restart/upgrade continuity from PR #950), `LocalShmQueueProducer`/`LocalShmQueueConsumer` over `rvisor_ring::ShmRing`, `LocalMultiReaderQueue`, `LocalRing`. Zero dependency on `rvisor-infra-data`. |
| `rvisor-warden-data` | Warden | `DataFile` (guest `/run/rvisor/data` character device, PR #285, with clone/handover hooks in PR #632 and `LeaseGuardian` expiry stop in PR #646), `WorkerRelayDataFile` (same-worker `RingPair` shm fast path + reconnect recovery, PR #670/#950), `DataScope` (namespace pinning, guest opcode allowlist, per-sandbox `object_id`/`session_id` isolation, PR #606), `WardenDataClient` over `rvisor_ring::RingPair`, `LeaseGuardian` (monotonic local expiry guard), `DataSessionSnapshot` (strips 100% of leases and queue claims on snapshot/clone). Wired into `rvisor-warden` via `--data-socket`, `--data-worker-socket`, and `--data-namespace` (`#596`/`#988`), verified end-to-end with stock Ubuntu Python SDK (`#1159`). Zero dependency on `rvisor-infra-data`. |
| Python SDK (`devex`) | SDK | `rvisor.{Ring, Queue, Dict, Counter, Lock, RLock, RWLock, Future}`, `App.run()` ephemeral session lifecycle & automatic reaping, `QueueStatsV2`, `DrainingError`, `RVISOR_DATA_URL` env var (`tcp://...`, `host:port`, `unix:///...`, `file:///run/rvisor/data` with `S_ISCHR` auto-default). Pure Python 3.10+ stdlib binary client (zero JSON, zero wheels). |

---

## Settled Decisions & Measured Numbers

Local benchmarks below ran in `--release` (`opt-level = 3`) on `rustc 1.100.0 (0ef1bc386 2026-11-09)`, AMD Ryzen 9 9950X3D (16 cores / 32 threads, `x86_64`), 78 GiB RAM, Ubuntu 24.04 on WSL2 (`Linux 6.18.58.1-microsoft-standard-WSL2`). Rented AWS NVMe and quiet-machine runs are labelled explicitly with their instance types and commits. Link to each crate's `BENCHMARKS.md` for full raw output and exact commands.

### 1. Generalized Lease Engine (`rvisor-lease` vs `rvisor-infra-volume`)
- **Measured (`crates/rvisor-lease/BENCHMARKS.md`, commit `0b70e0a`, 3 rounds):**
  - Uncontended `acquire + check + renew + release`: **36.23 M ops/s** (9.06 M cycles/s, p50 **130 ns**) at 1 resource; **33.61 M ops/s** (8.40 M cycles/s, p50 **131 ns**) at 10,000 resources.
  - `RLock` nested (depth=8): **42.11 M ops/s** (`42.09–42.27 M/s`); `RWLock` 16 concurrent readers: **12.61 M ops/s** (`12.56–12.67 M/s`).
  - WAL `encode + decode + apply`: **9.67 M cmds/s**; 10k-lease snapshot (`1,018.6 KiB`): encode **0.16 ms**, decode **1.29 ms**.
  - Indexing decision: per-instance randomized `FastMap` + dense `Vec` + `ActiveHolders::Single`/`Multi` + lazy deduplicating `BinaryHeap` beat `BTreeMap + BTreeSet` by **2.56×** and `StdHashMap + BTreeSet` by **1.85×** at 10k resources.
- **Cross-swath adoption decision (Issue #110):** `storage` kept `rvisor-infra-volume`'s native integer-keyed machine (`47.9 ns/cycle` with recall heap, PR #178); `data` adopted `rvisor_lease::LeaseEngine` inside `rvisor-infra-data` (PR #248, -106 net LOC).

### 2. Local Shared-Memory Fast Path & Guest `/run/rvisor/data` (`rvisor-worker-data` & `rvisor-warden-data`)
- **Measured (`crates/rvisor-worker-data/BENCHMARKS.md`, commit `bc153c7`, 3 back-to-back runs):**
  - **Direct single-reader `ShmRing` Queue (`batch=64`):** `64 B` **144.70–147.52 M msgs/s** (45.7×–46.2× competing broker), `1 KiB` **26.03–27.67 M msgs/s** (24.83–26.39 GiB/s), `4 KiB` **7.10–7.41 M msgs/s** (27.07–28.25 GiB/s).
  - **Cross-process `WardenDataClient` <-> `rvisor-worker-data` (`SCM_RIGHTS` + `rvisor_ring::RingPair`):** `Ping` RTT **240 ns p50 / 290–381 ns p99** (**3.10–3.21 M RPCs/s**); bounded `Ring` (`64 B, batch=256`) **43.55–44.46 M msgs/s**.
  - **`LeaseGuardian` local check latency:** `any_breached_at` **7.66–7.85 ns/op**, `poll_deadlines_at` **9.48–9.74 ns/op**, `check_local` **36.45–37.12 ns/op**.
- **Quiet-machine 3-column Rust guest benchmark (`crates/rvisor-warden-data/BENCHMARKS.md`, Issue `#972`, commit `37be950f`, AWS `i4i.xlarge` x86-64, 5 rotated trials, `runsc release-20261123.2`):**
  - `rvisor SeccompTrap` beats `runsc --platform=systrap` outside the 5-trial spread on **`Ring append` (`6.274` vs `4.560 M msgs/s`, `1.38×`; `382.93` vs `278.34 MiB/s`)**, **`Dict put p99` (`66.6` vs `112.5 us`, -41%)**, **`Dict get p99` (`61.2` vs `104.4 us`, -41%)**, **`Queue put+get` (`0.694` vs `0.666 M msgs/s`)**, and **`guest clock_gettime` (`2,695` vs `5,544 ns`, `2.06×`)**. KVM column is empty (no `/dev/kvm` on EC2 VM).
- **Live stock-Ubuntu Python SDK 3-column + `worker-relay` scoreboard (`crates/rvisor-warden-data/BENCHMARKS.md`, PR `#1159`, `0085c25d`, `Python 3.12.3`, 3 rotated trials, `runsc release-20261123.2 --platform=systrap`):**
  - `rvisor --platform=systrap` beats `runsc --platform=systrap` by **1.83×–2.25×** across all 6 primitives with disjoint spreads: `Dict put` **5,195.4** vs `2,529.3 ops/s` (p99 **319.5** vs `687.5 us`), `Dict get` **5,167.5** vs `2,705.1 ops/s` (p99 **306.0** vs `633.7 us`), `Ring append B=64` **302.8k** vs `134.8k msgs/s`, `Queue put+get+ack` **49.5k** vs `22.6k msgs/s`, `Counter add` **5,495.8** vs `2,781.8 ops/s`, `Lock acq+rel` **2,527.6** vs `1,380.3 ops/s`.
  - `rvisor worker-relay` (`--data-worker-socket` shm) beats `runsc --platform=systrap` by **3.74×–3.77×** (disjoint spreads) and exceeds native Linux over Unix sockets at median (overlapping spreads): `Ring append B=64` **503.7k** vs native `447.6k msgs/s`, `Queue put+get+ack` **85.2k** vs native `76.9k msgs/s`.

### 3. Single-Node WAL Group Commit, Checksum & Comparators (`valkey-server 7.2.14` & `nats-server 2.10.7`)
- **WAL group commit settled on real NVMe (`crates/rvisor-infra-data/BENCHMARKS.md`, Issue `#972`, `37be950f`, AWS `i4i.xlarge` NVMe, 6 rotated trials; adopted in PR `#1125`):** `Patient` is the sole WAL committer (`Leader`, `Relay`, `Hybrid`, `Thread` deleted). `Patient` ties `Leader`/`Hybrid` at 1c (`7,474` vs `7,434`/`7,364 ops/s`) and 4c (`23,138` vs `23,068`/`22,855`), beats `Thread` by **+10–15%** at 1c and **+8%** at 4c, matches `Hybrid`/`Thread` at 16c (`CounterAdd 16c P=16` `628.9k` vs `623.5k`/`624.2k`, **1.37×** Valkey `460.0k`) while cutting **16c p99 by 14–23% over `Leader`**, with zero background thread.
- **WAL checksum settled on quiet AWS x86-64 (`crates/rvisor-infra-data/BENCHMARKS.md`, Issue `#972`, `37be950f`, SSE4.2; adopted in PR `#1125`):** `crc32c` is unconditional (slice-by-16 deleted) — wins outside the 3-trial spread on buffered WAL `RingAppend` by **+38–42%** at 4 KiB (`230.9–240.9k` vs `162.6–173.1k msgs/s`), **+47–56%** at 1 KiB (`1.175–1.199M` vs `750.6–809.0k`), and **+21–22%** at 64 B (`7.584–7.670M` vs `6.262–6.273M`); micro-bench **2.5×–10.1×**.
- **In-memory & loopback (`crates/rvisor-infra-data/BENCHMARKS.md`, `f387bf0`; `COMPARATOR_BENCHMARKS.md`, `222bcdf`):** `Ring` append (`durable=false`, `64 B, B=1024, pipe=8`) **18.99–19.36 M msgs/s** (`1,158.9–1,181.7 MiB/s`); multi-connection in-memory `Dict`/`Counter`/`BoundedCounter` run **1.21×–5.70×** Valkey; `Ring` **2.12×–6.47×** NATS JetStream memory.

### 4. Multi-Host 3-Node Raft vs NATS JetStream R3 on Real AWS NVMe (Issue `#972`)
Source: `crates/rvisor-infra-data/BENCHMARKS.md`, "Multi-Host NVMe Run (Phase 2.6, Issue #972)", commit `37be950f` (includes `#935`, `#918`, `#658`, `#709`, `#690`; predates `#999`/`#1137` >32 MiB chunked off-loop async snapshot compaction and `#1125` `Patient`/`crc32c`), 3× `i4i.large` (2 vCPU, 16 GiB, Xeon 8375C, `ext4 noatime` NVMe) + 1× `c7i.xlarge` driver (`us-east-1c`), `nats-server v2.10.7` (`sync_interval=always`), 4 distributed trials × 5 s, **`failures=0`, `redirects=0`, `unknown=0` across every cell**:

| Workload (`fdatasync` / `sync_interval=always`) | `rvisor-infra-data` (Raft) | NATS JetStream R3 | Reading |
|---|---:|---:|---|
| `RingAppend` 64 B, `B=1`, 16 clients | 17,194–19,259 msgs/s | 6,056–6,178 msgs/s | **rvisor 2.78–3.18×** |
| `RingAppend` 64 B, `B=64`, 16 clients | 794,674–824,126 msgs/s | 6,250–6,609 msgs/s | **rvisor 120.2–131.9×** (p50 `1.23–1.28 ms` vs `155–164 ms`) |
| `RingAppend` 1024 B, `B=1`, 16 clients | 16,008–16,927 msgs/s | 5,344–5,614 msgs/s | **rvisor 2.85–3.17×** |
| `RingAppend` 1024 B, `B=64`, 16 clients | 259,367–272,206 msgs/s | 5,855–6,194 msgs/s | **rvisor 41.9–46.5×** (`p99 6.10–6.32 ms`, `0` redirects; `peak_rss_mib=3595` pre-`#999`/`#1137`) |
| `DictGet` 64 B, 16 clients (linearizable, sound lease) | 48,012–77,145 ops/s | — (no linearizable read) | **p50 `198–337 us`**, matches `DictGetStale`, **1.4–1.7×** NATS stale |
| `DictGetStale` 64 B, 16 clients | 48,347–78,068 ops/s | 33,644–45,138 ops/s | **rvisor 1.07–2.32×** |
| `DictGetReplica` 64 B, 16 clients | 51,312–56,704 ops/s | 33,991–35,878 ops/s | **rvisor 1.43–1.67×** |
| **Leader-kill failover** (5 trials, 4 writers) | **137.88–209.86 ms** | — | `max_ack_gap_ms 138.69–210.43 ms`; **0 losses, 0 duplicates, 0 errors** |
| **Graceful `SIGTERM` vs `SIGKILL` (single NVMe)** | **16.9–27.3 ms** (`0` unknown) | — | vs `SIGKILL` `140.2–237.2 ms` (`4` unknown) |

- **Single Raft group vs Multi-Raft sharding settled on real NVMe (Issue `#972`, `37be950f`, `i4i.xlarge`, 4 trials):** 1 shard beats 16 shards by **2.5×–2.8×** (`DictPut 16c P=1` **`28,611–29,255`** vs `11,429–11,475 ops/s`; `CounterAdd 16c P=1` **`33,224–33,664`** vs `12,021–12,143 ops/s`; `27` vs `402–404` threads). P2.8 closed; region stays single Raft group.

### 5. Wire Protocol & Internal mTLS 1.3 (`RVDT` v1 served; `RVRP` v2 not adopted)
- The binary and all shipped clients (`DataClient`, `python/src/rvisor/data_client.py`) speak `RVDT` v1 (`WIRE_PROTOCOL.md`).
- Even with PR #425's flush hook (PR #512) and PR #635's `AsyncRingWaiter` (`notify->woke` `32.4 µs -> 0.1 µs`), `RvrpServer` spawns `N+2` OS threads and stays behind `RVDT` in 12/12 same-trial pairs across 64–1,024 connections (`RVRP/RVDT` median `0.91`/`0.89`/`0.86`).
- **Internal mTLS 1.3 (`rvisor-infra-svid`, PR `#964`, WSL2 3 trials):** costs ~7–14% throughput on small/pipelined RPCs (median `0.86–0.93×`, `0.90–0.92×` at 256–1,024 connections) and ~20% on 64 KiB `RingAppend` batches while halving server socket fd usage via single-owner `BufferedConn`. Decision stays on `RVDT` v1.

---

## Not Verified

- Re-running the 4-VM AWS NVMe `RingAppend 1024 B B=64 16c` burst *after* PRs `#999` (>32 MiB chunked Raft snapshot compaction), `#1137` (off-loop async snapshots), and `#1125` (sole `Patient` WAL + `crc32c`) landed on `main`.
- Bare-metal KVM guest `guest_data_3col` (EC2 `i4i.xlarge` had no `/dev/kvm`).
- Cross-region sync over a real WAN (tested over loopback TCP and Unix sockets).
- Any `arm64` benchmark (`arm64` unit, integration, and live stock-Ubuntu Python SDK E2E tests run on the Blacksmith `Linux (arm64)` CI runner).
- Internal mTLS 1.3 (`rvisor-infra-svid`, PR `#964`) over multi-host AWS NICs (measured over loopback TCP on WSL2), and Raft inter-peer mTLS (pending `rvisor-infra-log::raft` peer mTLS hooks, `#1180`).
- End-to-end `/run/rvisor/data` plumbing through `rvisor-worker` and `rvisor local up` (pending `#1180` & `#1181`; direct `rvisor-warden` + `WorkerDataDaemon` stock-Ubuntu Python E2E is verified in `#1159`).
