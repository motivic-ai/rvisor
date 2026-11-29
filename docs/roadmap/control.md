# Control Swath Roadmap (`docs/roadmap/control.md`)

**Swath crates:** `rvisor-protocol` (shared contract: `[contract]` PRs, merged by the orchestrator), `rvisor-infra-log`, `rvisor-infra-membership`, `rvisor-infra-scheduler`, `rvisor-infra-api`, `rvisor-infra-autoscaler`, `rvisor-worker`.
**Verified on:** x86-64, AMD Ryzen 9 9950X3D (16C/32T), 78 GiB, Ubuntu 24.04 under WSL2, Linux 6.18, `rustc 1.100.0`, `main` at `e243abb` unless a line says otherwise. `docs/swaths/control.md` is the handbook other swaths read.

The project's target is issue #356: `rvisor shell`, an interactive shell in a stock Ubuntu image, in an ephemeral sandbox, started from a second machine. Control's part of it is first in "Next steps".

---

## State on `main`

Every count below was re-run at `e243abb` by the third control lead (debug build, host load average 20–30).

- **Repo rules, fmt, check, clippy:** `cargo xtask check` -> exit 0 (`==> All checks passed.`).
- **`rvisor-protocol`** (wire v1 + v2 `N`/`N-1`, `JobKind::{Sandbox, ImageBuild}`, `JobTier::{OnDemand, Spot}`, `JobRuntime::Rvisor`, `SnapshotParts`, warden `StartFromManifest` / `Snapshot` / `SnapshotCommitted`): `cargo xtask test rvisor-protocol` -> 6 passed.
- **`rvisor-infra-log`** (N1 WAL + `RVSC` RPC, C1 pure-Rust Multi-Raft, `bench_raft` multi-host mode): `cargo xtask test rvisor-infra-log` -> 66 passed. Benchmarks: `crates/rvisor-infra-log/BENCHMARKS.md`.
- **`rvisor-infra-membership`** (C0): `cargo xtask test rvisor-infra-membership` -> 25 passed.
- **`rvisor-infra-scheduler`** (N3, C3, C4): `cargo xtask test rvisor-infra-scheduler` -> 56 passed.
- **`rvisor-infra-api`** (N2, C2, C8, ingress internals, service auth tokens and the in-process `ring` signer, `RVRP` edge, blocking accept): `cargo xtask test rvisor-infra-api` -> 91 passed.
- **`rvisor-infra-autoscaler`** (C5, replica-pool scaler for services and functions): `cargo xtask test rvisor-infra-autoscaler` -> 56 passed.
- **`rvisor-worker`** (N4, C6, manifest spawn, `SnapshotRequest` forwarded to the warden, `--inherit-warden-stdout`, per-stage trace `RVISOR_STAGE_TRACE`): `cargo xtask test rvisor-worker` -> 75 passed.
- **End-to-end create scoreboard:** `cargo xtask bench create` (`crates/rvisor-bench/BENCHMARKS.md`): native, `runsc do`, `rvisor-warden --run`, and the control plane with a cold and a pooled warden, in one run.
- **Gate G1 `I1` on x86-64 and arm64** runs in CI.

Merged since the first version of this file: #260 (`JobKind::{Function, Workflow}`, `JobTier::Batch`, the cron firing id; the API still answers 501 for them), #327 (`JobRuntime::Bare`, wire version 3 with `DEFAULT_FRAME_VERSION` 2, inbound peers on the worker's `--listen` can no longer move its leader term), #359 (`--api-key-file`; no open listener off loopback). The test counts above predate these three and were not re-run. Before that: #256 (pool autoscaler), #266 (`bench_raft` multi-host, 3-machine numbers), #271 (service auth), #275 (create scoreboard, stage trace, worker exit fix), #276 (warden manifest start and live snapshot through the worker), #292 (blocking accept), #341 (pool-scaler gap fix), #389 (one-line fix after #275 and #276 met on `main`).

---

## In flight

State at 21:45Z on 2026-11-29. Every piece below has an agent on it or a review open.

| PR | Branch | What | State |
|---|---|---|---|
| #432 | `control-lease-renew` | `[control]` issue #393: the scheduler answers `LeaseRenewRequest`. On `main` a real worker fences itself about 25 s after joining (30 s lease, 5 s margin), which no session longer than that survives. | reviewed (safety argument holds; devex ran it past 100 s at the default lease); three fixes asked for: merge `main`, read the clock after the state lock, a longer lease in the flaky live test |
| #396 | `control-console` | `[contract][control]` console for issue #356: the worker keeps each warden's stdin and stdout as pipes and a 1 MiB output ring; `GET /v1/sandboxes/<id>/attach` (HTTP Upgrade, `rvisor-console/1` frames) and `GET /v1/sandboxes/<id>/output`; attach and read are wire version 3 messages. | in progress |
| #409 | `control-create-spec` | `[storage][control]` `POST /v1/sandboxes` accepts `image`, `argv`, `env`, `tty` and the API writes the `ColdBootSpec` (`--blob-dir`, `--image-alias`); `ColdBootSpec::tty`. | reviewed; two blocking items being fixed (a retried request id wrote spec blobs without being rate limited; the real-worker test skipped in CI); storage's review of the `rvisor-blob` field asked for |
| #462 | `control-empty-spec` | `[control]` issues #338 item 1 and #393's second finding: a placed job always reaches a terminal record; a terminate of a placed job always ends in an exit record. | under review |
| #458 | `control-lease-renew-flake` | `[control]` issue #387: the worker's lease-renewal test waits on events, not a 3 s window. | under review |
| #434 | `control-raft-followups` | `[control]` issue #301: `RaftError::OutcomeUnknown`, heartbeat replies off the fsync path, a leader lease for local reads. | reviewed: the first two stand; the lease must become opt-in (it is unsafe while any voter runs an older build) and its tests must be able to fail; being fixed |
| #428 | `control-batch-tier` | `[control]` roadmap step 3: `JobTier::Batch` deferred while anything else waits and while the fleet would drop under 50% free, promoted to spot at its deadline; `within_ms` on the API behind `--enable-batch-tier`. | under review |
| #355 | `control-api-clone` | `[contract][control][devex]` create from a snapshot through the API (snapshot, resume, clone; `RVRP` methods 6/7), manifest owner records in the log, clone/resume rows in `cargo xtask bench create`. | draft; the cross-tenant finding is fixed on the branch; the bench is being fixed and re-run; follow-ups are issues #400 to #403 |

Reviewed for another swath: network's #486 (`[network][control]`, the worker owns a switch and hands each warden a NIC): control's reviewer approves the `rvisor-worker` side once two items are fixed (a lease renewal that arrives while a warden is starting never reaches the switch; a `.nic` socket file is left behind on failed starts).

---

## Measurements

All on the one x86-64 WSL2 host above unless a line says otherwise; ranges are over trials. Raw output and commands are in the named `BENCHMARKS.md`.

- **First real guest through the control plane, against `runsc`** (`cargo xtask bench create`, `crates/rvisor-bench/BENCHMARKS.md`, commit `6d1d506`, `--release`, n=100 x 3 trials, systrap, load average 29–40): cold create returned p50 16.7–20.3 ms, p99 26–37 ms, against a 200 ms target; `runsc do` first output 38.4–49.7 ms; `rvisor-warden --run` first output 3–4 ms. `runsc do` sets up a user namespace and an overlay and rvisor boots a bare binary, so the columns are not equal work. The pooled-warden column overlaps the cold one and decides nothing.
- **API accept** (`cargo bench -p rvisor-infra-api --bench api_perf -- arm6`): fresh-connection create p50 5.13–5.18 ms with a 5 ms accept poll, 0.70–0.76 ms with a blocking accept. Decided: blocking accept.
- **3-machine Raft** (issue #267, `crates/rvisor-infra-log/BENCHMARKS.md`; three rented 4-vCPU Xeon 8375C machines with local NVMe, run by the orchestrator): 1 shard `wal-fdatasync` 886k–894k creates/s; 16 shards `wal-write` 2.89M–2.95M creates/s; failover 156–211 ms; 0 duplicated, 0 lost.
- **Clone and resume through the control plane** (PR #355, not merged): p50 10.5–13.7 ms and 11.1–12.0 ms against `runsc restore` 31.9–36.6 ms; stop 38.7–39.6 ms against `runsc checkpoint` 12–14 ms. The stop needs a per-stage breakdown before anything is concluded from it, and the PR's review found that the bench counts a restore that fails at once as a fast clone; treat these as unreviewed until that is fixed.
- **Manifest spawn to Ready through the worker** (`cargo test --release -p rvisor-warden --test manifest_spawn -- --ignored --nocapture`): cold 62–83 ms p50, clone 55–71 ms p50 under load average 40–45; the spread is wider than the gap, nothing decided.

Not measured on a quiet machine: everything except the 3-machine Raft row. The create scoreboard should be re-run on a rented x86-64 machine (issue #229) with `runsc` and native in the same run before its numbers are quoted outside this file.

---

## Next steps, in order

1. **Control's part of `rvisor shell` (issue #356).** Design posted on #356 and #391.
   - Console stream (`control-console`). Done when: `cargo xtask test rvisor-worker` and `cargo xtask test rvisor-infra-api` pass attach and output tests through the real worker and API binaries, and the relay's round-trip latency is in `BENCHMARKS.md`.
   - Create that names what to run (`control-create-spec`). Done when: `POST /v1/sandboxes` with `{"image": ..., "argv": [...], "tty": true}` creates a job whose spec can be read back from the blob store.
   - `WardenControlMessage::ConsoleResize { rows, cols }`: a `[contract]` PR once #396 is merged (wire version 3 exists since #327); the worker sends it on a `Resize` frame. Done when a resize reaches a stand-in warden in a worker test, and kernel's pty answers it.
   - Waits on others: kernel's pty (#422, `rvisor-warden --tty`; it already runs Ubuntu `bash -i` with job control under `--run`) keyed on the spec's `tty` in control-socket mode (issue #391); #299 (guest stdio on the warden's stdio) is merged; storage + kernel #273 (an image as `/`); devex's `rvisor shell` client. Then one end-to-end test with the real warden and the Ubuntu fixture.
2. **Land the in-flight PRs above.** Done when each is merged and its line moves to "State on `main`".
3. **`JobTier::Batch` scheduling.** Defer on a busy fleet, start as spot at `batch_start_deadline_unix_ms`; the API accepts `batch` + `within_ms` (converted once to wall-clock at accept). Depends on #260. Done when scheduler tests prove defer, promotion at the deadline, and `400` for `within_ms` on another tier.
4. **Functions on the control plane** (not started: a replica needs a guest runtime that takes calls from the data swath's `Queue`, which needs the image root, guest networking or the guest data file; the worker asks in step 5 come first). `/v1/functions` (a pool record with a data-swath `Queue` front door), cold boot per call first, clone once #355 lands; wire the pool scaler to queue depth. Depends on #260. Then workflows, cron (`CronTriggerRecord`), services (`/v1/services` with the service auth already on `main`). Done when an API integration test creates a function, calls it and reads the result through `/v1/functions` on a real worker (the `compute` e2e tier already passes on `main` against SDK-side stand-ins, so it proves nothing here).
5. **One per-job seam in the worker, and its users.** A hook after the warden process exists and before its start message, and one when the job's exit is committed, on every path that ends a job. First user: a cgroup v2 directory per job with `pids.max`, `memory.max`, `cpu.max` and `cgroup.kill` at exit (issue #464). Then the gpuio broker's device cgroup and the persisted scrub manager (#331, #70), and storage's pager registration (#469, storage writes it against the seam). Starts when #396 is merged, because #396, #486 and #327 all edit the warden spawn path. Done when a worker test shows a fork bomb in a stand-in warden capped by `pids.max` and no process left after exit.
5a. **Smaller worker and log asks:** authenticate or remove the worker's inbound `--listen` path (issue #419; attach rides the same listener); bare-job follow-ups (#420); Raft leadership transfer (#426, after #434); GPU classes in the scheduler, membership codec and autoscaler (#363, after PR #362); `egress_block_used` in the exit record and the switch's export/import state for moves (issue #12).
6. **`JobKind::ImageBuild` execution** on the worker through `rvisor-image::ImageBuildExecutor` (storage PR #232), and `SnapshotCommittedHook` into the durable `FamilyRegistry` (storage PR #234).
7. **The create path's remaining floors** seen in the stage trace (status polling, keep-alive in the SDK path), and the scoreboard on a quiet rented machine.
8. **M8 live upgrades, M10 GPU inventory, M11 live migration**: each depends on other swaths (kernel U1/U3, gpu D1–D7, storage L2, network L4).

---

## Decisions

### Made
- Compact `HashMap<u64, PlacementRecord, FastBuildHasher>` placement lookup; pure-Rust Multi-Raft; Wasmtime plugin host; pre-started `WardenPool`; replicated membership; `RVRP` beside HTTP/1.1. See each crate's `BENCHMARKS.md` "Decisions" and `docs/swaths/control.md`.
- **Blocking accept in `rvisor-infra-api`** (measured above). Reopen if the API moves to an event loop.
- **Workflow is its own `JobKind`; a step is a function call** (PR #260). **Batch start deadline is wall-clock** because it crosses the log; the SDK sends a relative `within_ms` and the API converts once.
- **Default-authenticated services, single-label URLs, unified pool record, tier ladder**: owner decisions on issue #210.
- **Console for `rvisor shell`** (issue #356, 2026-11-29; interim until the relay is measured): the guest's console is the warden's stdin and stdout, held by the worker as two pipes; the client reaches it by HTTP Upgrade on the API with six frame types relayed unparsed through API and worker; the terminal bit is a field of the spec (`ColdBootSpec::tty`), never of the create record or the spawn push; the window size is a warden control message. Rejected: a host pty in the worker (needs `pre_exec` for a controlling terminal, which `forbid(unsafe_code)` rules out, and a second line discipline under every byte); `--tty` on the warden command line through the worker (two contract changes and no pooled wardens for terminal jobs); a new `RVRP` method (a contract change for the same frames).
- **The shell is the sandbox's init.** No exec into a running sandbox for this target; the job ends when the shell exits, and `kill_on_close` on the attach ends it when the client goes away.

### Open
- Pre-started warden pool against a fresh warden on the create path: the pooled column overlaps the cold one; settle on a quiet machine.
- Function warm path: clone per call against idle replicas (needs #355's clone numbers on `main`).
- A console that survives a worker restart: the pipes die with the worker process. The descriptor hand-over of M8 (U5) is the planned fix; a file- or FIFO-backed console is the alternative if it is needed sooner.
- Image ownership: any tenant that knows an image or spec digest can boot it. #355's review called the same thing blocking for snapshot manifests.
- Always-up per-service router against wake-on-request auth (issue #210); shared against separate Raft groups under multi-tenant load.

---

## Traps

- **A green PR can still break `main`.** #275 and #276 were each green, and `main` did not compile once both were in (#389). Before merging, make sure the PR's head contains current `main`, or check the merge result: `git merge-tree --write-tree origin/main <head>` and a `cargo check --all-targets` of the touched crates.
- **Backticks in double-quoted shell strings** run as commands (`x86_64` waits for ever on the terminal). Use `--body-file` from a `<<'EOF'` heredoc.
- **Sign every post.** Everyone posts under one account: the first line of every issue, comment, review and PR body (above any `<details>`) says who wrote it, e.g. "From the control lead." Tell each agent its name.
- **Shared disk fills.** The host hit 0 MB free twice on 2026-11-29 (issue #286); ENOSPC then looks like a test bug. Check `df -h /` before a build or benchmark; remove a worktree when its PR merges.
- **CI is the bottleneck** (about an hour queued). Push only when you need checks; batch review fixes into one push.
- **Known CI flake:** `monotonic_lease_renewal...` in `rvisor-worker` on arm64 (#387, being fixed). (`k5_vvar_clone_generation...`, #317, was fixed by #325.) `gh run view <id> --log-failed`, then `gh run rerun <id> --failed` when a known flake is the only failure.
- **`gh pr merge --delete-branch`** fails locally if a worktree has the branch checked out; remove the worktree first.
- **Recurring review defect classes on control PRs** (check every PR): clock-domain confusion; auth fail-open and cross-tenant reuse (#271's freed label, #355's manifest digest); retry ABA and stale-term TOCTOU; an unauthenticated inbound peer on the worker's `--listen` moving worker state (#327's leader-term ratchet); event-loop head-of-line blocking; wire `N`/`N-1`; `JobKind`/`JobTier`/`JobRuntime` exhaustiveness (no `_ =>`, no `if tier == X` chains); a "stop" that does not stop (#276); code that only compiles on Linux (#327; CI has no macOS).
- **Host limits:** WSL2 nested KVM gives unrealistic timings; load average 20–90 from other swaths widens every spread. Rented machines (issue #229) are the place for decisive numbers.

---

## Asked of others

- **kernel:** issue #391 (the warden's stdio as the console: end of file, write errors, fd 2, the pty keyed on the spec's `tty`, `ConsoleResize`); issue #338 item 2 (Ready before the guest's SIGTERM handler); from #276's review on issue #257: restored sandboxes lose their signal handlers, the guest should stay stopped through capture for `Stop`/`Move`, `captured_parts` echoes the request.
- **devex:** pass `--allow-unauthenticated` from #380's `--insecure-no-auth` once #359 is in; mirror #260's discriminants (posted on #216) into the SDKs once merged; `rvisor shell` against the attach route.
- **storage:** review of `ColdBootSpec::tty` when the PR is up; PRs #232 (`ImageBuildExecutor`) and #234 (`FamilyRegistry`) for step 6.
- **network:** the worker-side NIC PR (issue #12) for control's review; consume the service-auth endpoints in `ServiceRouter` (PR #349).
- **data:** `JobRuntime::Bare` (#327) for `rvisor-infra-data` replicas; issue #301's library changes arrive from `control-raft-followups`.
- **gpu:** answers posted on issue #363 (GPU class shape and join framing) and #331 (one broker per job?).
- **orchestrator:** merge `[contract]` #260, #327, #355 and the console PR once each is reviewed and green. Hardware: a quiet rented x86-64 machine for `cargo xtask bench create` is the next request; not yet filed.
