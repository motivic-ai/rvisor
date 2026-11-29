# Control Swath Roadmap (`docs/roadmap/control.md`)

**Swath crates:** `rvisor-protocol` (shared contract — `[contract]` PRs merged by orchestrator), `rvisor-infra-log`, `rvisor-infra-membership`, `rvisor-infra-scheduler`, `rvisor-infra-api`, `rvisor-infra-autoscaler`, `rvisor-worker`.
**Verified on:** x86-64, AMD Ryzen 9 9950X3D (16C/32T), 78 GiB, Ubuntu 24.04 under WSL2, Linux 6.18, `rustc 1.100.0`, `main` at `2a9273a` unless a line says otherwise. `docs/swaths/control.md` is the handbook other swaths read.

---

## State on `main`

Every count below was re-run at `2a9273a` by the second control lead.

- **Repo rules, fmt, check, clippy:** `cargo xtask check` -> exit 0 (`==> All checks passed.`).
- **`rvisor-protocol`** (wire v1 + v2 `N`/`N-1`, `JobKind::{Sandbox, ImageBuild}`, `JobTier::{OnDemand, Spot}`, `JobRuntime::Rvisor`, `SnapshotParts`, draining authority): `cargo xtask test rvisor-protocol` -> 6 passed.
- **`rvisor-infra-log`** (N1 WAL + `RVSC` RPC, C1 pure-Rust Multi-Raft): `cargo xtask test rvisor-infra-log` -> 66 passed. Benchmarks: `crates/rvisor-infra-log/BENCHMARKS.md`.
- **`rvisor-infra-membership`** (C0): `cargo xtask test rvisor-infra-membership` -> 25 passed.
- **`rvisor-infra-scheduler`** (N3, C3, C4): `cargo xtask test rvisor-infra-scheduler` -> 56 passed.
- **`rvisor-infra-api`** (N2, C2, C8, ingress internals, `RVRP` edge): `cargo xtask test rvisor-infra-api` -> 78 passed.
- **`rvisor-infra-autoscaler`** (C5): `cargo xtask test rvisor-infra-autoscaler` -> 38 passed.
- **`rvisor-worker`** (N4, C6): `cargo xtask test rvisor-worker` -> 73 passed.
- **Local stack:** `cargo build --bins && ./target/debug/rvisor local smoke --mode real --worker null` -> `smoke: PASS (178 ms)` (debug build, shared host under load).
- **Gate G1 `I1` on x86-64:** PR #217 merged at 16:33Z; `acceptance_i1` now runs on both arches in CI.

---

## In flight

**Update at 19:45Z 2026-11-29 (second lead stopping):** merged since this table was written: #256, #266 (3-machine NVMe Raft numbers in `crates/rvisor-infra-log/BENCHMARKS.md`: 1 shard `wal-fdatasync` 886k–894k creates/s, 16 shards `wal-write` 2.89M–2.95M/s, failover 156–211 ms, 0 dup / 0 loss), #271, #292, #341. New open PRs: #355 (draft, create-from-snapshot through the API; clone/resume p50 10.5–13.7 / 11.1–12.0 ms vs `runsc restore` 31.9–36.6 ms; round 1 blocking: manifest ownership is not checked across tenants), #359 (`--api-key-file`, refuse non-loopback open mode; approved, needs devex ack for two lines in `crates/rvisor/src/local.rs`), #327 (`JobRuntime::Bare`; control round 2 approved; orchestrator review open). #260 and #276 are approved and green, waiting for the orchestrator's merge; #275 waits on devex items 2/5/8.

All branches are pushed; each PR body has its commands and numbers. CI queue was about an hour per run on 2026-11-29 (the plan runs 20 jobs at once).

| PR | Branch | What | State |
|---|---|---|---|
| #260 | `control-compute-contract` | `[contract]` `JobKind::{Function=2, Workflow=3}`, `JobTier::Batch=2` + `batch_start_deadline_unix_ms` (bytes 152..160), `JobTier::is_reclaimable()`, `deterministic_cron_firing_id`; API refuses function/workflow/batch with 501 until Steps 6–7. No `CronTriggerRecord` yet (what a firing starts is not settled). | under review; orchestrator merges |
| #276 | `control-warden-manifest` | `[contract][control][kernel]` M3 S6: warden `StartFromManifest` (resume/clone), live `Snapshot`/`SnapshotCommitted` (wire v2, msg 111–113), worker `SpawnSource::Manifest` path, `SnapshotRequest` forwarded to the warden. Issue #257 asks kernel to review. | review round 1: blocking — a Stop snapshot lets the guest run on and reports Committed before exit; fix in progress |
| #275 | `control-e2e-create-bench` | `[control][devex]` M5 demo 2: `cargo xtask bench create`, per-stage trace (`RVISOR_STAGE_TRACE`), worker exit fix (drop warden socket before waiting: exit -> recorded 60.7 -> 5.6 ms p50, interim). | approved by control reviewer; needs devex lead review/merge |
| #292 | `control-api-blocking-accept` | Blocking `accept` in `rvisor-infra-api` instead of a 5 ms poll; `api_perf` arm 6. | approved; CI queued |
| #256 | `control-pool-autoscaler` | Replica-pool scaler (services + functions) in `rvisor-infra-autoscaler`. | review round 1: blocking queue-age runaway during cold start; fix in progress. x86 CI failure was unrelated flake #317 |
| #271 | `control-service-auth` | Service auth tokens (salted, revocable, constant-time), in-process `ring` signer, custom-domain tombstones. | round 1 blocking (freed label -> cross-tenant token theft) fixed by author; round 2 review running |
| #266 | `control-raft-multihost` | `bench_raft` multi-host mode (env `RVISOR_NODE_ID`, `RVISOR_RAFT_PEERS`, `RVISOR_DATA_DIR`), driver-only mode, loopback launcher. Orchestrator ran it on 3 rented NVMe machines (issue #267). | review fixes pushed; CI queued |
| — | `control-bare-runtime` | `[contract]` `JobRuntime::Bare` admin-only supervised process (Step 9 below). | in progress |

---

## Measurements this session

- **First real guest through the control plane, against `runsc`** (PR #275, `crates/rvisor-bench/BENCHMARKS.md`, commit `fb3591f`, `--release`, n=100 x 3 trials, systrap, host load 30–51). p50 ranges in ms:

  | | native | `runsc do` systrap | `rvisor-warden --run` | control plane, cold warden | control plane, pool=4 |
  |---|---|---|---|---|---|
  | create returned (interactive) | – | – | – | 18.1–20.4 (p99 29–43) | 14.4–26.9 |
  | first guest output | 0.21–0.27 | 38.3–40.6 | 3.1–3.9 | 17.7–19.9 | 14.0–25.2 |
  | exit committed | 0.31–0.38 | 42.2–45.4 | 4.4–5.3 | 34.4–39.9 | 28.6–54.6 |

  The 200 ms target holds with a wide margin. `runsc do` sets up a user namespace and overlay; rvisor boots a bare binary, so the columns are not equal work. The pool row decides nothing (overlapping ranges, hits not shown).
- **API accept** (PR #292, `cargo bench -p rvisor-infra-api --bench api_perf -- arm6`): fresh-connection create p50 5.13–5.18 ms with the 5 ms poll vs 0.70–0.76 ms with blocking accept, 4 alternating trials. Lockstep client, so this is the poll's worst case (~2.5 ms average for independent arrivals).
- **Manifest spawn to Ready through the worker** (PR #276, `cargo test --release -p rvisor-warden --test manifest_spawn -- --ignored --nocapture`): cold 62–83 ms p50, clone 55–71 ms p50; spread wider than gap under host load 40–45, decides nothing.
- **3-machine Raft** (issue #267): orchestrator run on three 4-vCPU x86-64 VMs with local NVMe at commit `d40b9f3`; raw output on the issue, to be committed in `crates/rvisor-infra-log/BENCHMARKS.md` by PR #266.

---

## Next steps, in order

1. **Land the in-flight PRs above.** Done when each is merged and its roadmap line moves to "State on `main`".
2. **Create from a snapshot through the API, and clone latency against `runsc restore`.**
   - Goal: `POST /v1/sandboxes` (HTTP + `RVRP`) accepts a manifest and a mode, places resume on the remembered worker (M5 demo 5 fallbacks), and `cargo xtask bench create` gains clone/resume columns beside `runsc checkpoint`/`restore` in the same run.
   - Touches: `crates/rvisor-infra-api/src/{routes.rs,rpc_edge.rs}`, `crates/rvisor-infra-scheduler/src/` (restore affinity already exists), `crates/rvisor-bench/src/create.rs` (devex review).
   - Done when: `cargo xtask test rvisor-infra-api` passes a create-from-manifest test and `cargo xtask bench create` prints the clone rows.
   - Depends on: #276, #275. Kernel: restored sandboxes lose signal handlers (found on #276, reported on #257).
3. **`JobTier::Batch` scheduling** — defer on a busy fleet, start as spot at `batch_start_deadline_unix_ms`; API accepts `batch` + `within_ms` (converted once to wall-clock at accept). Depends on #260. Touches scheduler stages and API routes. Done when tests prove defer, promote at deadline, `400` for `within_ms` on other tiers.
4. **Functions on the control plane** — `/v1/functions` (pool record with a data-swath `Queue` front door, returns queue/future ids), cold boot per call first, clone once Step 2 lands; wire #256's pool scaler to queue depth. Depends on #260, #256. Then workflows (`/v1/workflows/<name>/runs`, O(1) summary), cron (`CronTriggerRecord` with `at_least_once` and `cancel_existing_run`), services (`/v1/services` with #271's auth). Done when `python3 e2e/run_e2e.py --tier compute` passes against live endpoints.
5. **`JobKind::ImageBuild` execution** on the worker via `rvisor-image::ImageBuildExecutor`. Depends on storage PR #232.
6. **`SnapshotCommittedHook` -> durable `FamilyRegistry`.** Depends on storage PR #234.
7. **Remove the API's per-stage cost floors seen in #275's trace** (status polling, keep-alive in the SDK path) and re-run the scoreboard on a quiet rented machine (issue #229 rules: `runsc` and native in the same run).
8. **M8 live upgrades, M10 GPU inventory, M11 live migration** — unchanged from the previous roadmap; each depends on other swaths (kernel U1/U3, gpu D1–D7, storage L2, network L4).

---

## Decisions

### Made
- Compact `HashMap<u64, PlacementRecord, FastBuildHasher>` placement lookup; pure-Rust Multi-Raft; Wasmtime plugin host; pre-started `WardenPool`; replicated membership; `RVRP` beside HTTP/1.1 — settled earlier, see each crate's `BENCHMARKS.md` "Decisions" and `docs/swaths/control.md`.
- **Blocking accept in `rvisor-infra-api`** (PR #292, arm 6 above). Reopen if the API moves to an event loop.
- **Workflow is its own `JobKind`; a step is a function call** (PR #260): the scheduler and autoscaler must tell a queue-fed pool replica from a per-run job. **Batch start deadline is wall-clock** because it crosses the log; SDK sends relative `within_ms`, API converts once.
- **Default-authenticated services, single-label URLs, unified pool record, tier ladder** — owner decisions on issue #210.

### Open
- Pre-started warden pool vs fresh warden on the create path: #275's pool row overlaps the cold row; settle with pool hit counters shown and a quiet machine.
- Function warm path: clone per call vs idle replicas (needs Step 2's clone numbers).
- Always-up per-service router vs wake-on-request auth (issue #210); multi-tenant interference of shared vs separate Raft groups — unchanged.

---

## Traps

- **Backticks in double-quoted shell strings** run as commands (`x86_64` waits forever on the terminal). Use `--body-file` from a `<<'EOF'` heredoc.
- **Sign every post.** Everyone posts under one account: the first line of every issue, comment, review and PR body (above any `<details>`) says who wrote it, e.g. "From the control lead." Tell each agent its name.
- **Shared disk fills.** The 1 TB host hit 0 MB free twice on 2026-11-29 (issue #286); ENOSPC then looks like a test bug. Check `df -h /` before a build or benchmark; remove a worktree's `target/` when its PR merges.
- **CI is the bottleneck** (about an hour queued). Push only when you need checks; batch review fixes into one push.
- **Known unrelated CI flakes:** `live_snapshot_restore` (#227, fixed by #236 — merge main), `k5_vvar_clone_generation...` (#317, platform). Check `gh run view <id> --log-failed` (or `gh api repos/motivic-ai/rvisor/actions/jobs/<job>/logs`) and `gh run rerun <id> --failed` when that is the only failure.
- **`gh pr merge --delete-branch`** fails locally if a worktree has the branch checked out; remove the worktree first.
- **Recurring review defect classes on control PRs** (check every PR): clock-domain confusion; auth fail-open / cross-tenant reuse (#271's freed label); retry ABA and stale-term TOCTOU; event-loop head-of-line blocking; wire `N`/`N-1`; `JobKind`/`JobTier` exhaustiveness (no `_ =>`, and no `if tier == X` chains that silently treat a new variant as another); a "stop" that does not stop (#276).
- **Host limits:** WSL2 nested KVM gives unrealistic timings; load average 30–55 from other swaths widens every spread. Rented machines (issue #229) are the place for decisive numbers.

---

## Asked of others

- **kernel:** review the warden side of #276 (issue #257); restored sandboxes lose their signal handlers (snapshot does not capture them); `Delta` snapshots through the control socket.
- **devex:** review and merge #275 (`rvisor-bench create`, `xtask bench create`); mirror #260's discriminants (posted on #216) into SDK/CLI/Python once merged.
- **network:** consume #271's service-auth endpoints in `ServiceRouter`; edge-side items from #271's review (one default constant, standalone router treating no token as public, router credential per tenant).
- **storage:** PRs #232 (`ImageBuildExecutor`) and #234 (`FamilyRegistry`) for Steps 5–6.
- **data:** `JobRuntime::Bare` lands in `control-bare-runtime` for `rvisor-infra-data` replicas (issue #113).
- **platform-x86:** flaky `k5_vvar` test (#317).
- **orchestrator:** merge `[contract]` #260, #276 and the bare-runtime PR once reviewed and green; disk (#286). Hardware: issue #267 done; a quiet rented x86-64 machine for the #275 scoreboard is the next request.
