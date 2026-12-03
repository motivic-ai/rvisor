# Devex Swath Status & Handbook

**Owns:** `rvisor` (CLI & local stack), `rvisor-sdk`, Python SDK (`python/`), unified end-to-end suite (`e2e/`), `rvisor-guest` (including `rvisor-vivid-agent`), `rvisor-conformance`, `rvisor-bench`, `xtask`, CI (`.github/workflows/ci.yml`, `.github/workflows/ci-coordinator.yml`, `.github/scripts/ci-plan.py`, `.config/nextest.toml`, `.github/modal/`), `docker/`, `dashboard/`, `docs/roadmap/devex.md`, and `docs/swaths/devex.md`. Shared contract crate authored by devex: `rvisor-rpc`.

Last refreshed at `origin/main` `2256b477` (2026-12-03).

---

## Status Summary

| Component | Package / Issue | Status | Key Merged / In-Flight PRs | Notes |
|---|---|---|---|---|
| `xtask` + CI + Modal VM Runners + Trunk Merge Queue + `docker/` | Step 0 / #734 / #1357–#1361 / #2472 / #2502 | **Merged** (`#2581` in flight) | #708, #782, #915, #1032, #1071, #1182, #1194, #1202, #1357–#1361, #1459, #1803, #1851, #1902, #2027, #2030, #2077, #2080, #2099, #2268, #2273, #2404, #2425, #2431, #2453, #2462, #2495, #2502, #2540; `#2581` (draft) | Rule 1/4/5/H1, `Cargo.lock` drift (`#1803`), `vN` alignment (`#1182`), Rust `1.100.0`, multi-arch musl/Ubuntu/Vivid fixtures (`#2271`, `#2431`). Single-use native Modal VM runners with compiled `main` caches & sharded full runs + hosted Blacksmith fallback, 8-output `ci-plan.py` (incl. `vivid`, `edge`), required no-skip Vivid/EL2/edge-netns steps, `verify-tree.py`, and Trunk Merge Queue (`/trunk merge`). |
| `rvisor-guest` & `rvisor-vivid-agent` | Guest helper / S8 / #1365 / #1919 | **Merged** | #662, #870, #1144, #1212, #1445, #2088, #2114, #2192, #2271 | Zero-dep `/run/rvisor/*` library & CLI with live warden S8/signal/snapshot-carry tests and `vN` reporting. `#![forbid(unsafe_code)]` Vivid guest agent (`rvisor-vivid-agent`): transport-neutral core, control messages (`[contract]` `#2088`), quiesce/release/restore handlers & host `Client`, live guest agent channel, and static PID 1 init shipped as a cpio (`#2271`). |
| `rvisor-sdk` + `rvisor` CLI + Local Stack | I2 / M3–M8 / #402 / #689 / #1335 / #2367 | **Merged** (`#1672` held) | #609, #676, #711, #846, #854, #877, #897, #1174, #1185, #1189, #1215, #1239, #1241, #1258, #1273, #1312, #1335, #1348, #1586, #1601, #1716, #1746, #2046, #2059, #2100, #2106, #2135, #2282, #2578, #2598 | Zero-dep pooled HTTP/1.1 + `RVRP` v2 Rust SDK and `rvisor` CLI: full compute/ingress/registry/snapshot/fork/function-revisions/exec-error/text-ID surfaces, single-connection `rvisor shell` upgrade (`#1348`, `#2598`), digest-free RVRP resume (`#2282`), `local up` with `--net`, `--data-socket`/`--data-relay` (`#1335`), `--pid-file` (`#1716`), `--log-dir` (`#1746`), `--edge` service router (`#2578`), and `--shell`. |
| Python SDK + Unified E2E Suite | I3 / #111 / #1384 / #1736 | **Merged** (`#2071`, `#1672` open) | #700, #854, #897, #965, #1171, #1185, #1202, #1204, #1241, #1273, #1312, #1444, #1532, #1586, #1601, #1697, #1736, #1748, #2023, #2046, #2106, #2126, #2135, #2374; `#2071` (draft) | Zero-dep Modal-style Python 3.10+ SDK matching `rvisor-sdk`, plus pause/resume handles (`#1736`, `#1748`), `LockContendedError` (`#1697`), pooled HTTP/1.1 + `RVRP` v2 (`#700`), and `RVDT` data client (`file:///run/rvisor/data`). Tiered `e2e/run_e2e.py` (`g1`, `rpc`, `frontend`, `m3`, `m5`, `data`, `compute`, `net`, `perf`, `remote`, `shell`) + `e2e/run_gpu_e2e.py`. |
| Dashboard (`dashboard/`) | #1364 / #1543 | **Merged** (`#1646` held) | #1425, #2059, #2106; `#1646` (draft) | Pinned React prototype with windowed inventory, URL as view state, `window.__dash` instrumentation, 20-char job-id grid, and text `worker-…` IDs. |
| `rvisor-conformance` & Gate G1 / U2 | W4 + I1 / M7 / M8 U2 | **Merged** | #493, #525, #703, #708, #903, #958, #1204, #1338, #1495 | Static gVisor syscall test builder/verifier (`263/263` static x86-64 ELFs + `10/10` helpers), 3-column runner (`native \| runsc \| rvisor`) with staged `--rootfs`, `--rvisor-platforms` matrix, x86-64 Tier 0–3 baseline at `3e67bf19` (`#1338`), and U2 snapshot-compat corpus v3 (`#1495`). |
| `rvisor-bench` | N5 / S7 / #1363 / #1581 / #2198 / #2486 | **Merged** (`#2644` queued) | #628, #667, #856, #864, #865, #914, #932, #945, #971, #1135, #1191, #1349, #1353, #1354, #1356, #1401, #1547, #1681, #1716, #1759, #1772, #1797, #1878, #1955, #1975, #2004, #2018, #2020, #2058, #2091, #2161, #2199, #2293, #2325, #2413, #2460, #2474, #2475; `#2644` (queued) | Core 3-column scoreboards (`runtime`, `workloads`, `snapshot`, `cutover`, `storage`, `gpu`, `gpu-snapshot`, `gpu-parity --clone`, `join`, `drain`, `create`, `null-worker` with frame/wait diagnostics, SDK lifecycle, serial create, idle cohort memory), plus committed harnesses & records: `dashboard_load/`, `context_upload/`, `parity/` (driver, Modal adapter, paired sweep; `#2644` adds `future_wakeup`), root-disk lifecycle, and log chatter. |
| `crates/rvisor-rpc` (`RVRP` v2 / `RVDT` unified) | #98 / #111 / M3 | **Merged** | `[contract]` #185, #231, #355, #425, #488, #2100, #2282 | Shared-tier `#![forbid(unsafe_code)]`, `0` proc-macros transport (`mio` + `rustls` TLS 1.3), `rvrpc-codegen` Rust+Python stubs, parked-durable flush (`#425`), EOF-chunk replies (`#488`), `SnapshotSandbox`/`RestoreSandbox`, `ForkSandbox` (`#2100`), and digest-free resume (`#2282`). |

---

## Developer Commands & Interfaces Other Swaths Can Rely On

### 1. Repository Tooling (`cargo xtask`)
- `cargo xtask check`: enforces Rule 1 strict kernel DAG + Rule H1 boundary, Rule 4 `#![forbid(unsafe_code)]` allowlist (zero exemptions), Rule 5 `[workspace.dependencies]`, `rust-toolchain.toml` / CI / Dockerfile alignment, `Cargo.lock` drift check (`#1803`), `verify_binary_version_alignment` (`vN`), `cargo fmt --check`, and `cargo clippy --workspace --all-targets -- -D warnings` (always checks the checkout it runs in, `#2027`).
- `cargo xtask -V` / `--version` / `version`: reports monotonic `vN` (`rvisor_protocol::BINARY_VERSION_TAG`).
- `cargo xtask fixtures [--arch arm64|x86_64|all] [--ubuntu] [--vivid] [--vivid-agent <path>]`: builds static musl gate fixtures, fetches sha256-pinned Alpine v3.21 `busybox-static-1.37.0-r15` (fixture pre-release first, Alpine second, `#2431`), optionally fetches Ubuntu 24.04.5 tarballs (`--ubuntu`), and optionally builds the Vivid guest kernel/rootfs + static init cpio (`--vivid`, `--vivid-agent`).
- `cargo xtask test <crate> [filter...]` / `cargo xtask linux-test <crate> [filter...]`: auto-builds fixtures, sets fixture env vars, and runs `-- --include-ignored`.
- `cargo xtask bench <name> [args...]`: builds and runs `rvisor-bench` in `--release` mode (`runtime`, `workloads`, `snapshot`, `cutover`, `gpu`, `gpu-snapshot`, `gpu-parity`, `join --live`, `drain`, `create`, `null-worker`, `loadgen`, `net`, `storage`, `hooks`, `des`).
- `cargo xtask conform [args...]`: builds and runs `rvisor-conformance` in `--release` mode (`--compare-runners all`, `--rootfs`, `--rvisor-platforms systrap,kvm,ptrace`, `tier3`/`net-sockets`, `triage`, U2 snapshot-compat corpus v3).
- `cargo xtask e2e [args...]` / `cargo xtask local-stack [args...]`: auto-builds local control-plane binaries, runs Python SDK unit tests + `e2e/run_e2e.py`, or launches the local stack via `rvisor local up`.

### 2. Local Stack & SDK Environment Contract
- **Control-plane URL & Auth:** `RVISOR_API_URL` (fallbacks `RVISOR_GATEWAY_URL`, `RVISOR_PLATFORM_GATEWAY_URL`) and `RVISOR_API_KEY` (`Authorization: Bearer <key>`) or `RVISOR_API_KEY_FILE` (`RVISOR_API_KEY` wins when both are set).
- **RVRP v2 URL:** optional `RVISOR_RPC_URL` (`rvrp://host:port` plaintext, `rvrps://host:port` TLS 1.3) for `rvisor-infra-api --rpc-listen`, with `RVISOR_RPC_CA_CERT` (PEM, no system-roots fallback) and optional `RVISOR_RPC_SERVER_NAME`.
- **Data-service URL & in-sandbox `/run/rvisor/data`:** `RVISOR_DATA_URL` (`host:port`, `tcp://`, `rvdt://`, `unix://`, or `file:///run/rvisor/data` in Python). `rvisor local up` bridges `rvisor-infra-data` via `DataUnixBridge` (`--data-socket`) by default, or spawns `rvisor-worker --personality data` with `--data-relay` (emitting `RVISOR_DATA_WORKER_SOCKET`, mutually exclusive with `--data-socket`, `#1335`).
- **Local edge service router (`--edge`):** `rvisor local up --worker real --edge [--edge-service-id ID]` starts `rvisor-infra-edge` beside the local stack inside a namespace with `CAP_NET_ADMIN`, configures the `fd00:7276::/48` route and scoped router token in a private ephemeral directory, and emits `RVISOR_EDGE_URL`, `RVISOR_EDGE_SERVICE_ID`, and `RVISOR_EDGE_TUN` (`#2578`).
- **Process/log capture:** `--pid-file <path>` (`#1716`) and `--log-dir <dir>` (`#1746`) for unattended stack runs and benchmarks.
- **Public IDs, tiers, runtimes, & states:** text `job-…` / `worker-…` IDs (`#2106`, `#2126`); tiers `on-demand`, `spot`, `batch` (`"general"` rejected everywhere); runtimes `rvisor|bare` (`vivid` reserved); `#794` `JobSchedulingConstraints`; `region_blackout` & `missing` states; `GET /v1/version` and `X-Rvisor-Binary-Version` (`vN`).
- **Live HTTP & RVRP surfaces:** snapshot, clone, default `last_snapshot` resume (digest-free over RVRP `#2282`), `DELETE /v1/snapshots/<hex64>`, `POST /v1/sandboxes/<id>/fork` (`#2046`, `#2100`), pause/resume handles (`#1736`), `/v1/frontend/*`, `/v1/aliases*`, `/v1/tenants*`, `/v1/ingress/*`, service tokens & `auth_mode`, registry, `/v1/functions` (revisions, status, rollback, retire, `max_concurrency`, `#1601`), `/v1/triggers/cron`, `/v1/workflows`, and `POST /v1/sandboxes/<id>/attach-ticket`.

### 3. Interactive Console & `rvisor shell`
Speaks `GET /v1/sandboxes/<id>/attach?offset=<n>&kill_on_close=<0|1>` (`rvisor-console/1`), `GET /v1/sandboxes/<id>/output?offset=<n>`, single-connection create-and-upgrade (`#1348`, `#2598`), and `POST /v1/sandboxes/<id>/attach-ticket`.
- **Commands:** `rvisor shell [--image <alias|66-hex> | --spec-digest <64-hex>] [-e KEY=VAL] [--no-tty] [--direct-ticket] [--heartbeat-timeout SECS] [-- cmd...]`, `rvisor attach <ID> [--direct-ticket]`, `rvisor sandbox attach-ticket <ID> [--kind pty|exec] [--offset N] [--kill-on-close] [--json]`, `rvisor output <ID>`; local Ubuntu seeding via `rvisor local up --shell`.
- **Escape & liveness:** `~.` at line start detaches/terminates (`~~` sends literal `~`); empty `Output` heartbeats arm `--heartbeat-timeout` (default 10 s); `503 worker_unavailable` retries with backoff (~3 s).

### 4. CI, Modal VM Runners, & Trunk Merge Queue
- **Required checks:** `Linux (x86_64)` and `Linux (arm64)` run on single-use native Modal VMs (`.github/modal/`, `ci-coordinator.yml`) when `RVISOR_CI_PROVIDER=modal` and `RVISOR_CI_HEARTBEAT` is fresh, with automatic fallback to hosted 4-vCPU Blacksmith runners.
- **Scoping:** `.github/scripts/ci-plan.py` emits 8 outputs (`check`, `tests`, `test_filter`, `stack`, `warden`, `gpu`, `vivid`, `edge`). Any PR modifying `.github/workflows/ci.yml` must update `WORKFLOW_SHA256` in `.github/modal/live_shards.py` (`test_live_shards.py` enforces this), and the coordinator must be refreshed after merge so full runs stay sharded.
- **No-skip gates:** Vivid x86-64 boot/partial-restore/guest-agent tests (on Modal VMs where `/dev/kvm` is open), arm64 KVM/Vivid tests in an emulated-EL2 guest on PR/queue x86-64 jobs, and edge network-namespace tests (`RVISOR_REQUIRE_EDGE_NETNS=1`); local edge test (`RVISOR_REQUIRE_LOCAL_EDGE=1`) is pending `#2581`. Tracked files are checked against the git index before and after test builds (`verify-tree.py`, `#2502`).
- **Queuing merges:** `main` uses **Trunk Merge Queue**. Queue ready, reviewed, green PRs with a signed comment (`From the devex lead.` + `/trunk merge`). Never use `gh pr merge` or put `[skip ci]` in any commit message.

---

## Key Engineering Decisions & Reproducible Benchmarks

Committed one-command `--release` records live in each crate's `BENCHMARKS.md` (note: numbers measured on earlier development hosts before 2026-12-03 are historical baselines; new decisions on new hardware require fresh paired runs on the same machine):

- **Rust & Python SDK transport (`crates/rvisor-sdk/BENCHMARKS.md`, `python/BENCHMARKS.md`):** Rust HTTP/1.1 keep-alive pooling (`0` external crates); Python pooled blocking RVRP vs multiplexed reader vs HTTP/1.1 (`#700`).
- **Unified `RVRP` v2 (`crates/rvisor-rpc/BENCHMARKS.md`):** 16-byte frame header, `RVRP-mux16`, `parked_durable` flush (`#425`).
- **Scoreboards & Harnesses (`crates/rvisor-bench/BENCHMARKS.md`):** 3-column `runtime`, `workloads`, loopback TCP, `snapshot`, `storage`, `cutover`, `gpu`/`gpu-snapshot`/`gpu-parity`, `join`, `drain`, SDK lifecycle (`#1349`), runtime workloads (`#1354`), serial create (`#1356`), idle cohort memory (`#1353`), dashboard read-load grid (`#2020`, `#2293`, `#2460`), build-context upload two-machine record (`#1878`), and null-worker diagnostics (`#2413`).
- **Scheduler Hook-Chain & CI Modal Runners (`crates/xtask/BENCHMARKS.md`, `.github/modal/BENCHMARKS.md`):** `cargo xtask bench hooks` (`#1235`) and Modal restored-VM CI sharding (`#1359`).
- **3-Column Conformance (`crates/rvisor-conformance/BENCHMARKS.md`):** x86-64 Tier 0–3 three-column baseline at `3e67bf19` (`#1338`), U2 snapshot-compat corpus v3 (`#1495`), and arm64 Gate G1 `acceptance_i1`.
- **`rvisor shell` echo (`crates/rvisor/BENCHMARKS.md`):** Loopback PTY round-trip against sim.

---

## Remaining Devex Work (see `docs/roadmap/devex.md`)

1. Drain active PRs: `#2581` (then close `#2367`), `#2644` (`devex/parity-future-wakeup`, `Part of #2486`, `Closes #2616`, queued), and finish control's two requested `functions.rs` fixes on `#2071` (`#1384`, prereq for `#1932`).
2. Re-establish local Linux x86-64 baselines on the new build host; then run `#2198` (once control approves `#2488`), `#1581` (two-machine rerun), `#1874` (paired Dict/Queue vs Modal), and `#1848` (CI cost ranking/sharding).
3. Deliver remaining post-scrum slices as dependencies land: Vivid SDK/CLI/E2E (`#1919` against `#2241`), rebase `#1672` (`#1616`/`#1478`) and `#1646` (`#1543`), Workflow runner (`#1932`), Server deploy (`#1557`), Volume & Image Build SDK/E2E (`#1366`), RVRP `Batch` tier (`#2287`), and bare-metal KVM / native arm64 / NVIDIA GPU hardware scoreboards (`#261`, `#1383`).
