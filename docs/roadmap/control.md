# Control Swath Handover Roadmap (`docs/roadmap/control.md`)

**Swath crates:** `rvisor-protocol` (shared contract — `[contract]` PRs merged by orchestrator), `rvisor-infra-log`, `rvisor-infra-membership`, `rvisor-infra-scheduler`, `rvisor-infra-api`, `rvisor-infra-autoscaler`, `rvisor-worker`.  
**Verified host baseline:** `x86_64`, AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, Ubuntu 24.04 on WSL2 Linux `6.18.58.1-microsoft-standard-WSL2`, `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `main` at `12ef452`.

---

## State on `main`

- **Workspace repo rules, fmt, check, clippy:** All 7 control crates carry `#![forbid(unsafe_code)]`, 0 warnings. Check: `cargo xtask check` -> exit 0 (`==> All checks passed.`).
- **`rvisor-protocol` (wire v1 + v2 `N`/`N-1`, `JobKind::{Sandbox, ImageBuild}`, `JobTier::{OnDemand, Spot}`, `JobRuntime::Rvisor`, `SnapshotParts`, draining authority; PRs #44, #93, #97, #117, #176, #202):** Check: `cargo xtask test rvisor-protocol` -> 6 passed, 0 failed, 0 ignored (unit + `protocol_roundtrip`).
- **`rvisor-infra-log` (G1 N1 single-node WAL + `RVSC` RPC, M5 C1 zero-dep pure-Rust Multi-Raft `ReplicatedShardLog` + generic `RaftNode<S>` / `ReplicatedLog` / `StateMachine`, 10k+ DST seeds, live job roots; PRs #33, #58, #91, #153, #156, #202):** Check: `cargo xtask test rvisor-infra-log` -> 66 passed, 0 failed, 0 ignored. Benchmarks: `cargo run --release -p rvisor-infra-log --example bench_log` and `cargo run --release -p rvisor-infra-log --example bench_raft` (16-shard `wal-write`: 1.67M–2.62M creates/s; 3-node `wal-fdatasync` leader-kill failover: 151.9–213.6 ms, 0 dup, 0 loss; see `crates/rvisor-infra-log/BENCHMARKS.md`).
- **`rvisor-infra-membership` (M5 C0 replicated `MembershipStateMachine` over `RaftNode<S>`, monotonic `Instant` leases, 1-RTT join + instant `EventHub` push, timed drain, `LeaseTerm`-fenced `MarkCloudTerminated`, `WorkerDeparted` feed, group directory, `"RVMB"` TCP RPC; PRs #126, #196):** Check: `cargo xtask test rvisor-infra-membership` -> 25 passed, 0 failed, 0 ignored. Benchmark: `cargo bench -p rvisor-infra-membership --bench membership_perf` (3-node 1-RTT join p50: 374.8–428.1 µs `InMemory` / 429.0–479.7 µs `WriteOnly`; fenced cloud-term -> `WorkerDeparted` p50: 370.1–380.8 µs / 415.8–429.0 µs; see `crates/rvisor-infra-membership/BENCHMARKS.md`).
- **`rvisor-infra-scheduler` (G1 N3 1-RTT join/spawn/exit, M5 C3+C4 Rule-6 generated built-in filter stages, 64B columnar `WorkerTable`, watermarked `ReservationTracker`, Wasmtime 51.0.0 `cranelift` plugin host with `pack`/`spread`/live-swap/shadow/replay/traces, live C0 membership bridge, fail-closed `JobKind::ImageBuild` refusal with FIFO-bounded `refused_jobs`; PRs #79, #130, #181, #219):** Check: `cargo xtask test rvisor-infra-scheduler` -> 56 passed, 0 failed, 0 ignored. Benchmark: `cargo bench -p rvisor-infra-scheduler --bench plugin_host` (W=20,000, B=64, k=32 Wasmtime `pack`: 54.8–55.3 µs, 1.16M–1.17M pl/s; B=512: 1.88M–1.96M pl/s; see `crates/rvisor-infra-scheduler/BENCHMARKS.md`).
- **`rvisor-infra-api` (G1 N2 ingest + direct worker `TerminateRequest`, M5 C2+C8 multi-shard router/batching, multi-tenancy salted SHA-256 keys, dual token buckets, per-tier quotas, `TenantAliasDirectory`, `IngressDirectory`, `CertificateKeySource`, `/v1/frontend/*`, C0 membership bridge, Issue #105 internal ingress routes `/v1/internal/{aliases,ingress/wakeup,ingress/certs/fetch,ingress/sign}`, live `rvisor-rpc` `RVRP` binary SDK edge over TCP + TLS 1.3 with `GOAWAY` drain and non-HoL `TerminateSandbox`, explicit HTTP `"kind"` validation; PRs #80, #145, #181, #197, #207, #224):** Check: `cargo xtask test rvisor-infra-api` -> 78 passed, 0 failed, 0 ignored. Benchmark: `cargo bench -p rvisor-infra-api --bench api_perf` (4-shard live `ApiServer` `c=8`: HTTP/1.1 20.0k–24.8k creates/s vs `RVRP SyncClientConn` 18.7k–22.2k creates/s; `c=1`: HTTP/1.1 3.36k–4.04k/s vs `RVRP SyncClientConn` 3.24k–4.11k/s; `IngressDirectory` lookup 230–321 ns; `TenantAliasDirectory` 60 ns; `/v1/internal/ingress/sign` 66.9k–67.4k/s; see `crates/rvisor-infra-api/BENCHMARKS.md`).
- **`rvisor-infra-autoscaler` (M5 C5 asymmetric `ShapeClassSpec`, Wasm scale plugins + cumulative guardrails, `StaticDriver` + `AwsDriver`, `DrainOrchestrator`, spot-aware `RolloutController`, live C0 membership adapter + 5 real-TCP multi-crate M5 E2E tests across log/membership/scheduler/api/autoscaler; PRs #121, #181):** Check: `cargo xtask test rvisor-infra-autoscaler` -> 38 passed, 0 failed, 0 ignored.
- **`rvisor-worker` (G1 N4 static bundle with `pager`/`switch`/`gpuio`/`data` personalities, M5 C6 wire v2 `TelemetryBatch` + per-shard `ShardWatermark`, monotonic lease renewal + parallel self-fencing + off-loop `RenewLease`, spot exposure accounting + off-loop fenced `SnapshotRequest`/`SnapshotResponse` with `SnapshotParts`, hardened IMDSv2 poller, pre-started `WardenPool`, `TlsSignerHook`, `GpuCleanupHook`, fail-closed O(1) `BlobSpecValidator`/`ReadOnlyLocalDirSpecValidator` refusing `RVBS`, `SnapshotCommittedHook` with worker-monotonic `snapshot_id`; PRs #30, #92, #159, #176, #182, #219):** Check: `cargo xtask test rvisor-worker` -> 73 passed, 0 failed, 0 ignored. Benchmark: `cargo bench -p rvisor-worker --bench warden_pool` (pooled spawn->Ready p50 154–171 µs vs fresh 1,889–1,899 µs = 11.1x–12.3x faster; see `crates/rvisor-worker/BENCHMARKS.md`).
- **G1 Local Stack & Gate G1 `I1`:** Real control-plane binaries with null worker: `cargo build --bins && ./target/debug/rvisor local smoke --mode real --worker null` -> `PASS` (last verified at PR #114 on Linux `6.18.58.1`: 64 ms; not re-run at `12ef452`). Full Gate G1 `I1` with real arm64 `rvisor-warden` (`cargo xtask test rvisor-conformance`) passes on CI `Linux (arm64)` (PR #186 / Issue #210; not locally verifiable on x86-64 host; x86-64 Gate G1 tracks open PR #217).
- **Live cross-process `rvisor-infra-edge` <-> `rvisor-infra-api` E2E (network PR #225):** Verified on `main` across `/v1/ingress/lookup`, `/v1/ingress/acme/{host}/{token}`, `/v1/internal/aliases`, `/v1/internal/ingress/wakeup`, `/v1/internal/ingress/certs/fetch`. Check: `cargo test -p rvisor-infra-edge --test replicated_egress_and_live_api` -> 2 passed (note: arm64 CI had one intermittent Raft election/reclaim flake; see Traps).

---

## In flight

- **Open control PRs on GitHub:** None besides this roadmap PR (#246). Every prior control and control-authored `[contract]` PR has merged to `main` (PRs #29, #30, #33, #44, #58, #79, #80, #91, #92, #93, #97, #117, #119, #121, #126, #130, #145, #153, #156, #159, #176, #181, #182, #184, #196, #197, #202, #207, #219, #224).
- **Local control worktrees (all clean, zero uncommitted edits, zero unpushed commits, zero WIP branches needed):**
  - `/home/jackie/proj/rvisor-worktrees/lead-control` (`lead-control`, at `12ef452`, clean): primary control lead worktree.
  - `/home/jackie/proj/rvisor-worktrees/control-autoscaler-pool-scaling` (`control-autoscaler-pool-scaling`, at `d5581d0`, clean, never pushed): freshly created worktree whose subagent was stopped before writing files; intended for unified Service + Function `PoolAutoscaler` (Next Step 3 below). Safe to remove or reuse.
  - `/home/jackie/proj/rvisor-worktrees/contract-compute-primitives` (`contract-compute-primitives`, at `12ef452`, clean, never pushed): freshly created worktree before any edits; intended for `[contract]` compute-primitives protocol PR (Next Step 4 below). Safe to remove or reuse.
  - `/home/jackie/proj/rvisor-worktrees/control-api-service-auth-and-signer` (`control-api-service-auth-and-signer`, at `12ef452`, clean, never pushed): freshly created worktree before any edits; intended for `RingIngressRemoteSigner` + service auth tokens + single-label URLs + domain tombstones (Next Step 2 below). Safe to remove or reuse.
  - `/home/jackie/proj/rvisor-worktrees/control-docs-pass2` (`control-docs-pass2`, at `12ef452`, clean, never pushed): freshly created worktree for refreshing `docs/swaths/control.md` (Next Step 1 below). Safe to remove or reuse.
- **Unanswered review findings:** None (all Round-1/Round-2 findings on PRs #159, #181, #196, #197, #207, #219, and #224 were resolved, verified, approved, and merged).
- **Related open PRs in other swaths that directly affect control next steps:**
  - PR #217 (`[kernel][platform]` x86-64 Gate G1 R8 + I1): once merged, runs real x86-64 `rvisor-warden` end-to-end through `rvisor-infra-api`/`scheduler`/`worker`.
  - PR #232 (`[storage]` `ImageOverlay` + `ImageBuildExecutor` in `rvisor-image`) and PR #234 (`[storage]` durable `FamilyRegistry` + `CompositeLiveRootSource` + `ProfileRecordingBlobStore`): storage halves for Next Steps 5 and 6.
  - PR #235 (`[network]` single-label service URLs, custom-domain ownership & multi-cert SNI, `DEFAULT_SERVICE_AUTH_REQUIRED`): network half for Next Step 2.
  - PR #231 (`[contract]` draft, `rvisor-rpc` runtime hooks): additive `rvisor-rpc` hooks; does not break `rvisor-infra-api/src/rpc_edge.rs`.

---

## Next steps, in order

Ordered to get real guest workloads running end-to-end through the control plane and measured against `runsc` soonest, then down through compute primitives and M8–M11.

1. **Refresh `docs/swaths/control.md` and run x86-64 real-warden Gate G1 E2E once PR #217 lands**
   - **Goal:** Update `docs/swaths/control.md` for PRs #176–#224 (removing stale `JobKind::RESERVED_IMAGE_BUILD` prose flagged on PR #209) and verify real `rvisor-warden` runs end-to-end through `rvisor-infra-api`/`scheduler`/`worker` on x86-64.
   - **Touches:** `docs/swaths/control.md` (and `crates/rvisor-worker/src/supervisor.rs` only if real x86-64 warden control-socket handshake surfaces a mismatch).
   - **Done when:** `git grep RESERVED_IMAGE_BUILD docs/swaths/control.md` returns exit 1 (0 hits), `cargo xtask check` exits 0, and (after PR #217) `cargo xtask test rvisor-conformance` passes `i1_gate_g1_spinloop_end_to_end` on x86-64 (`ok`).
   - **Depends on:** Docs update: nothing. x86-64 `i1` run: open PR #217 (`[kernel][platform]`).
   - **Size:** small.

2. **Wire `SpawnSource::Manifest` clone/resume and real-warden snapshot execution in `rvisor-worker` + `rvisor-infra-api`**
   - **Goal:** Replace mock/local-only snapshot backend hooks with real `rvisor-warden` manifest cold-clone/resume and live `SnapshotRequest` forwarding so multi-sandbox clone/restore benchmarks run end-to-end through the control plane against `runsc`.
   - **Touches:** `crates/rvisor-worker/src/{supervisor.rs,worker.rs,exposure.rs}`, `crates/rvisor-infra-api/src/routes.rs`, `crates/rvisor-worker/tests/m5_worker_scale.rs`.
   - **Done when:** `cargo xtask test rvisor-worker` and `cargo xtask test rvisor-infra-api` exit 0 with a real-warden clone+resume+snapshot round-trip test passing, and `cargo xtask bench` / `rvisor-bench` can drive clone/restore through the control plane.
   - **Depends on:** PR #217 (x86-64 real warden), PR #236 / #237 (`rvisor-warden-snapshot` hardening & CLI), PR #234 (`FamilyRegistry`).
   - **Size:** medium.

3. **Add in-process `RingIngressRemoteSigner`, service auth token records, single-label service URLs, and custom-domain tombstones in `rvisor-infra-api`**
   - **Goal:** Enable live cryptographic `POST /v1/internal/ingress/sign` out of the box in standalone `rvisor-infra-api` (Issue #105), enforce `DEFAULT_SERVICE_AUTH_REQUIRED = true` with salted SHA-256 revocable per-service/workspace tokens (`POST/GET/DELETE /v1/services/<id>/tokens`, `GET /v1/internal/ingress/service-auth`, `POST /v1/internal/ingress/service-auth/verify`, rejecting tokens in URL query strings), deterministic `<= 63`-byte single-DNS-label generated URLs (56-char + `-` + 6-hex SHA-256 truncation), and dangling-CNAME custom-domain tombstones on delete (Issues #210, #212).
   - **Touches:** `crates/rvisor-infra-api/{Cargo.toml,src/{lib.rs,main.rs,directory.rs,internal_ingress.rs,routes_m5.rs,routes.rs,service_auth.rs},tests/service_auth_and_signer.rs}`.
   - **Done when:** `cargo xtask check` exits 0 and `cargo xtask test rvisor-infra-api` passes all existing 78 tests + new tests verifying `ring` P-256/P-384/Ed25519 signatures via `UnparsedPublicKey::verify`, `<= 63`B label truncation, custom-domain tombstone `403`, and constant-time service-token verification.
   - **Depends on:** Nothing (aligns with merged network PR #228 and open PR #235; `ring` is already in root `[workspace.dependencies]`).
   - **Size:** medium.

4. **Add unified Service & Function `PoolAutoscaler` in `rvisor-infra-autoscaler`**
   - **Goal:** Scale unified replica pools from `ServiceAutoscalerSignals` (`in_flight_requests`, `held_requests`, `ready_replicas`, `draining_replicas`, `queue_wait_p99_us`) and function `Queue` depth with immediate scale-from-zero wake, asymmetric `scaleup_window`/`scaledown_window` monotonic hysteresis, draining-replica exclusion, strict `rejected_auth` non-scaling guarantee, and fleet `ClassSignals` aggregation.
   - **Touches:** `crates/rvisor-infra-autoscaler/src/{lib.rs,pool_scaler.rs}`, `crates/rvisor-infra-autoscaler/tests/pool_autoscaler.rs`.
   - **Done when:** `cargo xtask check` exits 0 and `cargo xtask test rvisor-infra-autoscaler` passes all existing 38 tests + new `pool_autoscaler` tests (including `rejected_auth = 1_000_000` keeping desired replicas at `0`).
   - **Depends on:** Nothing (matches `rvisor-infra-edge::service_router::ServiceAutoscalerSignals` already merged in PR #228).
   - **Size:** small.

5. **`[contract]` Add compute-primitives protocol types in `rvisor-protocol` (orchestrator merges)**
   - **Goal:** Add `JobKind::{Function = 2, Workflow = 3}`, `JobTier::Batch = 2`, `JobCreateRequest::batch_start_deadline_unix_ms: u64` (bytes `152..160` of existing 192B record, validated `0` unless `Batch`), and `CronFlags` + `CronTriggerRecord` + `deterministic_cron_firing_id(schedule_id, scheduled_unix_sec) -> RequestId`, updating all exhaustive workspace matches (with scheduler failing closed by name on `Function`/`Workflow` until Step 7).
   - **Touches:** `crates/rvisor-protocol/src/{lib.rs,records.rs}`, `crates/rvisor-protocol/tests/protocol_roundtrip.rs`, plus call-site updates in `rvisor-infra-{log,scheduler,api,autoscaler,registry}`, `rvisor-warden-guestfs`, `rvisor-sdk`, `rvisor`.
   - **Done when:** `cargo xtask check` exits 0 and `cargo xtask test rvisor-protocol`, `cargo xtask test rvisor-infra-log`, `cargo xtask test rvisor-infra-scheduler`, `cargo xtask test rvisor-infra-api`, `cargo test -p rvisor-sdk -p rvisor -p rvisor-warden-guestfs -p rvisor-infra-registry` all exit 0.
   - **Depends on:** Nothing (wait for PR #231 only if touching `rvisor-rpc`; otherwise independent).
   - **Size:** medium.

6. **Implement `JobTier::Batch` fleet-utilization heuristic and deadline-to-`Spot` promotion in `rvisor-infra-scheduler` + `rvisor-infra-api`**
   - **Goal:** Schedule `JobTier::Batch` jobs during low fleet utilization and automatically promote to `JobTier::Spot` once `now_unix_ms >= batch_start_deadline_unix_ms` (Issue #210); expose `batch` + `within_ms` on HTTP + `RVRP` (and `rvisor-infra-api` tenancy quotas).
   - **Touches:** `crates/rvisor-infra-scheduler/src/{scheduler.rs,filter.rs,stages/mod.rs,plugin/abi.rs}`, `crates/rvisor-infra-api/src/{routes.rs,rpc_edge.rs,tenancy.rs}`, tests in both crates.
   - **Done when:** `cargo xtask test rvisor-infra-scheduler` and `cargo xtask test rvisor-infra-api` exit 0 with tests proving batch defers on busy fleet, promotes to `Spot` at `batch_start_deadline_unix_ms`, and rejects `within_ms` on `on-demand`/`spot` with `400`.
   - **Depends on:** Step 5 merged by orchestrator.
   - **Size:** medium.

7. **Wire unified Pool/Service/Function/Workflow/Cron control-plane endpoints (HTTP + `RVRP`) and `JobKind::ImageBuild` execution**
   - **Goal:** Add unified `PoolRecord` (`/v1/services`, `/v1/functions` returning `rvisor-infra-data` queue/future IDs), `/v1/workflows/<name>/runs` + O(1) run summary + `pause`/`resume`/`fork`/`cancel`, `/v1/triggers/cron` (orthogonal `at_least_once` and `cancel_existing_run` tick dispatcher using `deterministic_cron_firing_id`), and `POST /v1/builds` + worker `ImageBuild` execution backed by `rvisor-image::ImageBuildExecutor` (Issues #161, #210, #212, #216).
   - **Touches:** `crates/rvisor-infra-api/src/`, `crates/rvisor-infra-scheduler/src/`, `crates/rvisor-worker/src/`, `crates/rvisor-protocol/src/worker.rs` (if adding `JobKind` to `SpawnItem` via `[contract]` PR).
   - **Done when:** `cargo xtask check`, `cargo xtask test rvisor-infra-api`, `cargo xtask test rvisor-infra-scheduler`, `cargo xtask test rvisor-worker`, and `python3 e2e/run_e2e.py --tier compute` exit 0 against live control-plane endpoints.
   - **Depends on:** Step 3, Step 4, Step 5, and storage PR #232 (`ImageBuildExecutor`).
   - **Size:** large.

8. **Wire `SnapshotCommittedHook` to durable `FamilyRegistry` and propagate `BlobProfile` digest (Issue #161 Item #2)**
   - **Goal:** Connect `rvisor-worker`'s `SnapshotCommittedHook` (`SnapshotCommitEvent`) to storage's `FamilyRegistry` HTTP/daemon client so committed snapshots register before `Stop` teardown and `FamilyCollector` sees live leases alongside `ShardLog::live_job_roots()`.
   - **Touches:** `crates/rvisor-worker/src/{hooks.rs,cli.rs,worker.rs}`, `crates/rvisor-worker/tests/m5_worker_scale.rs`.
   - **Done when:** `cargo xtask test rvisor-worker` exits 0 with an E2E test registering a committed snapshot into a live `FamilyRegistry` endpoint before `Stop` exit.
   - **Depends on:** Storage PR #234 (`FamilyRegistry` HTTP/daemon API).
   - **Size:** small.

9. **`[contract]` + `rvisor-worker` `JobRuntime::Bare = 1` admin-only supervised process path (Issues #113, #210)**
   - **Goal:** Promote `JobRuntime::Bare = 1` (admin API key only; rejected `403` for tenant keys) and supervise plain static binaries (e.g. `rvisor-infra-data` nodes) in `rvisor-worker/src/supervisor.rs` with `--listen`/`--state-dir`, clean `SIGTERM`, and lease fencing.
   - **Touches:** `crates/rvisor-protocol/src/records.rs` (`[contract]` PR), `crates/rvisor-infra-api/src/routes.rs`, `crates/rvisor-worker/src/{supervisor.rs,worker.rs}`.
   - **Done when:** `cargo xtask check`, `cargo xtask test rvisor-protocol`, `cargo xtask test rvisor-worker` exit 0 with tests proving tenant `bare` rejection (`403`) and admin `bare` spawn + `SIGTERM` exit + lease self-fence.
   - **Depends on:** Step 5 (optional, can run independently).
   - **Size:** medium.

10. **M8 live upgrades (U5 worker self-upgrade, U6 signed warden builds, U7 live rollout wiring)**
    - **Goal:** Add descriptor handover + warden re-attach across `rvisor-worker` self-replacement, boot-time bundle self-update when older than `N-1`, signed warden blob verification/caching on workers, and wire `rvisor-infra-autoscaler::RolloutController` to live blue-green warden handovers while ignoring spot reclaims in health gates.
    - **Touches:** `crates/rvisor-worker/src/{supervisor.rs,journal.rs,worker.rs}`, `crates/rvisor-infra-autoscaler/src/rollout.rs`.
    - **Done when:** `cargo xtask test rvisor-worker` and `cargo xtask test rvisor-infra-autoscaler` pass kill-at-every-step handover and live worker-restart re-attach tests with 0 dropped exits and 0 double-running wardens.
    - **Depends on:** Kernel M8 U1/U3 (blue-green warden handover).
    - **Size:** large.

11. **M10 worker GPU inventory/scrub (D6) and shape-class GPU filtering (D9)**
    - **Goal:** Enumerate real GPUs/MIG slices and driver versions in `rvisor-worker::probe`, enforce host device cgroups on `rvisor-warden-gpuio` brokers, persist clean-scrub marks (treating unverified cards dirty on restart), and populate manifest-keyed GPU/MIG/driver shape-class filter stages in `rvisor-infra-api` + `rvisor-infra-scheduler`.
    - **Touches:** `crates/rvisor-worker/src/{probe.rs,hooks.rs,worker.rs}`, `crates/rvisor-infra-scheduler/src/{stages/,table.rs}`, `crates/rvisor-infra-api/src/routes.rs`.
    - **Done when:** Mixed-GPU placement, GPU scrub-on-kill, and MIG isolation tests pass on native Linux GPU hardware.
    - **Depends on:** Native Linux NVIDIA GPU host (Issue #134 / #229) and GPU swath D1–D7.
    - **Size:** large.

12. **M11 live migration drain orchestration (L7), cross-region locality/relay (L10), and region evacuation (L11)**
    - **Goal:** Upgrade `DrainOrchestrator` from stop-and-resume to live `MoveIntent`/`MoveAborted` peer-pull migrations with concurrency/bandwidth budgets; add lexicographic `(VPC, AZ, region)` target ranking and region-pinning enforcement in `rvisor-infra-scheduler`; implement planned region evacuation (draining flag, learner->voter relocation across all Raft groups, repeating replicator, emptiness check).
    - **Touches:** `crates/rvisor-infra-autoscaler/src/drain.rs`, `crates/rvisor-infra-scheduler/src/{scheduler.rs,table.rs,stages/}`, `crates/rvisor-infra-log/src/raft/`, `crates/rvisor-infra-membership/src/`.
    - **Done when:** Loop-move under fault injection (target kill pre-commit, source partition, leader change mid-move) passes with 0 split-brain and 0 lost exits, and multi-region evacuation empties a region cleanly.
    - **Depends on:** M8 U3, kernel L1, storage L2 (peer tier), network L4 (dataplane cutover).
    - **Size:** large.

---

## Decisions

### Made

- **Compact `HashMap<u64, PlacementRecord, FastBuildHasher>` for O(1) shard placement lookup:** Settled by `crates/rvisor-infra-log/BENCHMARKS.md` (`## Run — Linux 6.18.58 (3 back-to-back runs)` / `## Decisions Settled`): 3.1–5.4 ns @ 100k live jobs vs 10.0–10.5 ns (`RandomState`) and 7.2–9.5 ns (`fat_entry`). **Reopen if:** job placement records grow past one cache line or adversarial hash-flooding becomes reachable from untrusted job IDs (job IDs are server-assigned monotonic sequences, not user-supplied).
- **Zero-dependency pure-Rust `#![forbid(unsafe_code)]` sans-I/O Multi-Raft (`rvisor-infra-log::raft`) over `openraft` and `raft-rs`:** Settled by `crates/rvisor-infra-log/eval/m5-consensus/BENCHMARKS.md` (`## Decision`, `## Run 1: Back-to-Back Repeated Decision Matrix on Linux 6.18.58 (Settled Run)`) and `crates/rvisor-infra-log/BENCHMARKS.md` (`## Production M5 C1 Replicated ShardLog Benchmarks`): 16-shard `wal-write` 1.67M–2.62M creates/s, 1-shard `wal-fdatasync` 447k–492k/s, 3-node leader-kill failover 151.9–213.6 ms (0 dup, 0 loss), 0 proc-macros, 0 `unsafe`, 0 async runtime. **Reopen if:** real 3-host NVMe network measurements (Issue #229) expose replication stalls or multi-node failover regressions that require a fundamentally different Raft engine.
- **Wasmtime 51.0.0 pruned Cranelift JIT with 64 B SoA copy-per-call + `k=32` sampled placement + cross-call zeroing + fuel metering + 6-stage host verification (`rvisor-infra-scheduler`):** Settled by `crates/rvisor-infra-scheduler/BENCHMARKS.md` (`#### 1. Linear-Memory Copy-Per-Call Cost`, `#### 2. Batch Placement — Production Sampled Mode`, `#### 2b. OnDemand Reclaimable-Scrubbing Overhead`, `#### 4. Cold Compilation, Live Atomic Swap, and Hostile Fuel Containment`, `## Decisions Settled`): 54.8–55.3 µs for `W=20,000, B=64` (1.16M–1.17M pl/s, 0.92–0.94x native), hostile infinite-loop trap+reset+fallback in 67.3–70.0 µs. **Reopen if:** plugin ABI grows beyond 64 B/worker or exact full-scan (`k=0`) becomes required at `W >= 20,000` (where copy + exact scan drops below 1M pl/s).
- **Pre-started idle `WardenPool` (`--warden-pool-size <N>`) in `rvisor-worker`:** Settled by `crates/rvisor-worker/BENCHMARKS.md` (`### Summary & Spread Across 3 Trials`, `## Decision Settled: Pre-Started WardenPool vs Fresh Process Spawn`): pooled spawn->Ready p50 154–171 µs vs fresh 1,889–1,899 µs (11.1x–12.3x faster), burst wall 3.76x–4.18x faster, saving ~1.73 ms per cold start. **Reopen if:** real `rvisor-warden` idle RSS per pre-started process makes keeping a pool more expensive than fresh `fork`/`exec` at target machine density.
- **Replicated `MembershipStateMachine` over `RaftNode<S>` with atomic `LeaseTerm`-fenced `MarkCloudTerminated` and instant `EventHub` push (`rvisor-infra-membership`):** Settled by `crates/rvisor-infra-membership/BENCHMARKS.md` (`#### 1. 1-RTT Worker join Latency`, `#### 3. Atomic mark_cloud_terminated_fenced End-to-End Latency`, `## Engineering Takeaways`): 3-node 1-RTT join 375–480 µs p50, atomic fenced cloud-term -> TCP `WorkerDeparted` 370–429 µs p50. **Reopen if:** 3-host WAN/AZ RTTs or subscriber fan-out > 100 cause `EventHub` push latency or Raft commit latency to breach drain/eviction budgets.
- **`RVRP` binary SDK edge (`rvisor-rpc`) alongside HTTP/1.1 JSON + separate `/v1/frontend/*` in `rvisor-infra-api`, with `TerminateSandbox` offloaded to `handle_stream`:** Settled by `crates/rvisor-infra-api/BENCHMARKS.md` (`#### 5. Same-Run HTTP/1.1 Keep-Alive JSON vs RVRP Binary Edge`, `## Engineering Takeaways & Decisions`): `RVRP SyncClientConn` matches HTTP/1.1 at `c=1` (3.24k–4.11k/s vs 3.36k–4.04k/s) and avoids head-of-line blocking on slow terminates; `RVRP ClientConn` single-conn multiplexing adds +64–67% over single-thread `ClientConn` on one socket. **Reopen if:** payload-aware stream dispatch is added to `rvisor-rpc::RvrpServer` (letting `CreateSandbox(wait_ready: true)` offload without penalizing `wait_ready: false`), or `ClientConn`'s ~65–70 µs `mio` `Waker`+`Condvar` hop is eliminated.
- **Default-authenticated services (`DEFAULT_SERVICE_AUTH_REQUIRED = true`), single-DNS-label `<= 63`B generated URLs, unified `PoolRecord` for functions & services, and `JobTier::{OnDemand, Spot, Batch}` ladder:** Decided by project owner on Issue #210 (not benchmark-reopenable).

### Open

- **Always-up tenant-boundary `ServiceRouter` vs wake-on-request auth check (Issue #210):** Whether holding a per-service `ServiceRouter` warm to reject unauthenticated requests with `401` before wake costs less than waking a replica warden to reject them. **Settlement measurement:** Same-run benchmark measuring steady-state idle RSS/CPU of an idle `ServiceRouter` vs wake+reject latency and wasted replica-seconds under unauthenticated probe load.
- **Single-connection multiplexed `RVRP` `CreateSandbox` inline serialization vs worker-pool dispatch:** `crates/rvisor-infra-api/BENCHMARKS.md` Arm 5 shows 8 callers multiplexed on 1 TCP `ClientConn` serialize on 1 `rvrpc-srv-conn` thread (~5.1k/s vs ~18k/s across 8 connections) because `handle_unary` runs inline on the connection I/O loop. **Settlement measurement:** Same-run Arm 5 comparison of inline `handle_unary` vs bounded worker-pool dispatch for `CreateSandbox` at `c=1` and `c=8` (1 mux conn and 8 conns), verifying `c=1` p50 regression < 5 µs.
- **When an egress port block is assigned (at placement vs first outbound flow) and `JobKind::Function` warm pool (clone-per-call vs idle warm replicas):** **Settlement measurement:** Same-run end-to-end benchmark once real `rvisor-warden` M3 clone works: clone-from-template p50/p99 latency + unique RSS vs idle replica memory cost across arrival rates.
- **Multi-node real-NVMe Raft `fdatasync` throughput and 3-machine failover latency:** All C1 and C0 benchmarks so far ran on 1 WSL2 host over loopback and virtualized `ext4`. **Settlement measurement:** 3-machine rented Linux NVMe run (Issue #229; see Asked of others).
- **Separate consensus groups vs shared control-plane groups for tenant-facing Locks/Futures/global Dicts, and `RVRP` `CreateSandbox(wait_ready: true)` HoL mitigation:** **Settlement measurement:** Multi-tenant interference benchmark (p99 sandbox create latency under 100k/s tenant Lock/Future load on shared vs isolated `RaftNode` groups).

---

## Traps

- **Shell backticks inside double quotes (`gh ... --body "..."`):** Never put backticks inside a double-quoted shell string — bash executes them as command substitution, and `x86_64` is a real Linux command (`setarch x86_64`) that spawns an interactive subshell and hangs forever waiting on stdin! Always pass `--body-file` written via a single-quoted heredoc (`cat <<'EOF' > /path/to/file ... EOF`).
- **Intermittent unrelated CI failures on `main`:**
  - `rvisor-warden::live_snapshot_restore::live_x86_64_clone_isolation_and_optional_kvm_snapshot_restore` intermittently fails on `Linux (x86_64)` CI (`assertion left == right failed: left: 35, right: 0` / leaked `ExtentPool` frames; tracked in Issue #227, fix in PR #236).
  - `rvisor-infra-edge::replicated_egress_and_live_api::replicated_port_block_raft_failover_move_eviction_tenant_reserved_and_spoof_drop` intermittently failed on `Linux (arm64)` CI (`left: 0, right: 3` reclaimed blocks under load).
  - When a control-only PR fails CI on either of those tests, inspect `gh run view <id> --log-failed` before changing code and rerun failed jobs (`gh run rerun <id> --failed`).
- **Transient GitHub GraphQL HTTP 504 during `gh pr checks --watch` and `gh pr merge --delete-branch` with worktrees:**
  - `gh pr checks --watch` periodically drops with HTTP 504; wrap it in a retry loop that exits on `\bfail\b` instead of treating a 504 as a CI failure.
  - `gh pr merge <N> --merge --delete-branch` merges on GitHub and deletes the remote branch, then exits 1 locally if a git worktree still has that branch checked out. Always run `git worktree remove <path>` before `git branch -d <branch>`.
- **Host / environment limits on this x86-64 WSL2 machine:**
  - Shared-host CPU load spikes under WSL2 widen benchmark trial spreads (e.g. Trial 3 of `rvisor-infra-api` Arm 5 dropped ~15–20% during sibling agents' cargo builds). Always run 3 back-to-back trials at one clean commit SHA and report the full spread transparently.
  - Virtualized `ext4` `fdatasync` and single-host loopback do not reflect bare-metal NVMe `fdatasync` or real multi-host RTTs; arm64 tests (`acceptance_r8`, `acceptance_i1`) cannot run locally on x86-64 (rely on `Linux (arm64)` CI or rented arm64 Linux under Issue #229).
  - `rvisor_protocol::HashAlgorithm` currently has ONLY `HashAlgorithm::Sha256Leaf` (not `Blake3`); `JobCreateRequest` `blob_tag` must use `BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index)` to pass `ShardLog` validation.
  - `Cargo.lock` churns frequently across 9 active swaths; check `git merge-tree --write-tree origin/main HEAD` before pushing or merging any PR that adds a workspace dependency.
- **Recurring adversarial review defect classes caught on control PRs (check EVERY new PR against this list):**
  1. **Clock-domain confusion (monotonic `Instant` vs Unix wall-clock ms):** Caught on PR #181 (treating monotonic `drain_until_ms` remaining ms as Unix epoch ms clamped drains to 365 days) and PR #176 doc comments. Rule: leases, fence margins, drain deadlines, and hysteresis windows are ALWAYS monotonic `Instant` / remaining ms; never mix with `SystemTime`.
  2. **Auth-channel smuggling, open-mode privilege elevation, & fail-open errors:** Caught on PR #224 (simultaneous `ctx.auth_token` + `"authorization"` metadata, open-mode returning `AuthIdentity::Admin` instead of `Unauthenticated`, missing `is_ascii_graphic()` token check), PR #197 (cross-tenant `ReplicaPool.service_id` hijack, unbounded rate-limiter map), and PR #219 (`BlobSpecValidator` failing open on non-`NotFound` `BlobError`s and doing unbounded full-blob reads instead of O(1) <=20B `head`+`get_range`).
  3. **Idempotent retry ABA & stale-term TOCTOU:** Caught on PR #224 (stale dedup retry overwriting a rebound/deleted alias), PR #196 (`MarkCloudTerminated` racing a worker rejoin without atomic `expected_lease_term` inside the Raft command), PR #159 (inbound `--listen` peer lease hijack, serial blocking self-fence, `LocalSnapshotBackend` poisoning EWMA), and PR #219 (`run_pass_scheduler` missing `!state.shutdown`/`!lease_expired` and caller `correlation_id` colliding with `snapshot_id`).
  4. **Event-loop / read-loop head-of-line blocking:** Caught on PR #224 (`TerminateSandbox` blocking `rvrpc-srv-conn`'s inline `mio` loop -> fixed by moving to `is_streaming` / `handle_stream`), PR #159 (blocking snapshot / `RenewLease` on worker read loop), and PR #219 (`SpecValidatorHook` synchronous on `run_connection_loop` -> bounded to O(1) <=20B read-only local check).
  5. **Subscribe-before-snapshot resurrection & missed `RenewLease` updates:** Caught on PR #181 (`MembershipWorkerBridge` must subscribe to `EventHub` before reading the snapshot and seed tombstones, and must periodically sync linearizable renewals because `EventHub` only broadcasts state transitions, not every `RenewLease`).
  6. **Wire `N`/`N-1` compatibility & read-only mounts:** Caught on PR #159 (`JoinRequest` MUST stay v1-framed so real v1 peers accept it) and PR #219 (default worker spec validator must NOT call `LocalDirStore::open` / `mkdir` post-join on read-only blob mounts).
  7. **Protocol exhaustiveness (`JobKind` / `JobTier`):** Never add a wildcard `_ =>` arm on `JobKind` or `JobTier` in scheduler/API/worker; any accepted `JobKind` that workers do not yet execute MUST be explicitly refused by name with a test (Orchestrator note on Issue #161 / PR #209).

---

## Asked of others

### Waiting on other swaths

- **`kernel` + `platform` (PR #217, Issue #172, Issue #210):** Merge x86-64 Gate G1 (`acceptance_r8` + `acceptance_i1`) and M3 `rvisor-warden-snapshot` hardening (PR #236 / #237) so `rvisor-worker` can run real x86-64 cold-boot, clone, restore, and snapshot workloads end-to-end through the control plane against `runsc` (Next Steps 1 and 2).
- **`network` (Issue #105, Issue #212, PR #235):** Confirm whether `GET /v1/internal/ingress/service-auth?tenant_id=<u64>&service_id=<id>` (salted SHA-256 verifier snapshot versioned by `auth_version`) or embedding auth metadata inside `GET /v1/ingress/lookup` is preferred for `ServiceRouter` pre-wake bearer verification (asked in our Issue #105 comment).
- **`storage` (Issue #161, PR #232, PR #234):** Merge `ImageBuildExecutor` (PR #232) and durable `FamilyRegistry` HTTP/daemon API (PR #234) to unblock Next Steps 7 (`JobKind::ImageBuild` execution) and 8 (`SnapshotCommittedHook` -> `FamilyRegistry` wiring).
- **`devex` (Issue #216, PR #231):** Mirror the `rvisor-protocol` compute-primitives discriminants (`JobKind::{Function = 2, Workflow = 3}`, `JobTier::Batch = 2`, `batch_start_deadline_unix_ms`, `CronTriggerRecord`) into `rvisor-sdk`, `rvisor`, `rvisor-rpc`, and `python/` once Next Step 5 lands, and keep `rvisor-bench` / `e2e/run_e2e.py` aligned.
- **`data` (Issue #113):** Confirm when `rvisor-infra-data` wants `JobRuntime::Bare = 1` promoted via `[contract]` PR (Next Step 9) so `rvisor-worker` can supervise `rvisor-infra-data` binaries as admin-only `bare` jobs.

### Waiting on the project owner / orchestrator

- **Service public suffix domain registration (Issue #210):** Dedicated production domain separate from the API/console domain for `<single-label>.<service-domain>` wildcard routing (does not block local stack or tests, which take `service_domain` via config).
- **Owner policy calls (M8 / M11):**
  - M8: Whether stored snapshots promise forever-forward compatibility through chained upgrade steps vs a bounded release window, and add-then-switch vs roll-forward-only schema activation.
  - M11: Confirm evacuation semantics for non-checkpointable GPU sandboxes (terminate at deadline with `maintenance` notice) and cloud-owned public addresses (relay until deadline then reset).
- **Orchestrator merges:** Review & merge this roadmap PR (#246), and later the `[contract]` PRs in Next Steps 5 and 9 once opened.

### Rented hardware to request (Issue #229)

No hardware request has been filed for `control` yet; once Next Steps 1–2 are in place, file a `[to:orchestrator]` hardware request under Issue #229 for:

1. **3-node real-NVMe multi-host Raft & membership replication run (15–20 minutes total):**
   - **Shape:** 3 small Linux machines (`x86_64`, 4 vCPUs each, real NVMe disk, private VPC networking between all 3; no KVM or GPU needed).
   - **Why:** All C1 `rvisor-infra-log` and C0 `rvisor-infra-membership` Raft benchmarks on `main` ran on 1 WSL2 host over loopback + virtualized `ext4`. Real NVMe `fdatasync` + real multi-host RTT will verify >1M creates/s across shards, 3-node leader-kill failover, and 1-RTT join/cloud-termination latency without loopback bias.
   - **Pre-req before requesting:** Add env-driven remote peer address support (e.g. `RVISOR_RAFT_PEERS` / `RVISOR_NODE_ID` / `RVISOR_DATA_DIR`) to `crates/rvisor-infra-log/examples/bench_raft.rs` and `crates/rvisor-infra-membership/benches/membership_perf.rs` (currently single-process loopback) so one command per node runs from a clean checkout of `main` with zero hardcoded addresses.
2. **Native Linux bare-metal `x86_64` and `arm64` KVM host (once quota granted, 15 minutes, shared with `devex`/`kernel`/`platform`):**
   - **Why:** Re-measure `rvisor-worker` `WardenPool` (`cargo bench -p rvisor-worker --bench warden_pool`) and full control-plane create-to-exec / clone-from-template latency with real `rvisor-warden` against `runsc` in the same run (eliminating WSL2 nested-KVM and virtualized disk noise).
3. **Native Linux NVIDIA GPU host (once quota granted, shared with `gpu` Issue #134):**
   - **Why:** Verify M10 D6 (`rvisor-worker` real GPU/MIG inventory, device cgroups, `GpuScrubManager`) and D9 (mixed-GPU shape-class scheduling).
