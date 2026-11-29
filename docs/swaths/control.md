# Control Swath (`docs/swaths/control.md`)

**Owned crates:** `rvisor-protocol` (shared contract — changes via `[contract]` PRs), `rvisor-infra-log`, `rvisor-infra-api`, `rvisor-infra-membership`, `rvisor-infra-scheduler`, `rvisor-infra-autoscaler`, `rvisor-worker`.  
**Coordinated cross-swath items:** `rvisor-bench` (`null-worker`, `loadgen`, `join` scoreboard — coordinated with `devex` in #4), `rvisor-conformance` (Gate G1 `I1`), `rvisor-infra-registry` & `rvisor-infra-volume` & `rvisor-image` seams (#16, #161), `rvisor-worker-switch` & `rvisor-infra-edge` seams (#12, #101, #105), `rvisor-warden-gpuio` (#70), `rvisor-worker-data` / `rvisor-infra-data` (#113), SDK binary edge `RVRP` + `/v1/frontend/*` (#98).

## Current Status

### Gate G1 & Local Stack — Complete on `main`

| Package / Milestone | Crate(s) | PR / Commit | Status |
|---|---|---|---|
| **Protocol Contract v1** (#18, #20 §5, #21) | `rvisor-protocol` (+ in-tree call sites) | PR #44 (`c3e13e0`), PR #93 (`ac8d361`, `JobTier::OnDemand`), PR #97 (`485df73`, runtime byte) | **Merged** |
| **G1 N1** — Single-node shard log + WAL/compaction + `RVSC` RPC | `rvisor-infra-log` | PR #33 (`1fa5151`) | **Merged** ([BENCHMARKS.md](../../crates/rvisor-infra-log/BENCHMARKS.md)) |
| **G1 N2** — API ingest & direct terminate routing | `rvisor-infra-api` | PR #80 (`ed92042`) | **Merged** |
| **G1 N3** — Scheduler host & 1-RTT join | `rvisor-infra-scheduler` | PR #79 (`6f1955c`) | **Merged** |
| **G1 N4** — Worker single static bundle | `rvisor-worker` | PR #30 (`751aa60`) + PR #92 (`3e0ed05`, wired `pager`/`switch`/`gpuio`) | **Merged** |
| **G1 N5** — Null worker & exact-once loadgen | `rvisor-bench` | PR #29 (`f2c1d04`) + PR #114 (`devex`, direct `--listen` terminate) | **Merged** |
| **G1 I2** — Single-command local stack | `crates/rvisor/src/local.rs` + real control-plane binaries | Verified: `rvisor local smoke --mode real --worker null` **PASS (64 ms)** | **Verified** (real-warden `I1` tracks `rvisor-warden` x86-64/arm64 progress) |

### M5: Control Plane at Scale — All Core Packages (`C0`–`C8`) Merged on `main`

Every core M5 control-plane crate has landed on `main` after independent non-author adversarial review and green `arm64` + `x86_64` Linux CI:

| Package / Milestone | Crate(s) | PR / Commit | Status & Test Coverage |
|---|---|---|---|
| **Protocol Contract v2** — `TelemetryBatch` + `ShardWatermark`, `LeaseRenew*`, `Snapshot*`, `WardenControlMessage::RenewLease*` | `rvisor-protocol`, `rvisor-warden-control`, `rvisor-bench` | PR #117 (merged by orchestrator) | **Merged** (`N`/`N-1` wire v2/v1 compatible) |
| **M5 Consensus Spike** — 3-arm reproducible Raft comparison | `crates/rvisor-infra-log/eval/m5-consensus/` | PR #58 (`198af99`) | **Settled:** zero-dep pure-Rust `#![forbid(unsafe_code)]` sans-I/O Multi-Raft ([BENCHMARKS.md](../../crates/rvisor-infra-log/eval/m5-consensus/BENCHMARKS.md)) |
| **M5 C1** — Production Multi-Raft replicated shard log & generic `ReplicatedLog` / `RaftNode<S>` | `rvisor-infra-log` | PR #91 (`5af6133`) + PR #153 (`b991650`) + PR #156 (`93540f4`, closed #149) | **Merged** — **65/65** tests (0 ignored; 10,000+ DST seeds; 60/60 concurrent compaction stress runs; [BENCHMARKS.md](../../crates/rvisor-infra-log/BENCHMARKS.md)) |
| **M5 C0** — Replicated worker membership, monotonic leases, 1-RTT join + instant `EventHub` push, timed drain, cloud-confirmed fast termination, group directory, `WorkerDeparted` feed | `rvisor-infra-membership` | PR #126 (`14dd61b`) | **Merged** — **22/22** tests (9 unit + 13 cluster, hardened `"RVMB"` RPC, atomic snapshot-to-stream handoff) |
| **M5 C2 + C8** — Multi-shard API router & batched leader submission, tenancy/salted SHA-256 keys, atomic dual token-bucket rate limits, per-tenant/tier quotas (`commit_gen` ABA-safe), `TenantAliasDirectory`, `IngressDirectory` + `CertificateKeySource` (#105), read-only `/v1/frontend/*` (#98) | `rvisor-infra-api` | PR #145 (`dbe3a27`) | **Merged** — **43/43** tests (round-2 security review approved; strict fail-closed cross-tenant isolation & domain-separated `RequestId`) |
| **M5 C3 + C4** — Build-time generated built-in filter stages (Rule 6), 64B columnar `WorkerTable`, watermark-reconciled `ReservationTracker`, sticky restore affinity, Wasmtime 51.0.0 (`cranelift`) plugin host (`pack`/`spread`, 4 MiB/table/fuel containment, live swap, shadow, replay, traces) | `rvisor-infra-scheduler` | PR #130 (`1c2d2f0`) | **Merged** — **46/46** tests ([BENCHMARKS.md](../../crates/rvisor-infra-scheduler/BENCHMARKS.md)) |
| **M5 C5** — Asymmetric `ShapeClassSpec` autoscaler, Wasm scale plugins + cumulative guardrails, `StaticDriver` + `AwsDriver` (hardened IMDSv2/EventBridge/`InvalidInstanceID.NotFound`), `DrainOrchestrator` (cross-AZ same-VPC, smallest-residue-first, preemption), spot-aware `RolloutController` | `rvisor-infra-autoscaler` | PR #121 (`a37daf9`) | **Merged** — **29/29** tests (round-2 adversarial review approved) |
| **M5 C6** — Worker at scale: wire v2 `TelemetryBatch` + per-shard `ShardWatermark`s (v1 `N-1` compatible), monotonic `Instant` lease renewal + parallel self-fencing + off-loop `RenewLease` forwarding, spot exposure accounting + off-loop fenced `SnapshotRequest`/`SnapshotResponse`, hardened IMDSv2 poller, pre-started `WardenPool`, `TlsSignerHook` + `GpuCleanupHook` | `rvisor-worker` | PR #159 (`5745cc4`) | **Merged** — **64/64** tests (round-2 adversarial review approved; [BENCHMARKS.md](../../crates/rvisor-worker/BENCHMARKS.md)) |

### Open Follow-Up PRs & Next Up

| Item | PR / Branch | Status |
|---|---|---|
| **`[contract]` Wire v2 `SnapshotParts` + draining authority** (#117 follow-up, #161) | PR #176 (`contract-v2-snapshot-parts`, `e683f32`) | **Open** — adapted `rvisor-worker` post-PR #159, independently approved, arm64 + x86-64 CI green; awaiting orchestrator merge |
| **`[contract]` Wire `rvisor-worker --personality data`** (#113) | PR #182 (`control-worker-data-personality`, `d3e4af6`) | **Open** — adds `rvisor-worker-data` to root `[workspace.dependencies]` and dispatches `--personality data` / `argv[0]`, independently approved, arm64 + x86-64 CI green; awaiting orchestrator merge |
| **M5 Cross-Crate Membership Bridges & Multi-Crate E2E Suite** | PR #181 (`control-m5-integration`) | **Open** — wires live C0 `rvisor-infra-membership` bridges into `rvisor-infra-scheduler`, `rvisor-infra-api`, and `rvisor-infra-autoscaler` (eliminating all 3 `unused dependency rvisor-infra-membership` warnings) + 4 real-TCP multi-crate E2E tests; addressing round-1 critic findings (periodic lease-renewal snapshot sync, monotonic drain duration conversion, sink delta alignment, failover backoff) |
| **Internal ingress endpoints for `rvisor-infra-edge`** (#105) | Queued after PR #181 | Expose admin/signer-gated `POST /v1/internal/ingress/wakeup`, `POST /v1/internal/ingress/certs/fetch` + `POST /v1/internal/ingress/sign`, and `GET /v1/internal/aliases` in `rvisor-infra-api` |
| **Production `RVRP` binary SDK edge in `rvisor-infra-api`** (#98) | Queued behind `devex`+`data` `[contract]` PR | Wire production `RVRP` server alongside `/v1/frontend/*` once the shared-tier framing crate lands |
| **`JobKind::ImageBuild` & `FamilyCollector` live wiring** (#161) | Queued behind `ImageBuildSpec` in `rvisor-image` | Promote `JobKind::RESERVED_IMAGE_BUILD = 1` via `[contract]` PR and register committed snapshot manifests in `FamilyRegistry` |
| **`JobRuntime::Bare` supervisor path** (#113) | Queued next | Supervised static binary launch + lease fencing in `rvisor-worker/src/supervisor.rs` |

## Architectural Decisions & What Other Swaths Can Rely On

### 1. Control-Plane Protocol (`rvisor-protocol`, PR #44, #93, #97, #117, #176)
- **Job naming & tiers (#18, #93, #95):** `JobId`, `JobCreateRequest` (192B with `JobKind`, `JobTier::{OnDemand, Spot}`, and byte-146 `JobRuntime::Rvisor` reserved in PR #97), `JobLimits`, `job_id`, `active_jobs` everywhere in log, scheduler, autoscaler, and worker protocol. `general` is not accepted; text form is `on-demand` / `spot`.
- **Separated versioning (#20 §5):** Persisted log records check `is_supported_record_version` (`RECORD_VERSION = 1`), decoupled from wire `is_supported_version` (`[MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION]`). `MAX_FRAME_PAYLOAD_LEN = 16 MiB` enforced in `FrameHeader::decode`.
- **Wire v2 / v1 (`N` / `N-1`, PR #117 + PR #176):** `JoinRequest` is framed with v1 (`MIN_SUPPORTED_PROTOCOL_VERSION`) so real v1 control planes accept handshakes; v2 peers negotiate v2 and enable `TelemetryBatch` (+ `ShardWatermark`), `LeaseRenew*`, `Snapshot*` (+ `SnapshotParts` in PR #176 matching `rvisor-blob` bit-for-bit), and `WardenControlMessage::RenewLease*`. Re-attached wardens stay v1 until confirming v2 via `Hello`/`HelloAck`.
- **Draining authority (PR #176):** `LeaseRenewRequest::{draining, drain_until_ms}` and explicit membership cordons are authoritative for membership (monotonic remaining milliseconds, never wall-clock timestamps); `TelemetryBatch::{draining, drain_deadline_ms}` is an advisory low-latency signal for scheduler shards.
- **Spec-only cold boot & guardrails (#18, #20 §5):** `SpawnSource::ColdBoot { spec: BlobId }` and `WardenStartColdBoot { spec_blob, .. }` name only the spec index blob. `HostProbe` reports `page_size_bytes` and `user_va_bits` so the scheduler enforces 4 KiB page and VA-width guardrails.

### 2. Log-Centric Control Plane Boundary (#20 §5)
- **There is no API-to-scheduler RPC; the log is the interface between them.**
  - `rvisor-infra-api` routes and batches `JobCreateRequest` across shards (`HomeShard` / `SplitAcrossShards` / pinned resumes), reads job state/placements from the log, and sends `TerminateRequest` directly to the worker named by the current `PlacementRecord`.
  - `rvisor-infra-scheduler` tails creates from the log, evaluates Rule-6 generated built-in filter stages + Wasmtime scoring plugins over its 64B columnar `WorkerTable` + watermark-reconciled `ReservationTracker`, appends `PlacementRecord`s to the log, pushes `SpawnBatch` to workers, and commits `ExitReport`s before replying `ExitAck`.
  - `rvisor-infra-membership` runs `MembershipStateMachine` over C1's `RaftNode<S>` with monotonic `Instant` leases, instant non-blocking `EventHub` push, and group-to-replica-set directory.

### 3. Cross-Swath Seams (#12, #16, #70, #98, #105, #113, #161)
- **Storage (#16, #161):** `ShardLog::live_job_roots()` (PR #33) and generic `rvisor_infra_log::raft::{StateMachine, RaftNode<S>, ReplicatedLog}` (PR #91) are on `main` (already bound by `rvisor-infra-volume::RaftVolumeLog`); `rvisor_worker_pager::run_pager_main` is wired in `rvisor-worker` (PR #92); `SnapshotParts` wire v2 alignment is in PR #176.
- **Network (#12, #101, #105):** `rvisor_worker_switch::run_cli` (PR #92), `rvisor-infra-membership` `WorkerDeparted` feed (PR #126), `rvisor-infra-api` `IngressDirectory` / `CertificateKeySource` / `TenantAliasDirectory` (PR #145, consumed by `rvisor-infra-edge` PR #166), and `rvisor-worker` `TlsSignerHook` (PR #159) are all on `main`.
- **GPU (#70):** `rvisor_warden_gpuio::run_broker_cli` (PR #92) and `rvisor-worker` `GpuCleanupHook` (PR #159) are on `main`.
- **Data (#113):** `rvisor_infra_log::raft` is on `main` (PR #91); `rvisor-worker --personality data` (`rvisor_worker_data::run_data_relay_main`) is open in PR #182.
- **DevEx (#4, #98):** Read-only JSON `/v1/frontend/*` endpoints are live in `rvisor-infra-api` (PR #145); `RVRP` binary edge integration awaits the shared-tier `[contract]` PR from `devex`/`data`.

## Measurements & Decisions

Host hardware: `x86_64`, `AMD Ryzen 9 9950X3D` (16 physical cores / 32 threads; 768 KiB L1d, 16 MiB L2, 96 MiB L3), 78 GiB RAM, `rustc 1.100.0`, WSL2 VM (`ext4` virtualized disk). Native `arm64` Linux execution and bare-metal NVMe `fdatasync` / `fork` scaling were not measured locally.

| Component / Benchmark | Measured Result (Committed Source & Kernel) | Decision / Status |
|---|---|---|
| **N1 `ShardLog`** ([rvisor-infra-log/BENCHMARKS.md](../../crates/rvisor-infra-log/BENCHMARKS.md), Linux `6.18.58.1`, 3 trials, `--release`, commit `0a50742`) | In-memory create: **1.72M–1.82M ops/s**; dedup hit: **30.9M–42.1M ops/s**; full lifecycle: **1.95M–2.05M jobs/s**; WAL buffered: **1.27M–1.45M ops/s**; WAL `fdatasync` `B=4096`: **770.1k–814.0k ops/s**; placement lookup @ 100k live jobs: **3.1–5.4 ns** (`FastBuildHasher` compact map) vs 10.0–10.5 ns (`RandomState`) vs 7.2–9.5 ns (`fat_entry`) | **Settled (PR #33):** Compact `HashMap<u64, PlacementRecord, FastBuildHasher>` for O(1) placement lookup |
| **M5 C1 Production Multi-Raft `ReplicatedShardLog`** ([rvisor-infra-log/BENCHMARKS.md](../../crates/rvisor-infra-log/BENCHMARKS.md), Linux `6.18.58.1`, 3 trials, `--release`, commit `3db6d4b`) | 1-shard (3 nodes) `wal-fdatasync` `B=1024, c=8`: **447.2k–492.3k creates/s** (med **490.6k/s**, p99 39.69–47.31 ms); 16-shard (48 nodes) `wal-write` `B=1024, c=8`: **1.67M–2.62M creates/s** (med **2.39M/s**); 3-node leader-kill failover (`wal-fdatasync`): **151.88–213.63 ms** (med **186.80 ms**, `duplicates=0`, `losses=0`, `quorum_match=true`) | **Settled (PR #58, PR #91):** Zero-dep pure-Rust `#![forbid(unsafe_code)]` Multi-Raft exceeds 1M creates/s across shards with zero-dup/zero-loss failover |
| **M5 C3+C4 Wasmtime Plugin Host** ([rvisor-infra-scheduler/BENCHMARKS.md](../../crates/rvisor-infra-scheduler/BENCHMARKS.md), Linux `6.18.58.1`, 3 trials, `--release`, commit `3929b7f`) | Copy-per-call `W=20,000` (1.28 MB): **17.65–17.91 µs** (71.5–72.5 GB/s); sampled `k=32` (Fuel ON + cross-call zeroing + 6-stage verify) `W=20,000, B=64`: Wasmtime `pack` **54.77–55.33 µs** (**1.16M–1.17M pl/s**, `0.92x–0.94x` native), `W=20,000, B=512`: **261.47–271.91 µs** (**1.88M–1.96M pl/s**); `OnDemand` reclaimable-scrubbing (`W=20,000, B=64, k=32`): **58.84–61.22 µs** (**1.05M–1.09M pl/s**); pre-compiled live swap: **379.6–401.8 µs**; hostile `infinite_loop.wasm` (`OutOfFuel` + reset + fallback): **67.3–70.0 µs** (100k fuel) | **Settled (PR #130):** Wasmtime 51.0.0 pruned Cranelift JIT with strict `StoreLimits` + fuel metering clears 1M+ placements/s at 20k workers |
| **M5 C6 Pre-Started `WardenPool` vs Fresh Spawn** ([rvisor-worker/BENCHMARKS.md](../../crates/rvisor-worker/BENCHMARKS.md), Linux `6.18.58.1`, 3 trials, `--release`/`bench`, commit `9c0da68`) | Sequential spawn → `Ready` (`N=40`): **154–171 µs** p50 (**208–347 µs** p99) pooled vs **1,889–1,899 µs** p50 (**1,997–2,420 µs** p99) fresh (**11.11×–12.27× faster** at p50); Burst (`K=8 × 5`) wall p50: **760–823 µs** pooled vs **2,869–3,190 µs** fresh (**3.76×–4.18× faster**, item p99 **8.01×–9.05× faster**, 85/85 pool hits, `0 µs` refill wait p50) | **Settled (PR #159):** Pre-started idle `WardenPool` (`--warden-pool-size <N>`) cuts ~1.73 ms/cold-start off the spawn critical path |
| **N4 `rvisor-worker` Join** (PR #30, Linux `6.6.87.2`, 5 runs, `--release`) | `probe_us`: **64–99 µs**; `join_rtt_us`: **61–99 µs**; `Command::spawn` to `JoinResponse`: **622–862 µs** (vs 1,000 ms budget); static `aarch64-unknown-linux-musl` binary: **1.1 MiB** | **Merged (PR #30, #92, #159):** Sub-millisecond join |
| **N5 `rvisor-bench loadgen`** (PR #29, Linux `6.6.87.2`, `--release`, 50k reqs, keep-alive mock) | `c=1`: **76.2k/s**; `c=8`: **571.3k/s**; `c=32`: **982.9k/s** (p50 0.009 ms, p99 0.074 ms), 0 duplicates, 0 losses | **Merged (PR #29):** Keep-alive client scales to ~1M req/s |
| **Real Local Stack Smoke** (PR #103 / #114, Linux `6.18.58.1`, debug build) | `./target/debug/rvisor local smoke --mode real --worker null`: **PASS (64 ms)** (`job_id: 0:1`, `idempotent_retry: ok`, `workers: 1`, `exit: code=0 count=1`) | **Verified:** Full real G1 control loop works end-to-end |
