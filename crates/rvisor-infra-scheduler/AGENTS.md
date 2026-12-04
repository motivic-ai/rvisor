# `rvisor-infra-scheduler`

The built-in `gpu` stage subtracts active GPU placements and earlier decisions in the batch from matching advertised slots. A reservation counts against every selector that could share a card with it.

## Architecture & Module Layout

- `src/scheduler/` — Core scheduler server decomposed into cohesive modules:
  - `mod.rs`: public exports, constants, `build_spawn_item`, and utility helpers.
  - `config.rs`: `LogMode`, `SchedulerConfig` (including builders for placement hook chains, blackout coordination, admission policy, and worker catalog), and refusal/cancellation types.
  - `state.rs`: `SchedulerState`, worker/job tracking, exclusion backoff, region blackout placement gating, and `HookChain` / `PluginHost` batch placement preparation.
  - `shared.rs`: `SchedulerShared` runtime handles, dispatch execution, rollback, and shutdown coordination.
  - `server.rs`: `SchedulerServer` public lifecycle/operator APIs and `SchedulerBridgeSink` (including live `RegionStatusChanged` delivery to `RegionBlackoutCoordinator`).
  - `accept.rs`: inbound TCP / mTLS 1.3 accept loop and `"RVSP"` / `"RVSC"` protocol multiplexing.
  - `session.rs`: per-worker connection session loop, fast-path lease renewals, telemetry reconciliation, and spawn/RPC handlers.
  - `exit_pipeline.rs`: scoped worker exit pipeline, in-flight exit fencing, and departed-placement cleanup.
  - `loops.rs`: background log poller, placement loop, lease reaper, and membership shard discovery.
  - `tests/`: unit tests (`mod.rs` and `renewal_stall.rs`).
- `src/plugin/host/` — Wasmtime WebAssembly plugin host (`mod.rs`, `compile.rs`, `instance.rs`, `shadow.rs`, `overlay.rs`, `tests.rs`), plus `abi.rs`, `replay.rs`, `trace.rs` (RFC 8259 JSON via `rvisor-common::json`), and `wasm_gen.rs`.
- `src/membership_bridge/` — Live `rvisor-infra-membership` bridge (`mod.rs`, `config.rs`, `state.rs`, `loops.rs`, `tests.rs`), forwarding worker snapshots/events and `RegionStatusChanged` events to `SchedulerServer`.
- **Wired Policy & Failover Modules:**
  - `src/hook_chain.rs`: Netfilter-style hot-swappable `HookChain` / `HookChainHandle` wired into `SchedulerConfig`, `SchedulerState::place_candidates`, `SchedulerServer`, and `main.rs` (`--placement-policy hook-chain`).
  - `src/admission_policy.rs`: `WorkerJoinAdmissionPolicy`, `WorkerCatalogSnapshot`, and `AmiCatalogFilterHook` wired into `SchedulerConfig` / `SchedulerServer`.
  - `src/bursting.rs`: two-ledger `WorkerCapacityLedger`, `JobPlacementConstraints`, `EqPeakHoldEstimator`, and OOM policy feeding `BurstPlacementContext` during live hook-chain placement.
  - `src/constraint_hooks.rs`: built-in `AmiRolloutVersionHook`, `SensitiveNumaPoolHook`, `GpuAffinityScarcityHook`, `RegionLocalityHook`, `MachinePerfTierHook`, and `build_production_placement_chain` wired via `SchedulerConfig::with_production_placement_chain`.
  - `src/blackout.rs`: `RegionBlackoutCoordinator` wired into `SchedulerState` and `MembershipWorkerBridge` to cordon new placements during regional `Degraded` / `Blackout` / `Recovering` states and plan deterministic peer failovers.
- `src/mtls.rs`: thin scheduler-typed adapter delegating TLS 1.3 listener/connector/peer-verification boilerplate to `rvisor_infra_svid::service::{ServiceMtlsListener, ServiceMtlsConnector}`.
- `src/stages/`: Repo Rule 6 one-file-per-stage generated built-in filter pipeline.

Keep the crate `#![forbid(unsafe_code)]`.

## Core Behaviours

- **Worker table and one-round-trip `join`:** Answer `rvisor_protocol::JoinRequest` in one round trip with `JoinResponse` (assigning a `WorkerId`, monotonic `LeaseTerm`, `lease_duration_ms`, `fence_margin_ms`, tunnel key, and fleet config) and insert the worker into the 64-byte/worker SoA `WorkerTable` immediately (never waiting for a periodic telemetry tick).
- **Placement pipeline:** Filter workers by draining state, available capacity, GPU classes, runtime, and job tier — **on-demand-tier requests must never be placed on reclaimable workers**. Select a worker via `PluginHost` (or the configured `HookChainHandle` when attached), commit a `PlacementRecord` to `rvisor-infra-log`, and push `SpawnBatch` carrying both `LeaderTerm` and `LeaseTerm`.
- **Two per-item spawn answers and refusal retry:** Process `SpawnAdmitReply` and `SpawnReadyEvent` per item without waiting for an entire batch. When a worker returns `SpawnAdmitReply::Refused(_)`, re-place the item onto another eligible worker excluding the refuser.
- **Exit handling:** Accept `ExitReport` frames from workers, deduplicate/commit to the log for the current placement, and reply `WorkerMessage::ExitAck` so the worker can retire the outbox entry. Each worker session starts a scoped finisher thread (`Builder::spawn_scoped`); if thread creation fails, the session logs a diagnostic, shuts down the outbound socket, and retires the worker. Each submitted exit claims its job in `exits_in_flight` until `finish_exit` finishes applying its answer (or the pipeline tears down), fencing concurrent same-job exits across sessions, poller retries and creates, placement of pending/batch jobs, `cancel_placement` and `terminate_job` callers, `SpawnAdmitReply`, and worker rejoin/departure reconciliation.
- **Terminate forwarding:** Expose placement/worker address lookup and terminate forwarding for `rvisor-infra-api`.

## CLI Contract

```sh
rvisor-infra-scheduler --listen <host:port> \
  [--state-dir <dir> | --log <host:port> | --durability memory] \
  [--durability <disk|memory>] \
  [--region <region>] \
  [--placement-policy <builtin|hook-chain>] \
  [--addr-file <path>] \
  [--membership-addr <host:port>] \
  [--tunnel-key-file <path>] \
  [--tls-cert <pem> --tls-key <pem> --tls-trust-bundle <pem> \
   --tls-trust-domain <domain> --tls-region <region> [--tls-log-shard <name>]] \
  [-V | --version] [-h | --help]
```

Speaks framed `rvisor_protocol::WorkerMessage` over TCP on `--listen` (when `--listen 127.0.0.1:0`, writes the bound address atomically via `rvisor_common::fs::write_addr_file` to `--addr-file` if supplied and prints `listening=<addr>` on stdout). `-V` / `--version` emits `rvisor-infra-scheduler <BINARY_VERSION_TAG>`.

## Acceptance & Verification Commands

```sh
cargo xtask test rvisor-infra-scheduler
```

## Known Hazards

- **Join latency budget:** Pushing newly joined workers into the active worker table immediately on `join` is essential to the sub-second join target; never wait for periodic heartbeats/telemetry before placing onto a fresh worker.
- **Monotonic leases only:** Lease durations are monotonic milliseconds, never wall-clock timestamps (waiting for clock sync breaks fast spot joins).
- **Strict job-tier filter:** On-demand-tier jobs accept zero rollback risk and must never be placed on workers with `probe.reclaimable == true`.
- **No head-of-line blocking in batches:** Handle per-item `SpawnAdmitReply` and `SpawnReadyEvent` asynchronously as they arrive; one slow job in a batch must not stall readiness for the rest.
- **Safe re-placement:** Never re-place a job whose first worker did not refuse it unless a `CancelRequest` returned `CancelStatus::Cancelled` or the worker's lease expired.
- **Lease renewal:** The scheduler answers `LeaseRenewRequest` itself (issue #393). Renewals are answered on the session's read thread and do not wait behind the log appends other worker frames cause (`benches/lease_renew.rs`), as long as those frames, queued as their wire bytes, fit the connection's share of `SESSION_BACKLOG_TOTAL_BYTES` (4 GiB over `max_connections`: 16 MiB at the default 256); past that the read thread blocks and renewals queue again. A session's lease is read from `session_leases`, which outlives the connection, never from a copy taken at placement time.
