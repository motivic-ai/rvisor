# Devex Swath Status & Handbook

**Owns:** `rvisor` (CLI & local stack), `rvisor-sdk`, Python SDK (`python/`), unified end-to-end suite (`e2e/`), `rvisor-guest`, `rvisor-conformance`, `rvisor-bench`, `xtask`, CI (`.github/workflows/ci.yml`, `.github/scripts/ci-plan.py`, `.config/nextest.toml`), and `docker/`. Shared contract crate authored by devex: `rvisor-rpc`.

Last refreshed at `origin/main` `dae92026` (2026-12-01).

---

## Status Summary

| Component | Package / Issue | Status | Key Merged / In-Flight PRs | Notes |
|---|---|---|---|---|
| `xtask` + CI + Trunk Merge Queue + `docker/` | Step 0 / #459 / #734 / #905 / #1023 / #1054 / Step 16 | **Merged** | #263, #405, #708, #782, #864, #865, #914, #915, #998, #1032, #1071, #1182, #1194, #1202, #1235, #1247 | Strict Rule 1/4/5/H1 & `verify_binary_version_alignment` (`vN`) checks, Rust `1.100.0` alignment, multi-arch musl/Ubuntu fixtures, unified `bench storage`/`cutover`/`hooks` (3-trial baseline `#1235`)/`des` (`#1182`), Blacksmith 4-vCPU CI with 6-output `ci-plan.py` (incl. `gpu` `#1202`), unified `--workspace` + `nextest -E` + arm64 `lld` + Step 18/20 artifact reuse + `tests=none` guard (`#1032`, `#1071`, `#1194`, `#1247`), U2 snapshot-compat CI gate (`#708`), guarded TCP bench (`#865`), and Trunk Merge Queue (`/trunk merge`). |
| `rvisor-guest` | Guest helper / #84 / #212 / S8 / #689 | **Merged** | #27, #89, #222, #662, #870, #1144, #1212 | Zero-dep library & CLI for `/run/rvisor` (`events`, `maintenance`, `hold`, `meta`, `snapshot`, `fork`, `lifetime`, `load`, `signal`) and cgroup v2 limits, structured transaction error parsing, live warden S8 + signal + snapshot-carry tests (`#662`, `#870`, `#1144`), and monotonic `vN` `-V`/`--version`/`version [--json]` (`#1212`). |
| `rvisor-sdk` + `rvisor` CLI + Local Stack | I2 / M3 / M5 / M6 / M8 / #356 / #402 / #689 / #1181 / Step 12–16 | **Merged** | #380, #424, #547, #587, #589, #595, #609, #676, #711, #728, #846, #854, #877, #881, #897, #933, #966, #982, #1174, #1185, #1189, #1215, #1239, #1241, #1258, #1273, #1312 | Zero-dep pooled HTTP/1.1 + `RVRP` v2 Rust SDK and `rvisor` CLI: `on-demand`/`spot`/`batch` (`#595`), `runtime` `rvisor\|bare` (`#877`), `#794` scheduling constraints & `GET /v1/version` & `attach-ticket` (`#1185`, `#1239`, closed `#689`), `#402` `last_snapshot` + default resume + `DELETE /v1/snapshots/<hex64>` (`#1241`, `#1258`, `#1273`), `region_blackout`/`missing` (`#728`), `WorkerInfo` topology (`#966`), `/v1/frontend/*`, `/v1/aliases*`, `/v1/tenants*`, `/v1/ingress/*` certs/ACME (`#711`), service tokens & `auth_mode` (`#676`), M8 U6/U8 registry (`#846`), `/v1/functions` & `/v1/triggers/cron` (`#854`), `/v1/workflows` (`#897`), `rvisor machines` (`ls`/`show`/`cpu-class`/`check-version`/`probe`/`hillclimb`, `#933`, `#1189`), `rvisor local up --net` (`#1174`), bridged `rvisor-infra-data` Unix socket (`--data-socket`, `#1312`, closed `#1181`), & `--shell` Ubuntu PTY + API alias wiring (`#1215`). |
| Python SDK + Unified E2E Suite | I3 / #111 / M3 / M5 / M6 / M8 / #356 / #402 / #689 / #1121 / #1181 | **Merged** | #287, #380, #570, #587, #589, #595, #609, #631, #676, #700, #711, #728, #846, #854, #877, #897, #912, #965, #966, #1171, #1185, #1202, #1204, #1241, #1273, #1312 | Zero-dep Modal-style Python 3.10+ SDK matching every Rust SDK surface above (`runtime`, `/v1/workflows`, `WorkerInfo` topology, `#689` `version` + `#794` constraints + `attach-ticket`, `#402` `last_snapshot` + `delete_snapshot`), pooled HTTP/1.1 + `RVRP` v2 (`#700`), and `RVDT` data client (`DrainingError` `#570`, `QueueStatsV2` + `file://` chardev `#631`). Tiered `e2e/run_e2e.py` covers `g1`, `rpc` (`#1171` closed `#1121`), `frontend`, `m3` (`#1273`), `m5`, `data`, `compute` (`#965`, `#1204`, `#1273`), `net` (`#912`), `perf`, `remote`, `shell` (`#1215`, `#1312` `/run/rvisor/data` check), plus scripted GPU E2E (`e2e/run_gpu_e2e.py` `#1202`). |
| `rvisor-conformance` & Gate G1 I1 & M8 U2 | W4 + I1 / M7 / M8 U2 / #689 | **Merged** | #282, #493, #525, #703, #708, #903, #958, #1204 | Static gVisor syscall test builder/verifier (`263/263` static x86-64 ELFs + `10/10` helpers), 3-column runner (`native \| runsc \| rvisor`) with staged `--rootfs` (`#525`), M7 `--rvisor-platforms` matrix (`#703`), `tier3`/`net-sockets` (`#903`, closed `#875`), post-`#430`/`#265`/`#515` `g1`/`tier1`/`tier2` baseline (`#958`), M8 U2 snapshot-compat CI gate (`#708`), and monotonic `vN` `-V`/`--version` + `binary_version` metadata (`#1204`). |
| `rvisor-bench` | N5 + 3-Column Scoreboards + S7 / #859 / M10 / #689 | **Merged** | #251, #275, #345, #355, #465, #482, #628, #645, #667, #856, #864, #865, #914, #932, #945, #971, #1135, #1191, #1204 | `null-worker` (`#914`), `loadgen`, `join --live`, `drain --sim` & `drain --live --worker null\|real` (`#628`, `--with-gpu` `#1191`), `create`, `cutover` (`#856`), S7 `snapshot` (`#667`), settled loopback TCP (`#865`), post-`#515` 9-row `runtime` (`#945`, 8/9 rows faster than `runsc`), post-`#430`/`#515` `workloads` (`#932`), unified V7 `storage` (`#864`), `gpu` (`#1135`) & `gpu-snapshot` (`#1191`), `#859` two-machine EC2 `c7i.xlarge` remote run (`#971`), and monotonic `vN` metadata (`#1204`). |
| `crates/rvisor-rpc` (`RVRP` v2 / `RVDT` unified) | #98 / #111 / M3 | **Merged** | `[contract]` #185, #231, #355, #425, #488 | Shared-tier `#![forbid(unsafe_code)]`, `0` proc-macros transport (`mio` + `rustls` TLS 1.3) unifying 16-byte `RVRP` v2 & `RVDT` (`0x1000 \| opcode`), `rvrpc-codegen` Rust+Python stubs, parked-durable flush hook (`#425`), EOF-chunk reply delivery (`#488`), and `SnapshotSandbox`/`RestoreSandbox` (`#355`). |

---

## Developer Commands & Interfaces Other Swaths Can Rely On

### 1. Repository Tooling (`cargo xtask`)
- `cargo xtask check`: enforces Rule 1 strict kernel DAG + Rule H1 boundary, Rule 4 `#![forbid(unsafe_code)]` allowlist (zero exemptions), Rule 5 `[workspace.dependencies]`, `rust-toolchain.toml` / CI / Dockerfile alignment, `verify_binary_version_alignment` (`vN`), `cargo fmt --check`, and `cargo clippy --workspace --all-targets -- -D warnings`.
- `cargo xtask -V` / `--version` / `version`: reports monotonic `vN` (`rvisor_protocol::BINARY_VERSION_TAG`, `#1182`).
- `cargo xtask fixtures [--arch arm64|x86_64|all] [--ubuntu]`: atomically and incrementally builds static musl gate fixtures (`spinloop`, `spinloop-raw-sigaction`), fetches sha256-pinned Alpine v3.21 static musl `busybox` 1.37.0, and (with `--ubuntu`) fetches & verifies Canonical's `ubuntu-base-24.04.5-base-{arm64,amd64}.tar.gz` tarball + unpacked `ubuntu-rootfs/` tree under `target/fixtures/`.
- `cargo xtask test <crate> [filter...]` / `cargo xtask linux-test <crate> [filter...]`: auto-builds fixtures, sets `RVISOR_FIXTURES_DIR`, `RVISOR_X86_64_FIXTURES_DIR`, and (when installed) `RVISOR_UBUNTU_FIXTURE_DIR`, and runs `-- --include-ignored`.
- `cargo xtask bench <name> [args...]`: builds and runs `rvisor-bench` in `--release` mode (`runtime`, `workloads`, `snapshot`, `cutover`, `gpu`, `gpu-snapshot`, `join --live`, `drain --sim`, `drain --live --worker null|real [--with-gpu]`, `create`, `null-worker`, `loadgen`), plus `bench net` (CI-guarded `#865`), `bench storage` (unified V7 `#864`), `bench hooks` (`#998`, baseline `#1235`), and `bench des` (`#1182`).
- `cargo xtask conform [args...]`: builds and runs `rvisor-conformance` in `--release` mode (`--compare-runners all`, `--rootfs`, `--rvisor-platforms systrap,kvm,ptrace`, `tier3`/`net-sockets` `#903`, `triage`, M8 U2 snapshot-compat corpus `#708`, and `-V`/`--version` `#1204`).
- `cargo xtask e2e [args...]` / `cargo xtask local-stack [args...]`: auto-builds local control-plane binaries, runs Python SDK unit tests (`python/tests/`) + `e2e/run_e2e.py`, or launches the local stack via `rvisor local up`.

### 2. Local Stack & SDK Environment Contract
- **Control-plane URL & Auth:** `RVISOR_API_URL` (fallbacks `RVISOR_GATEWAY_URL`, `RVISOR_PLATFORM_GATEWAY_URL`) and `RVISOR_API_KEY` (`Authorization: Bearer <key>`) or `RVISOR_API_KEY_FILE` (`RVISOR_API_KEY` wins when both are set).
- **RVRP v2 URL:** optional `RVISOR_RPC_URL` (`rvrp://host:port` plaintext, `rvrps://host:port` TLS 1.3) for `rvisor-infra-api --rpc-listen`, with `RVISOR_RPC_CA_CERT` (PEM, no system-roots fallback) and optional `RVISOR_RPC_SERVER_NAME`. `rvisor local up --mode real` starts the API with `--rpc-listen` and emits `RVISOR_RPC_URL=rvrp://...` (including remote `--client-env` via `#982`).
- **Data-service URL & in-sandbox `/run/rvisor/data`:** `RVISOR_DATA_URL` (`host:port`, `tcp://`, `rvdt://`, `unix://`, or `file:///run/rvisor/data` in Python for guest chardev transport via `#631`). Emitted automatically by `rvisor local up` when `rvisor-infra-data` is built, and bridged via `DataUnixBridge` (`--data-socket <path>`) into real `rvisor-worker` processes so sandboxes receive per-tenant scoped `/run/rvisor/data` out of the box (`#1312`, closed `#1181`).
- **Job tiers, runtimes, constraints, & states:** `on-demand`, `spot`, `batch` (`within_ms`, `#595`; `"general"` rejected everywhere); `runtime` `rvisor|bare` (`#877`); `#794` `JobSchedulingConstraints` (`arch`, `os`, `cpu_caps`, `cpu_perf`, `gpu`, `region`, `vcpus`, `ram`, `disk`, `sensitive`, `#1185`, `#1239`); `region_blackout` & `missing` states (`#728`).
- **Binary versions (`vN`):** `GET /v1/version`, `X-Rvisor-Binary-Version`, and `-V`/`--version` across `rvisor`, `rvisor-guest`, `rvisor-bench`, `rvisor-conformance`, `xtask`, `rvisor-sdk`, and `python/` (`#1182`, `#1185`, `#1204`, `#1212`, `#1239`, closed `#689`).
- **Live HTTP & RVRP surfaces:** M3 / `#402` snapshot, clone, default `last_snapshot` resume, & `DELETE /v1/snapshots/<hex64>` (`#609`, `#1241`, `#1258`, `#1273`), M5/M6 `/v1/frontend/*` (with `WorkerInfo` topology `#966`), `/v1/aliases*`, `/v1/tenants*`, `/v1/ingress/{routes,domains,certs,acme/*}` (`#711`), service bearer tokens & `auth_mode` (`#676`), M8 U6/U8 `rvisor-infra-registry` (`#846`), `/v1/functions` & `/v1/triggers/cron` (`#854`), `/v1/workflows` (`#897`), and `POST /v1/sandboxes/<id>/attach-ticket` (`#1185`, `#1239`).
- **Multi-worker & real local stack:** `rvisor local up --mode real --worker real --workers N` (`#881`, `#982`, `#1174`, `#1312`) enables `--net` + `--egress-uplink host` by default, bridges `rvisor-infra-data` via `--data-socket`, configures mode-`0600` `--peer-key-file` (`#396`), uses automatic worker lease renewal (zero lease stand-ins), and supports `--shell` Ubuntu seeding (`#1215`).

### 3. Remote Client to a Local Stack (Issue `#356` / `#859`)
Only the API listener faces the network; scheduler, log, worker, warden, and data service stay on loopback. Non-loopback `--listen` requires `--api-key-file` unless `--insecure-no-auth` is passed.

Stack machine (x86-64 Linux, clean checkout):
```sh
cargo xtask local-stack --release --worker real --shell --listen 192.0.2.10:7411 --api-key-file ~/rvisor-api.key --client-env ~/rvisor-client.env
```
Client machine (any OS, Python 3.10+, copy of `~/rvisor-client.env`):
```sh
PYTHONDONTWRITEBYTECODE=1 python3 e2e/run_e2e.py --client-env ~/rvisor-client.env --tier remote,shell
```
Verified on two AWS EC2 `c7i.xlarge` machines for `g1,rpc,remote` in `#859` (`#971`, 60/60 real-guest lifecycles); stock `origin/main` now passes 3/3 local `--tier shell` trials (`#1215`) and is ready for the two-machine EC2 `--tier shell` run.

### 4. Interactive Console, Direct Attach Tickets, & `rvisor shell` (Issues `#356` & `#689`)
Speaks control's `GET /v1/sandboxes/<id>/attach?offset=<n>&kill_on_close=<0|1>` (`rvisor-console/1`), `GET /v1/sandboxes/<id>/output?offset=<n>`, and `POST /v1/sandboxes/<id>/attach-ticket` (`#1185`, `#1239`).
- **Commands:** `rvisor shell [--image <alias|66-hex> | --spec-digest <64-hex>] [-e KEY=VAL] [--no-tty] [--direct-ticket] [--heartbeat-timeout SECS] [-- cmd...]`, `rvisor attach <ID> [--direct-ticket]`, `rvisor sandbox attach-ticket <ID> [--kind pty|exec] [--offset N] [--kill-on-close] [--json]`, `rvisor output <ID>`; local Ubuntu seeding via `rvisor local up --shell` (`#587`, `#1215`).
- **Escape & liveness:** `~.` at line start detaches/terminates (`~~` sends literal `~`); empty `Output` heartbeats arm `--heartbeat-timeout` (default 10 s); `503 worker_unavailable` retries with backoff (~3 s).
- **Verified on stock `main` (`#1215`):** `e2e/run_e2e.py --local-stack --local-mode real --worker real --shell --tier shell` passes 3/3 trials (`first_prompt_ms` `354.67–363.54 ms`, `exit_code=7`) and live `rvisor shell --image ubuntu` exits cleanly with full `/output`.

### 5. CI & Trunk Merge Queue (`.github/workflows/ci.yml`, `.github/scripts/ci-plan.py`)
- **Required checks:** `Linux (x86_64)` and `Linux (arm64)` on 4-vCPU Blacksmith runners.
- **Scoping:** `ci-plan.py` emits 6 outputs (`check`, `tests`, `test_filter`, `stack`, `warden`, `gpu`) scoping tests to changed crates and reverse dependents on PRs and `trunk-merge/**` queue branches (including U2 snapshot-compat on `rvisor-warden-snapshot` `#708`, `rvisor-bench -> rvisor-infra-scheduler` `#914`, and scripted GPU E2E `#1202`).
- **Parallelism, OOM hardening, & disk budget:** Unified `--workspace` builds with `cargo-nextest -E` (1 retry in `.config/nextest.toml`, `#782`, `#1032`), job-wide build cap + arm64 `lld` + Step 18/20 artifact reuse (`#1071`, `#1247`), and `CARGO_INCREMENTAL=0` / `CARGO_PROFILE_{DEV,TEST}_DEBUG=0` (`#915`).
- **Queuing merges:** `main` uses **Trunk Merge Queue**. Queue ready, reviewed, green PRs with a signed comment (`From the devex lead.` + `/trunk merge`). Never put `[skip ci]` in any commit message.

---

## Key Engineering Decisions & Reproducible Benchmarks

All local x86-64 measurements come from committed one-command `--release` runs on `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64` (16 cores / 32 threads, `rustc 1.100.0`, `Python 3.12.3`, `runsc release-20261123.2 --platform=systrap`); full raw outputs and "Not Measured Here" live in each crate's `BENCHMARKS.md`:

- **Rust SDK HTTP/1.1 keep-alive pooling (`crates/rvisor-sdk/BENCHMARKS.md`):** `1.89x–8.51x` speedup over fresh TCP (`0` external crates).
- **Python SDK transport (`python/BENCHMARKS.md`, `#700`):** Pooled `HttpTransport` `3,925–4,366 req/s` (`1.54x–1.80x` over `urllib.request`, `25.1–26.1 ms` cold import); `#700` settles pooled blocking RVRP vs multiplexed reader thread vs HTTP/1.1.
- **Unified `RVRP` v2 (`crates/rvisor-rpc/BENCHMARKS.md`):** `32 B/RPC` header (`-33%` vs 48 B `RVDT`), `RVRP-mux16` `2.72M–2.81M items/s`, `parked_durable` wave p50 `67–73 us` vs `228–431 us` (`#425`).
- **3-Column Runtime, Workloads, TCP, Snapshot, Storage, Cutover, GPU, & Drain Scoreboards (`crates/rvisor-bench/BENCHMARKS.md`):**
  - Post-`#515` 3-trial 9-row `runtime` (`#945`): `rvisor` leads `runsc` on 8/9 rows with zero overlap (`getpid` `290.77–301.54 ns` vs `399.13–422.59 ns`).
  - Post-`#430`/`#515` 3-trial `workloads` (`#932`): `bash -lc true` and `glibc /usr/bin/true` pass in `rvisor`; `busybox` ~4.2–4.7× faster and 3,000-file tree ~2.1–2.9× faster than `runsc`.
  - Settled loopback TCP (`#865`), S7 `snapshot` (`#667`), unified V7 `storage` (`#864`), `cutover` (`#856`), `gpu` (`#1135`) & `gpu-snapshot` (`#1191`), live `join` (`0.93–1.37 ms`), and live spot drain (`#628`).
  - Two-machine AWS EC2 `c7i.xlarge` `g1,rpc,remote` hardware run (`#859`, `#971`): 60/60 real-guest lifecycles, `get_sandbox_rtt_ms` p50 `0.614–0.789 ms`, `create_to_ready_ms` p50 `26.19–27.20 ms`.
- **Scheduler Hook-Chain Scaling (`crates/xtask/BENCHMARKS.md`, `#1235`):** 3-trial `--release` baseline for `cargo xtask bench hooks`.
- **3-Column Conformance (`crates/rvisor-conformance/BENCHMARKS.md`):** Staged `--rootfs` x86-64 baselines (`#525`, `#958`), `tier3`/`net-sockets` (`#903`), M8 U2 snapshot-compat corpus (`#708`), and live arm64 Gate G1 `acceptance_i1`.
- **`rvisor shell` echo (`crates/rvisor/BENCHMARKS.md`):** Loopback PTY round-trip p50 `61–118 us` against sim.

---

## Remaining Devex Work (see `docs/roadmap/devex.md`)

All open devex PRs (`0`) and `[to:devex]` issues (`0`) are drained and merged on `main`. Remaining items are blocked only on peer API routes or hardware:

1. Run the two-machine AWS EC2 `--tier shell` hardware verification (`#356`) on stock `origin/main` (`#1215`).
2. Wire remaining operational/observability CLI+SDK surfaces (`worker cordon/drain`, hook-chain CAS, SVID mTLS/two-ledger telemetry) as control exposes API routes, and execute bare-metal KVM / native arm64 / NVIDIA GPU hardware scoreboards as hardware becomes available (`#229`).
