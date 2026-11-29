# Control Swath (`docs/swaths/control.md`)

**Owned crates:** `rvisor-protocol` (shared contract — changes via `[contract]` PRs), `rvisor-infra-log`, `rvisor-infra-api`, `rvisor-infra-membership`, `rvisor-infra-scheduler`, `rvisor-infra-autoscaler`, `rvisor-worker`.  
**Coordinated cross-swath items:** `rvisor-bench` (`null-worker`, `loadgen`, `join` scoreboard — coordinated with `devex` in #4), `rvisor-conformance` (Gate G1 `I1`), `rvisor-infra-registry` & `rvisor-infra-volume` seams (#16), `rvisor-worker-switch` & `rvisor-infra-edge` seams (#12).

## Current Status

| Package / Milestone | Crate(s) | PR / Branch | Status |
|---|---|---|---|
| **Protocol Contract** (#18, #20 §5, #21) | `rvisor-protocol` (+ in-tree call sites) | PR #44 (`control-contract-protocol`) | CI green (arm64 + x86-64); awaiting orchestrator merge |
| **G1 N1** — Single-node shard log + WAL/compaction + `RVSC` RPC | `rvisor-infra-log` | PR #33 (`control-n1-log`) | CI green (arm64 + x86-64); independent critic review in flight; adding Log Client/Server protocol per #20 §5 |
| **G1 N4** — Worker single static bundle | `rvisor-worker` | PR #30 (`control-n4-worker`) | CI green (arm64 + x86-64); critic review done, fix-up pass in flight |
| **G1 N5** — Null worker & exact-once loadgen | `rvisor-bench` | PR #29 (`control-n5-bench`) | CI green (arm64 + x86-64); awaiting `devex` review/merge |
| **G1 N2** — API ingest & direct terminate routing | `rvisor-infra-api` | Queued behind N1 + PR #44 | Pure log client + direct worker `TerminateRequest` per #20 §5 |
| **G1 N3** — Scheduler host & 1-RTT join | `rvisor-infra-scheduler` | Queued behind N1 + PR #44 | Follows log creates, appends placements, pushes `SpawnBatch`, enforces 4 KiB page / VA ceiling / job-tier filters |
| **G1 I2** — Single-command local stack | `rvisor-infra-api` (`rvisor-local-stack`) | Queued behind N2/N3 | Starts log + scheduler + API + worker (or null-worker) on one machine |
| **M5 Spike** — WebAssembly scheduler plugin host | Report only (interim) | PR #47 (`control-m5-wasm-spike`, [m5-wasm-spike.md](../benchmarks/m5-wasm-spike.md)) | Interim (`wasmtime 51.0.0` minimal); will be settled with a committed `benches/` harness in M5 C4 per #51 |
| **M5 Spike** — Replicated log consensus | `crates/rvisor-infra-log/eval/m5-consensus/` | `control-m5-consensus-spike` ([m5-consensus-spike.md](../benchmarks/m5-consensus-spike.md)) | Complete (reproducible 3-arm harness committed) — settles on Arm A (zero-dep pure-Rust batched Multi-Raft, 7.60M/s across 16 shards, 154 ms failover, 0 dupes/losses) |
| **M5 C0–C8** — Replicated log, membership, Wasm plugins, autoscaler, spot drain, tenancy | Control swath | Planned after G1 | Driven by spike measurements |

## Architectural Decisions & What Other Swaths Can Rely On

### 1. Control-Plane Protocol (`rvisor-protocol`, PR #44, #18, #20 §5)
- **Job naming (#18):** `JobId`, `JobCreateRequest` (192B with `JobKind`), `JobLimits`, `job_id`, `active_jobs` everywhere in log, scheduler, autoscaler, and worker protocol. Public HTTP routes remain `/v1/sandboxes` returning `job_id`.
- **Separated versioning (#20 §5):** Persisted log records check `is_supported_record_version` (`MIN_SUPPORTED_RECORD_VERSION..=RECORD_VERSION`), decoupled from wire `is_supported_version` (`MIN_SUPPORTED_PROTOCOL_VERSION..=PROTOCOL_VERSION`). `MAX_FRAME_PAYLOAD_LEN = 16 MiB` enforced in `FrameHeader::decode`.
- **Version negotiation (`N` / `N-1`):** `JoinRequest` advertises `(min_protocol_version, max_protocol_version)` and `JoinResponse` returns `negotiated_protocol_version`; `WardenControlMessage` adds `Hello` / `HelloAck` handled in `rvisor-warden-control`.
- **Spec-only cold boot (#20 §5):** `SpawnSource::ColdBoot { spec: BlobId }` and `WardenStartColdBoot { spec_blob, .. }` drop `image` / `image_blob`; the warden resolves the image data blob from the `Spec` index blob, and the scheduler never reads blobs.
- **Host capability guardrails (#18):** `HostProbe` reports `page_size_bytes: u32` and `user_va_bits: u8` so the scheduler rejects non-4 KiB page hosts and 39-bit arm64 hosts.
- **Fencing fixes (#21):** `CancelRequest` carries `deadline_unix_ms: u64`; `WorkerMessage::ExitAck` carries `(job_id, attempt, epoch)` so delayed acks cannot erase a resumed incarnation's exit.

### 2. Log-Centric Control Plane Boundary (#20 §5)
- **There is no API-to-scheduler RPC; the log is the interface between them.**
  - `rvisor-infra-api` appends `JobCreateRequest` to the log, reads job state/placements from the log, and sends `TerminateRequest` directly to the worker named by the current `PlacementRecord`.
  - `rvisor-infra-scheduler` follows creates from the log, appends `PlacementRecord`s to the log, pushes `SpawnBatch` to workers, and commits `ExitReport`s to the log before replying `ExitAck`.
  - The log client/server protocol (`RVSC` framed messages in `rvisor-infra-log::rpc`) works identically whether `rvisor-infra-log` runs as a standalone process or is embedded inside a colocated shard leader process (M5).

### 3. Agreed HTTP API v1 (`rvisor-infra-api`, #4)
Locked in with `devex` (#4). Content negotiation: JSON when `Content-Type: application/json`, body starts with `{`, or `Accept: application/json`; otherwise G1 `key=value` plain text. Canonical env vars: `RVISOR_API_URL`, `RVISOR_API_KEY` (`Authorization: Bearer <key>`).

- `GET /healthz` -> `200 OK` (`ok\n` or `{"status":"ok"}`)
- `POST /v1/sandboxes` — Create or Resume (idempotent on `request_id` / `Idempotency-Key`; shard log assigns `JobId`). Plain text returns `job_id=<shard>:<sequence>`; JSON returns `"job_id"` (and compatible metadata fields `state`, `worker_id`, `attempt`, `epoch`, `control_endpoint`, `tier`, `preemption_outcome`).
- `GET /v1/sandboxes/<shard>:<sequence>` -> `200 OK` or `404 Not Found` (includes `exit_reason`, `exit_code`, `exit_count` once exited).
- `POST /v1/sandboxes/<shard>:<sequence>/terminate` -> `200 OK` or `404 Not Found` (optional `grace_ms`, default `5000`).
- `GET /v1/sandboxes`, `GET /v1/workers` -> JSON objects (`{"sandboxes":[...]}`, `{"workers":[...]}`) or plain-text lines.
- Reserved M2/M3 routes (`501 Not Implemented` JSON in G1): `/v1/sandboxes/<id>/{exec,snapshot,fork}`.

### 4. Cross-Swath Seams (#12, #16)
- **Storage (`rvisor-infra-registry` #16):** `ShardLog::live_job_roots()` returns active `(JobId, manifest_blob, spec_blob)` directly from shard state for GC mark without per-job registry writes.
- **Storage (`rvisor-infra-volume` #16):** M5 C1 will expose a reusable replicated-log trait (`append_batch`, `replay_from`, `leader_term`, `compact_snapshot`, dynamic membership change) shared by request-log shards, `rvisor-infra-membership`, and `rvisor-infra-volume`.
- **Worker personalities (#12, #16):** `rvisor-worker` dispatches `--personality worker|pager|switch|gpuio` and `argv[0]` basenames; ready to wire `rvisor_worker_pager::run_pager_main` and `rvisor_worker_switch::run_cli` once landed.
- **Network (`rvisor-worker-switch` / `rvisor-infra-edge` #12):** `ShardLog::placement(JobId)` provides O(1) placement lookup; M5 C0 `rvisor-infra-membership` will expose `on_worker_departed(worker_id)` for immediate tunnel/route eviction.

## Measurements & Settled Decisions

All measurements below were run on: Linux `6.6.87.2-microsoft-standard-WSL2` x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads, 96 MiB L3), 78 GiB RAM, `rustc 1.100.0`. Native arm64 execution and bare-metal NVMe `fdatasync` were not measured locally.

| Component / Spike | Measured Result | Settled Decision |
|---|---|---|
| **N1 `ShardLog`** (`bench_log` release) | In-memory create: **2.35M ops/s** (425 ns); dedup hit: **46.1M ops/s** (21.7 ns); full lifecycle: **2.20M jobs/s**; buffered WAL: **1.62M ops/s**; group-commit fsync WAL B=4096: **999k ops/s**; placement lookup @ 100k live jobs: **3.1 ns** (`FastBuildHasher` compact map) vs 9.3 ns (`RandomState`) vs 6.7 ns (fat entry map) | Keep dedicated compact `HashMap<u64, PlacementRecord, FastBuildHasher>` for O(1) placement lookups (~3x faster than `RandomState`) |
| **N4 `rvisor-worker`** (release, 5 runs) | `probe_us`: **64–99 µs**; `join_rtt_us`: **61–99 µs**; `Command::spawn` to `JoinResponse`: **622–862 µs** (vs 1,000 ms budget); static `aarch64-unknown-linux-musl` binary: **1.1 MiB** | Pure-std static bundle with non-blocking host probe easily clears sub-second join budget |
| **N5 `rvisor-bench loadgen`** (release, 50k reqs, keep-alive mock) | c=1: **76.2k/s** (p99 0.11 ms); c=8: **571.3k/s** (p99 0.048 ms); c=32: **982.9k/s** (p50 0.009 ms, p99 0.074 ms), 0 duplicates, 0 losses | Reusable zero-allocation HTTP/1.1 keep-alive client is not the bottleneck for M5 1M/s runs |
| **M5 Wasm Plugin Host** ([m5-wasm-spike.md](../benchmarks/m5-wasm-spike.md)) | *Interim (uncommitted `/tmp` harness, Linux 6.6.87.2)* — `W=20,000, B=256, k=32`, Fuel ON, full 1.28 MB refresh (17.7 µs): **`wasmtime 51.0.0`** minimal = **3.59M pl/s** (1 core) / **35.83M pl/s** (16 threads), median 1.10x native; **`wasmi 2.0.4`** minimal = **0.79M pl/s** (1 core) / **9.70M pl/s** (16 threads), collapses on full scans (128–509 ms @ W=20k) | **Interim:** **`wasmtime 51.0.0`** (`cranelift`, `runtime`, `std`, fuel ON, 4 MiB cap, 64B SoA ABI); to be re-verified with committed `benches/` in M5 C4 (#51) |
| **M5 Replicated Log Consensus** (`crates/rvisor-infra-log/eval/m5-consensus/`, [m5-consensus-spike.md](../benchmarks/m5-consensus-spike.md)) | *Reproducible 3-arm harness, Linux 6.6.87.2* — 16 shards (48 Raft nodes, loopback TCP): **Arm A (custom pure-Rust, 0 deps, 3.36s build)** = **7.60M creates/s** (`mem`, p99 65.3 ms) / **5.88M/s** (`wal-write`), failover **154 ms** median (0 dupes/losses), dynamic reconfig **6.8 ms / 66.2 ms**; **Arm B (`openraft`, 64 crates, 27.2s)** = 4.41M/s (`mem`), failover 1,009 ms; **Arm C (`raft-rs`, 34 crates, 9.1s)** = 7.39M/s (`mem`), failover 162 ms | **Settled:** Adopt **Arm A** (zero-dependency `#![forbid(unsafe_code)]` sans-I/O batched Multi-Raft with dedicated async WAL writer + DST) shared by C1 shards, C0 membership, and M9 volumes |
