# Devex Swath — Roadmap

Last full pass at `origin/main` `54f3fd0a` (2026-11-30; Phase 2 refresh covering issues `#792` and `#689`). Swath owns: `crates/rvisor`, `crates/rvisor-sdk`, `python/`, `e2e/`, `crates/rvisor-guest`, `crates/rvisor-conformance`, `crates/rvisor-bench`, `crates/xtask`, `.github/workflows/ci.yml`, `.github/scripts/ci-plan.py`, `.config/nextest.toml`, `docker/`, and `docs/swaths/devex.md`. Shared contract crate authored by devex (orchestrator merges `[contract]` PRs): `crates/rvisor-rpc`.

---

## State on `main` (`54f3fd0a`)

- **`xtask` policy & lint gate (`crates/xtask`):** Enforces Rule 1/H1 crate DAG, Rule 4 `#![forbid(unsafe_code)]` allowlist (zero exemptions), Rule 5 workspace deps, toolchain alignment (`1.100.0`), `rustfmt`, `cargo check --workspace --all-targets`, and `cargo clippy --workspace --all-targets -- -D warnings`.
- **Multi-arch static musl & pinned Ubuntu fixtures (`crates/xtask`, `fixtures/`):** Atomically builds `aarch64-linux-musl/{spinloop,spinloop-raw-sigaction}` and `x86_64-linux-musl/spinloop`, fetches sha256-pinned Alpine v3.21 `busybox-static-1.37.0-r14` (`#263` `72e8c180`) and upstream `ubuntu-base` 24.04.5 tarballs (`#405` `bfe04a82`) for both arches with offline cache reuse.
- **CI workflow, Blacksmith runners, `cargo-nextest`, & Trunk Merge Queue (`.github/workflows/ci.yml`, `.github/scripts/ci-plan.py`, `.config/nextest.toml`, `docker/dev.Dockerfile`):** 2-arch CI (`Linux (x86_64)` and `Linux (arm64)` on 4-vCPU Blacksmith runners) with change-scoped planning (`ci-plan.py`), `cargo-nextest` parallel execution + single scheduling-flake retry (`#763`, `#782`), workspace crate caching, `trunk-merge/**` queue triggers without duplicate push runs (`#713`, `#730`, `#731`, `#733`, `#752`), active **Trunk Merge Queue** (`/trunk merge`, `#734`), arm64 ENOSPC fix (`#915`, closes `#905`: `CARGO_INCREMENTAL=0`, `CARGO_PROFILE_{DEV,TEST}_DEBUG=0`, `shared-key: ci-debug0`, and reusing step 11/17 artifacts in step 21 I1 suite), automatic U2 snapshot-compat CI gating on `rvisor-warden-snapshot` (`#708`), guarded `tcp_rtt_us`/`tcp_bulk_mbps` checks (`#865`), and `rvisor-bench -> rvisor-infra-scheduler` planning edge (`#914`).
- **`rvisor-guest` (`crates/rvisor-guest`):** Zero-dep guest library & CLI for `/run/rvisor/{events,maintenance,hold,meta,snapshot,fork,lifetime,load,signal}` and cgroup v2 limits, structured transaction error parsing, live `rvisor-warden` S8 test (`#662`), and `/run/rvisor/signal` library, CLI, and live warden test matching kernel `#652` (`#870`).
- **`rvisor-sdk` (`crates/rvisor-sdk`):** Zero-dep pooled HTTP/1.1 keep-alive + unified `RVRP` v2 (`rvrp://`/`rvrps://`) Rust client covering:
  - Sandbox lifecycle (`on-demand`/`spot`/`batch` with `within_ms` & `batch_start_deadline_unix_ms` via `#595`, inline-spec `argv`/`env`/`tty` + `spec_digest` via `#589`, non-idempotent replay guard via `#557`, `RVISOR_API_KEY_FILE` via `#380`, `region_blackout` & `missing` job states via `#728`).
  - M3 snapshot, clone, and resume over HTTP + `RVRP` (`SnapshotSandbox`/`RestoreSandbox`, `#609`).
  - Interactive console (`attach_console` -> `ConsoleSession`/`ConsoleWriter`, `sandbox_output`, heartbeats & 503 retry via `#424`, `#547`).
  - M5/M6 & compute surfaces: `/v1/frontend/*`, `/v1/aliases*`, `/v1/tenants*`, `/v1/ingress/routes`, `/v1/ingress/domains`, `/v1/ingress/certs` & `/v1/ingress/acme/*` (`#711`), service bearer tokens `/v1/services/*/tokens`, `/v1/service-tokens`, and ingress `auth_mode` (`#676`), `/v1/functions` (`#649`) & `/v1/triggers/cron` (`#661`) CRUD (`#854`).
  - M8 U6/U8 registry client: `rvisor-infra-registry` warden builds, template schema-epoch routes (`#699`), snapshots, families, profiles, and GC (`#846`).
- **`rvisor` CLI & local stack (`crates/rvisor`):**
  - Subcommands: `sandbox` (`create`/`get`/`list`/`terminate`/`wait`/`snapshot`/`clone`/`resume`/`shell`/`attach`/`output`, `#609`, `#728`), `frontend`, `alias`, `tenant`, `ingress` (routes, domains, certs, acme, `auth_mode`, `#676`, `#711`), `service-token` (`#676`), `function` & `cron` (`#854`), `local up` / `local smoke`.
  - `rvisor local up --mode real --worker null|real` with `--listen`, `--api-key-file`, `--client-env`, `--insecure-no-auth`, `--workers N`, `--shell` / `--ubuntu-tarball` Ubuntu seeding (`#587`), mode-`0600` `--peer-key-file` wiring for `#396` (`#881`), dropped 30-day `--lease-duration-ms` stand-in for `WorkerKind::Warden` after `#432` (`#881`), `RVISOR_RPC_URL`, `RVISOR_DATA_URL`, real-worker musl fixture seeding, and `SIGTERM`/`SIGINT` process-group reaping (`#270`, `#380`).
  - `rvisor shell --image <alias|66-hex> [-e KEY=VAL] [--no-tty] [-- cmd...]` with heartbeats, 503 retry, console error hints, and `~.` escape (`#424`, `#547`, `#589`).
- **Python SDK (`python/src/rvisor/`):** Zero-dep Modal-style Python 3.10+ SDK (`from rvisor import rvisor`, `App`, `Sandbox`, `Image`, `Secret`, `Volume`, `frontend`/`aliases`/`tenants`/`ingress` including TLS certs & ACME via `#711`, service bearer tokens & `auth_mode` via `#676`, M3 snapshot/clone/resume via `#609`, `region_blackout`/`missing` states via `#728`, `rvisor-infra-registry` warden builds & template epochs via `#846`, `/v1/functions` & `/v1/triggers/cron` via `#854`, `ConsoleSession`/`Sandbox.interact`, `JobTier.BATCH` + `within_ms` via `#595`, inline-spec `argv`/`env`/`tty` via `#589`, `RVISOR_API_KEY_FILE` via `#380`), binary `RVRP` v2 transport with pooled blocking vs multiplexed reader vs HTTP/1.1 benchmark (`#700`), and `RVDT` data client (`Ring`/`Queue`/`Dict`/`Counter`/`Lock`/`RLock`/`RWLock`/`Future`) with `DrainingError` + stream-0 shutdown notice (`#570`), `QueueStatsV2` `oldest_queued_age_ms` (`#631` / `#616`), and `file:///run/rvisor/data` chardev fd transport (`#631` / `#618`).
- **Unified tiered E2E suite (`e2e/run_e2e.py`):** Tiers `g1`, `rpc`, `frontend`, `m3` (`#609`), `m5`, `data`, `compute`, `perf`, `remote` (`#380`), `shell` (`#587`), plus `--runtime-bench` and `--self-test`.
- **`rvisor-conformance` (`crates/rvisor-conformance`):** Static gVisor syscall test builder/verifier (`263/263` static x86-64 ELFs + `10/10` helpers), parallel 3-column runner (`native | runsc | rvisor`) with staged guest root (`--rootfs`, `#525`), multi-platform `--rvisor-platforms` matrix (`#703`, M7), native `strace` `triage`, live Gate G1 `acceptance_i1` on `arm64` CI, and M8 U2 snapshot format compatibility corpus & restore-on-HEAD suite (`#708`, CI-gated on `rvisor-warden-snapshot`).
- **`rvisor-bench` (`crates/rvisor-bench`):** `null-worker` (with automatic worker lease renewal & self-fencing matching `#432`, `#914`), `loadgen`, `join --live`, `drain --sim` & `drain --live --worker null|real` (`#628`), `create` per-stage breakdown (`#275`, `#355`), M3 S7 `snapshot` size-scaling & multi-clone PSS density scoreboard (`#667`), settled 3-column loopback TCP scoreboard on `main` after `#265` (`#865`), 3-column `runtime` (`.bss`-free multi-arch freestanding probe `#645`; post-`#515` 3-trial 9-row scoreboard `#945` where `rvisor` leads `runsc` on 8/9 rows with zero overlap, including libc-shaped `getpid` `290.77–301.54 ns` vs `399.13–422.59 ns`), `bench storage` (`#465`), and 3-trial post-`#430`/`#515` `workloads` scoreboard (`#482`, `#932`: `bash -lc true` and `glibc /usr/bin/true` pass in `rvisor`; `busybox` ~4.2–4.7× faster and 3,000-file tree ~2.1–2.9× faster than `runsc`).
- **`crates/rvisor-rpc` (`RVRP` v2 unified transport):** `#![forbid(unsafe_code)]`, `0` proc-macros, `mio` + `rustls` TLS 1.3, dual-target `rvrpc-codegen` (Rust + pure-stdlib Python), parked-durable flush hook (`#425`), EOF-chunk reply delivery (`#488`), and `SnapshotSandbox`/`RestoreSandbox` (`#355`).

---

## In flight (`54f3fd0a`)

### In Trunk Merge Queue (approved & green)
- **PR `#864` (M9 V7):** `cargo xtask bench storage` unifying storage's V7 comparator (`#672`).
- **PR `#903` (Closes `#875`):** `rvisor-conformance` `tier3`/`net-sockets` preset and baseline.
- **PR `#856` (Step 15):** `cargo xtask bench cutover` comparing `SCM_RIGHTS` vs `execve+memfd` worker handover pause.
- **PR `#877` (Step 12):** `runtime` (`rvisor|bare`) across `rvisor-sdk`, `rvisor` CLI, and `python/` (against `#603`).
- **PR `#912` (Step 17 M6):** `e2e --tier net` live network egress/ingress/TLS suite.
- **PR `#966` (Step 16 / M11):** `WorkerInfo` topology fields (`region_id`, `az_id`, `vpc_id`, `cpus`, `mem_mb`).
- **PR `#971` (Step 14 / Issue `#859`):** Two-machine AWS EC2 `c7i.xlarge` `g1,rpc,remote` hardware benchmark (60/60 real-guest lifecycles, `get_sandbox_rtt_ms` p50 `0.614–0.789 ms`, `create_to_ready_ms` p50 `26.19–27.20 ms`).

### Approved & green, staged cleanly behind adjacent Trunk PRs
- **PR `#897` (Step 12, behind `#877`):** `/v1/workflows` (`#705`) across `rvisor-sdk`, `rvisor` CLI, and `python/`.
- **PR `#933` (Step 16, behind `#877`):** `rvisor machines` CLI backed by `rvisor-infra-ami`.
- **PR `#958` (behind `#903`):** Post-`#430`/`#265`/`#515` x86-64 `g1`/`tier1`/`tier2` 3-column conformance baseline.
- **PR `#965` (Step 12, behind `#912`):** Live `/v1/functions` & `/v1/triggers/cron` CRUD in `e2e --tier compute`.

### Active WIP
- Dropping the remaining `WorkerKind::Null` lease stand-in in `crates/rvisor/src/local.rs` and emitting remote `RVISOR_RPC_URL` in `--client-env` (`#859` follow-up).

### Cross-swath dependencies landed vs still open
- **Newly landed on `main`:** `#265` (warden `NetSubsystem`), `#430` (stock Ubuntu 24.04 userland under warden), `#486` (`rvisor-worker --net` switch NIC wiring), `#515` (x86-64 systrap adaptive spin by default), `#652` (`/run/rvisor` snapshot transactions & signal), `#670` (guest `/run/rvisor/data` RingPair fast path), `#705` (`/v1/workflows` CRUD & durable runs), `#848` (`ConsoleResize` forwarding for `#695`), `#861` (M8 signed `vN` warden build delivery & pager restart continuity), `#867` (two-ledger bursting & Netfilter `HookChain`), `#872` & `#946` (`rvisor-infra-svid` mTLS 1.3 + `AttachTicket` + GCP attestor), `#873` & `#942` (`rvisor-infra-ami` Machine Registry, `BinaryVersion`, Linux sysfs/procfs/PCI probe & AMI hillclimbing), `#887` (2-host real-NIC mode in `guest_tcp_3col`), `#920` (scheduler admission wiring for `ami`/`svid`), `#944` (arm64 host facts & AMI `cpu_caps`).
- **Completed hardware runs:** `#859` (two-machine AWS EC2 `c7i.xlarge` `remote` tier, recorded in `#971`); earlier runs `#710`, `#533`, `#526`/`#537`, `#550`, `#828`/`#947`.
- **Still open / tracked in peer swaths:** `#913` (`[contract][control]` shared `vN` binary version source), remaining `#695` (post-exit `GET /v1/sandboxes/<id>/output` 409; `ConsoleResize` landed in `#848`), `#409` (control/storage create by `image`/`argv`/`env`/`tty`), `#422` + `#694` (kernel `--tty` & `ColdBootSpec::tty`), `#338` (guest-driven ready signal), `#687` / `#794` (control wire schemas for scheduling constraints & direct attach ticket API endpoint), `#895` (DES backtester).

---

## Completed Milestones (Steps 1–11 summary)

- **Step 1 (Done, `#251`, `#645`, `#945`):** 3-column runtime scoreboard (`native | runsc | rvisor`) across `systrap`/`kvm`/`ptrace`, arm64 `runsc` probe fix, and post-`#515` 9-row baseline (`rvisor` leads `runsc` on 8/9 rows).
- **Step 2 (Done, `#282`, `#493`, `#525`, `#703`):** x86-64 `rvisor-conformance` 3-column baselines, staged `--rootfs`, unified per-case counting, and M7 `--rvisor-platforms` matrix (`#903` `tier3`/`net-sockets` & `#958` post-`#430`/`#265`/`#515` refresh in flight).
- **Step 3–4 (Done, `#185`, `#231`, `#287`, `#425`, `#488`, `#700`):** Unified `RVRP` v2 in `rvisor-rpc`, SDK/CLI/local-stack/Python adoption, and Python pooled vs mux RVRP benchmarks.
- **Step 5–5a (Done, `#270`, `#380`, `#881`; `#859` remote hardware run recorded in `#971`):** `rvisor local up --worker real --workers N` + remote stack (`--listen`, `--api-key-file`, `--client-env`, `e2e --tier remote`).
- **Step 6 (Done, `#465`, `#345`, `#865`):** `cargo xtask bench storage` (`#864` unifies V7 `#672`) and settled 3-column loopback TCP scoreboard (`#865`, guarded in CI).
- **Step 7 (Done, `#424`, `#547`, `#589`, `#587`):** `rvisor shell --image`, `attach`, `output`, heartbeats, 503 retry, `~.` escape, `rvisor local up --shell` Ubuntu seeding, and `e2e --tier shell`.
- **Step 8 (Done, `#609`, `#667`, `#662`, `#870`):** M3 snapshot/clone/resume SDK/CLI/Python/e2e, S7 snapshot size-scaling/PSS scoreboard, and `rvisor-guest` S8 + `/run/rvisor/signal`.
- **Step 9 (Done, `#595`, `#854`):** `batch` tier with `within_ms` and `/v1/functions` + `/v1/triggers/cron` CRUD across SDK/CLI/Python.
- **Step 10 (Done, `#275`, `#355`, `#628`, `#914`):** `create` per-stage breakdown, `cargo xtask bench drain --live --worker null|real`, and `null-worker` lease renewal/self-fencing.
- **Step 11 (Done, `#728`, `#846`, `#676`, `#708`):** `region_blackout`/`missing` job states, `rvisor-infra-registry` Rust + Python SDK (M8 U6/U8), service bearer tokens & ingress `auth_mode`, and M8 U2 snapshot-compat conformance corpus + CI gating.

---

## Phase 2 Roadmap (Remaining Steps, in Priority Order)

12. **Complete control compute endpoints: `runtime` (`#603`), `/v1/functions` (`#649`), `/v1/triggers/cron` (`#661`), and `/v1/workflows` (`#705`)** — **Nearly done**
    - **Done on `main`:** `/v1/functions` & `/v1/triggers/cron` CRUD across `rvisor-sdk`, `rvisor` CLI, and `python/` (`#854`).
    - **In flight (approved & green):** `#877` (`runtime` `rvisor|bare` across SDK/CLI/Python, queued in Trunk), `#897` (`/v1/workflows` across SDK/CLI/Python, staged behind `#877`), `#965` (live `/v1/functions` & `/v1/triggers/cron` CRUD in `e2e --tier compute`, staged behind `#912`).
    - **Remaining:** Land `#877`, `#897`, `#965`, and add `runtime=bare` + `/v1/workflows` live cases to `e2e --tier compute`.
    - **Done when:** `cargo test -p rvisor-sdk -p rvisor`, `python3 -m unittest`, and `e2e/run_e2e.py --local-stack --local-mode real --worker null --tier compute` exercise live `runtime`, `/v1/functions`, `/v1/triggers/cron`, and `/v1/workflows` in CI.

13. **Issue `#689` Phase 2 — Monotonic `vN` binary versioning, job scheduling constraints, and direct signed attach tickets** — **Size: large (split into 3 PRs as control schemas land via `#794`)**
    - **13a. Monotonic `vN` binary versioning:** Wire `rvisor -V` / `--version`, `xtask` release/check metadata, `rvisor-bench` scoreboard JSON/Markdown headers, and `e2e` banner output to the shared `vN` version source (waiting on `[contract][control]` `#913`).
    - **13b. Job scheduling constraints & defaults:** Expose and client-validate `cpu_caps`, `arch`, `os`, `cpu_perf` (`--cpu-score` / `--cpu`), `gpu` (kind + qty), logical `region` (`us-west`, `latam`, `eu-west`, `jp-east`), `vcpus` requested/limit (min & default `0.125`), `ram` requested/limit (min & default `256 MiB`), `disk` (min & default `10 GiB`), and `sensitive` (non-bursting NUMA pool) across `rvisor-sdk`, `rvisor` CLI, `python/`, and `e2e/`.
    - **13c. Direct interactive attach (`rvisor shell`):** Add signed attach ticket negotiation in `rvisor-sdk`, `rvisor shell`/`attach`, and `python/` so interactive byte streams connect directly to the target worker/warden (or edge), bypassing the control plane, with clean fallback/diagnostics when direct reachability fails (waiting on control API ticket endpoint; `AttachTicket` landed in `rvisor-infra-svid` `#872`).

14. **Issue `#356` completion — `local.rs` cleanup & two-machine `--tier shell` hardware run** — **Size: small**
    - **Done:** `#587` (`rvisor local up --shell` + `e2e --tier shell`), `#881` (multi-worker `--workers N`, mode-`0600` `--peer-key-file`, dropped `WorkerKind::Warden` 30-day lease stand-in), and `#859` two-machine AWS EC2 `c7i.xlarge` `g1,rpc,remote` hardware run (recorded in `#971`, queued in Trunk).
    - **Remaining:** Drop the remaining `WorkerKind::Null` lease stand-in in `crates/rvisor/src/local.rs` and emit remote `RVISOR_RPC_URL` in `--client-env` (`#859` follow-up, active WIP), then run the two-machine `--tier shell` hardware run once `#409`, `#422`, `#694`, and remaining `#695` (post-exit output 409) land on `main`.
    - **Done when:** `rvisor shell --image ubuntu` from a second machine reaches a working Ubuntu 24.04 `bash` prompt, passes `e2e/run_e2e.py --client-env ... --tier remote,shell`, and records the two-machine `shell` numbers.

15. **M8 Live Upgrade CI & Worker Operational Tooling** — **Size: medium**
    - **Done / Queued:** U2 snapshot-compat CI gating (`#708` merged); `cargo xtask bench cutover` comparing `SCM_RIGHTS` vs `execve+memfd` (`#856`, queued in Trunk).
    - **Remaining:**
      - Wire `rvisor local up --net` (`#486` worker switch NIC wiring).
      - Expose explicit Worker state machine states (`Provisioning`, `Attesting`, `Joining`, `Active`, `Upgrading`, `Cordoned`, `Draining(reason, deadline)`, `Drained`, `Terminating`, `Terminated`, `Lost`) and `rvisor worker cordon|uncordon|drain` CLI/SDK operations once control exposes the API routes.
    - **Touches:** `crates/rvisor-sdk/`, `crates/rvisor/`, `python/`.

16. **Control-Plane Policy, SVID/AMI, & Two-Ledger Observability Tooling** — **Size: medium–large (staged behind control API routes)**
    - **In flight (approved & green):** `#966` (`WorkerInfo` topology fields `region_id`/`az_id`/`vpc_id`/`cpus`/`mem_mb`, queued in Trunk) and `#933` (`rvisor machines` CLI backed by `rvisor-infra-ami`, staged behind `#877`).
    - **Remaining:**
      - **`rvisor-infra-ami` probe:** `rvisor machines probe` (`#942`) and local-stack fixture registry integration so `--cpu-score` / `--cpu` constraints work locally.
      - **Netfilter Wasm hook chains & DES backtester (`#867`, `#895`):** CLI/SDK commands for whole-chain CAS hook swaps (`expected_epoch`, `chain_hash`), shadow-mode diff inspection, and `cargo xtask bench hooks` / DES backtester integration once control exposes API routes.
      - **`rvisor-infra-svid` mTLS & two-ledger telemetry (`#872`, `#946`, `#867`):** Optional local-stack SVID mTLS mode in `rvisor local up`, plus surfacing `guaranteed_free`/`effective_free` ledgers, two-level nested cgroup (`warden` vs `guest`) memory, `interval_peak_rss`, and PSI counters in `rvisor frontend workers` / `rvisor-sdk`.

17. **M6–M11 Long-Horizon 3-Column Scoreboards & E2E Tiers** — **Size: large (one PR per milestone when unlocked)**
    - **M6 (Network/Ingress — nearly done):** Settled loopback TCP scoreboard merged & guarded in CI (`#865`); `e2e --tier net` (`#912`) queued in Trunk.
    - **M7 (Fast Platforms/vDSO):** Record bare-metal non-nested KVM + native arm64 3-column scoreboards when bare-metal KVM hardware becomes available (Issue `#229`).
    - **M9 (Shared Volumes — Package V7):** Unified `cargo xtask bench storage` (`#864`) queued in Trunk; wire SDK `Volume` close-to-open, SQLite rollback-journal vs WAL refusal, and bucket import/export into `e2e --tier volume`.
    - **M10 (GPUs & MIG — Package D10):** Expose SDK GPU/MIG specs, PyTorch inference/training + GPU snapshot/clone E2E, and D10 3-column GPU proxy/snapshot scoreboard on native Linux NVIDIA GPU host.
    - **M11 (Live Migration & Evacuation — Package L9):** Multi-worker `rvisor local up --workers N` merged (`#881`); add continuous-load live migration fault-injection E2E and cross-region blackout/evacuation scoreboard building on `#686` / `#725`.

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
  - *Settled by:* `crates/rvisor-bench/BENCHMARKS.md` (`### 1`, `### 1a`, `### 1b`), `#645` (`.bss` removal so arm64 `runsc` loads cleanly), and `#945` (post-`#515` 9-row baseline: `rvisor` leads `runsc` on 8/9 rows with zero overlap).
- **Rootless `runsc --platform=systrap --rootless --ignore-cgroups --network=none do -quiet` + GoogleTest 1.18 stdout skipped-footer filtering + pure-Rust ELF verifier in `rvisor-conformance`.**
  - *Settled by:* `crates/rvisor-conformance/BENCHMARKS.md`.
- **Interactive console transport = control's HTTP/1.1 upgrade (`rvisor-console/1`) for initial `#356`, evolving to signed direct-attach tickets under `#689`.**
  - *Settled by:* issue `#356` (2026-11-29) and owner decision in `#689` (2026-11-30).
- **`rvisor-rpc` `flush_durable_batch` runs for read chunks whose durable calls were all parked; skip-wake and cross-thread direct write omitted.**
  - *Settled by:* `crates/rvisor-rpc/BENCHMARKS.md` (`parked_durable`, 3 runs).
- **Ubuntu fixture = upstream `ubuntu-base` 24.04.5 tarball from cdimage, sha256-pinned, both arches.**
  - *Settled by:* `crates/xtask/BENCHMARKS.md`.
- **CI parallelization & disk budget = Blacksmith 4-vCPU runners + `cargo-nextest` (1 retry in `.config/nextest.toml`) + `CARGO_INCREMENTAL=0` / `CARGO_PROFILE_{DEV,TEST}_DEBUG=0` (`shared-key: ci-debug0`) + Trunk Merge Queue (`trunk-merge/**`).**
  - *Settled by:* `#713`, `#730`, `#731`, `#733`, `#752`, `#763`, `#782`, `#734`, `#915`.
- **x86-64 default platform for the warden in devex scoreboards and stacks = `systrap`.**
  - *Settled by:* `crates/rvisor-bench/BENCHMARKS.md` §0, §0a, `#932`, `#945`.
- **Settled 3-column loopback TCP scoreboard guarded in CI (`tcp_rtt_us` / `tcp_bulk_mbps`).**
  - *Settled by:* `crates/rvisor-bench/BENCHMARKS.md` §0b-2 and `#865` (after `#265`).

### Open
- **x86-64 & arm64 `rvisor-warden` (`Ptrace` vs `SeccompTrap` vs non-nested `KVM`) vs `runsc` across all runtime metrics:** Settled on bare-metal non-nested KVM Linux (Issue `#229`).
- **Two-machine `shell` end-to-end latency (Issue `#356`):** `remote` tier settled in `#859` / `#971` (AWS EC2 `c7i.xlarge`); `shell` tier settles once `#409`/`#422`/`#694`/remaining `#695` land.
- **Live `rvisor-worker` upgrade cutover pause (`AF_UNIX` `SCM_RIGHTS` vs `execve`+`memfd`):** Harness queued in `#856` (`cargo xtask bench cutover`).
- **Netfilter Wasm hook-count scaling & guardrail overhead:** Settled by `cargo xtask bench hooks` in Step 16 once control exposes API routes.
- **Compact varint option in `rvrpc-codegen` for large `ListSandboxes` / batch responses:** Settled by `ListSandboxes(1000)` WAN measurement under M5 load testing.

---

## Traps

- **Backticks inside double quotes on shell commands (`gh ... --body "..."`):** Bash executes them (`x86_64` is a real Linux command that hangs waiting for stdin). Always use `--body-file - <<'EOF'`.
- **Trunk Merge Queue (`main`):** Queue ready, reviewed, green PRs ONLY via `gh pr comment <n> --repo motivic-ai/rvisor --body "/trunk merge"` (never `gh pr merge` or GitHub `merge-async`). Never put `[skip ci]` in any commit message.
- **Unbounded blocking processes on shared hosts:** Always wrap servers, `docker run`, `strace`, and E2E runs in explicit `timeout` and clean up child process groups (`setsid`/`start_new_session=True` + `killpg` in RAII guard). Never use `pkill`/`killall`.
- **Host & measurement limits (WSL2 x86-64 dev host):**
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
- **`#913` (`[contract][control]`):** Shared `vN` binary version source needed for Step 13a (`rvisor -V`, `xtask`, `rvisor-bench`, `e2e`).
- **`#794` (`[to:control]`):** Align shared wire schemas for `#689` — scheduling constraints JSON/RVRP fields and direct attach ticket API endpoint (Step 13b/13c).
- **`#695` (`[to:control]`) & `#694` (`[to:kernel]`):** Remaining `#356` shell seam fixes (post-exit `GET /v1/sandboxes/<id>/output` 409; `ConsoleResize` forwarding already landed in `#848`; `ColdBootSpec::tty` in warden control-socket mode).
- **`#338` (`kernel`):** Guest-driven ready signal to replace fixed settle timers in `local smoke` / `e2e`.

### Hardware (Issue `#229`)
- **Completed — 2× AWS EC2 `c7i.xlarge` Linux x86-64 VMs (`#859`, recorded in `#971`):** Two-machine `g1,rpc,remote` hardware benchmark completed (60/60 real-guest lifecycles, `get_sandbox_rtt_ms` p50 `0.614–0.789 ms`, `create_to_ready_ms` p50 `26.19–27.20 ms`).
- **Next 2-VM run (pending `#409`/`#422`/`#694`/remaining `#695`):** Repeat two-machine AWS EC2 run for `e2e --tier shell` against real Ubuntu 24.04 userland.
- **Bare-metal non-nested KVM (1× x86-64, 1× arm64 Linux ≥ 6.10; pending quota):** Settles true 3-column `native | runsc | rvisor` numbers without WSL2 nested KVM.
- **Native Linux x86-64 with NVIDIA GPU + MIG (pending quota; M10):** Package D10 3-column GPU proxy/snapshot scoreboard once M10 D3/D8 land.
