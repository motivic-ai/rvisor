# Control Swath Roadmap (`docs/roadmap/control.md`)

**Swath crates:** `rvisor-protocol` (shared contract: `[contract]` PRs, merged by the orchestrator), `rvisor-infra-log`, `rvisor-infra-membership`, `rvisor-infra-scheduler`, `rvisor-infra-api`, `rvisor-infra-autoscaler`, `rvisor-worker`.
**Verified on:** x86-64, AMD Ryzen 9 9950X3D (16C/32T), 78 GiB, Ubuntu 24.04 under WSL2, Linux 6.18, `rustc 1.100.0`, `main` at `9726fcb3` unless a line says otherwise. `docs/swaths/control.md` is the handbook other swaths read.

The project's target is issue #356: `rvisor shell`, an interactive shell in a stock Ubuntu image, in an ephemeral sandbox, started from a second machine. Control's part of it is first in "Next steps".

---

## State on `main`

Every baseline count below was re-run at `e243abb` (debug build, host load average 20–30); subsequently merged control PRs are listed underneath.

- **Repo rules, fmt, check, clippy:** `cargo xtask check` -> exit 0 (`==> All checks passed.`).
- **`rvisor-protocol`** (wire v1 + v2 + v3 `N`/`N-1`, `JobKind::{Sandbox, ImageBuild, Function, Workflow}`, `JobTier::{OnDemand, Spot, Batch}`, `JobRuntime::{Rvisor, Bare}`, `SnapshotParts`, warden `StartFromManifest` / `Snapshot` / `SnapshotCommitted`): `cargo xtask test rvisor-protocol` -> 6 passed at `e243abb`.
- **`rvisor-infra-log`** (N1 WAL + `RVSC` RPC, C1 pure-Rust Multi-Raft, `bench_raft` multi-host mode): `cargo xtask test rvisor-infra-log` -> 66 passed at `e243abb`. Benchmarks: `crates/rvisor-infra-log/BENCHMARKS.md`.
- **`rvisor-infra-membership`** (C0): `cargo xtask test rvisor-infra-membership` -> 25 passed at `e243abb`.
- **`rvisor-infra-scheduler`** (N3, C3, C4, `JobTier::Batch` deferral & 50% headroom): `cargo xtask test rvisor-infra-scheduler` -> 56 passed at `e243abb`.
- **`rvisor-infra-api`** (N2, C2, C8, ingress internals, service auth tokens and the in-process `ring` signer, `RVRP` edge, blocking accept, `--api-key-file`, `--enable-batch-tier`): `cargo xtask test rvisor-infra-api` -> 91 passed at `e243abb`.
- **`rvisor-infra-autoscaler`** (C5, replica-pool scaler for services and functions): `cargo xtask test rvisor-infra-autoscaler` -> 56 passed at `e243abb`.
- **`rvisor-worker`** (N4, C6, manifest spawn, `SnapshotRequest` forwarded to the warden, `--inherit-warden-stdout`, per-stage trace `RVISOR_STAGE_TRACE`, `JobRuntime::Bare`, event-driven lease-renewal test): `cargo xtask test rvisor-worker` -> 75 passed at `e243abb`.
- **End-to-end create scoreboard:** `cargo xtask bench create` (`crates/rvisor-bench/BENCHMARKS.md`): native, `runsc do`, `rvisor-warden --run`, and the control plane with a cold and a pooled warden, in one run.
- **Gate G1 `I1` on x86-64 and arm64** runs in CI.

Merged since the first version of this file: #428 (`JobTier::Batch` deferral, 50% fleet headroom, promotion at deadline, API `within_ms` behind `--enable-batch-tier`), #458 (event-driven worker lease-renewal test, #387), #260 (`JobKind::{Function, Workflow}`, `JobTier::Batch`, the cron firing id), #327 (`JobRuntime::Bare`, wire version 3 with `DEFAULT_FRAME_VERSION` 2, inbound peers on the worker's `--listen` can no longer move its leader term), #359 (`--api-key-file`; no open listener off loopback). Before that: #256 (pool autoscaler), #266 (`bench_raft` multi-host, 3-machine numbers), #271 (service auth), #275 (create scoreboard, stage trace, worker exit fix), #276 (warden manifest start and live snapshot through the worker), #292 (blocking accept), #341 (pool-scaler gap fix), #389 (one-line fix after #275 and #276 met on `main`).

---

## In flight

State at 03:06Z on 2026-11-30.

### Queued in merge queue / ready for orchestrator queue

| PR | Branch | What | State |
|---|---|---|---|
| #432 | `control-lease-renew` | `[control]` issue #393: scheduler answers `LeaseRenewRequest` so real workers keep their lease past 25 s. | **In merge queue** (`CLEAN`, both CI legs green). |
| #434 | `control-raft-followups` | `[control]` issue #301 / #480: `RaftError::OutcomeUnknown`, heartbeat replies off the fsync path, opt-in leader lease, `rvisor-infra-volume` / `rvisor-infra-data` arms acked by storage, data, and network. | **In merge queue** (`CLEAN`, both CI legs green). |
| #355 | `control-api-clone` | `[contract][control][devex]` snapshot, resume, and clone through the API (`RVRP` methods 6/7), manifest owner records in the log, clone/resume rows in `cargo xtask bench create`; follow-ups are #400–#403. | **In merge queue** (`CLEAN`, both CI legs green, reviewed by control lead). |
| #575 | `control-scoped-router-token` | `[control]` Closes #433: per-`(tenant_id, service_id)` scoped router credentials (`/v1/internal/services/<id>/router-tokens`), scoped ingress routes, RVRP open-mode rejection, auto-revocation on service delete. | **In merge queue** (`CLEAN`, both CI legs green, independently approved). |
| #409 | `control-create-spec` | `[storage][control]` `POST /v1/sandboxes` accepts `image`, `argv`, `env`, `tty`, writes `ColdBootSpec` (`--blob-dir`, `--image-alias`); `ColdBootSpec::tty`. | **In merge queue** (`CLEAN`, both CI legs green, approved by control reviewer & storage lead). |
| #603 | `control-bare-followups` | `[control]` Part of #420 (items 1 & 3): `HostedJob.runtime` forces `PreemptionOutcome::Terminate` for `JobRuntime::Bare` on drain; `runtime` (`"rvisor"` / `"bare"`) exposed on create, `GET /v1/sandboxes/<id>`, and `GET /v1/sandboxes`. | **In merge queue** (`CLEAN`, both CI legs green, approved by control lead). |
| #588 | `control-batch-deadline` | `[control]` Fix #428 batch `deadline_unix_ms`: default `JobTier::Batch` `deadline_unix_ms` to `batch_start_deadline_unix_ms + 300 s`, reject explicit `< batch_start_deadline_unix_ms` with `400`. | **In merge queue** (`CLEAN`, both CI legs green, approved by control lead). |
| #611 | `control-functions` | `[control]` Part of #538: `QueueSignalPoller` in `rvisor-infra-autoscaler` polls real `rvisor-infra-data` `Opcode::QueueStatsV2` (leader-only, no `FLAG_STALE_OK`) into `PoolLoad::Function` / `PoolSignals` / `PoolAutoscaler` with real data-server integration tests. | **In merge queue** (`CLEAN`, both CI legs green, approved by control lead). |
| #396 | `control-console` | `[contract][control]` console for issue #356: worker stdin/stdout pipes + 1 MiB ring, `GET /v1/sandboxes/<id>/attach` (`rvisor-console/1`) & `/output`, peer MAC (`--peer-key-file`), quiet-session heartbeats, `503` busy/restart handling. | Approved by orchestrator's reviewer and control lead; both PR checks green (`CLEAN`). Ejected from merge queue solely by unrelated arm64 systrap fd-count flake (#544/#553, fixed by #567); orchestrator notified to re-queue. |

### Open PRs — reviewed & approved, awaiting CI or base merge

| PR | Branch | What | State |
|---|---|---|---|
| #569 | `control-cpu-fingerprint` | `[control]` Part of #519: arm64 `HostProbe::cpu_fingerprint` hashes `rvisor_kernel_arch::arm64::features::host_cpu_features().guest_view()` (exhaustive destructuring, LE encoding, unit + live arm64 tests). | Approved by control lead; x86_64 green, awaiting arm64 rerun (unrelated kernel futex timeout). |
| #462 | `control-empty-spec` | `[control]` issues #338 item 1 and #393 finding 2: placed jobs always reach a terminal record; terminate of a placed job ends in an exit record. | Approved once re-merged onto `main` after #432 lands (arm departure sweep in `retire_worker_session`). |

### Reviewed & locally green branches — ready to open PRs once base merges

| Branch | Base | What | Verification |
|---|---|---|---|
| `control-raft-transfer` (`5681bb9a`) | #434 | `[control]` Closes #426: Raft §3.10 `RaftNode::transfer_leadership`, `TimeoutNow` (tag 9), `MSG_FORCE_REQUEST_VOTE` (tag 10), `lease_revoked_for_term` Lease Safety guard across aborted transfers, 40-seed DST + delayed-`TimeoutNow`-after-abort regression test + 3-node TCP cluster test. | Independently **Approved** (`cargo xtask check` exit 0; `rvisor-infra-log` 83 passed). |
| `control-console-resize` (`22383e46`) | #396 | `[contract][control]` #356 / #391: `WardenControlMessage::ConsoleResize { rows, cols }` (tag 114, v3-gated), lock-free `AtomicU32` slot on `SandboxControl` flushed post-`HelloAck`, forwarded through `rvisor-warden-control` to `rvisor-warden` no-op hook for kernel #422. | Reviewed by control lead (`cargo xtask check` exit 0; `rvisor-protocol` 16 passed; full `rvisor-worker` suite passed including 20 console tests; `rvisor-warden console_through_worker` 1 passed). |
| `control-worker-seam-cgroup` (`c6e29401`) | #396 | `[control]` Closes #464, provides seam for #469 & #331: `JobLifecycleHook` (`after_spawn(&JobSpawnContext)` before `Start*`, idempotent LIFO `on_exit_committed(job_id, attempt, epoch)` on every exit/failure/fence/restart path) + `#![forbid(unsafe_code)]` `CgroupV2Hook` (`pids.max`, `memory.max`, `cpu.max`, `cgroup.kill`, delegated root auto-detection + self-evacuation, strict `--cgroup-root`, ABA-free dir naming). | Independently **Approved** (`cargo xtask check` exit 0; `rvisor-worker --lib` 59 passed; `job_lifecycle_and_cgroup` 13 passed; real Linux 6.18 delegated cgroup v2 live fork-bomb/`cgroup.kill` test passed in 0.45 s with zero env vars). |
| `control-console-followups` (`30ab1123`) | #396 | `[control]` Closes #539, #540, #541, #542: Linux `RLIMIT_NOFILE` soft->hard lift via `rustix` (zero `unsafe`), no `Console`/pipes for `JobRuntime::Bare`, epoch-fenced `kill_on_close` (safe across job moves), and per-tenant fair `ExitedConsoleCache`. | Reviewed by control lead (`cargo xtask check` exit 0; `rvisor-worker --lib` 54 passed; `rvisor-worker console` 19 passed; `rvisor-infra-api console` 10 passed). |

Reviewed for another swath: network's #486 (`[network][control]`, worker switch & NIC hand-over) remains a draft rebased onto #265; ready for control re-review when network marks it ready.

---

## Measurements

All on the one x86-64 WSL2 host above unless a line says otherwise; ranges are over trials. Raw output and commands are in the named `BENCHMARKS.md`.

- **First real guest through the control plane, against `runsc`** (`cargo xtask bench create`, `crates/rvisor-bench/BENCHMARKS.md`, commit `6d1d506`, `--release`, n=100 x 3 trials, systrap, load average 29–40): cold create returned p50 16.7–20.3 ms, p99 26–37 ms, against a 200 ms target; `runsc do` first output 38.4–49.7 ms; `rvisor-warden --run` first output 3–4 ms. `runsc do` sets up a user namespace and an overlay and rvisor boots a bare binary, so the columns are not equal work. The pooled-warden column overlaps the cold one and decides nothing.
- **API accept** (`cargo bench -p rvisor-infra-api --bench api_perf -- arm6`): fresh-connection create p50 5.13–5.18 ms with a 5 ms accept poll, 0.70–0.76 ms with a blocking accept. Decided: blocking accept.
- **3-machine Raft** (issue #267, `crates/rvisor-infra-log/BENCHMARKS.md`; three rented 4-vCPU Xeon 8375C machines with local NVMe, run by the orchestrator): 1 shard `wal-fdatasync` 886k–894k creates/s; 16 shards `wal-write` 2.89M–2.95M creates/s; failover 156–211 ms; 0 duplicated, 0 lost.
- **Clone and resume through the control plane** (PR #355, in merge queue): p50 10.5–13.7 ms and 11.1–12.0 ms against `runsc restore` 31.9–36.6 ms; stop 38.7–39.6 ms against `runsc checkpoint` 12–14 ms. The stop needs a per-stage breakdown before anything is concluded from it.
- **Manifest spawn to Ready through the worker** (`cargo test --release -p rvisor-warden --test manifest_spawn -- --ignored --nocapture`): cold 62–83 ms p50, clone 55–71 ms p50 under load average 40–45; the spread is wider than the gap, nothing decided.

Not measured on a quiet machine: everything except the 3-machine Raft row. The create scoreboard should be re-run on a rented x86-64 machine (issue #229) with `runsc` and native in the same run before its numbers are quoted outside this file.

---

## Next steps, in order

1. **Control's part of `rvisor shell` (issue #356).**
   - Land #396 (`control-console`), #409 (`control-create-spec`), and #432 (`control-lease-renew`).
   - Open and land `[contract][control]` `control-console-resize` (`WardenControlMessage::ConsoleResize`) once #396 lands, plus `control-console-followups` (#539–#542).
   - Waits on others: kernel's pty (#422) keyed on `ColdBootSpec::tty` and `ConsoleResize` (#391); storage + kernel #273 (image as `/`); devex's `rvisor shell` (#547, #380 in merge queue). Then one end-to-end test with the real warden and the Ubuntu fixture.
2. **Land the queued/open control PRs and stacked branches above.**
   - Enqueue #569 as soon as its arm64 rerun passes (`#432`, `#434`, `#355`, `#575`, `#409`, `#603`, `#588`, `#611` are already in the merge queue).
   - Re-merge #462 (`control-empty-spec`) onto `main` after #432 lands (arm departure sweep in `retire_worker_session`), then enqueue.
   - Open and land `control-raft-transfer` (#426) once #434 lands, and `control-worker-seam-cgroup` (#464, seam for #469 & #331) once #396 lands.
3. **Worker seam users & smaller worker/scheduler/log asks:**
   - Notify storage on #469 and gpu on #331 once `JobLifecycleHook` (`control-worker-seam-cgroup`) lands on `main`.
   - Authenticate `TerminateRequest` and `SnapshotRequest` on worker `--listen` via `#396`'s `peer_auth` MAC (#419, `[contract]` change).
   - Scheduler & worker placement reliability: #520 (reload/reconcile placed jobs on scheduler restart / journal-lost rejoin), #521 (expiring worker exclusion), #522 (tombstone early terminate before spawn push), #523 (retry scheduler-written exits), #513 (fleet-wide batch headroom across multiple shards), #400–#403 (resume precondition, shard capability gate, racing stop+terminate).
   - GPU classes in worker join (`FrameHeader::decode_worker` + `ConnectionReset` fallback), scheduler, membership, and autoscaler once PR #362 lands (#363 follow-up).
   - x86-64 half of #519 once `rvisor-kernel-arch::x86_64` exposes `CpuFeatures::guest_view()`.
   - Item 2 of #420 (`validate_runtime` rejecting non-`Terminate` `preemption_outcome` for bare records, `[contract]` rollout).
4. **Functions on the control plane** (Step 4; `QueueSignalPoller` for #538 is in PR #611):
   - `/v1/functions` pool record + data-service queue front door, wiring `QueueSignalPoller` into the live autoscaler loop; cold boot per call first, clone once #355 lands; then workflows, cron (`CronTriggerRecord`), and services (`/v1/services`).
5. **`JobKind::ImageBuild` execution** on the worker through `rvisor-image::ImageBuildExecutor` (storage PR #232), and `SnapshotCommittedHook` into the durable `FamilyRegistry` (storage PR #234).
6. **The create path's remaining floors** seen in the stage trace (status polling, keep-alive in the SDK path), and the scoreboard on a quiet rented machine.
7. **M8 live upgrades, M10 GPU inventory, M11 live migration**: each depends on other swaths (kernel U1/U3, gpu D1–D7, storage L2, network L4).

---

## Decisions

### Made
- Compact `HashMap<u64, PlacementRecord, FastBuildHasher>` placement lookup; pure-Rust Multi-Raft; Wasmtime plugin host; pre-started `WardenPool`; replicated membership; `RVRP` beside HTTP/1.1. See each crate's `BENCHMARKS.md` "Decisions" and `docs/swaths/control.md`.
- **Blocking accept in `rvisor-infra-api`** (measured above). Reopen if the API moves to an event loop.
- **Workflow is its own `JobKind`; a step is a function call** (PR #260). **Batch start deadline is wall-clock** because it crosses the log; the SDK sends a relative `within_ms` and the API converts once.
- **Default-authenticated services, single-label URLs, unified pool record, tier ladder**: owner decisions on issue #210.
- **Console for `rvisor shell`** (issue #356, 2026-11-29; interim until the relay is measured): the guest's console is the warden's stdin and stdout, held by the worker as two pipes; the client reaches it by HTTP Upgrade on the API with six frame types relayed unparsed through API and worker; the terminal bit is a field of the spec (`ColdBootSpec::tty`), never of the create record or the spawn push; the window size is a warden control message (`WardenControlMessage::ConsoleResize`, tag 114, v3-gated). Rejected: a host pty in the worker (`forbid(unsafe_code)` + double line discipline); `--tty` on the warden command line through the worker; a new `RVRP` method.
- **The shell is the sandbox's init.** No exec into a running sandbox for this target; the job ends when the shell exits, and `kill_on_close` on the attach ends it when the client goes away (epoch-fenced in `control-console-followups` so a moved job is not killed).
- **One per-job worker lifecycle seam (`JobLifecycleHook`)** keyed by `(JobId, attempt, PlacementEpoch)` instead of per-feature supervisor edits: `CgroupV2Hook` (#464) is the first user, with pager registration (#469) and gpuio broker (#331) plugging into the same trait.
- **Raft §3.10 leadership transfer Lease Safety** (`control-raft-transfer`, #426): once `TimeoutNow` is emitted in term `T`, `lease_revoked_for_term` stays `true` for the rest of term `T` even if the transfer aborts, so a delayed `TimeoutNow` cannot violate Lease Safety (reads fall back to `ReadIndex`).

### Open
- Pre-started warden pool against a fresh warden on the create path: the pooled column overlaps the cold one; settle on a quiet machine.
- Function warm path: clone per call against idle replicas (needs #355's clone numbers on `main`).
- A console that survives a worker restart: the pipes die with the worker process. The descriptor hand-over of M8 (U5) is the planned fix; a file- or FIFO-backed console is the alternative if it is needed sooner.
- Image ownership: any tenant that knows an image or spec digest can boot it. #355's review called the same thing blocking for snapshot manifests.
- Always-up per-service router against wake-on-request auth (issue #210); shared against separate Raft groups under multi-tenant load.

---

## Traps

- **Merge queue on `main`:** Enqueue green, reviewed PRs with `gh api -X PUT repos/motivic-ai/rvisor/pulls/<n>/merge-async` (no params; do not pass `-f merge_method=squash` or use `gh pr merge`). Never use `[skip ci]` on docs-only PRs.
- **A green PR can still break `main`.** Before queueing, merge current `main` or check `git merge-tree --write-tree origin/main <head>` and `cargo check --all-targets`.
- **Backticks in double-quoted shell strings** run as commands (`x86_64` waits for ever on the terminal). Use `--body-file` from a `<<'EOF'` heredoc.
- **Sign every post.** Everyone posts under one account: the first line of every issue, comment, review and PR body (above any `<details>`) says who wrote it, e.g. "From the control lead." Tell each agent its name.
- **Shared disk fills.** Check `df -h /` before a build or benchmark; remove a worktree when its PR merges.
- **CI is the bottleneck.** Push only when you need checks; batch review fixes into one push.
- **Known CI flake:** `systrap_arm64_lifecycle_zero_zombies_sigkill_and_64_rapid_cycles` in `rvisor-kernel-platform` on arm64 (#544/#553, fixed by #567 currently in the merge queue). `gh run view <id> --log-failed`, then `gh run rerun <id> --failed` when a known flake is the only failure.
- **`gh pr merge --delete-branch`** is refused on a merge-queued branch and fails locally if a worktree has the branch checked out; remove the worktree and delete the remote branch after merge.
- **Recurring review defect classes on control PRs:** clock-domain confusion; auth fail-open and cross-tenant reuse (#271's freed label, #355's manifest digest, #575's RVRP open mode); retry/epoch ABA and stale-term TOCTOU (#464's `(job_id, attempt, epoch)` cgroup teardown); Lease Safety across aborted leadership transfer (#426); Linux cgroup v2 no-internal-processes delegation rule; an unauthenticated inbound peer on the worker's `--listen` moving worker state (#327's leader-term ratchet); event-loop head-of-line blocking; wire `N`/`N-1`; `JobKind`/`JobTier`/`JobRuntime` exhaustiveness (no `_ =>`, no `if tier == X` chains); a "stop" that does not stop (#276); code that only compiles on Linux (#327; CI has no macOS).
- **Host limits:** WSL2 nested KVM gives unrealistic timings; load average 20–90 from other swaths widens every spread. Rented machines (issue #229) are the place for decisive numbers.

---

## Asked of others

- **kernel:** issue #391 (`ConsoleResize` wired to `RunningSandbox::resize_tty`, pty keyed on `ColdBootSpec::tty`, fd 2 / EOF); issue #338 item 2 (Ready before the guest's SIGTERM handler).
- **devex:** mirror #260's discriminants (#216) into the SDKs; `rvisor shell` against the attach route (#547, #380 in merge queue).
- **storage:** PR #409 (`ColdBootSpec::tty`) approved by storage; pager registration (#469) can plug directly into `JobLifecycleHook` once `control-worker-seam-cgroup` lands; PRs #232 (`ImageBuildExecutor`) and #234 (`FamilyRegistry`) for step 5.
- **network:** PR #486 (worker switch & NIC) ready for control re-review once network marks it ready; #433 scoped router tokens in PR #575 (in merge queue).
- **data:** `JobRuntime::Bare` (#327) on `main`; #301 Raft follow-ups in PR #434 (in merge queue); #538 `QueueStatsV2` poller in PR #611.
- **gpu:** PR #362 (`HostProbe` GPU slot classes) in merge queue; #331 gpuio broker plugs into `JobLifecycleHook` once `control-worker-seam-cgroup` lands.
- **orchestrator:** re-queue `[contract][control]` #396 (ejected only by #544/#553 flake); merge `[contract][control]` `control-console-resize` once #396 lands and it is opened. Hardware: a quiet rented x86-64 machine for `cargo xtask bench create` is the next request; not yet filed.
