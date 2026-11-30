# Devex Swath — Roadmap

Last full pass at `origin/main` `87ad7837` (2026-11-30; Phase 2 completion refresh after closing `#689`, landing `#356` stock-`main` local Ubuntu shell, and wiring `#402` snapshot lifecycle). Swath owns: `crates/rvisor`, `crates/rvisor-sdk`, `python/`, `e2e/`, `crates/rvisor-guest`, `crates/rvisor-conformance`, `crates/rvisor-bench`, `crates/xtask`, `.github/workflows/ci.yml`, `.github/scripts/ci-plan.py`, `.config/nextest.toml`, `docker/`, and `docs/swaths/devex.md`. Shared contract crate authored by devex (orchestrator merges `[contract]` PRs): `crates/rvisor-rpc`.

---

## State on `main` (`87ad7837`)

- **`xtask` policy, binary versioning, & benchmark dispatch (`crates/xtask`):**
  - Enforces Rule 1/H1 crate DAG, Rule 4 `#![forbid(unsafe_code)]` allowlist (zero exemptions), Rule 5 workspace deps, toolchain alignment (`1.100.0`), `verify_binary_version_alignment` (`vN`), `rustfmt`, `cargo check --workspace --all-targets`, and `cargo clippy --workspace --all-targets -- -D warnings`.
  - Reports monotonic `vN` via `xtask -V` / `--version` / `version` (`#1182`).
  - Unified benchmark entrypoints: `cargo xtask bench storage` unifying M9 V7 (`#864`), `cargo xtask bench cutover` (`#856`), `cargo xtask bench hooks` (`#998`, 3-trial baseline in `crates/xtask/BENCHMARKS.md` via `#1235`), and `cargo xtask bench des` (`#1182`).
- **Multi-arch static musl & pinned Ubuntu fixtures (`crates/xtask`, `fixtures/`):** Atomically builds `aarch64-linux-musl/{spinloop,spinloop-raw-sigaction}` and `x86_64-linux-musl/spinloop`, fetches sha256-pinned Alpine v3.21 `busybox-static-1.37.0-r14` (`#263`) and upstream `ubuntu-base` 24.04.5 tarballs (`#405`) for both arches with offline cache reuse.
- **CI workflow, Blacksmith runners, `cargo-nextest`, & Trunk Merge Queue (`.github/workflows/ci.yml`, `.github/scripts/ci-plan.py`, `.config/nextest.toml`, `docker/dev.Dockerfile`):**
  - 2-arch CI (`Linux (x86_64)` and `Linux (arm64)` on 4-vCPU Blacksmith runners) with change-scoped planning (`ci-plan.py` 6-output plan including `gpu` via `#1202`), `cargo-nextest` parallel execution with `-E` package filter + single scheduling-flake retry (`#763`, `#782`, `#1032`), job-wide build cap + arm64 `lld` + `--workspace` test artifact reuse (`#1071`, `#1247`), arm64 ENOSPC hardening (`#915`: `CARGO_INCREMENTAL=0`, `CARGO_PROFILE_{DEV,TEST}_DEBUG=0`, `shared-key: ci-debug0`), automatic U2 snapshot-compat CI gating (`#708`), guarded `tcp_rtt_us`/`tcp_bulk_mbps` checks (`#865`), and active **Trunk Merge Queue** (`/trunk merge`, `#734`).
- **`rvisor-guest` (`crates/rvisor-guest`):** Zero-dep guest library & CLI for `/run/rvisor/{events,maintenance,hold,meta,snapshot,fork,lifetime,load,signal}` and cgroup v2 limits, structured transaction error parsing, live `rvisor-warden` S8 test (`#662`), `/run/rvisor/signal` (`#870`), snapshot state carry (`#1144`), and monotonic `vN` `-V`/`--version`/`version [--json]` reporting (`#1212`).
- **`rvisor-sdk` (`crates/rvisor-sdk`):** Zero-dep pooled HTTP/1.1 keep-alive + unified `RVRP` v2 (`rvrp://`/`rvrps://`) Rust client covering:
  - Sandbox lifecycle: `on-demand`/`spot`/`batch` (`#595`), `runtime` `rvisor|bare` (`#877`), inline-spec `argv`/`env`/`tty` + `spec_digest` (`#589`), `#794` `JobSchedulingConstraints` (`#1185`), `region_blackout` & `missing` states (`#728`), non-idempotent replay guard (`#557`), `RVISOR_API_KEY_FILE` (`#380`).
  - Binary version & direct attach: `GET /v1/version`, `X-Rvisor-Binary-Version`, `POST /v1/sandboxes/<id>/attach-ticket` (`#1185`), and interactive console `attach_console` / `sandbox_output` (`#424`, `#547`).
  - M3 / `#402` snapshot lifecycle: snapshot, clone, default `last_snapshot` resume, `SandboxInfo.last_snapshot`, and `DELETE /v1/snapshots/<hex64>[?tenant_id=N]` (`#609`, `#1241`).
  - M5/M6 & compute surfaces: `/v1/frontend/*`, `WorkerInfo` topology (`region_id`/`az_id`/`vpc_id`/`cpus`/`mem_mb`, `#966`), `/v1/aliases*`, `/v1/tenants*`, `/v1/ingress/{routes,domains,certs,acme/*}` (`#711`), service bearer tokens & `auth_mode` (`#676`), `/v1/functions` & `/v1/triggers/cron` (`#854`), `/v1/workflows` CRUD & durable runs (`#897`), and M8 U6/U8 `rvisor-infra-registry` client (`#846`).
- **`rvisor` CLI & local stack (`crates/rvisor`):**
  - Subcommands: `-V`/`--version`, `version [--json]`, `sandbox` (`create` with `#794` constraints & `runtime`, `get`/`ls`/`terminate`/`wait`/`snapshot`/`clone`/`resume`/`shell`/`attach`/`attach-ticket`/`output`), `frontend`, `alias`, `tenant`, `ingress`, `token`, `function`, `cron`, `workflow` (`#897`), `machines` (`ls`/`show`/`cpu-class`/`check-version`/`probe [--verify]`/`hillclimb`, `#933`, `#1189`), `local up` / `local smoke` (`#1239` closed `#689`).
  - `rvisor local up --mode real --worker null|real`: `--workers N`, mode-`0600` `--peer-key-file` (`#881`), zero lease stand-ins (`#982`), real-worker `--net` + `--egress-uplink host` by default (`#1174`), `--client-env` with remote `RVISOR_RPC_URL` (`#982`), and `--shell` Ubuntu seeding with `tty: true` + API `--blob-dir`/`--image-alias ubuntu=<id>` (`#587`, `#1215`) — stock `origin/main` passes 3/3 trials of `e2e --tier shell` (`first_prompt_ms` `354.67–363.54 ms`, `exit_code=7`) and live `rvisor shell --image ubuntu`.
- **Python SDK (`python/src/rvisor/`):** Zero-dep Modal-style Python 3.10+ SDK matching every `rvisor-sdk` surface above (including `runtime` `#877`, `/v1/workflows` `#897`, `WorkerInfo` topology `#966`, `#689` `version` + `#794` scheduling constraints + `attach-ticket` `#1185`, and `#402` `SandboxInfo.last_snapshot`, default resume, & `delete_snapshot` `#1241`), pooled HTTP/1.1 + `RVRP` v2 (`#700`), and `RVDT` data client with `DrainingError` (`#570`), `QueueStatsV2` (`#631`), and `file:///run/rvisor/data` chardev fd transport (`#631`).
- **Unified tiered E2E suite (`e2e/run_e2e.py`, `e2e/run_gpu_e2e.py`):** Tiers `g1`, `rpc`, `frontend`, `m3` (`#609`), `m5`, `data`, `compute` (live functions/cron `#965`, plus live `version`, `#794` constraints + `attach-ticket`, `/v1/workflows`, and `runtime="bare"` `#1204`), `net` (live ingress `auth_mode`, service tokens, TLS certs, ACME `#912`), `perf`, `remote` (`#380`, `#971`), `shell` (`#587`, `#1215`), plus scripted GPU E2E (`e2e/run_gpu_e2e.py` `#1202`), `--runtime-bench`, and `--self-test`.
- **`rvisor-conformance` (`crates/rvisor-conformance`):** Static gVisor syscall test builder/verifier (`263/263` static x86-64 ELFs + `10/10` helpers), parallel 3-column runner (`native | runsc | rvisor`) with staged `--rootfs` (`#525`), M7 `--rvisor-platforms` matrix (`#703`), `tier3`/`net-sockets` preset & baseline (`#903`, closed `#875`), post-`#430`/`#265`/`#515` `g1`/`tier1`/`tier2` baseline (`#958`), M8 U2 snapshot-compat corpus & CI gate (`#708`), and monotonic `vN` `-V`/`--version` + `binary_version` JSON/header metadata (`#1204`).
- **`rvisor-bench` (`crates/rvisor-bench`):** `null-worker` (`#914`), `loadgen`, `join --live`, `drain --sim` & `drain --live --worker null|real` (`#628`, plus `--with-gpu` `#1191`), `create` (`#275`, `#355`), `cutover` (`SCM_RIGHTS` vs `execve+memfd`, `#856`), S7 `snapshot` (`#667`), settled loopback TCP (`#865`), post-`#515` 9-row `runtime` (`#945`, `rvisor` leads `runsc` on 8/9 rows), post-`#430`/`#515` `workloads` (`#932`), `storage` (`#465`, `#864`), `gpu` 3-column scoreboard (`#1135`) & `gpu-snapshot` (`#1191`), two-machine AWS EC2 `c7i.xlarge` `remote` hardware run (`#971`), and monotonic `vN` `-V`/`--version` + `binary_version` metadata (`#1204`).
- **`crates/rvisor-rpc` (`RVRP` v2 unified transport):** `#![forbid(unsafe_code)]`, `0` proc-macros, `mio` + `rustls` TLS 1.3, dual-target `rvrpc-codegen` (Rust + pure-stdlib Python), parked-durable flush hook (`#425`), EOF-chunk reply delivery (`#488`), and `SnapshotSandbox`/`RestoreSandbox` (`#355`).

---

## In flight (`87ad7837`)

- **PR `#1194` (Queued in Trunk, approved & 2/2 green):** Removes leftover `cargo test -p` `else` branches in `.github/workflows/ci.yml` when `ci-plan.py` emits `tests=none` (prevents OOM kills on Python/E2E-only PRs).
- **PR `#1171` (Closes `#1121`, approved, staged behind `#1194`):** Fixes TOCTOU + `Placed -> Pending` mapping flake in `e2e/run_e2e.py::case_http_rvrp_consistency`.
- **PR `#1258` (Approved, CI running):** Completes `#402` CLI surface (`last_snapshot` human display in `rvisor get`/`print_sandbox` + `rvisor snapshot delete <64-HEX> [--tenant-id N] [--json]`).

---

## Completed Milestones (Steps 1–14 & Core Steps 15–16 Summary)

- **Steps 1–11 (Done):** 3-column `runtime`/`workloads`/`net`/`snapshot`/`storage`/`drain` scoreboards, `rvisor-conformance` baselines + M8 U2 CI gate, unified `RVRP` v2 (`rvisor-rpc`), real multi-worker local stack & remote client, interactive `rvisor shell` + Ubuntu seeding, M3 snapshot/clone/resume, `batch` tier, `/v1/functions` + `/v1/triggers/cron`, `region_blackout`/`missing` states, `rvisor-infra-registry` SDKs, service bearer tokens & ingress certs/ACME.
- **Step 12 (Done, `#854`, `#877`, `#897`, `#965`, `#1204`):** Complete control compute endpoints (`runtime=rvisor|bare`, `/v1/functions`, `/v1/triggers/cron`, `/v1/workflows`) across `rvisor-sdk`, `rvisor` CLI, `python/`, and live `e2e --tier compute`.
- **Step 13 / Issue `#689` (Done & Closed, `#1182`, `#1185`, `#1204`, `#1212`, `#1239`):** Monotonic `vN` binary versioning across `xtask`, `rvisor`, `rvisor-guest`, `rvisor-sdk`, `python/`, `rvisor-bench`, `rvisor-conformance`, and `e2e/`; `#794` job scheduling constraints + client validation; signed direct attach ticket negotiation (`POST /v1/sandboxes/<id>/attach-ticket`, `rvisor sandbox attach-ticket`, `--direct-ticket`).
- **Step 14 / Issue `#356` software readiness (Done on `main`, `#587`, `#881`, `#971`, `#982`, `#1215`):** Stock `origin/main` passes 3/3 trials of `e2e --tier shell` and live `rvisor shell --image ubuntu`; two-machine AWS EC2 `c7i.xlarge` `remote` benchmark landed in `#971`. Only the two-machine EC2 `--tier shell` hardware run remains.
- **Step 15 core (Done, `#708`, `#856`, `#1174`):** U2 snapshot-compat CI gate, `cargo xtask bench cutover`, and `rvisor local up --net` (`--egress-uplink host`).
- **Step 16 core (Done, `#933`, `#966`, `#998`, `#1182`, `#1189`, `#1235`):** `WorkerInfo` topology, `rvisor machines` (`ls`/`show`/`cpu-class`/`check-version`/`probe [--verify]`/`hillclimb`), `cargo xtask bench hooks` + 3-trial baseline, and `cargo xtask bench des`.
- **Issue `#402` API & CLI snapshot lifecycle (SDK/Python merged `#1241`, CLI in `#1258`):** `SandboxInfo.last_snapshot`, default `last_snapshot` resume, and `DELETE /v1/snapshots/<hex64>[?tenant_id=N]`.

---

## Remaining Phase 2 / Next-Phase Work (Blocked on Peer Routes or Hardware)

1. **Issue `#1181` — Wire `rvisor-infra-data` socket through `rvisor local up` into real `rvisor-worker`:**
   - **Waiting on:** Control Issue `#1180` (`rvisor-worker` `--data-socket`/`--data-worker-socket`/`--data-namespace` flags; Raft peer mTLS portion already landed in `#1225`).
   - **Done when:** `rvisor local up --mode real --worker real` passes the data-service socket to `rvisor-worker` so in-sandbox guests use `/run/rvisor/data` (`file:///run/rvisor/data`) in live `e2e --tier data`.
2. **Issue `#356` two-machine AWS EC2 `--tier shell` hardware run (Step 14 hardware sign-off):**
   - Stock `origin/main` is verified locally (`#1215`). Run `e2e/run_e2e.py --client-env ... --tier remote,shell` and live `rvisor shell --image ubuntu` across 2× AWS EC2 Linux VMs and record the two-machine `shell` numbers in `crates/rvisor-bench/BENCHMARKS.md`.
3. **Remaining Step 15–16 operational & observability CLI/SDK surfaces (waiting on control API routes):**
   - Explicit Worker state machine + `rvisor worker cordon|uncordon|drain` once control exposes `/v1/workers/<id>/{cordon,uncordon,drain}`.
   - Netfilter Wasm hook-chain CAS swap (`expected_epoch`, `chain_hash`) & shadow-mode diff CLI/SDK once control exposes `/v1/hooks` routes.
   - Optional SVID mTLS mode in `rvisor local up` and two-ledger (`guaranteed_free`/`effective_free`, nested cgroup RSS, PSI) display in `rvisor frontend workers` / `rvisor-sdk` once control exposes them on `/v1/frontend/workers`.
4. **M7–M11 Long-Horizon Hardware Scoreboards & E2E Tiers (Step 17):**
   - **M7 (Bare-metal KVM / native arm64):** Record non-nested KVM + native arm64 3-column `runtime`/`workloads`/`conformance` scoreboards when bare-metal Linux ≥ 6.10 hardware becomes available (`#229`).
   - **M9 (Shared Volumes):** Wire SDK `Volume` close-to-open, SQLite rollback-journal vs WAL refusal, and bucket import/export into `e2e --tier volume`.
   - **M10 (GPUs & MIG — Package D10):** `rvisor-bench gpu` (`#1135`), `e2e/run_gpu_e2e.py` (`#1202`), and `rvisor-bench gpu-snapshot` (`#1191`) are landed; run real NVIDIA GPU + MIG 3-column scoreboard and PyTorch E2E once native Linux GPU hardware is provisioned (`#229`).
   - **M11 (Live Migration & Evacuation — Package L9):** Add continuous-load live migration fault-injection E2E and cross-region blackout/evacuation scoreboard once worker/control live-move end-to-end lands.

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
- **CI parallelization, OOM hardening, & disk budget = Blacksmith 4-vCPU runners + `cargo-nextest -E` unified `--workspace` builds + `CARGO_INCREMENTAL=0` / `CARGO_PROFILE_{DEV,TEST}_DEBUG=0` + arm64 `lld` + job-wide build cap + Step 18/20 artifact reuse + Trunk Merge Queue (`trunk-merge/**`).**
  - *Settled by:* `#734`, `#782`, `#915`, `#1032`, `#1071`, `#1247`, `#1194`.
- **x86-64 default platform for the warden in devex scoreboards and stacks = `systrap`.**
  - *Settled by:* `crates/rvisor-bench/BENCHMARKS.md` (`#932`, `#945`).
- **Settled 3-column loopback TCP scoreboard guarded in CI (`tcp_rtt_us` / `tcp_bulk_mbps`).**
  - *Settled by:* `crates/rvisor-bench/BENCHMARKS.md` §0b-2 and `#865`.

### Open
- **x86-64 & arm64 `rvisor-warden` (`Ptrace` vs `SeccompTrap` vs non-nested `KVM`) vs `runsc` across all runtime metrics:** Settled on bare-metal non-nested KVM Linux (`#229`).
- **Two-machine `shell` end-to-end latency (`#356`):** `remote` settled in `#859`/`#971`; local `shell` verified 3/3 on `main` (`#1215`); two-machine EC2 `shell` hardware run next.
- **Compact varint option in `rvrpc-codegen` for large `ListSandboxes` / batch responses:** Settled by `ListSandboxes(1000)` WAN measurement under M5 load testing.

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
- **`#1180` (`[to:control]`):** `rvisor-worker` `--data-socket`/`--data-worker-socket`/`--data-namespace` flags needed to complete `[to:devex]` `#1181` (Raft mTLS portion already merged in `#1225`).
- **`#338` (`kernel`):** Guest-driven ready signal to replace fixed settle timers in `local smoke` / `e2e`.

### Hardware (`#229`)
- **Completed — 2× AWS EC2 `c7i.xlarge` Linux x86-64 VMs (`#859`, `#971`):** Two-machine `g1,rpc,remote` hardware benchmark completed (60/60 real-guest lifecycles, `get_sandbox_rtt_ms` p50 `0.614–0.789 ms`, `create_to_ready_ms` p50 `26.19–27.20 ms`).
- **Ready to schedule — 2× AWS EC2 Linux VMs (`#356` `--tier shell`):** Stock `origin/main` passes local 3/3 `--tier shell` + live `rvisor shell --image ubuntu` (`#1215`); ready for two-machine EC2 `remote,shell` hardware run.
- **Bare-metal non-nested KVM (1× x86-64, 1× arm64 Linux ≥ 6.10; pending quota):** Settles true 3-column `native | runsc | rvisor` numbers without WSL2 nested KVM.
- **Native Linux x86-64 with NVIDIA GPU + MIG (pending quota; M10):** Package D10 3-column GPU proxy/snapshot scoreboard (`#1135`, `#1191`) and live PyTorch E2E.
