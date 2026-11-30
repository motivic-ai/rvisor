# Devex Swath Status & Handbook

**Owns:** `rvisor` (CLI & local stack), `rvisor-sdk`, Python SDK (`python/`), unified end-to-end suite (`e2e/`), `rvisor-guest`, `rvisor-conformance`, `rvisor-bench`, `xtask`, CI (`.github/workflows/ci.yml`, `.github/scripts/ci-plan.py`, `.config/nextest.toml`), and `docker/`. Shared contract crate authored by devex: `rvisor-rpc`.

Last refreshed at `origin/main` `c0f5e1fd` (2026-11-30).

---

## Status Summary

| Component | Package / Issue | Status | Key Merged / Open PRs | Notes |
|---|---|---|---|---|
| `xtask` + CI + Trunk Merge Queue + `docker/` | Step 0 / #459 / #734 | **Merged** | #263, #405, #495, #529, #713, #730, #731, #733, #752, #763, #782 | Strict Rule 1/4/5/H1 checks (zero Rule 4 exemptions), Rust `1.100.0` toolchain alignment, multi-arch musl `spinloop` + `busybox` + pinned Ubuntu 24.04.5 fixtures, Blacksmith 4-vCPU `Linux (x86_64)` & `Linux (arm64)` CI with `ci-plan.py`, `cargo-nextest` (1 retry in `.config/nextest.toml`), workspace crate caching, and Trunk Merge Queue (`/trunk merge`). |
| `rvisor-guest` | Guest helper / #84 / #212 / S8 | **Merged** | #27, #89, #222, #662 | Zero-dep library & CLI for `/run/rvisor` (`events`, `maintenance`, `hold`, `meta`, `snapshot`, `fork`, `lifetime`, `load`) and cgroup v2 limits, plus structured transaction error parsing and live `rvisor-warden` S8 test (`#662`). |
| `rvisor-sdk` + `rvisor` CLI + Local Stack | I2 / M3 / M5 / M6 / #356 / #689 | **Merged + In-Flight** | Merged: #270, #287, #380, #424, #547, #557, #589, #595, #711. Open: #609, #676, #728, #587 | Zero-dep pooled HTTP/1.1 + `RVRP` v2 Rust SDK and `rvisor` CLI: `on-demand`/`spot`/`batch` (`within_ms`, `#595`), `rvisor shell --image` + inline-spec `argv`/`env`/`tty` (`#424`, `#547`, `#589`), `local up --worker real --listen --api-key-file --client-env` (`#270`, `#380`), non-idempotent replay guard (`#557`), M5 `/v1/frontend/*`, `/v1/aliases*`, `/v1/tenants*`, `/v1/ingress/*` including TLS certs & ACME HTTP-01 (`#711`). Queued/open: M3 snapshot/clone/resume (`#609`), service bearer tokens & `auth_mode` (`#676`), `region_blackout`/`missing` states (`#728`), `--shell` local stack (`#587`). |
| Python SDK + Unified E2E Suite | I3 / #111 / M5 / #210 / #212 / #356 | **Merged + In-Flight** | Merged: #222, #287, #380, #424, #570, #589, #595, #631, #700, #711. Open: #609, #676, #728, #587 | Zero-dep Modal-style Python 3.10+ SDK (`from rvisor import rvisor`), pooled HTTP/1.1 + `RVRP` v2 (`#700`), `ConsoleSession`/`Sandbox.interact`, M5/M6 ingress certs & ACME (`#711`), `JobTier.BATCH` + `within_ms` (`#595`), inline-spec (`#589`), and `RVDT` data client with `DrainingError` (`#570`), `QueueStatsV2` (`#631`), and `file://` chardev fd transport (`#631`). Tiered `e2e/run_e2e.py` covers `g1`, `rpc`, `frontend`, `m5`, `data`, `compute`, `perf`, `remote` (`m3` in `#609`, `shell` in `#587`). |
| `rvisor-conformance` & Gate G1 I1 & M8 U2 | W4 + I1 / M7 / M8 U2 | **Merged + Queued** | Merged: #282, #493, #525, #703. Queued: #708 | Static gVisor syscall test builder/verifier (`263/263` static x86-64 ELFs + `10/10` helpers), 3-column runner (`native \| runsc \| rvisor`) with staged `--rootfs` (`#525`), M7 multi-platform `--rvisor-platforms` matrix (`#703`), live arm64 Gate G1 `acceptance_i1` in CI, and M8 U2 snapshot format compatibility corpus (`#708`, queued in Trunk). |
| `rvisor-bench` | N5 + 3-Column Scoreboards + S7 | **Merged + Queued** | Merged: #251, #275, #345, #355, #465, #482, #628, #645. Queued: #667 | `null-worker`, `loadgen`, `join --live`, `drain --sim` & `drain --live --worker null\|real` (`#628`), `create` per-stage breakdown (`#275`, `#355`), 3-column `runtime` (`.bss`-free multi-arch freestanding probe fixed for arm64 `runsc` in `#645`), `bench net` (`#345`), `bench storage` (`#465`), 7-row `workloads` (`#482`), and S7 snapshot size-scaling/PSS density (`#667`, queued in Trunk). |
| `crates/rvisor-rpc` (`RVRP` v2 / `RVDT` unified) | #98 / #111 / M3 | **Merged** | `[contract]` #185, #231, #355, #425, #488 | Shared-tier `#![forbid(unsafe_code)]`, `0` proc-macros transport (`mio` + `rustls` TLS 1.3) unifying 16-byte `RVRP` v2 & `RVDT` (`0x1000 \| opcode`), `rvrpc-codegen` Rust+Python stubs, parked-durable flush hook (`#425`), EOF-chunk reply delivery (`#488`), and `SnapshotSandbox`/`RestoreSandbox` (`#355`). |

---

## Developer Commands & Interfaces Other Swaths Can Rely On

### 1. Repository Tooling (`cargo xtask`)
- `cargo xtask check`: enforces Rule 1 strict kernel DAG + Rule H1 boundary, Rule 4 `#![forbid(unsafe_code)]` allowlist (zero exemptions), Rule 5 `[workspace.dependencies]`, `rust-toolchain.toml` / CI / Dockerfile alignment, `cargo fmt --check`, and `cargo clippy --workspace --all-targets -- -D warnings`.
- `cargo xtask fixtures [--arch arm64|x86_64|all] [--ubuntu]`: atomically and incrementally builds static musl gate fixtures (`spinloop`, `spinloop-raw-sigaction`), fetches sha256-pinned Alpine v3.21 static musl `busybox` 1.37.0, and (with `--ubuntu`) fetches & verifies Canonical's `ubuntu-base-24.04.5-base-{arm64,amd64}.tar.gz` tarball + unpacked `ubuntu-rootfs/` tree under `target/fixtures/`.
- `cargo xtask test <crate> [filter...]` / `cargo xtask linux-test <crate> [filter...]`: auto-builds fixtures, sets `RVISOR_FIXTURES_DIR`, `RVISOR_X86_64_FIXTURES_DIR`, and (when installed) `RVISOR_UBUNTU_FIXTURE_DIR`, and runs `-- --include-ignored`.
- `cargo xtask bench <name> [args...]`: builds and runs `rvisor-bench` in `--release` mode (`runtime`, `workloads`, `join --live`, `drain --sim`, `drain --live --worker null|real`, `create`, `null-worker`, `loadgen`; `snapshot` in `#667`). `bench net` runs `guest_tcp_3col`; `bench storage` runs `storage_runsc_bench` and `snapshot_runsc_bench` under `timeout 1800`.
- `cargo xtask conform [args...]`: builds and runs `rvisor-conformance` in `--release` mode (`--compare-runners all`, `--rootfs`, `--rvisor-platforms systrap,kvm,ptrace`, `triage`; U2 snapshot corpus in `#708`).
- `cargo xtask e2e [args...]` / `cargo xtask local-stack [args...]`: auto-builds local control-plane binaries, runs Python SDK unit tests (`python/tests/`) + `e2e/run_e2e.py`, or launches the local stack via `rvisor local up`.

### 2. Local Stack & SDK Environment Contract
- **Control-plane URL & Auth:** `RVISOR_API_URL` (fallbacks `RVISOR_GATEWAY_URL`, `RVISOR_PLATFORM_GATEWAY_URL`) and `RVISOR_API_KEY` (`Authorization: Bearer <key>`) or `RVISOR_API_KEY_FILE` (file path; `RVISOR_API_KEY` wins when both are set).
- **RVRP v2 URL:** optional `RVISOR_RPC_URL` (`rvrp://host:port` plaintext, `rvrps://host:port` TLS 1.3) for `rvisor-infra-api --rpc-listen`, with `RVISOR_RPC_CA_CERT` (PEM, no system-roots fallback) and optional `RVISOR_RPC_SERVER_NAME`. `rvisor local up --mode real` starts the API with `--rpc-listen` and emits `RVISOR_RPC_URL=rvrp://...`.
- **Data-service URL:** `RVISOR_DATA_URL` (`host:port`, `tcp://`, `rvdt://`, `unix://`, or `file:///run/rvisor/data` in Python for guest chardev transport via `#631`). Emitted automatically by `rvisor local up` when `rvisor-infra-data` is built.
- **Job tiers:** `on-demand`, `spot`, and `batch` (with `within_ms` / `batch_start_deadline_unix_ms`, `#595`). `"general"` is rejected everywhere.
- **M5 & M6 HTTP surfaces:** `/v1/frontend/*`, `/v1/aliases*`, `/v1/tenants*`, `/v1/ingress/routes`, `/v1/ingress/domains`, `/v1/ingress/certs`, and `/v1/ingress/acme/*` (`#711`) are live across `rvisor-sdk`, `rvisor` CLI, and `python/`.
- **Real local stack & arm64 Gate G1 in CI:** `rvisor local smoke --mode real --worker null --strict-g1`, `e2e/run_e2e.py --local-stack --local-mode real --worker real --tier g1`, and `cargo xtask linux-test rvisor-conformance acceptance_i1 --nocapture` all run in CI.

### 3. Remote Client to a Local Stack (Issue #356)
Only the API listener faces the network; scheduler, log, worker, warden, and data service stay on loopback. Non-loopback `--listen` requires `--api-key-file` unless `--insecure-no-auth` is passed.

Stack machine (x86-64 Linux, clean checkout):
```sh
cargo xtask local-stack --release --worker real --listen 192.0.2.10:7411 --api-key-file ~/rvisor-api.key --client-env ~/rvisor-client.env
```
Client machine (any OS, Python 3.10+, copy of `~/rvisor-client.env`):
```sh
PYTHONDONTWRITEBYTECODE=1 python3 e2e/run_e2e.py --client-env ~/rvisor-client.env --tier remote
```
Add `--rpc-url rvrp://<host>:<rpc-port>` to drive sandbox lifecycle over RVRP instead of HTTP.

### 4. Interactive Console & `rvisor shell` (Issue #356)
Speaks control's `GET /v1/sandboxes/<id>/attach?offset=<n>&kill_on_close=<0|1>` upgraded to `rvisor-console/1` and `GET /v1/sandboxes/<id>/output?offset=<n>`.
- **Commands:** `rvisor shell [--image <alias|66-hex> | --spec-digest <64-hex>] [-e KEY=VAL] [--no-tty] [--heartbeat-timeout SECS] [-- cmd...]`, `rvisor attach <ID>`, `rvisor output <ID>` (`#424`, `#547`, `#589`).
- **Escape & liveness:** `~.` at line start detaches/terminates (`~~` sends literal `~`); empty `Output` heartbeats arm the `--heartbeat-timeout` (default 10 s); `503 worker_unavailable` retries with backoff (~3 s).
- **SDKs:** `rvisor_sdk::Client::attach_console` / `ConsoleSession` / `ConsoleWriter` / `sandbox_output`; Python `Client.attach_console` / `Sandbox.attach` / `Sandbox.interact` / `Sandbox.output`.
- **Stand-in server:** `rvisor local up --mode sim` serves a scripted shell for local PTY tests (`crates/rvisor/tests/shell.rs`).
- **Waits on for real Ubuntu shell:** `#396` (+ `#695`), `#409`, `#430`, `#422` (+ `#694`), and devex `#587` (`local up --shell`, `e2e --tier shell`).

### 5. CI & Trunk Merge Queue (`.github/workflows/ci.yml`, `.github/scripts/ci-plan.py`)
- **Required checks:** `Linux (x86_64)` and `Linux (arm64)` on 4-vCPU Blacksmith runners.
- **Scoping:** `ci-plan.py` scopes tests to changed crates and reverse dependents on PRs and `trunk-merge/**` queue branches; pushes to `main` run the full suite (Markdown/docs-only pushes skip runs on `main`; docs-only PRs report both checks in seconds without building Rust).
- **Parallelism & retries:** Workspace tests run via `cargo-nextest` with 1 retry for scheduling flakes (`.config/nextest.toml`, `#763`, `#782`).
- **Queuing merges:** `main` uses **Trunk Merge Queue**. Queue ready, reviewed, green PRs with `gh pr comment <n> --repo motivic-ai/rvisor --body "/trunk merge"`. Never put `[skip ci]` in any commit message.
- **Maintaining `ci-plan.py`:** Whoever adds a test starting another crate's binary or adds a workflow step updates `.github/scripts/ci-plan.py` and `.github/scripts/test_ci_plan.py`.

---

## Key Engineering Decisions & Reproducible Benchmarks

All x86-64 local measurements come from committed one-command `--release` runs on `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64` (16 cores / 32 threads, `rustc 1.100.0`, `Python 3.12.3`, `runsc release-20261123.2 --platform=systrap`); full raw outputs and "Not Measured Here" live in each crate's `BENCHMARKS.md`:

- **Rust SDK HTTP/1.1 keep-alive pooling (`crates/rvisor-sdk/BENCHMARKS.md`):** `1.89x–8.51x` speedup over fresh TCP (`0` external crates).
- **Python SDK transport (`python/BENCHMARKS.md`, `#700`):** Pooled `HttpTransport` `3,925–4,366 req/s` (`1.54x–1.80x` over `urllib.request`, `25.1–26.1 ms` cold import); `#700` adds same-run 3-trial comparisons of pooled blocking RVRP vs multiplexed reader thread vs HTTP/1.1.
- **Unified `RVRP` v2 (`crates/rvisor-rpc/BENCHMARKS.md`):** `32 B/RPC` header (`-33%` vs 48 B `RVDT`), `RVRP-mux16` `2.72M–2.81M items/s` (`3.3x–3.4x` single-stream `RVDT-24B`), `parked_durable` wave p50 `67–73 us` vs `228–431 us` (`#425`).
- **3-Column Runtime, Workloads, Storage, & Drain Scoreboards (`crates/rvisor-bench/BENCHMARKS.md`):** Shared-host & quiet 8-vCPU x86-64 `native | runsc | rvisor` baselines (§0, §0a), `bench storage` (§0c, `#465`), 7-row `workloads` (`#482`), remote same-host stack (§4, `#380`), live `join` (`0.93–1.37 ms`), and live spot drain `--live --worker null|real` (`#628`).
- **3-Column Conformance (`crates/rvisor-conformance/BENCHMARKS.md`):** Staged `--rootfs` x86-64 baselines (`#525`) and live arm64 Gate G1 `acceptance_i1`.
- **`rvisor shell` echo (`crates/rvisor/BENCHMARKS.md`):** Loopback PTY round-trip p50 `61–118 us` against sim.

---

## Upcoming Devex Work (Phase 2 — see `docs/roadmap/devex.md`)

1. Land in-flight PRs: `#728` (`region_blackout`/`missing` states, Part of `#689`), `devex-registry-sdk` (M8 U6/U8 `rvisor-infra-registry` SDK/Python for `#699`), and `#676` (service bearer tokens behind `#609`).
2. Wire already-merged control endpoints: `runtime` (`#603`), `/v1/functions` (`#649`), and `/v1/triggers/cron` (`#661`) across `rvisor-sdk`, `rvisor` CLI, `python/`, and `e2e --tier compute`.
3. Deliver Issue `#689` Phase 2 (aligned with control in `#794`): monotonic `vN` binary versioning, full job scheduling constraints/defaults (`cpu_caps`/`arch`/`os`/`cpu_perf`/`gpu`/`region`/`vcpus`/`ram`/`disk`/`sensitive`), and signed direct-attach tickets for `rvisor shell`.
4. Complete Issue `#356` (`#587` `--shell` + `e2e --tier shell` and two-machine `remote` + `shell` hardware runs) and M8–M11 CI/scoreboard/tooling integration.
