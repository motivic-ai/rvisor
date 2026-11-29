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
- **Job records.** `JobCreateRequest` is a fixed 192-byte record with `JobKind`, `JobTier`, `JobRuntime` and `JobLimits`. Persisted records check `RECORD_VERSION`, decoupled from the wire version. Text forms of tiers are `on-demand` / `spot` / `batch`. A kind that no worker executes yet (`ImageBuild`) is accepted by the log and refused by name in the scheduler and worker. Every `match` on `JobKind`, `JobTier` and `JobRuntime` is exhaustive (no `_ =>` arm).
- **Batch tier (PR #428).**
  - **Request.** `POST /v1/sandboxes` takes `"tier":"batch"` with `within_ms`, a bound on when the job *starts*: 60,000 to 604,800,000 ms (60 s to 7 days; the 60 s floor is interim). The API turns it into `batch_start_deadline_unix_ms = now + within_ms` once, when it accepts the create. A retry with the same request id returns the first job and its first deadline. The sandbox view shows `tier` and `batch_start_deadline_unix_ms`. Out of bounds, missing for batch, or present on another tier is `400`.
  - **Gate.** `rvisor-infra-api --enable-batch-tier`, off by default, is an interim rollout gate. While it is off, every batch create is `501 unsupported_job_tier`, whatever its other fields. Turn it on only when every log replica, scheduler and API front runs a build at or after `c468eec`: an older decoder refuses tier byte 2, stalls its poller on it, or (as a raft follower) silently skips it. A scheduler between `c468eec` and #428 is safe, but it places batch jobs as spot at once; deferral needs schedulers at #428 or later. A cluster-version check is to replace the flag (a later `[contract]` change).
  - **Quota.** Each tenant has a `batch` line beside `on_demand` and `spot`. Its default equals spot's (interim). A batch job counts against it from acceptance, and still does after promotion. Whether a promoted job should be charged to spot instead is the owner's open question.
  - **Scheduling.** A batch job waits in a deadline-ordered backlog outside the placement queue. It is offered only after the ordinary pass, in a pass that dispatched nothing else, so it never takes capacity that a waiting job could have used in that pass. Within that pass it gets only this scheduler's share of the room above 50% of the fleet's CPU and memory: the room divided by `rvisor-infra-scheduler --batch-room-shards <n>` (default 1). Free capacity is worker telemetry minus the scheduler's own unreflected reservations. So the fleet keeps 50% free while no more than `n` schedulers place onto it. With `S > n`, batch can take up to `S/n` times the room within one telemetry interval (issue #513). A fill that places nothing pauses fills for 100 ms.
  - **Deadline.** At its start deadline the job joins the ordinary queue and is placed exactly as spot. Once running it is reclaimable like spot.
  - **Re-queues and restarts.** A batch job that is refused, cancelled or loses its worker before promotion goes back to the backlog with its original deadline. After promotion it stays spot.
  - **Clocks.** The deadline is wall-clock in the record, so a scheduler restart or a leader change keeps it. Each scheduler converts it to a monotonic instant once, at ingest, clamped to 7 days plus 1 hour. A scheduler clock that differs from the API's by `E` at ingest shifts the start by `E`, until the record is ingested again.
  - **Not yet.** `RVRP` (`rvisor-rpc`) cannot ask for batch, and it shows a batch job as `Spot`. The autoscaler gets no queue-depth signal from the scheduler for any tier, so waiting batch jobs never scale the fleet up.
- **Wire versions.** `JoinRequest` is framed v1 so v1 control planes accept it; v2 peers negotiate v2. Leases, fence margins and drain deadlines are monotonic remaining milliseconds, never wall-clock. `LeaseRenewRequest::{draining, drain_until_ms}` is authoritative for membership; `TelemetryBatch` draining fields are advisory for the scheduler.
- **Spawn sources.** `SpawnSource::ColdBoot { spec }` names a spec index blob; `SpawnSource::Manifest { manifest, spec }` with `SpawnMode::{Resume, Clone}` starts a warden from a snapshot manifest (`WardenControlMessage::StartFromManifest`), and a fenced `SnapshotRequest` reaches the warden as a live `Snapshot` (PR #276). Creating from a manifest through the API is PR #355, not merged.
- **Storage.** `ShardLog::live_job_roots()` for the registry's collector; `rvisor_infra_log::raft::{StateMachine, RaftNode<S>, ReplicatedLog}` for any replicated state machine (bound by `rvisor-infra-volume` and `rvisor-infra-data`); `SnapshotParts` matches `rvisor-blob` bit for bit.
- **Network.** `IngressDirectory`, `CertificateKeySource`, `TenantAliasDirectory` and the `/v1/internal/*` ingress routes are consumed by `rvisor-infra-edge` (live cross-process E2E in network PR #225); membership's `WorkerDeparted` feed; the worker's `TlsSignerHook`.
- **GPU.** `rvisor_warden_gpuio::run_broker_cli` behind `--personality gpuio`; `GpuCleanupHook`.
- **Data.** `--personality data` runs `rvisor_worker_data::run_data_relay_main`.
- **DevEx.** HTTP/1.1 JSON at `/v1/*`, read-only `/v1/frontend/*`, and `RVRP` (`rvisor-rpc`) at the SDK edge.
- **Console (issue #356).** The worker gives every warden, fresh or pre-started, a pipe for stdin and a pipe for stdout (never a host pty) and keeps the last 1 MiB of each job's output in a ring with absolute byte offsets, from spawn until it forgets the job (exited jobs share a 64 MiB budget, oldest dropped first). One poll thread per worker drains every stdout into its ring, so a guest never waits on a client. Two routes, with the authentication and tenant check of `GET /v1/sandboxes/<id>` (another tenant's id is the same `404` as an unknown one):
  - `GET /v1/sandboxes/<id>/attach?offset=<n>&kill_on_close=<0|1>` with `Connection: Upgrade` and `Upgrade: rvisor-console/1` answers `101 Switching Protocols`, then frames `[type: u8][len: u32 LE][payload]`, `len <= 65536`, both ways. Errors: `400` without the upgrade headers, `401`, `404`, `409` (`job_not_placed`; `no_console` when the worker restarted since the job started or dropped its output; `worker_job_not_found`), `501` when the hosting worker (or its control-plane session) predates the console messages: it closed twice without a reply, `502`, `503` (`console_busy`, `too_many_attaches`, `worker_not_found`, `worker_unavailable` when the worker reset the connection because it is busy or restarting: retry). `kill_on_close=1` terminates the job when the stream ends for any reason, including a client that vanishes while the guest is not reading stdin, and a graceful API shutdown; after `Exit` that is a no-op.
  - `GET /v1/sandboxes/<id>/output?offset=<n>` answers `200 application/octet-stream` with up to 1 MiB, `X-Rvisor-Output-Offset` (first byte returned, later than asked if the ring dropped it) and `X-Rvisor-Output-Next`, while the job runs and after it exits; same errors.

  | type | direction | payload |
  |---|---|---|
  | 1 `Stdin` | client -> | bytes for guest fd 0 |
  | 2 `StdinEof` | client -> | empty; the worker closes the warden's stdin once what was sent is written |
  | 3 `Resize` | client -> | `rows: u16 LE, cols: u16 LE`; accepted and kept, not yet sent to the warden |
  | 16 `Start` | -> client | `offset: u64 LE` of the next output byte; first, and again whenever the client fell behind the ring |
  | 17 `Output` | -> client | bytes the guest wrote; empty every 2 s on a stream that carried nothing (a heartbeat: writing it is how a relay learns that its client went away) |
  | 18 `Exit` | -> client | `reason: u8, code: i32 LE` of the exit record, after the last output byte; the stream closes after it |

  Either end skips a type it does not know. The API relays the frames without reading them; the worker is the far endpoint of the protocol: it turns `Stdin` into writes to the warden's stdin (a bounded 64 KiB queue per job: a guest that does not read stalls only the streams feeding it), `StdinEof` into closing it, and produces `Start`, `Output` and `Exit` from the ring and the exit record. `Exit` waits for stdout to reach end of file, at most 250 ms after the warden exits (a descendant may hold the pipe). A client that stops reading loses bytes and gets a new `Start`; closing the stream (or half-closing it) ends the session, so send `StdinEof` for end of input. API to worker it is `ConsoleAttachRequest` / `ConsoleReadRequest` on the worker's `--listen` socket (wire version 3), fenced like `TerminateRequest` and never advancing a term; a wrong term is answered like an unknown job. A worker started with `--inherit-warden-stdout` keeps no consoles.

  What else to rely on:
  - **Authentication of `--listen`.** The console requests carry a MAC (`rvisor_protocol::peer_auth`: HMAC-SHA256 over a domain tag, the message type and the payload with the field zeroed) under one operator-provisioned key given to both `rvisor-infra-api` and `rvisor-worker` as `--peer-key-file <path>` (one token, no whitespace inside). A worker with a key answers a bad or missing MAC as it answers an unknown job; a worker without one serves console requests to loopback peers only and says so at start-up when `--listen` is not loopback. So `rvisor local up` on one machine works without a key; a worker on another machine needs the same key file as the API. `TerminateRequest` is not yet authenticated (issue #419).
  - **Every job's stdin is an open pipe now, not `/dev/null`.** A guest that reads stdin to end of file waits until a client sends `StdinEof` or the worker goes away, whether or not anyone ever attaches; there is no create option for "no stdin" yet.
  - **A worker restart closes every guest's stdin** (and its stdout pipe): an interactive shell reads end of file and ends, though the warden keeps running and is re-attached; its console answers `409 no_console`.
  - **Offsets are per placement.** A job placed again or moved starts a new console at offset 0, so a `Start` below the offset asked for means a new placement.
  - **Output of exited jobs** is in the worker's memory only (gone after a restart) and all exited jobs on a worker share a 64 MiB budget, oldest dropped first, across tenants.
  - Up to 8 streams per job; every stream sees all output, and all feed the same stdin, interleaved at frame boundaries.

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
| Console (#356) | `cargo bench -p rvisor-worker --bench console` | keystroke echo through API and worker p50 74.2-75.6 µs vs 12.4-12.8 µs over a bare pipe; bulk 587-721 MiB/s; one poll loop 0.36 KiB per idle job vs 11.8-14.1 KiB per reader thread |
| Create through the control plane, against `runsc` | `cargo xtask bench create` (`crates/rvisor-bench/BENCHMARKS.md`) | cold create p50 16.7–20.3 ms, p99 26–37 ms; `runsc do` first output 38.4–49.7 ms; not equal work, see the file |
