# Devex Swath — Roadmap

Last full pass at `origin/main` `4c40e60c` (2026-12-01; work stretch after the `#1362` roadmap scrum, started by `#1363`). Swath owns: `crates/rvisor`, `crates/rvisor-sdk`, `python/`, `e2e/`, `crates/rvisor-guest`, `crates/rvisor-conformance`, `crates/rvisor-bench`, `crates/xtask`, `.github/workflows/ci.yml`, `.github/scripts/ci-plan.py`, `.config/nextest.toml`, `.github/modal/`, `.github/workflows/ci-coordinator.yml`, `docker/`, the top-level `dashboard/` (once its first change lands, `#1364`), and `docs/swaths/devex.md`. Shared contract crate authored by devex (orchestrator merges `[contract]` PRs): `crates/rvisor-rpc`.

---

## State on `main` (`4c40e60c`)

- **`xtask` policy, binary versioning, & benchmark dispatch (`crates/xtask`):**
  - Enforces Rule 1/H1 crate DAG, Rule 4 `#![forbid(unsafe_code)]` allowlist (zero exemptions), Rule 5 workspace deps, toolchain alignment (`1.100.0`), `verify_binary_version_alignment` (`vN`), `rustfmt`, `cargo check --workspace --all-targets`, and `cargo clippy --workspace --all-targets -- -D warnings`.
  - Reports monotonic `vN` via `xtask -V` / `--version` / `version` (`#1182`).
  - Unified benchmark entrypoints: `cargo xtask bench storage` unifying M9 V7 (`#864`), `cargo xtask bench cutover` (`#856`), `cargo xtask bench hooks` (`#998`, 3-trial baseline in `crates/xtask/BENCHMARKS.md` via `#1235`), and `cargo xtask bench des` (`#1182`).
- **Multi-arch static musl & pinned Ubuntu fixtures (`crates/xtask`, `fixtures/`):** Atomically builds `aarch64-linux-musl/{spinloop,spinloop-raw-sigaction}` and `x86_64-linux-musl/spinloop`, fetches sha256-pinned Alpine v3.21 `busybox-static-1.37.0-r15` from a pre-release of this repository, with Alpine's mirror as the second source (`#263`, `#2407`) and upstream `ubuntu-base` 24.04.5 tarballs (`#405`) for both arches with offline cache reuse.
- **CI workflow, `cargo-nextest`, & Trunk Merge Queue (`.github/workflows/ci.yml`, `.github/scripts/ci-plan.py`, `.config/nextest.toml`, `docker/dev.Dockerfile`):**
  - 2-arch CI (`Linux (x86_64)` and `Linux (arm64)`; which runners they use is the next item) with change-scoped planning (`ci-plan.py` 6-output plan including `gpu` via `#1202`), `cargo-nextest` parallel execution with `-E` package filter + single scheduling-flake retry (`#763`, `#782`, `#1032`), job-wide build cap + arm64 `lld` + `--workspace` test artifact reuse + `tests=none` guard (`#1071`, `#1247`, `#1194`), arm64 ENOSPC hardening (`#915`: `CARGO_INCREMENTAL=0`, `CARGO_PROFILE_{DEV,TEST}_DEBUG=0`, `shared-key: ci-debug0`), automatic U2 snapshot-compat CI gating (`#708`), guarded `tcp_rtt_us`/`tcp_bulk_mbps` checks (`#865`), and active **Trunk Merge Queue** (`/trunk merge`, `#734`).
- **Native Modal VM runners (`.github/modal/`, `.github/workflows/ci-coordinator.yml`):** when the repository variable `RVISOR_CI_PROVIDER` is `modal` and the coordinator's heartbeat is fresh, or a pull request carries the `ci:modal` label, the two required Linux jobs run on single-use native Ubuntu 24.04 VMs restored from compiled snapshots of `main`; whole-workspace runs that are not on `main` are sharded across restored VMs. Otherwise the same jobs run on the hosted 4-vCPU Blacksmith runners (`#1357`–`#1361`). Measurements and reproduction in `.github/modal/BENCHMARKS.md`. The coordinator polls GitHub with one session's hourly REST quota; on 2026-12-01 it spent that quota and assigned no job for 28 minutes (`#1455`, fix in `#1459`).
- **`rvisor-guest` (`crates/rvisor-guest`):** Zero-dep guest library & CLI for `/run/rvisor/{events,maintenance,hold,meta,snapshot,fork,lifetime,load,signal}` and cgroup v2 limits, structured transaction error parsing, live `rvisor-warden` S8 test (`#662`), `/run/rvisor/signal` (`#870`), snapshot state carry (`#1144`), and monotonic `vN` `-V`/`--version`/`version [--json]` reporting (`#1212`).
- **`rvisor-sdk` (`crates/rvisor-sdk`):** Zero-dep pooled HTTP/1.1 keep-alive + unified `RVRP` v2 (`rvrp://`/`rvrps://`) Rust client covering:
  - Sandbox lifecycle: `on-demand`/`spot`/`batch` (`#595`), `runtime` `rvisor|bare` (`#877`), inline-spec `argv`/`env`/`tty` + `spec_digest` (`#589`), `#794` `JobSchedulingConstraints` (`#1185`), `region_blackout` & `missing` states (`#728`), non-idempotent replay guard (`#557`), `RVISOR_API_KEY_FILE` (`#380`).
  - Binary version & direct attach: `GET /v1/version`, `X-Rvisor-Binary-Version`, `POST /v1/sandboxes/<id>/attach-ticket` (`#1185`), and interactive console `attach_console` / `sandbox_output` (`#424`, `#547`).
  - M3 / `#402` snapshot lifecycle: snapshot, clone, default `last_snapshot` resume, `SandboxInfo.last_snapshot`, and `DELETE /v1/snapshots/<hex64>[?tenant_id=N]` (`#609`, `#1241`).
  - M5/M6 & compute surfaces: `/v1/frontend/*`, `WorkerInfo` topology (`region_id`/`az_id`/`vpc_id`/`cpus`/`mem_mb`, `#966`), `/v1/aliases*`, `/v1/tenants*`, `/v1/ingress/{routes,domains,certs,acme/*}` (`#711`), service bearer tokens & `auth_mode` (`#676`), `/v1/functions` & `/v1/triggers/cron` (`#854`), `/v1/workflows` CRUD & durable runs (`#897`), and M8 U6/U8 `rvisor-infra-registry` client (`#846`).
- **`rvisor` CLI & local stack (`crates/rvisor`):**
  - Subcommands: `-V`/`--version`, `version [--json]`, `sandbox` (`create` with `#794` constraints & `runtime`, `get` with `last_snapshot` display / `ls`/`terminate`/`wait`/`snapshot` (`create`/`delete` `#1258`)/`clone`/`resume`/`shell`/`attach`/`attach-ticket`/`output`), `frontend`, `alias`, `tenant`, `ingress`, `token`, `function`, `cron`, `workflow` (`#897`), `machines` (`ls`/`show`/`cpu-class`/`check-version`/`probe [--verify]`/`hillclimb`, `#933`, `#1189`), `local up` / `local smoke` (`#1239` closed `#689`; `#1273` added `#402` sim/e2e parity).
  - `rvisor local up --mode real --worker null|real`: `--workers N`, mode-`0600` `--peer-key-file` (`#881`), zero lease stand-ins (`#982`), real-worker `--net` + `--egress-uplink host` by default (`#1174`), bridged `DataUnixBridge` passing `--data-socket <path>` into `rvisor-worker` for live per-tenant `/run/rvisor/data` (`#1312` closed `#1181`), `--client-env` with remote `RVISOR_RPC_URL` (`#982`), and `--shell` Ubuntu seeding with `tty: true` + API `--blob-dir`/`--image-alias ubuntu=<id>` (`#587`, `#1215`) — stock `origin/main` passes 3/3 trials of `e2e --tier shell` (`first_prompt_ms` `354.67–363.54 ms`, `exit_code=7`) and live `rvisor shell --image ubuntu`.
- **Python SDK (`python/src/rvisor/`):** Zero-dep Modal-style Python 3.10+ SDK matching every `rvisor-sdk` surface above (including `runtime` `#877`, `/v1/workflows` `#897`, `WorkerInfo` topology `#966`, `#689` `version` + `#794` scheduling constraints + `attach-ticket` `#1185`, and `#402` `SandboxInfo.last_snapshot`, default resume, & `delete_snapshot` `#1241`), pooled HTTP/1.1 + `RVRP` v2 (`#700`), and `RVDT` data client with `DrainingError` (`#570`), `QueueStats` (`#631`), and `file:///run/rvisor/data` chardev fd transport (`#631`).
- **Unified tiered E2E suite (`e2e/run_e2e.py`, `e2e/run_gpu_e2e.py`):** Tiers `g1`, `rpc` (`#1171` closed `#1121` TOCTOU flake), `frontend`, `m3` (`#609`, `#1273` `#402` stop/resume/delete parity), `m5`, `data`, `compute` (live functions/cron `#965`, plus live `version`, `#794` constraints + `attach-ticket`, `/v1/workflows`, `runtime="bare"`, & `#402` snapshot delete `#1204`, `#1273`), `net` (live ingress `auth_mode`, service tokens, TLS certs, ACME `#912`), `perf`, `remote` (`#380`, `#971`), `shell` (`#587`, `#1215`, `#1312` `/run/rvisor/data` chardev check), plus scripted GPU E2E (`e2e/run_gpu_e2e.py` `#1202`), `--runtime-bench`, and `--self-test`.
- **`rvisor-conformance` (`crates/rvisor-conformance`):** Static gVisor syscall test builder/verifier (`263/263` static x86-64 ELFs + `10/10` helpers), parallel 3-column runner (`native | runsc | rvisor`) with staged `--rootfs` (`#525`), M7 `--rvisor-platforms` matrix (`#703`), `tier3`/`net-sockets` preset & baseline (`#903`, closed `#875`), post-`#430`/`#265`/`#515` `g1`/`tier1`/`tier2` baseline (`#958`), M8 U2 snapshot-compat corpus & CI gate (`#708`), and monotonic `vN` `-V`/`--version` + `binary_version` JSON/header metadata (`#1204`).
- **Conformance baseline:** x86-64 Tier 0–3 three-column baseline at `3e67bf19`, two runs, in `crates/rvisor-conformance/BENCHMARKS.md` (`#1338`).
- **`rvisor-bench` (`crates/rvisor-bench`):** `null-worker` (`#914`), `loadgen`, `join --live`, `drain --sim` & `drain --live --worker null|real` (`#628`, plus `--with-gpu` `#1191`), `create` (`#275`, `#355`), `cutover` (`SCM_RIGHTS` vs `execve+memfd`, `#856`), S7 `snapshot` (`#667`), settled loopback TCP (`#865`), post-`#515` 9-row `runtime` (`#945`, `rvisor` leads `runsc` on 8/9 rows), post-`#430`/`#515` `workloads` (`#932`), `storage` (`#465`, `#864`), `gpu` 3-column scoreboard (`#1135`) & `gpu-snapshot` (`#1191`), two-machine AWS EC2 `c7i.xlarge` `remote` hardware run (`#971`), and monotonic `vN` `-V`/`--version` + `binary_version` metadata (`#1204`).
- **`crates/rvisor-rpc` (`RVRP` v2 unified transport):** `#![forbid(unsafe_code)]`, `0` proc-macros, `mio` + `rustls` TLS 1.3, dual-target `rvrpc-codegen` (Rust + pure-stdlib Python), parked-durable flush hook (`#425`), EOF-chunk reply delivery (`#488`), and `SnapshotSandbox`/`RestoreSandbox` (`#355`).
- **Merged since the scrum:** `rvisor shell` upgrades its create request in place to the console, so one connection creates and attaches (`#1348`); `rvisor-bench` measures idle guest and microVM memory across retained cohorts (`#1353`).

---

## In flight (`4c40e60c`, 2026-12-01 13:00 UTC)

| PR / issue | What | State | Next |
|---|---|---|---|
| `#1350` `[contract]` (kernel) | SDK exec in a live sandbox; the three benchmark PRs below were measured on a tree that includes it | Devex consumer review at `1a1d05f1`: changes requested (no bound on `timeout_ms`; exec joins protocol version 3). The end-to-end result and the machine it ran on are in that review on the pull request | Kernel revises; devex re-checks the new head, then follows with SDK error mapping for `408` and the Rust client's read timeout |
| `#1349`, `#1354`, `#1356` | SDK lifecycle, runtime workloads, serial create benchmarks | Each reviewed at its head, green, out of draft | Queue once `#1350` is on `main`. `BENCHMARKS.md` conflicts (`#1349` with `#1354`; `#1356` with the merged `#1353`): queue one, rebase the others |
| `#1401` | Dashboard read-load harness (`crates/rvisor-bench/dashboard_load/`) | Third independent review approved `3e7cc562`; the measured grid is running from that head | Add the grid record to `crates/rvisor-bench/BENCHMARKS.md`, review that commit, queue; then the browser pass |
| `#1425` | Dashboard prototype in top-level `dashboard/`: React, windowed inventory, URL as view state, `window.__dash` instrumentation (`#1364`) | First review requested changes at `6bc81ed2`; fixes pushed as `449709e4`; second review running | Queue when approved; `rvisor dashboard` loopback proxy in the CLI |
| `#1444` | `e2e/run_e2e.py` keeps the shell spec digest from a `--client-env` file (`#1422`) | Reviewed and approved at `adba9f3c`; queued | Help text for `--client-env` and `--spec-digest` in the next `e2e/` change |
| `#1445` | Transport-neutral core of the Vivid guest agent in `crates/rvisor-guest` (`#1365`), based on `#1350` | Draft; independent review not started | Review; replace the local timeout constants when `#1350` defines them; retarget to `main` |
| `#1459` | CI coordinator: scan cost independent of the number of open runs; pause after a rate-limit refusal (`#1455`) | Third independent review approved `5147c548`; queued | Install on the coordinator after merge, measure the hourly call count, close `#1455` |
| `#1351` follow-up | Snapshot corpus | `SNAPSHOT_MANIFEST_VERSION` is 3 on `main`; `crates/rvisor-conformance/fixtures/snapshot_corpus/` has no version 3 entry and its README still labels version 2 as current | Add the entry and correct the label |
| `#1368`, `#1384`, `#1369` | Parity harness interfaces with data and control | Agreed in the issues; data's workload package is draft `#1439` | Driver and Modal adapter in `crates/rvisor-bench/parity/` once `#1439` is on `main` |
| `#1388` | Vivid guest kernel and root filesystem fixtures | Shape agreed; the pull request is platform-x86's | Review its `crates/xtask` part; add the `ci-plan.py` output it names |

---

## Completed Milestones (Steps 1–14 & Core Steps 15–16 Summary)

- **Steps 1–11 (Done):** 3-column `runtime`/`workloads`/`net`/`snapshot`/`storage`/`drain` scoreboards, `rvisor-conformance` baselines + M8 U2 CI gate, unified `RVRP` v2 (`rvisor-rpc`), real multi-worker local stack & remote client, interactive `rvisor shell` + Ubuntu seeding, M3 snapshot/clone/resume, `batch` tier, `/v1/functions` + `/v1/triggers/cron`, `region_blackout`/`missing` states, `rvisor-infra-registry` SDKs, service bearer tokens & ingress certs/ACME.
- **Step 12 (Done, `#854`, `#877`, `#897`, `#965`, `#1204`):** Complete control compute endpoints (`runtime=rvisor|bare`, `/v1/functions`, `/v1/triggers/cron`, `/v1/workflows`) across `rvisor-sdk`, `rvisor` CLI, `python/`, and live `e2e --tier compute`.
- **Step 13 / Issue `#689` (Done & Closed, `#1182`, `#1185`, `#1204`, `#1212`, `#1239`):** Monotonic `vN` binary versioning across `xtask`, `rvisor`, `rvisor-guest`, `rvisor-sdk`, `python/`, `rvisor-bench`, `rvisor-conformance`, and `e2e/`; `#794` job scheduling constraints + client validation; signed direct attach ticket negotiation (`POST /v1/sandboxes/<id>/attach-ticket`, `rvisor sandbox attach-ticket`, `--direct-ticket`).
- **Step 14 / Issue `#356` software readiness (Done on `main`, `#587`, `#881`, `#971`, `#982`, `#1215`):** Stock `origin/main` passes 3/3 trials of `e2e --tier shell` and live `rvisor shell --image ubuntu`; two-machine AWS EC2 `c7i.xlarge` `remote` benchmark landed in `#971`. Only the two-machine EC2 `--tier shell` hardware run remains.
- **Step 15 core (Done, `#708`, `#856`, `#1174`, `#1312`):** U2 snapshot-compat CI gate, `cargo xtask bench cutover`, `rvisor local up --net` (`--egress-uplink host`), and bridged `rvisor-infra-data` Unix socket (`--data-socket`) into real `rvisor-worker` for out-of-the-box in-sandbox `/run/rvisor/data` (`#1312` closed `#1181`).
- **Step 16 core (Done, `#933`, `#966`, `#998`, `#1182`, `#1189`, `#1235`):** `WorkerInfo` topology, `rvisor machines` (`ls`/`show`/`cpu-class`/`check-version`/`probe [--verify]`/`hillclimb`), `cargo xtask bench hooks` + 3-trial baseline, and `cargo xtask bench des`.
- **Issue `#402` API, CLI, sim, & E2E snapshot lifecycle (Done, `#1241`, `#1258`, `#1273`):** `SandboxInfo.last_snapshot`, default `last_snapshot` resume, and `DELETE /v1/snapshots/<hex64>[?tenant_id=N]` across `rvisor-sdk`, `python/`, `rvisor` CLI, `sim.rs`, and `e2e/run_e2e.py`.
- **CI OOM & E2E flake hardening (Done, `#1194`, `#1171`):** Removed `tests=none` `cargo test -p` OOM fallback in `.github/workflows/ci.yml` and closed `#1121` (`case_http_rvrp_consistency` TOCTOU flake).

---

## Work after the `#1362` scrum

Devex's part of each workstream in the scrum conclusions, in the order it can start.

1. **Runtime and SDK performance.** Land the reviewed benchmark PRs in the order above. Then one row each in `crates/rvisor-bench/BENCHMARKS.md` for `rvisor shell` launch-to-prompt with the round-trip count (same host and laptop-to-fleet), SDK call latency with request and response bytes, and warm and cold snapshot bandwidth. Profiles go to the owning swath as `[to:<swath>]` issues with the reproducing command. The shared corpus for the codec comparisons (`#1395`) is devex's to name.
2. **Dashboard (`#1364`, `#1379`).** React (pinned current stable) in a top-level `dashboard/`, served same-origin: first by a loopback proxy in the CLI, later by the API or edge under project sessions. The benchmark has an API pass (`#1401`) and a browser pass (heap, input latency, event-to-screen lag through the DevTools protocol), with resources, history, event rate, burst and viewers varied independently. The page-boundary check moves to control's cursor reads when they exist.
3. **SDK compute and data parity (`#1368`, `#1384`, `#1369`).** Open-loop fleet driver and Modal adapter; data owns the workload definitions and checker, control the pool status. SDK changes: admission call with a cached validity window, revision-pinned retries, `max_concurrency`, and deployed functions never auto-working in the caller's process. Rollout under traffic and spot replacement rows follow control's pool status.
4. **Staged images and Volume (`#1366`, `#1377`, `#1378`).** SDK submit and poll for image builds with an explicit `platform`, and `e2e --tier image` (two-stage build, unchanged rebuild, last-step edit, boot from the digest). `rvisor local up` starts the volume service; Python `Volume` and `e2e --tier volume` follow the mount carrier.
5. **Project access (`#1379`).** Retire "tenant" from the public names of both SDKs and the CLI in favour of project and environment, client-side first, then on the wire with control.
6. **Vivid (`#1365`, `#1381`, `#1388`).** `rvisor-vivid-agent` in `crates/rvisor-guest`: exec with the bounds of `#1350`, SDK filesystem operations, `quiesce` and `resume`, able to run as PID 1. Rename the Python `vm` runtime placeholder in platform-x86's runtime-byte PR.

Carried forward and waiting on routes or hardware: the two-machine `--tier shell` run (`#356`), `rvisor worker cordon|uncordon|drain` and hook-chain CLI (control routes), SVID mTLS in `rvisor local up`, conformance columns for KVM, ptrace and arm64, the GPU scoreboards on native hardware, and the live-migration E2E.

---

## Decisions

### Made
- **SDK edge protocol = `rvisor-rpc` (`RVRP` v2, 16-byte frame header, `mio` + `rustls` TLS 1.3, 0 proc-macros, pure-stdlib Python); JSON moves to `/v1/frontend`.**
  - *Settled by:* `crates/rvisor-sdk/eval/edge-proto/BENCHMARKS.md` and `crates/rvisor-rpc/BENCHMARKS.md`.
- **Python `RVRP` transport = pooled blocking client for sync SDK (vs multiplexed reader thread vs HTTP/1.1).**
  - *Settled by:* `python/BENCHMARKS.md` (`#700`).
- **Rust SDK HTTP/1.1 keep-alive connection pool (bounded 16 idle sockets, `TCP_NODELAY`, zero deps) enabled by default.**
  - *Settled by:* `crates/rvisor-sdk/BENCHMARKS.md` (`1.89x–8.51x` speedup over fresh TCP).
- **Freestanding `.bss`-free zero-libc multi-arch (`x86_64` + `aarch64`) 6-syscall static ELF probe, host process-tree `/proc/<pid>/smaps_rollup` PSS, and unprivileged `unshare -Urm` `runsc` OCI checkpoint/restore in `rvisor-bench runtime`.**
  - *Settled by:* `crates/rvisor-bench/BENCHMARKS.md`, `#645`, `#945` (`rvisor` leads `runsc` on 8/9 rows).
- **Rootless `runsc --platform=systrap --rootless --ignore-cgroups --network=none do -quiet` + GoogleTest 1.18 stdout skipped-footer filtering + pure-Rust ELF verifier in `rvisor-conformance`.**
  - *Settled by:* `crates/rvisor-conformance/BENCHMARKS.md`.
- **Interactive console transport = HTTP/1.1 upgrade (`rvisor-console/1`) with optional signed direct-attach ticket negotiation (`#689`, `#1185`, `#1239`).**
  - *Settled by:* `#356`, `#689`, `#1215`, `#1239`.
- **Monotonic `vN` binary version source = `rvisor_protocol::BINARY_VERSION` / `BINARY_VERSION_TAG`, checked by `cargo xtask check` (`verify_binary_version_alignment`).**
  - *Settled by:* `#689`, `#1182`, `#1185`, `#1204`, `#1212`, `#1239`.
- **`rvisor-rpc` `flush_durable_batch` runs for read chunks whose durable calls were all parked; skip-wake and cross-thread direct write omitted.**
  - *Settled by:* `crates/rvisor-rpc/BENCHMARKS.md` (`parked_durable`, 3 runs).
- **Ubuntu fixture = upstream `ubuntu-base` 24.04.5 tarball from cdimage, sha256-pinned, both arches.**
  - *Settled by:* `crates/xtask/BENCHMARKS.md`.
- **CI parallelization, OOM hardening, & disk budget = native Modal VMs with hosted Blacksmith 4-vCPU runners as the fallback + `cargo-nextest -E` unified `--workspace` builds + `CARGO_INCREMENTAL=0` / `CARGO_PROFILE_{DEV,TEST}_DEBUG=0` + arm64 `lld` + job-wide build cap + Step 18/20 artifact reuse + Trunk Merge Queue (`trunk-merge/**`).**
  - *Settled by:* `#734`, `#782`, `#915`, `#1032`, `#1071`, `#1247`, `#1194`.
- **x86-64 default platform for the warden in devex scoreboards and stacks = `systrap`.**
  - *Settled by:* `crates/rvisor-bench/BENCHMARKS.md` (`#932`, `#945`).
- **Settled 3-column loopback TCP scoreboard guarded in CI (`tcp_rtt_us` / `tcp_bulk_mbps`).**
  - *Settled by:* `crates/rvisor-bench/BENCHMARKS.md` §0b-2 and `#865`.

- **Dashboard stack = current stable React, pinned, in a top-level `dashboard/` owned by devex; same-origin serving; the URL is the view state; shared revision history for dashboard edits and SDK deploys.**
  - *Settled by:* the owner's decision on `#1364`.
- **Vivid guest agent = an executable `rvisor-vivid-agent` in `crates/rvisor-guest`, no `unsafe`, transport-neutral core over a dedicated virtio console, helpers for GPU and OS-specific work.**
  - *Settled by:* the owner's acceptance on `#1365`; channel from platform-x86 and helper shape from gpu in the same issue.
- **Benchmarks that need a controlled history start a fresh local stack per run.** Exited jobs stay in `/v1/frontend/sandboxes`, so history otherwise accumulates across runs.
  - *Settled by:* the first live run of the `#1401` harness.

### Open
- **x86-64 & arm64 `rvisor-warden` (`Ptrace` vs `SeccompTrap` vs non-nested `KVM`) vs `runsc` across all runtime metrics:** Settled on bare-metal non-nested KVM Linux (`#229`).
- **Two-machine `shell` end-to-end latency (`#356`):** `remote` settled in `#859`/`#971`; local `shell` verified 3/3 on `main` (`#1215`); two-machine EC2 `shell` hardware run next.
- **Compact varint option in `rvrpc-codegen` for large `ListSandboxes` / batch responses:** Settled by `ListSandboxes(1000)` WAN measurement under M5 load testing.
- **Image build submit body (`#1366`):** structured fields encoded by the API (devex's recommendation) or `ImageBuildSpec` bytes from every SDK. The owner decides the route.
- **Dashboard performance targets (`#1364`):** the proposed numbers are provisional until the first measured grid.
- **Whether the agent's raw-mode setup adds `rustix` to `crates/rvisor-guest`:** raised in the pull request that needs it.

---

## Traps

- **Backticks inside double quotes on shell commands (`gh ... --body "..."`):** Bash executes them (`x86_64` is a real Linux command that hangs waiting for stdin). Always use `--body-file - <<'EOF'`.
- **Trunk Merge Queue (`main`):** Queue ready, reviewed, green PRs ONLY via `gh pr comment <n> --repo motivic-ai/rvisor --body-file -` containing `From the devex lead.` + `/trunk merge` (never `gh pr merge` or `merge-async`). Never put `[skip ci]` in any commit message.
- **Never run `cargo test -p <crate>` in CI steps when `tests=none`:** Triggers uncached feature-mismatched rebuilds that OOM Blacksmith runners (`#1071`, `#1194`).
- **Unbounded blocking processes on shared hosts:** Always wrap servers, `docker run`, `strace`, and E2E runs in explicit `timeout` and clean up child process groups (`setsid`/`start_new_session=True` + `killpg` in RAII guard). Never use `pkill`/`killall`.
- **Host & measurement limits (WSL2 x86-64 dev host):**
  - `/dev/kvm` is nested virtualization; `/dev/dxg` only (no native `/dev/nvidia*`).
  - Shared-host concurrent builds cause latency spikes; always run 3 back-to-back trials and report min–max spread.
  - No local `aarch64` host; arm64 runtime numbers come only from `Linux (arm64)` CI or rented arm64 machines and must never be mixed into x86-64 tables.
- **Tool & runtime quirks:**
  - `runsc` requires `--rootless --ignore-cgroups` on non-root hosts; checkpoint/restore requires `unshare -Urm` + full OCI bundle.
  - GoogleTest 1.18 prints a `[  SKIPPED ] N tests, listed below:` footer that double-counts skips if parsed naively (`rvisor-conformance` filters it).
  - Always pass `PYTHONDONTWRITEBYTECODE=1` to `python3` commands so `__pycache__/*.pyc` does not dirty worktrees.
  - Always put `set -euo pipefail` at the top of verification/benchmark scripts, remove `target/` from idle worktrees after local verification, and delete only exact temp paths you created under `/tmp`.
- **Recurring review findings (check before review):**
  - `rvisor-rpc`: `GOAWAY` vs `FRAME_OPEN` `SeqCst` Dekker pair, duplicate `stream_id` check before inline execution, flush staged unary replies before direct writes, poison `SyncClientConn` on partial I/O/framing errors, `#[cfg(unix)]` Unix-socket tests.
  - SDK/CLI/Python: reject `"general"` job tier everywhere; never replay non-idempotent POST without `Idempotency-Key`; redact plaintext secrets/tokens/private keys in `Debug`/`__repr__`; validate URL path segments and hex digests client-side before network I/O; keep `to_dict()` / `from_dict()` round-trip parity; clean up ephemeral sandboxes on error paths; never silently parse-and-discard unsupported CLI flags.
  - Repo hygiene: no fixed `/tmp` paths or fixed ports in tests; never self-merge `[contract]` PRs; sign line 1 of every GitHub post (`From the devex lead.`).

---

## Asked of others & Hardware

### Open cross-swath asks
- **`#338` (`kernel`):** Guest-driven ready signal to replace fixed settle timers in `local smoke` / `e2e`.
- **`#1366` (`storage`, `control`):** A client call that uploads a build context and returns its blob id; the cache index resolved server-side from a build name.

### Hardware (`#229`)
- **Completed — 2× AWS EC2 `c7i.xlarge` Linux x86-64 VMs (`#859`, `#971`):** Two-machine `g1,rpc,remote` hardware benchmark completed (60/60 real-guest lifecycles, `get_sandbox_rtt_ms` p50 `0.614–0.789 ms`, `create_to_ready_ms` p50 `26.19–27.20 ms`).
- **Ready to schedule — 2× AWS EC2 Linux VMs (`#356` `--tier shell`):** Stock `origin/main` passes local 3/3 `--tier shell` + live `rvisor shell --image ubuntu` (`#1215`); ready for two-machine EC2 `remote,shell` hardware run.
- **Bare-metal non-nested KVM (1× x86-64, 1× arm64 Linux ≥ 6.10; pending quota):** Settles true 3-column `native | runsc | rvisor` numbers without WSL2 nested KVM.
- **Native Linux x86-64 with NVIDIA GPU + MIG (pending quota; M10):** Package D10 3-column GPU proxy/snapshot scoreboard (`#1135`, `#1191`) and live PyTorch E2E.
- **Measured 2026-12-01 — the native VMs the CI legs run on (`#261`, `#1371`):** the x86 class is an AMD EPYC 9655P KVM guest with `/dev/kvm` (root-only, API 12); the Arm class is a Neoverse-V2 with SVE and no `/dev/kvm`. The arm64 bench batch from `#1371` ran there once and is recorded on `#1244`.
