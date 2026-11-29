# Control Swath (`docs/swaths/control.md`)

**Owned crates:** `rvisor-protocol` (shared contract — changes via `[contract]` PRs), `rvisor-infra-log`, `rvisor-infra-api`, `rvisor-infra-membership`, `rvisor-infra-scheduler`, `rvisor-infra-autoscaler`, `rvisor-worker`.

The handover state (what is on `main` with the command that proves it, what is in flight, next steps, decisions, traps) is `docs/roadmap/control.md`. This file is what other swaths can rely on.

## What is on `main`

| Package | Crate(s) | PRs |
|---|---|---|
| Protocol v1 + v2 (`N`/`N-1`): job records, `JobKind::{Sandbox, ImageBuild}`, `JobTier::{OnDemand, Spot}`, `JobRuntime::Rvisor`, `TelemetryBatch` + `ShardWatermark`, `LeaseRenew*`, `Snapshot*` + `SnapshotParts`, draining authority | `rvisor-protocol` | #44, #93, #97, #117, #176, #202 |
| G1 N1 single-node shard log + WAL + `RVSC` RPC; M5 C1 pure-Rust Multi-Raft `ReplicatedShardLog`, generic `RaftNode<S>` / `ReplicatedLog` / `StateMachine` | `rvisor-infra-log` | #33, #58, #91, #153, #156, #266 |
| M5 C0 replicated membership: monotonic leases, 1-RTT join, `EventHub` push, timed drain, `LeaseTerm`-fenced cloud termination, `WorkerDeparted` feed, `RVMB` RPC | `rvisor-infra-membership` | #126, #196 |
| G1 N3 + M5 C3/C4 scheduler: Rule-6 generated filter stages, 64 B columnar `WorkerTable`, `ReservationTracker`, Wasmtime plugin host (pack/spread, live swap, shadow, replay, traces), fail-closed refusal of kinds no worker executes | `rvisor-infra-scheduler` | #79, #130, #181, #219 |
| G1 N2 + M5 C2/C8 API: multi-shard router + batching, tenants / salted SHA-256 keys / rate limits / per-tier quotas, `TenantAliasDirectory`, `IngressDirectory`, `CertificateKeySource`, `/v1/frontend/*`, `/v1/internal/{aliases,ingress/wakeup,ingress/certs/fetch,ingress/sign}`, `RVRP` binary SDK edge over TCP + TLS 1.3, service auth tokens (salted, revocable) and the in-process `ring` signer, blocking accept | `rvisor-infra-api` | #80, #145, #181, #197, #207, #224, #271, #292 |
| M5 C5 autoscaler: asymmetric `ShapeClassSpec`, Wasm scale plugins + guardrails, `StaticDriver` + `AwsDriver`, `DrainOrchestrator`, spot-aware `RolloutController`, replica-pool scaler for services and functions | `rvisor-infra-autoscaler` | #121, #181, #256, #341 |
| G1 N4 + M5 C6 worker: one static bundle (`pager`/`switch`/`gpuio`/`data` personalities), wire v2 telemetry, lease renewal + self-fencing, spot exposure accounting, fenced `SnapshotRequest`, IMDSv2 poller, pre-started `WardenPool`, `TlsSignerHook`, `GpuCleanupHook`, `SnapshotCommittedHook`, fail-closed spec validators, manifest spawn (resume and clone), `--inherit-warden-stdout`, per-stage trace | `rvisor-worker` | #30, #92, #159, #176, #182, #219, #275, #276 |

Gate G1 `I1` (real scheduler, API, worker and warden processes, spinloop created and SIGTERMed through the API, exit 0 recorded once) runs in CI on arm64 and x86-64.

## What other swaths can rely on

- **The log is the interface between API and scheduler.** There is no API-to-scheduler RPC. The API routes and batches `JobCreateRequest`s to shard leaders, reads state and placements from the log, and sends `TerminateRequest` straight to the worker named by the current `PlacementRecord`. The scheduler tails creates, places, appends `PlacementRecord`s, pushes `SpawnBatch`es and commits `ExitReport`s before `ExitAck`.
- **Job records.** `JobCreateRequest` is a fixed 192-byte record with `JobKind`, `JobTier`, `JobRuntime` and `JobLimits`. Persisted records check `RECORD_VERSION`, decoupled from the wire version. Text forms of tiers are `on-demand` / `spot`. A kind that no worker executes yet (`ImageBuild`) is accepted by the log and refused by name in the scheduler and worker; the remaining `_ =>` arms on `JobKind` and `JobTier` (scheduler filter and plugin host) go away with PR #260.
- **Wire versions.** `JoinRequest` is framed v1 so v1 control planes accept it; v2 peers negotiate v2. Leases, fence margins and drain deadlines are monotonic remaining milliseconds, never wall-clock. `LeaseRenewRequest::{draining, drain_until_ms}` is authoritative for membership; `TelemetryBatch` draining fields are advisory for the scheduler.
- **Spawn sources.** `SpawnSource::ColdBoot { spec }` names a spec index blob; `SpawnSource::Manifest { manifest, spec }` with `SpawnMode::{Resume, Clone}` starts a warden from a snapshot manifest (`WardenControlMessage::StartFromManifest`), and a fenced `SnapshotRequest` reaches the warden as a live `Snapshot` (PR #276). Creating from a manifest through the API is PR #355, not merged.
- **Storage.** `ShardLog::live_job_roots()` for the registry's collector; `rvisor_infra_log::raft::{StateMachine, RaftNode<S>, ReplicatedLog}` for any replicated state machine (bound by `rvisor-infra-volume` and `rvisor-infra-data`); `SnapshotParts` matches `rvisor-blob` bit for bit.
- **Network.** `IngressDirectory`, `CertificateKeySource`, `TenantAliasDirectory` and the `/v1/internal/*` ingress routes are consumed by `rvisor-infra-edge` (live cross-process E2E in network PR #225); membership's `WorkerDeparted` feed; the worker's `TlsSignerHook`.
- **GPU.** `rvisor_warden_gpuio::run_broker_cli` behind `--personality gpuio`; `GpuCleanupHook`.
- **Data.** `--personality data` runs `rvisor_worker_data::run_data_relay_main`.
- **DevEx.** HTTP/1.1 JSON at `/v1/*`, read-only `/v1/frontend/*`, and `RVRP` (`rvisor-rpc`) at the SDK edge.
- **Naming what to run (`POST /v1/sandboxes`).** Either `spec_digest` (64 hex, a `ColdBootSpec` already in the worker's blob store) or the inline form: `image` (required: the 66-hex `BlobId` wire form, tag byte + digest, as `rvisor-image` prints `image_id`, or a name from the API's alias table), `argv` (array of strings; `[]` means the image's entrypoint), `env` (object of string values, stored as `KEY=VALUE` in key order) and `tty` (boolean). A body is in the inline form when it has `argv`, `env` or `tty`; a client that sends only `image` gets no resolution, and `image` stays a label as before. The inline form with `spec_digest`, `manifest_digest` or `mode=resume` is a 400. The API writes the composed spec to its blob store and creates the job with that digest exactly as if the client had sent it; the sandbox view (create response and `GET /v1/sandboxes/<id>`) carries `spec_digest`. Limits: at most 256 entries in each of `argv` and `env`, 64 KiB over both, no NUL bytes, `env` names non-empty without `=`. Refusals: `invalid_request` (shape, limits, a bare 64-hex digest or a 66-hex id with an unknown tag), `unknown_image` (not an alias, or not in the store; the same answer either way), `inline_spec_unavailable` (501, the API has no blob store), `spec_store_unavailable` (503, the store failed). A retried HTTP create (same request id) whose spec digest differs from the recorded one, in either form, is a 409 `request_id_conflict`; the `RVRP` edge does not compare.
- **API flags for it.** `--blob-dir <dir>` (on one machine, the worker's `--blob-dir`) and `--image-alias <name>=<66-hex blob id>` (repeatable, requires `--blob-dir`; names are 1..=128 of `[A-Za-z0-9._:/-]` and not 64 or 66 hex digits). Without `--blob-dir` the inline form is refused.

## Measurements

Each number is in the crate's `BENCHMARKS.md` with its command, commit, machine and raw output. All were measured on one x86-64 WSL2 host (loopback, virtualised ext4) except the 3-machine Raft row.

| What | Command | Headline |
|---|---|---|
| Shard log (N1) | `cargo run --release -p rvisor-infra-log --example bench_log` | in-memory create 1.72M–1.82M ops/s; placement lookup 3.1–5.4 ns at 100k live jobs |
| Multi-Raft shard log (C1) | `cargo run --release -p rvisor-infra-log --example bench_raft` | 16 shards `wal-write` 1.67M–2.62M creates/s; 3-node leader-kill failover 152–214 ms, 0 dup, 0 loss |
| Membership (C0) | `cargo bench -p rvisor-infra-membership --bench membership_perf` | 3-node 1-RTT join p50 375–480 µs |
| Scheduler plugin host (C4) | `cargo bench -p rvisor-infra-scheduler --bench plugin_host` | W=20,000 B=64 Wasmtime `pack` 54.8–55.3 µs (1.16M–1.17M placements/s) |
| API (C2) | `cargo bench -p rvisor-infra-api --bench api_perf` | 4 shards c=8: HTTP/1.1 20.0k–24.8k creates/s, `RVRP` 18.7k–22.2k/s |
| Worker pool (C6) | `cargo bench -p rvisor-worker --bench warden_pool` | pooled spawn→Ready p50 154–171 µs vs fresh 1,889–1,899 µs |
| Multi-Raft on 3 machines | issue #267; three rented 4-vCPU x86-64 machines with local NVMe | 1 shard `wal-fdatasync` 886k–894k creates/s; 16 shards `wal-write` 2.89M–2.95M/s; failover 156–211 ms, 0 dup, 0 loss |
| Create through the control plane, against `runsc` | `cargo xtask bench create` (`crates/rvisor-bench/BENCHMARKS.md`) | cold create p50 16.7–20.3 ms, p99 26–37 ms; `runsc do` first output 38.4–49.7 ms; not equal work, see the file |
