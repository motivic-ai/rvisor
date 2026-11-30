# Devex Swath — Roadmap

Last full pass at `origin/main` `c0f5e1fd` (2026-11-30; reconstituted under issue #792 and 2026-11-30 architecture decisions in #689 / `design-notes/{README,contracts,fanout,spot,milestones}.md`). Swath owns: `crates/rvisor`, `crates/rvisor-sdk`, `python/`, `e2e/`, `crates/rvisor-guest`, `crates/rvisor-conformance`, `crates/rvisor-bench`, `crates/xtask`, `.github/workflows/ci.yml`, `.github/scripts/ci-plan.py`, `.config/nextest.toml`, `docker/`, and `docs/swaths/devex.md`. Shared contract crate authored by devex (orchestrator merges `[contract]` PRs): `crates/rvisor-rpc`.

---

## State on `main` (`c0f5e1fd`)

- **`xtask` policy & lint gate (`crates/xtask`):** Enforces Rule 1/H1 crate DAG, Rule 4 `#![forbid(unsafe_code)]` allowlist (zero exemptions), Rule 5 workspace deps, toolchain alignment (`1.100.0`), `rustfmt`, `cargo check --workspace --all-targets`, and `cargo clippy --workspace --all-targets -- -D warnings`.
- **Multi-arch static musl & pinned Ubuntu fixtures (`crates/xtask`, `fixtures/`):** Atomically builds `aarch64-linux-musl/{spinloop,spinloop-raw-sigaction}` and `x86_64-linux-musl/spinloop`, fetches sha256-pinned Alpine v3.21 `busybox-static-1.37.0-r14` (`#263` `72e8c180`) and upstream `ubuntu-base` 24.04.5 tarballs (`#405` `bfe04a82`) for both arches with offline cache reuse.
- **CI workflow, Blacksmith runners, `cargo-nextest`, & Trunk Merge Queue (`.github/workflows/ci.yml`, `.github/scripts/ci-plan.py`, `.config/nextest.toml`, `docker/dev.Dockerfile`):** 2-arch CI (`Linux (x86_64)` and `Linux (arm64)` on 4-vCPU Blacksmith runners) with change-scoped planning (`ci-plan.py`), `cargo-nextest` parallel execution + single scheduling-flake retry (`#763`, `#782`), workspace crate caching, `trunk-merge/**` queue triggers without duplicate push runs (`#713`, `#730`, `#731`, `#733`, `#752`), and active **Trunk Merge Queue** on `main` (queue ready, reviewed, green PRs via `/trunk merge`, issue #734).
- **`rvisor-guest` (`crates/rvisor-guest`):** Zero-dep guest library & CLI for `/run/rvisor/{events,maintenance,hold,meta,snapshot,fork,lifetime,load}` and cgroup v2 limits, plus structured transaction error parsing and live `rvisor-warden` S8 test (`#662`).
- **`rvisor-sdk` (`crates/rvisor-sdk`):** Zero-dep pooled HTTP/1.1 keep-alive + unified `RVRP` v2 (`rvrp://`/`rvrps://`) Rust client covering:
  - Sandbox lifecycle (`on-demand`/`spot`/`batch` with `within_ms` & `batch_start_deadline_unix_ms` via `#595`, inline-spec `argv`/`env`/`tty` + `spec_digest` via `#589`, non-idempotent replay guard via `#557`, `RVISOR_API_KEY_FILE` via `#380`).
  - Interactive console (`attach_console` -> `ConsoleSession`/`ConsoleWriter`, `sandbox_output`, heartbeats & 503 retry via `#424`, `#547`).
  - M5/M6 surfaces: `/v1/frontend/*`, `/v1/aliases*`, `/v1/tenants*`, `/v1/ingress/routes`, `/v1/ingress/domains`, `/v1/ingress/certs` & `/v1/ingress/acme/*` (`#711`).
- **`rvisor` CLI & local stack (`crates/rvisor`):**
  - Subcommands: `sandbox` (`create`/`get`/`list`/`terminate`/`wait`/`shell`/`attach`/`output`), `frontend`, `alias`, `tenant`, `ingress` (routes, domains, certs, acme), `local up` / `local smoke`.
  - `rvisor local up --mode real --worker null|real` with `--listen`, `--api-key-file`, `--client-env`, `--insecure-no-auth`, `RVISOR_RPC_URL`, `RVISOR_DATA_URL`, real-worker musl fixture seeding, and `SIGTERM`/`SIGINT` process-group reaping (`#270`, `#380`).
  - `rvisor shell --image <alias|66-hex> [-e KEY=VAL] [--no-tty] [-- cmd...]` with heartbeats, 503 retry, console error hints, and `~.` escape (`#424`, `#547`, `#589`).
- **Python SDK (`python/src/rvisor/`):** Zero-dep Modal-style Python 3.10+ SDK (`from rvisor import rvisor`, `App`, `Sandbox`, `Image`, `Secret`, `Volume`, `frontend`/`aliases`/`tenants`/`ingress` including TLS certs & ACME via `#711`, `ConsoleSession`/`Sandbox.interact`, `JobTier.BATCH` + `within_ms` via `#595`, inline-spec `argv`/`env`/`tty` via `#589`, `RVISOR_API_KEY_FILE` via `#380`), binary `RVRP` v2 transport with pooled blocking vs multiplexed reader vs HTTP/1.1 benchmark (`#700`), and `RVDT` data client (`Ring`/`Queue`/`Dict`/`Counter`/`Lock`/`RLock`/`RWLock`/`Future`) with `DrainingError` + stream-0 shutdown notice (`#570`), `QueueStatsV2` `oldest_queued_age_ms` (`#631` / `#616`), and `file:///run/rvisor/data` chardev fd transport (`#631` / `#618`).
- **Unified tiered E2E suite (`e2e/run_e2e.py`):** Tiers `g1`, `rpc`, `frontend`, `m5`, `data`, `compute`, `perf`, `remote` (`#380`), plus `--runtime-bench` and `--self-test`.
- **`rvisor-conformance` (`crates/rvisor-conformance`):** Static gVisor syscall test builder/verifier (`263/263` static x86-64 ELFs + `10/10` helpers), parallel 3-column runner (`native | runsc | rvisor`) with staged guest root (`--rootfs`, `#525`), multi-platform `--rvisor-platforms` matrix (`#703`, M7), native `strace` `triage`, and live Gate G1 `acceptance_i1` on `arm64` CI.
- **`rvisor-bench` (`crates/rvisor-bench`):** `null-worker`, `loadgen`, `join --live`, `drain --sim` & `drain --live --worker null|real` (`#628`), `create` per-stage breakdown (`#275`, extended for clone/resume in `#355`), 3-column `runtime` (`native | runsc | rvisor` with `.bss`-free multi-arch freestanding probe fixed for arm64 `runsc` in `#645` / `#624`), `bench net`, `bench storage` (`#465`), and `workloads` 7 real-workload rows (`#482`).
- **`crates/rvisor-rpc` (`RVRP` v2 unified transport):** `#![forbid(unsafe_code)]`, `0` proc-macros, `mio` + `rustls` TLS 1.3, dual-target `rvrpc-codegen` (Rust + pure-stdlib Python), parked-durable flush hook (`#425`), EOF-chunk reply delivery (`#488`), and `SnapshotSandbox`/`RestoreSandbox` (`#355`).

---

## In flight (`c0f5e1fd`)

### In Trunk Merge Queue (approved & green on both Blacksmith legs)
- **PR #667 `devex-bench-snapshot` (M3 S7):** `rvisor-bench snapshot` size-scaling and multi-clone PSS density scoreboard.
- **PR #609 `devex-m3-snapshot-sdk` (M3):** Snapshot, clone, and resume over HTTP + RVRP (`SnapshotSandbox`/`RestoreSandbox`) across `rvisor-sdk`, `rvisor` CLI/sim, `python/`, and `e2e --tier m3`.

### Open / Resolving / WIP (next to land)
- **PR #708 `devex-u2-snapshot-compat` (M8 U2):** `rvisor-conformance` snapshot format compatibility corpus and restore-on-HEAD suite (updating `SnapshotManifest::guest_cpu` after `#682` before re-queuing in Trunk).
- **PR #676 `devex-service-tokens-sdk` (M6):** Service bearer tokens (`/v1/services/*/tokens`, `/v1/service-tokens`) and ingress `auth_mode` across `rvisor-sdk`, `rvisor` CLI, and `python/`. Green on both arches; re-queue via `/trunk merge` once `#609` clears Trunk (shared adjacent lines in `crates/rvisor-sdk/src/client.rs` and `crates/rvisor/src/sim.rs`).
- **PR #728 `devex-blackout-states` (Part of #689):** Surface `region_blackout` and `missing` job states cleanly across `rvisor-sdk`, `rvisor` CLI (`ls`/`inspect`/`wait`), and `python/`. Rebased on `origin/main` and ready for review.
- **WIP `devex-registry-sdk` (M8 U6/U8):** `rvisor-sdk` + `python/` client & live tests for `rvisor-infra-registry` warden builds and template schema-epoch HTTP routes (server routes already merged in storage `#699`). Needs rebase onto `origin/main`, CLI wiring check, verification, independent review, and PR.
- **PR #587 `devex-shell-stack` (Draft, Issue #356):** `rvisor local up --shell` / `--ubuntu-tarball` Ubuntu seeding + `e2e --tier shell`. Rebase and wire `--peer-key-file` / `--blob-dir` / `--image-alias ubuntu=<id>` once `#409`, `#430`, `#422` (plus `#694`, `#695`) land on `main` (`#396` merged at `73a74ea9`).

### Cross-swath dependencies landed vs still open
- **Landed on `main` (unblocking devex Phase 2 work now):** `#355` (snapshot/clone/resume API + bench), `#396` (control console attach/output), `#432` (worker lease renewal), `#603` (`runtime` field on sandbox API + bare drain termination), `#649` (`/v1/functions` pool CRUD), `#661` (`/v1/triggers/cron` CRUD), `#671` (M8 live warden blue-green handover), `#672` (M9 V7 shared volume comparator), `#685` (`rvisor-infra-svid` & `rvisor-infra-ami`), `#699` (M8 U6/U8 `rvisor-infra-registry` HTTP routes), `#725` (M11 cross-region live evacuation E2E). Hardware runs closed: `#710` (4-VM NVMe Raft vs NATS), `#533` (100k AWS S3 GC), `#526`/`#537` (native arm64 Neoverse-V1), `#550` (two-machine GSO/GRO tunnel).
- **Still open / tracked in peer swaths:** `#695` (post-exit output 409 + resize forwarding follow-up to `#396`), `#409` (control/storage create by `image`/`argv`/`env`/`tty`), `#430` (kernel Ubuntu userland), `#422` (kernel `--tty` + `#694`), `#265` (warden `NetSubsystem` for `rvisor` TCP scoreboard cells), `#338` (guest-driven ready signal), `#687` / `#794` (control wire schemas for `vN`, scheduling constraints, and direct attach tickets).

---

## Completed Phase 1 Milestones (Steps 1–10 summary)

- **Step 1 (Done, `#251`, `#645`):** 6-row 3-column runtime scoreboard (`native | runsc | rvisor`) across `systrap`/`kvm`/`ptrace` and arm64 `runsc` probe fix.
- **Step 2 (Done, `#282`, `#493`, `#525`, `#703`):** x86-64 `rvisor-conformance` 3-column baselines, staged `--rootfs`, unified per-case counting, and M7 `--rvisor-platforms` matrix.
- **Step 3–4 (Done, `#185`, `#231`, `#287`, `#425`, `#488`, `#700`):** Unified `RVRP` v2 in `rvisor-rpc`, SDK/CLI/local-stack/Python adoption, and Python pooled vs mux RVRP benchmarks.
- **Step 5–5a (Done, `#270`, `#380`):** `rvisor local up --worker real` + remote stack (`--listen`, `--api-key-file`, `--client-env`, `e2e --tier remote`). Two-machine hardware run ready to request now that `#380` is on `main`.
- **Step 6 (Storage done `#465`; Network rows done `#345`, `rvisor` TCP cells wait on `#265`):** `cargo xtask bench storage` and `cargo xtask bench net` / runtime TCP rows.
- **Step 7 (SDK/CLI done `#424`, `#547`, `#589`; local `--shell` + `e2e --tier shell` in `#587`):** `rvisor shell --image`, `attach`, `output`, heartbeats, 503 retry, `~.` escape.
- **Step 8 (Queued `#609`, `#667`; `rvisor-guest` S8 done `#662`):** M3 snapshot/clone/resume SDK/CLI/Python/e2e and S7 snapshot size-scaling/PSS scoreboard.
- **Step 9 (Batch done `#595`; server `/v1/functions` & `/v1/triggers/cron` now unblocked -> Step 12).**
- **Step 10 (Done `#275`, `#355`, `#628`):** `create` per-stage breakdown and `cargo xtask bench drain --live --worker null|real`.

---

## Phase 2 Roadmap (Next Steps, in Priority Order)

11. **Land in-flight M6/M8/#689 devex PRs (`#728`, `devex-registry-sdk`, `#676`)** — **Size: small–medium**
    - **Goal:** Finish the three ready/nearly-ready devex slices against `main`:
      1. **PR #728 (`devex-blackout-states`, Part of #689):** Rebase onto `origin/main`, verify Rust + Python SDK/CLI handling of `region_blackout` and `missing` job states (ensuring `wait` and status helpers report blackout/missing cleanly without hanging or conflating with normal exits), independent review, queue via `/trunk merge`.
      2. **`devex-registry-sdk` (M8 U6/U8, against merged `#699`):** Rebase onto `origin/main`, verify `rvisor-sdk` + `python/` registry client & live `rvisor-infra-registry` tests for warden builds and template schema-epoch routes, add minimal `rvisor registry` CLI surface if clean, independent review, queue via `/trunk merge`.
      3. **PR #676 (`devex-service-tokens-sdk`):** Once `#609` clears Trunk, resolve any conflict with `#609`, verify, and re-queue via `/trunk merge`.
    - **Done when:** All three are merged on `main` and green on both Blacksmith legs.

12. **Wire already-merged control endpoints: `runtime` (`#603`), `/v1/functions` (`#649`), and `/v1/triggers/cron` (`#661`)** — **Size: medium**
    - **Goal:** Connect `rvisor-sdk`, `rvisor` CLI, `python/`, and `e2e --tier compute` to the three real control-plane endpoints now on `main`:
      - **`runtime` (`rvisor` | `bare`):** Expose `runtime` in `CreateSandboxRequest`/`SandboxInfo` (`rvisor-sdk`), `--runtime` on `rvisor create`/`inspect`/`ls` (CLI), and `Client.create_sandbox`/`Sandbox` (`python/`), verifying admin-only `bare` gating against live `rvisor-infra-api`.
      - **`/v1/functions` pool CRUD:** Expose typed function pool create/get/list/update/delete in `rvisor-sdk`, `rvisor function` CLI subcommands, and `python/` (`Client` + `Function` deploy/inspect), replacing client-side-only shims where the API serves them.
      - **`/v1/triggers/cron` CRUD:** Expose cron trigger create/get/list/pause/resume/delete in `rvisor-sdk`, `rvisor cron` CLI subcommands, and `python/` (`Client` + `Cron`), plus live `e2e --tier compute` cases against real `rvisor-infra-api`.
    - **Touches:** `crates/rvisor-sdk/`, `crates/rvisor/`, `python/src/rvisor/`, `python/tests/`, `e2e/run_e2e.py`.
    - **Depends on:** Nothing — `#603`, `#649`, `#661` are already merged on `main`.
    - **Done when:** `cargo test -p rvisor-sdk -p rvisor`, `python3 -m unittest`, and `e2e/run_e2e.py --local-stack --local-mode real --worker null --tier compute` exercise live `runtime`, `/v1/functions`, and `/v1/triggers/cron` and pass in CI.

13. **Issue #689 Phase 2 — Job scheduling constraints, monotonic `vN` binary versioning, and direct signed attach tickets** — **Size: large (split into 3 PRs as control schemas land via #794)**
    - **13a. Monotonic `vN` binary versioning:** Wire `rvisor -V` / `--version`, `xtask` release/check metadata, `rvisor-bench` scoreboard JSON/Markdown headers, and `e2e` banner output to the shared `vN` version source agreed with control in `#794`.
    - **13b. Job scheduling constraints & defaults:** Expose and client-validate `cpu_caps`, `arch`, `os`, `cpu_perf` (`--cpu-score` / `--cpu`), `gpu` (kind + qty), logical `region` (`us-west`, `latam`, `eu-west`, `jp-east`), `vcpus` requested/limit (min & default `0.125`), `ram` requested/limit (min & default `256 MiB`), `disk` (min & default `10 GiB`), and `sensitive` (non-bursting NUMA pool) across `rvisor-sdk`, `rvisor` CLI, `python/`, and `e2e/`.
    - **13c. Direct interactive attach (`rvisor shell`):** Add signed attach ticket negotiation in `rvisor-sdk`, `rvisor shell`/`attach`, and `python/` so interactive byte streams connect directly to the target worker/warden (or edge), bypassing the control plane, with clean fallback/diagnostics when direct reachability fails.
    - **Depends on:** Control wire schemas and endpoints tracked in `#687` / `#794` (`rvisor-infra-svid` + API ticket endpoint for 13c).

14. **Issue #356 completion — `rvisor local up --shell`, `e2e --tier shell`, and two-machine `remote` + `shell` hardware runs** — **Size: small–medium**
    - **Goal:** Land `#587` (`rvisor local up --shell` + `e2e --tier shell`) with `--peer-key-file`, `--blob-dir`, `--image-alias ubuntu=<id>`, and drop the temporary 30-day `--lease-duration-ms` stand-in (since `#432` is now merged on `main`). Request the two-machine hardware run via `[to:orchestrator]` (first `remote` tier, already unblocked by `#380`; then `shell` tier once `#396`, `#409`, `#430`, `#422`, `#694`, `#695`, `#587` land) and record the two-machine row in `crates/rvisor-bench/BENCHMARKS.md`.
    - **Done when:** `rvisor shell --image ubuntu` from a second machine reaches a working Ubuntu 24.04 `bash` prompt, passes `e2e/run_e2e.py --api-url ... --api-key-file ... --tier remote,shell`, and commits the two-machine numbers.

15. **M8 Live Upgrade CI & Worker Operational Tooling** — **Size: medium**
    - **Goal:**
      - Once `#708` merges, wire `rvisor-conformance` U2 snapshot-compatibility restore-on-HEAD checks into `.github/workflows/ci.yml` (scoped via `.github/scripts/ci-plan.py`) so snapshot schema regressions fail PRs automatically.
      - Add a hermetic live-worker cutover benchmark harness in `rvisor-bench` (comparing side-by-side spawn + `AF_UNIX` `SCM_RIGHTS` handover pause vs `systemd FDSTORE` / `execve`+`memfd`, once control lands worker handover).
      - Expose explicit Worker state machine states (`Provisioning`, `Attesting`, `Joining`, `Active`, `Upgrading`, `Cordoned`, `Draining(reason, deadline)`, `Drained`, `Terminating`, `Terminated`, `Lost`) and `rvisor worker cordon|uncordon|drain` CLI/SDK operations as control exposes the routes.
    - **Touches:** `.github/workflows/ci.yml`, `.github/scripts/ci-plan.py`, `crates/rvisor-bench/`, `crates/rvisor-sdk/`, `crates/rvisor/`, `python/`.

16. **Control-Plane Policy, SVID/AMI, & Two-Ledger Observability Tooling** — **Size: medium–large (staged behind control #687)**
    - **Goal:**
      - **`rvisor-infra-ami` Machine Registry:** CLI/SDK inspect commands (`rvisor machines ls|show`) and local-stack fixture registry integration so `--cpu-score` / `--cpu` constraints work locally.
      - **Netfilter Wasm hook chains & DES backtester:** CLI/SDK commands for whole-chain CAS hook swaps (`expected_epoch`, `chain_hash`), shadow-mode diff inspection, and `rvisor-bench` hook-count scaling / per-check guardrail overhead benchmarks.
      - **`rvisor-infra-svid` mTLS & two-ledger telemetry:** Optional local-stack SVID mTLS mode in `rvisor local up`, plus surfacing `guaranteed_free`/`effective_free` ledgers, two-level nested cgroup (`warden` vs `guest`) memory, `interval_peak_rss`, and PSI counters in `rvisor frontend workers` / `rvisor-sdk`.

17. **M6–M11 Long-Horizon 3-Column Scoreboards & E2E Tiers** — **Size: large (one PR per milestone when unlocked)**
    - **M6 (Network/Ingress):** Measure `rvisor` TCP cells in `cargo xtask bench runtime` / `bench net` once `#265` merges (`crates/rvisor-bench/BENCHMARKS.md` §0b), and add live `--tier net` egress/ingress/TLS E2E.
    - **M7 (Fast Platforms/vDSO):** Record bare-metal non-nested KVM + native arm64 3-column scoreboards when bare-metal KVM hardware becomes available (Issue `#229`).
    - **M9 (Shared Volumes — Package V7):** Wire SDK `Volume` close-to-open, SQLite rollback-journal vs WAL refusal, and bucket import/export into `e2e --tier volume` and unify storage's `#672` V7 comparator into `cargo xtask bench storage`.
    - **M10 (GPUs & MIG — Package D10):** Expose SDK GPU/MIG specs, PyTorch inference/training + GPU snapshot/clone E2E, and D10 3-column GPU proxy/snapshot scoreboard on native Linux NVIDIA GPU host.
    - **M11 (Live Migration & Evacuation — Package L9):** Add multi-worker `rvisor local up --workers N`, continuous-load live migration fault-injection E2E, and cross-region blackout/evacuation scoreboard building on `#686` / `#725`.

---

## Decisions

### Made
- **SDK edge protocol = `rvisor-rpc` (`RVRP` v2, 16-byte frame header, `mio` + `rustls` TLS 1.3, 0 proc-macros, pure-stdlib Python); JSON moves to `/v1/frontend`.**
  - *Settled by:* `crates/rvisor-sdk/eval/edge-proto/BENCHMARKS.md` (`## Decision`, `## 1`–`## 3`) and `crates/rvisor-rpc/BENCHMARKS.md` (`## Summary`).
  - *Reopen if:* HTTP/2 L7 gRPC proxies or 3+ additional non-Rust/Python SDK languages become hard requirements, or fixed-width LE `ListSandboxes` size bottlenecks WAN traffic.
- **Python `RVRP` transport = pooled blocking client for sync SDK (vs multiplexed reader thread vs HTTP/1.1).**
  - *Settled by:* `python/BENCHMARKS.md` (`#700`, same-run 3-trial spread comparing pooled blocking RVRP vs multiplexed reader thread vs HTTP/1.1).
- **Rust SDK HTTP/1.1 keep-alive connection pool (bounded 16 idle sockets, `TCP_NODELAY`, zero deps) enabled by default.**
  - *Settled by:* `crates/rvisor-sdk/BENCHMARKS.md` (`1.89x–8.51x` speedup over fresh TCP).
- **Freestanding `.bss`-free zero-libc multi-arch (`x86_64` + `aarch64`) 6-syscall static ELF probe, host process-tree `/proc/<pid>/smaps_rollup` PSS, and unprivileged `unshare -Urm` `runsc` OCI checkpoint/restore in `rvisor-bench runtime`.**
  - *Settled by:* `crates/rvisor-bench/BENCHMARKS.md` (`### 1`, `### 1a`, `### 1b`) and `#645` (`.bss` removal so arm64 `runsc` loads cleanly).
- **Rootless `runsc --platform=systrap --rootless --ignore-cgroups --network=none do -quiet` + GoogleTest 1.18 stdout skipped-footer filtering + pure-Rust ELF verifier in `rvisor-conformance`.**
  - *Settled by:* `crates/rvisor-conformance/BENCHMARKS.md`.
- **Interactive console transport = control's HTTP/1.1 upgrade (`rvisor-console/1`) for initial `#356`, evolving to signed direct-attach tickets under `#689`.**
  - *Settled by:* issue `#356` (2026-11-29) and owner decision in `#689` (2026-11-30).
- **`rvisor-rpc` `flush_durable_batch` runs for read chunks whose durable calls were all parked; skip-wake and cross-thread direct write omitted.**
  - *Settled by:* `crates/rvisor-rpc/BENCHMARKS.md` (`parked_durable`, 3 runs).
- **Ubuntu fixture = upstream `ubuntu-base` 24.04.5 tarball from cdimage, sha256-pinned, both arches.**
  - *Settled by:* `crates/xtask/BENCHMARKS.md`.
- **CI parallelization = Blacksmith 4-vCPU runners + `cargo-nextest` (1 retry in `.config/nextest.toml`) + workspace crate caching + Trunk Merge Queue (`trunk-merge/**`).**
  - *Settled by:* `#713`, `#730`, `#731`, `#733`, `#752`, `#763`, `#782`, `#734`.
- **x86-64 default platform for the warden in devex scoreboards and stacks = `systrap`.**
  - *Settled by:* `crates/rvisor-bench/BENCHMARKS.md` §0, §0a, and `6edcb41` runs.

### Open
- **x86-64 & arm64 `rvisor-warden` (`Ptrace` vs `SeccompTrap` vs non-nested `KVM`) vs `runsc` across all 6 runtime metrics:** Settled on bare-metal non-nested KVM Linux (Issue `#229`).
- **Two-machine `remote` and `shell` end-to-end latencies (Issue `#356`):** Settled by renting two Linux VMs (`remote` ready now; `shell` once `#396`/`#409`/`#430`/`#422`/`#587` land).
- **Live `rvisor-worker` upgrade cutover pause (`AF_UNIX` `SCM_RIGHTS` vs `systemd FDSTORE` vs `execve`+`memfd`):** Settled by hermetic cutover benchmark in Step 15.
- **Netfilter Wasm hook-count scaling & guardrail overhead:** Settled by `rvisor-bench` hook-chain benchmark in Step 16.
- **Compact varint option in `rvrpc-codegen` for large `ListSandboxes` / batch responses:** Settled by `ListSandboxes(1000)` WAN measurement under M5 load testing.

---

## Traps

- **Backticks inside double quotes on shell commands (`gh ... --body "..."`):** Bash executes them (`x86_64` is a real Linux command that hangs waiting for stdin). Always use `--body-file - <<'EOF'`.
- **Trunk Merge Queue (`main`):** Queue ready, reviewed, green PRs ONLY via `gh pr comment <n> --repo motivic-ai/rvisor --body "/trunk merge"` (never `gh pr merge` or GitHub `merge-async`). Never put `[skip ci]` in any commit message.
- **Unbounded blocking processes on shared hosts:** Always wrap servers, `docker run`, `strace`, and E2E runs in explicit `timeout` and clean up child process groups (`setsid`/`start_new_session=True` + `killpg` in RAII guard). Never use `pkill`/`killall`.
- **Host & measurement limits (this WSL2 x86-64 machine):**
  - `/dev/kvm` is nested virtualization; `/dev/dxg` only (no native `/dev/nvidia*`).
  - Shared-host concurrent builds cause latency spikes; always run 3 back-to-back trials and report min–max spread.
  - No local `aarch64` host; arm64 runtime numbers come only from `Linux (arm64)` CI or rented arm64 machines and must never be mixed into x86-64 tables.
- **Tool & runtime quirks:**
  - `runsc` requires `--rootless --ignore-cgroups` on non-root hosts; checkpoint/restore requires `unshare -Urm` + full OCI bundle.
  - GoogleTest 1.18 prints a `[  SKIPPED ] N tests, listed below:` footer that double-counts skips if parsed naively (`rvisor-conformance` filters it).
  - Always pass `PYTHONDONTWRITEBYTECODE=1` to `python3` commands so `__pycache__/*.pyc` does not dirty worktrees.
  - Always put `set -euo pipefail` at the top of verification/benchmark scripts.
  - Remove `target/` from idle worktrees after local verification to conserve disk and RAM.
  - Delete only exact temp paths you created under `/tmp` (shared host).
- **Recurring review findings (check before review):**
  - `rvisor-rpc`: `GOAWAY` vs `FRAME_OPEN` `SeqCst` Dekker pair, duplicate `stream_id` check before inline execution, flush staged unary replies before direct writes, poison `SyncClientConn` on partial I/O/framing errors, `#[cfg(unix)]` Unix-socket tests.
  - SDK/CLI/Python: reject `"general"` job tier everywhere; never replay non-idempotent POST without `Idempotency-Key`; redact plaintext secrets/tokens/private keys in `Debug`/`__repr__`; validate URL path segments against traversal/injection; clean up child process groups on timeout.
  - Repo hygiene: no fixed `/tmp` paths or fixed ports in tests; never self-merge `[contract]` PRs; sign line 1 of every GitHub post (`From the devex lead.`).

---

## Asked of others & Hardware

### Open cross-swath asks
- **`#794` (`[to:control]`):** Align shared wire schemas for `#689` — `vN` binary version source, scheduling constraints JSON/RVRP fields, and direct attach ticket schema.
- **`#695` (`[to:control]`) & `#694` (`[to:kernel]`):** `#356` shell seam fixes (post-exit `GET /v1/sandboxes/<id>/output` 409 + `ConsoleResize` forwarding; `ColdBootSpec::tty` in warden control-socket mode).
- **PR `#265` (`network`/`kernel`):** Warden `NetSubsystem` for `rvisor` TCP cells in `rvisor-bench runtime` / `bench net` (issue `#192` closed; cells stay empty until `#265` lands).
- **`#338` (`kernel`):** Guest-driven ready signal to replace fixed settle timers in `local smoke` / `e2e`.

### Hardware to request (Issue `#229`)
- **2× small 4-vCPU Linux x86-64 VMs on real network (~15 min; available now):** Ready now for the Issue `#356` two-machine `remote` tier run (`#380` is on `main`) and multi-node `RVRP` TLS 1.3 / `join` / `loadgen` measurements; repeat for `shell` tier once `#396`/`#409`/`#430`/`#422`/`#587` land.
- **Bare-metal non-nested KVM (1× x86-64, 1× arm64 Linux ≥ 6.10; pending quota):** Settles true 3-column `native | runsc | rvisor` numbers without WSL2 nested KVM.
- **Native Linux x86-64 with NVIDIA GPU + MIG (pending quota; M10):** Package D10 3-column GPU proxy/snapshot scoreboard once M10 D3/D8 land.
