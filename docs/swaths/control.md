# Control Swath (`docs/swaths/control.md`)

**Owned crates:** `rvisor-protocol` (shared contract — changes via `[contract]` PRs), `rvisor-infra-log`, `rvisor-infra-api`, `rvisor-infra-membership`, `rvisor-infra-scheduler`, `rvisor-infra-autoscaler`, `rvisor-worker`.  
**Coordinated cross-swath items:** `rvisor-bench` (`null-worker`, `loadgen`, `join` scoreboard — coordinated with `devex` in #4), `rvisor-conformance` (Gate G1 `I1`), `rvisor-infra-registry` & `rvisor-infra-volume` seams (#16), `rvisor-worker-switch` & `rvisor-infra-edge` seams (#12, #101), `rvisor-warden-gpuio` (#70), SDK binary edge eval (#98).

## Current Status

### Gate G1 & Local Stack — Complete on `main`

| Package / Milestone | Crate(s) | PR / Commit | Status |
|---|---|---|---|
| **Protocol Contract v1** (#18, #20 §5, #21) | `rvisor-protocol` (+ in-tree call sites) | PR #44 (`c3e13e0`), PR #93 (`ac8d361`, `JobTier::OnDemand`), PR #97 (`485df73`, runtime byte) | **Merged** |
| **G1 N1** — Single-node shard log + WAL/compaction + `RVSC` RPC | `rvisor-infra-log` | PR #33 (`1fa5151`) | **Merged** (36/36 tests, [BENCHMARKS.md](../../crates/rvisor-infra-log/BENCHMARKS.md)) |
| **G1 N2** — API ingest & direct terminate routing | `rvisor-infra-api` | PR #80 (`ed92042`) | **Merged** (16/16 tests) |
| **G1 N3** — Scheduler host & 1-RTT join | `rvisor-infra-scheduler` | PR #79 (`6f1955c`) | **Merged** (22/22 tests) |
| **G1 N4** — Worker single static bundle | `rvisor-worker` | PR #30 (`751aa60`) + PR #92 (`3e0ed05`, wired real `pager`/`switch`/`gpuio` personalities) | **Merged** (32/32 tests) |
| **G1 N5** — Null worker & exact-once loadgen | `rvisor-bench` | PR #29 (`f2c1d04`) + PR #103 (direct `--listen` terminate for real local stack) | **Merged** (#29); **PR #103 CI green**, awaiting `devex` merge |
| **G1 I2** — Single-command local stack | `crates/rvisor/src/local.rs` + real control-plane binaries | Verified with PR #103: `rvisor local smoke --mode real --worker null` **PASS (64 ms)** | **Verified** (`rvisor local up` SIGTERM child cleanup tracked in `devex` #96; full warden `I1` awaits kernel `R8`) |

### M5: Control Plane at Scale — Active Wave

| Package / Milestone | Crate(s) | PR / Branch | Status |
|---|---|---|---|
| **M5 Spike** — Replicated log consensus | `crates/rvisor-infra-log/eval/m5-consensus/` | PR #58 (merged) | **Settled:** zero-dep pure-Rust `#![forbid(unsafe_code)]` sans-I/O Multi-Raft ([BENCHMARKS.md](../../crates/rvisor-infra-log/eval/m5-consensus/BENCHMARKS.md)) |
| **M5 Spike** — WebAssembly scheduler plugin host | [m5-wasm-spike.md](../benchmarks/m5-wasm-spike.md) | PR #47 (`efc6e3a`, merged) | **Interim** (`wasmtime` minimal); being settled with committed `benches/` target on Linux `6.18.58` in `C3`/`C4` (#51) |
| **Protocol Contract v2** — M5 wire messages (`TelemetryBatch` + `ShardWatermark`, `LeaseRenew*`, `Snapshot*`, `WardenControlMessage::RenewLease*`) | `rvisor-protocol`, `rvisor-warden-control`, `rvisor-bench` | PR #117 (`contract-m5-protocol`) | **Open**, awaiting orchestrator review & merge (`N`/`N-1` wire v2/v1 compatible) |
| **M5 C1** — Production Multi-Raft replicated shard log & generic `ReplicatedLog` / `RaftNode<S>` | `rvisor-infra-log` | PR #91 (`control-c1-raft`) | **Open**, CI green (arm64 + x86-64); author addressing independent critic round-1 findings (5 Raft/WAL safety Blockers, 5 Majors, 9 Minors) |
| **M5 C0** — Replicated worker membership, monotonic leases, instant join push, `"draining until T"`, group directory, `WorkerDeparted` feed | `rvisor-infra-membership` | `control-c0-membership` | **In progress** (built on C1's `RaftNode<S>`) |
| **M5 C3 + C4** — Generated built-in filter stages (Rule 6), 64B columnar worker table, watermark reservations (`A:F17.2`), Wasmtime plugin host (fuel + 4 MiB cap, live swap, shadow, replay, traces, `BENCHMARKS.md`) | `rvisor-infra-scheduler` | `control-c3-c4-scheduler` | **In progress** |
| **M5 C5** — Autoscaler host, `StaticDriver` + `AwsDriver`, IMDSv2/EventBridge reclaim notices, cordon, smallest-residue-first drain, spot-aware rollout controller | `rvisor-infra-autoscaler` | `control-c5-autoscaler` | **In progress** |
| **M5 C2 + C8** — Multi-shard API router, batched leader submission, tenancy, API keys, rate limits, per-tenant/tier quotas, aliases & `/v1/frontend/*` preview | `rvisor-infra-api` | Queued next | Starts as current wave lands |
| **M5 C6** — Worker at scale: telemetry watermarks, lease renewal + self-fencing, exposure accounting, IMDS poller, pre-started warden pool benchmark, T9 signer & `GpuScrubManager` hooks | `rvisor-worker` | Queued behind PR #117 + C0 | Starts after PR #117 merges |

## Architectural Decisions & What Other Swaths Can Rely On

### 1. Control-Plane Protocol (`rvisor-protocol`, PR #44, #93, #97, #117)
- **Job naming & tiers (#18, #93, #95):** `JobId`, `JobCreateRequest` (192B with `JobKind`, `JobTier::{OnDemand, Spot}`, and byte-146 `JobRuntime::Rvisor` reserved in PR #97), `JobLimits`, `job_id`, `active_jobs` everywhere in log, scheduler, autoscaler, and worker protocol. `general` is not accepted; text form is `on-demand` / `spot`.
- **Separated versioning (#20 §5):** Persisted log records check `is_supported_record_version` (`RECORD_VERSION = 1`), decoupled from wire `is_supported_version` (`[MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION]`). `MAX_FRAME_PAYLOAD_LEN = 16 MiB` enforced in `FrameHeader::decode`.
- **Wire v2 / v1 (`N` / `N-1`, PR #117):** Wire v2 adds `TelemetryBatch` (with per-shard `ShardWatermark`), `LeaseRenewRequest`/`LeaseRenewResponse`, `SnapshotRequest`/`SnapshotResponse`, and `WardenControlMessage::RenewLease`/`RenewLeaseAck` while keeping all v1 frames (`1..=13`, `100..=108`) wire-identical and rejecting v2-only messages on v1 sessions.
- **Spec-only cold boot (#20 §5):** `SpawnSource::ColdBoot { spec: BlobId }` and `WardenStartColdBoot { spec_blob, .. }` name only the spec index blob; the scheduler never reads blobs.
- **Host capability guardrails (#18):** `HostProbe` reports `page_size_bytes: u32` and `user_va_bits: u8` so the scheduler rejects non-4 KiB page hosts and narrow-VA hosts.
- **Fencing (#21):** `CancelRequest` carries `deadline_unix_ms: u64`; `WorkerMessage::ExitAck` carries `(job_id, attempt, epoch)`.

### 2. Log-Centric Control Plane Boundary (#20 §5)
- **There is no API-to-scheduler RPC; the log is the interface between them.**
  - `rvisor-infra-api` appends `JobCreateRequest` to the log, reads job state/placements from the log, and sends `TerminateRequest` directly to the worker named by the current `PlacementRecord`.
  - `rvisor-infra-scheduler` follows creates from the log, appends `PlacementRecord`s to the log, pushes `SpawnBatch` to workers, and commits `ExitReport`s to the log before replying `ExitAck`.
  - `RVSC` framed RPC (`rvisor-infra-log::rpc`) works identically standalone (`rvisor-infra-log`) or multiplexed with `RVSP` on `rvisor-infra-scheduler --listen`.

### 3. HTTP API v1 & Upcoming Binary SDK Edge (#4, #98)
- Current `/v1/sandboxes` HTTP/1.1 + JSON/text surface stays stable until the Issue #98 benchmark settles gRPC vs our own multiplexed binary frames; JSON display reads will live under `/v1/frontend/*`.
- Canonical env vars: `RVISOR_API_URL`, `RVISOR_API_KEY` (`Authorization: Bearer <key>`).
- Routes on `main`: `GET /healthz`, `POST /v1/sandboxes`, `GET /v1/sandboxes/<id>`, `POST /v1/sandboxes/<id>/terminate`, `GET /v1/sandboxes`, `GET /v1/workers`, plus reserved `501` `/v1/sandboxes/<id>/{exec,snapshot,fork}`.

### 4. Cross-Swath Seams (#12, #16, #70, #101)
- **Storage (`rvisor-infra-registry` #16):** `ShardLog::live_job_roots()` is on `main` (PR #33).
- **Storage (`rvisor-infra-volume` #16):** Generic `ReplicatedLog` / `RaftNode<S>` is in PR #91 (`control-c1-raft`).
- **Single-bundle worker personalities (#12, #16, #70):** ALL 3 real daemon entrypoints (`rvisor_worker_pager::run_pager_main`, `rvisor_worker_switch::run_cli`, `rvisor_warden_gpuio::run_broker_cli`) are wired into `rvisor-worker` on `main` (PR #92, `3e0ed05`).
- **Network (`rvisor-worker-switch` / `rvisor-infra-edge` #12, #101):** `ShardLog::placement(JobId)` is on `main`; M5 `C0` adds `WorkerDeparted` subscriber feed; `rvisor-infra-api` will host the service name directory & certificate key/remote-signer lookup once Issue #101 settles TLS termination placement.

## Measurements & Decisions

Host hardware: x86-64 `AMD Ryzen 9 9950X3D` (16 cores / 32 threads, 96 MiB L3), 78 GiB RAM, `rustc 1.100.0`, WSL2 VM (`ext4` virtualized disk). Native `arm64` execution and bare-metal NVMe `fdatasync` were not measured locally.

| Component / Spike | Measured Result (Source & Kernel) | Decision / Status |
|---|---|---|
| **N1 `ShardLog`** ([BENCHMARKS.md](../../crates/rvisor-infra-log/BENCHMARKS.md), Linux `6.18.58.1`, 3 runs, `--release`) | In-memory create: **1.72M–1.82M ops/s**; dedup hit: **30.9M–42.1M ops/s**; full lifecycle: **1.95M–2.05M jobs/s**; WAL buffered: **1.27M–1.45M ops/s**; WAL `fdatasync` B=4096: **770k–814k ops/s**; placement lookup @ 100k live jobs: **3.1–5.4 ns** (`FastBuildHasher` compact map) vs 10.0–10.5 ns (`RandomState`) vs 7.2–9.5 ns (`fat_entry`) | **Settled (PR #33):** Keep compact `HashMap<u64, PlacementRecord, FastBuildHasher>` for O(1) placement lookup |
| **N4 `rvisor-worker`** (PR #30, Linux `6.6.87.2`, 5 runs, `--release`) | `probe_us`: **64–99 µs**; `join_rtt_us`: **61–99 µs**; `Command::spawn` to `JoinResponse`: **622–862 µs** (vs 1,000 ms budget); static `aarch64-unknown-linux-musl` binary: **1.1 MiB** | **Merged (PR #30, #92):** Pure-std static bundle with non-blocking host probe clears sub-second join budget |
| **N5 `rvisor-bench loadgen`** (PR #29, Linux `6.6.87.2`, `--release`, 50k reqs, keep-alive mock) | c=1: **76.2k/s** (p99 0.11 ms); c=8: **571.3k/s** (p99 0.048 ms); c=32: **982.9k/s** (p50 0.009 ms, p99 0.074 ms), 0 duplicates, 0 losses | **Merged (PR #29):** Reusable keep-alive client does not bottleneck M5 1M/s runs |
| **M5 Replicated Log Consensus** ([eval/m5-consensus/BENCHMARKS.md](../../crates/rvisor-infra-log/eval/m5-consensus/BENCHMARKS.md), Linux `6.18.58.1` + historical `6.6.87.2`, `--release`) | Arm A (zero-dep pure-Rust sans-I/O Multi-Raft) vs `openraft` vs `raft-rs`: Arm A leads 16-shard scaling & failover while remaining 0-dep and `#![forbid(unsafe_code)]` | **Settled (PR #58):** Build production Multi-Raft in `rvisor-infra-log` (PR #91, re-benchmarking post-critic fixes on clean commit) |
| **M5 Wasm Plugin Host** ([m5-wasm-spike.md](../benchmarks/m5-wasm-spike.md), Linux `6.6.87.2`) | *Interim (uncommitted `/tmp` harness)* — `wasmtime` minimal = **3.59M pl/s** (1 core) / **35.83M pl/s** (16 threads), 1.10x native vs `wasmi` collapsing on full scans | **Interim (PR #47):** Being re-measured & settled with committed `benches/plugin_host.rs` + `BENCHMARKS.md` on Linux `6.18.58.1` in `control-c3-c4-scheduler` (#51) |
| **Real Local Stack Smoke** (PR #103, Linux `6.18.58.1`, debug build) | `./target/debug/rvisor local smoke --mode real --worker null`: **PASS (64 ms)** (`job_id: 0:1`, `idempotent_retry: ok`, `workers: 1`, `exit: code=0 count=1 (terminate=delivered)`) | **Verified:** Full real control-plane loop (`rvisor-infra-scheduler` + `rvisor-infra-api` + `null-worker` + `rvisor-sdk` + `rvisor`) works end-to-end |
