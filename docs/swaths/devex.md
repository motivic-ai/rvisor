# Devex Swath Status & Handbook

**Owns:** `rvisor` (CLI & local stack), `rvisor-sdk`, Python SDK (`python/`), unified end-to-end suite (`e2e/`), `rvisor-guest`, `rvisor-conformance`, `rvisor-bench`, `xtask`, CI (`.github/workflows/ci.yml`), and `docker/`.

---

## Status Summary

| Component | Package / Issue | Status | Merged / Open PRs | Notes |
|---|---|---|---|---|
| `xtask` + CI + `docker/` | Step 0 / #8 / #24 / #53 | **Merged** | #15, #26, #31, #34, #72, #87, #175, #186, #198, #203, #206, #211 | Strict Rule 1/4/5/H1 checks (zero Rule 4 exemptions), Rust `1.100.0` toolchain alignment, incremental multi-arch musl gate fixtures (`arm64` + `x86_64`), `--release` `bench` & `conform`, `cargo xtask e2e` / `local-stack` (auto-builds control-plane binaries), CI runs `xtask check`, workspace tests (`timeout-minutes: 10`), Python SDK unit tests, `e2e --self-test`, real N1+N2+N3+N5 `local smoke --mode real`, Rust real-stack M5 CLI test, live Python E2E (`g1,frontend,m5,data,compute,perf`), live arm64 Gate G1 Package I1 warden E2E (`timeout-minutes: 5`), and live arm64 `rvisor-warden` runtime scoreboard (`timeout-minutes: 5`). |
| `rvisor-guest` | Guest helper / #84 / #212 | **Merged** | #27, #89, #222 | Zero-dep library & CLI for `/run/rvisor` (`events`, `maintenance`, `hold`, `meta`, `snapshot`, `fork`, `lifetime`, `load` for Issue #212 `least_loaded_reported`) and `/sys/fs/cgroup` v2 limits (`25/25` tests + 1 doc-test; Linux + macOS clippy clean). |
| `rvisor-sdk` + `rvisor` CLI + Local Stack | I2 / #4 / #96 / #98 / M5 | **Merged** | #57, #114, #144, #168, #175, #203 | Zero-dep HTTP/1.1 keep-alive Rust SDK (`crates/rvisor-sdk/BENCHMARKS.md`), M5 read-only `/v1/frontend/*`, `/v1/aliases*`, `/v1/tenants*`, and `/v1/ingress/*` methods & CLI subcommands (`frontend`, `alias`, `tenant`, `ingress`), `rvisor local up`/`smoke` (`--mode real` & `--mode sim`) with `SIGTERM`/`SIGINT` child reaping (`signal-hook`, Unix-only) and opportunistic `rvisor-infra-data` launch (`RVISOR_DATA_URL`). |
| Python SDK + Unified E2E Suite | I3 / #111 / #98 / M5 / #210 / #212 | **Merged** | #71, #144, #175, #203, #211, #222 | Zero-dep Modal-style Python 3.10+ SDK (`from rvisor import rvisor`, `App`, `Sandbox` + `bind_alias()`, fluent `Image` + `ImageBuildRecipe`, `Secret`, `Volume`, `rvisor.frontend.*`, `rvisor.aliases.*`, `rvisor.tenants.*`, `rvisor.ingress.*`, binary `RVDT` v1 data primitives `Ring`/`Queue`/`Dict`/`Counter`/`Lock`/`RLock`/`RWLock`/`Future`, and Issue #210/#212 compute primitives `Function`/`@app.function`, `Workflow`+`Step`/`@app.workflow`+`@app.step` with O(1) status + CAS first-commit-wins + `Ring` journal + pause/resume/fork/cancel, `Cron` with orthogonal `at_least_once` & `cancel_existing_run`, `JobTier.BATCH` + `within`, `JobRuntime`, and `ServiceSpec`/`@app.server`) plus tiered `e2e/run_e2e.py` (`g1`, `frontend`, `m5`, `m2`, `m3`, `data`, `compute`, `perf`, `--runtime-bench` wired to `rvisor-bench runtime`) exercising the real local control-plane + data stack in CI. |
| `rvisor-conformance` & Gate G1 Package I1 | W4 + I1 / #6 | **Merged** | #73, #87, #186 | Automated static gVisor syscall test builder (`263/263` static x86-64 ELFs + `10/10` helpers verified), tiered presets (`g1-adjacent`, `vfs-proc`, `threads-readiness-pty`), parallel 3-column runner (`native \| runsc \| rvisor`), baselines in `crates/rvisor-conformance/BENCHMARKS.md` and `NATIVE_BASELINE.md`. **Package I1 (`acceptance_i1`) is now live and un-ignored on `aarch64` Linux & CI** (zero remaining `#[ignore = "acceptance:..."]` tests in the workspace). |
| `rvisor-bench` | N5 + Scoreboards / #4 / #51 / #96 / #200 | **Merged** | #29, #90, #114, #206 | `null-worker` (including direct inbound `--listen` `TerminateRequest` listener), `loadgen` (case-insensitive `--tier`), `join --live`, `drain --sim`, 3-column `runtime` (`native \| runsc \| rvisor` with `~9.8 KiB` freestanding multi-arch 6-syscall zero-libc static ELF probe + host process-tree `/proc/<pid>/smaps_rollup` PSS, verified live with `rvisor-warden` on `arm64` CI), scoped JSON `--compare`, recorded 3-run x86-64 + live arm64 CI baselines in `crates/rvisor-bench/BENCHMARKS.md`. |
| Binary Edge Protocol Eval | #98 | **Merged** | #151 | Standalone reproducible eval workspace (`crates/rvisor-sdk/eval/edge-proto/`) comparing HTTP/1.1+JSON vs gRPC (`tonic`/`prost`/`grpcio`) vs `rvisor-rpc` (`RVRP`) with shared 11-property Rust + Python conformance suite and 3-trial Linux 6.18.58 `BENCHMARKS.md`. Retained intact as the historical comparator. |
| `crates/rvisor-rpc` (`RVRP` v2 / `RVDT` unified) | #98 / #111 | **Merged** | `[contract]` PR #185 | Shared-tier `#![forbid(unsafe_code)]`, `0` proc-macros transport (`mio` + `rustls` TLS 1.3 + `rustls-pki-types`) with unified 16-byte `RVRP` v2 / `RVDT` framing (`FLAG_NO_META`, `FLAG_DURABLE`, `FLAG_STALE_OK`, `FLAG_HAS_DETAILS`, `data_method_id = 0x1000 \| opcode`, unified `StatusCode`), `rvrpc-codegen` Rust+Python stubs, pure-stdlib Python runtime, 11-property conformance + adversarial/stress/50k fuzz + standalone libFuzzer target, and committed 3-trial `Ring`/`Queue` benchmark (`crates/rvisor-rpc/BENCHMARKS.md`). |

---

## Developer Commands & Interfaces Other Swaths Can Rely On

### 1. Repository Tooling (`cargo xtask`)
- `cargo xtask check`: enforces Rule 1 strict kernel DAG + Rule H1 boundary, Rule 4 `#![forbid(unsafe_code)]` allowlist (zero exemptions), Rule 5 `[workspace.dependencies]`, `rust-toolchain.toml` / CI / Dockerfile alignment, `cargo fmt --check`, `cargo check --workspace --all-targets`, and `cargo clippy --workspace --all-targets -- -D warnings`.
- `cargo xtask fixtures [--arch arm64|x86_64|all] [--ubuntu]`: atomically and incrementally builds static musl gate fixtures (`aarch64-linux-musl/spinloop`, `spinloop-raw-sigaction`, `x86_64-linux-musl/spinloop`, with deterministic `ready\n` emission).
- `cargo xtask fixtures` also fetches static musl `busybox` 1.37.0 into `target/fixtures/{aarch64,x86_64}-linux-musl/busybox` (Alpine v3.21 `busybox-static-1.37.0-r14`, sha256-pinned, cached in `target/fixtures/downloads/`, verified ELF64 with no `PT_INTERP`/`PT_DYNAMIC`), so M2 tests find it under `RVISOR_FIXTURES_DIR` / `RVISOR_X86_64_FIXTURES_DIR`; choice and costs in [`crates/xtask/BENCHMARKS.md`](../../crates/xtask/BENCHMARKS.md).
- `cargo xtask fixtures --ubuntu [--arch arm64|x86_64|all]` (opt-in; without `--arch`, the host's architecture) also installs a stock Ubuntu 24.04 root filesystem in `target/fixtures/{aarch64,x86_64}-linux-gnu/`, the same bytes for every swath:
  - `ubuntu-base.tar.gz`: Canonical's `ubuntu-base-24.04.5-base-{arm64,amd64}.tar.gz`, sha256-pinned in `crates/xtask/src/main.rs`, downloaded once and verified on every run (no network needed after the first). **This is the fixture.** It records root ownership, the setuid and setgid bits and every mode, so anything that needs those (an image the worker mounts, `su`, `sudo`) starts from the tarball: `rvisor-image import <tarball> --format rootfs` (storage, PR #392).
  - `ubuntu-rootfs/`: the tarball unpacked without root, for `runsc` (OCI bundle root), a native `unshare -Ur chroot`, and `rvisor-warden --rootfs`. **Every file in it is owned by the user who ran the command**, and setuid and setgid bits are cleared; `ubuntu-rootfs.dropped` lists each owner and mode the tree does not carry (26 lines; the archive has no device nodes and no extended attributes). File contents, types, link targets, the other mode bits and whole-second modification times (not of symbolic links) match the archive. Treat the tree as read-only and copy it for a workload that writes to `/`.
  - `ubuntu-rootfs.sha256`: the digest of the tarball the tree was unpacked from.
  - The unpacker is `crates/xtask/src/untar.rs`: it writes only through directories it created itself, so a member cannot leave the tree through `..`, an absolute path or a symbolic link. Choice of source, sizes and times in [`crates/xtask/BENCHMARKS.md`](../../crates/xtask/BENCHMARKS.md).
- `cargo xtask test <crate> [filter...]` / `cargo xtask linux-test <crate> [filter...]`: auto-builds fixtures, sets `RVISOR_FIXTURES_DIR` and `RVISOR_X86_64_FIXTURES_DIR`, and runs `-- --include-ignored`. When the Ubuntu fixture for the host's architecture is installed they also set `RVISOR_UBUNTU_FIXTURE_DIR` to its directory; they never download it, so a test that wants it skips when the variable is unset.
- `cargo xtask bench <name> [args...]`: always builds and runs `rvisor-bench` in `--release` mode (`runtime`, `join --live`, `drain --sim`, `null-worker`, `loadgen`).
- `cargo xtask conform [args...]`: builds and runs `rvisor-conformance` in `--release` mode.
- `cargo xtask e2e [args...]` / `cargo xtask local-stack [args...]`: auto-builds the local control-plane binaries (`rvisor`, `rvisor-infra-scheduler`, `rvisor-infra-api`, `rvisor-bench`, `rvisor-infra-data`), runs Python SDK unit tests (`python/tests/`) + `e2e/run_e2e.py`, or launches the local stack via `rvisor local up`.

### 2. Local Stack & SDK Environment Contract
- **Control-plane URL:** `RVISOR_API_URL` (fallbacks `RVISOR_GATEWAY_URL`, `RVISOR_PLATFORM_GATEWAY_URL`) and optional `RVISOR_API_KEY` (`Authorization: Bearer <key>`).
- **Data-service URL:** `RVISOR_DATA_URL` (`host:port`, `tcp://`, `rvdt://`, or `unix://`) — emitted automatically by `rvisor local up` when `rvisor-infra-data` is built and available, while remaining strictly optional for control-plane-only apps.
- **Job tiers & runtimes:** `on-demand` (`JobTier::OnDemand`, Python `JobTier.ON_DEMAND`), `spot` (`JobTier::Spot`, Python `JobTier.SPOT`), and `batch` (Python `JobTier.BATCH` + start-time bound `within`); `"general"` is rejected everywhere. Python `JobRuntime` exposes `rvisor`, `vm`, and `bare`.
- **Frontend & M5 control-plane surfaces:** `/v1/frontend/*`, `/v1/aliases*`, `/v1/tenants*`, and `/v1/ingress/*` are exposed across `rvisor-sdk`, `rvisor` CLI (`frontend`, `alias`, `tenant`, `ingress`), and `python/` (`Client.*` and `rvisor.frontend.*`, `rvisor.aliases.*`, `rvisor.tenants.*`, `rvisor.ingress.*`, `Sandbox.bind_alias()`), verified live in CI via `e2e/run_e2e.py --tier g1,frontend,m5,data,compute,perf` (including fail-closed `401` + issued tenant key + `403` admin boundary checks) and the Rust real-stack CLI test.
- **Real local stack smoke (wired in CI):** `rvisor local smoke --mode real --worker null --strict-g1` exercises real `rvisor-infra-log` + `rvisor-infra-api` + `rvisor-infra-scheduler` + `rvisor-bench null-worker` end-to-end and cleans up all child processes cleanly on `SIGTERM`/`SIGINT`.
- **Live arm64 Gate G1 Package I1 suite (wired in CI):** `cargo xtask linux-test rvisor-conformance acceptance_i1 --nocapture` boots real `rvisor-infra-scheduler` + `rvisor-infra-api` + `rvisor-worker` + `rvisor-warden` against both arm64 musl fixtures (`spinloop` and `spinloop-raw-sigaction`) on `ubuntu-24.04-arm`.

### 3. Conformance & Scoreboard Seams for Other Swaths
- **Kernel (`#6`, `#172`):** `cargo xtask conform run --bins-dir target/conformance-bins/x86_64 --preset g1-adjacent --compare-runners all --warden-bin target/release/rvisor-warden` populates the `rvisor` column side-by-side with `native` and `runsc` once x86-64 `rvisor-warden` lands on `main`.
- **Storage (`#140`):** Both `crates/rvisor-image/tests/storage_runsc_bench.rs` (rootfs/volume VFS workloads, pending VFS syscalls + mount flags) and `crates/rvisor-warden/tests/snapshot_runsc_bench.rs` (PR #187, live 3-column cold-start + 16 MiB full/delta snapshot + lazy `PagerClientBlobStore` restore: `24.73 ms` `rvisor KVM` vs `35.38 ms` `runsc systrap`, `0.84 ms` delta STW pause, `3.02 ms` lazy restore) are tracked for unified `rvisor-bench` integration once merged to `main`.
- **Network (`#192`):** `crates/rvisor-infra-edge/benches/guest_tcp_3col.rs` (PR #191, live 3-column guest TCP: `23.24 us` 64 B loopback RTT on `SeccompTrap` vs `151.47 us` `runsc`, `1,809 Mbps` bulk vs `135 Mbps` `runsc`) is tracked for unified `rvisor-bench` integration once PR #183 & PR #191 merge to `main`.
- **Data (`#111`) & Control (`#98`, `#210`):** `[contract]` PR #185 (`crates/rvisor-rpc`) and `rvisor-infra-data` (PR #138) are both merged on `main`, and Issue #210 has opened the compute primitives (`Function`, `Workflow` + `Step`, `Cron`, `batch` tier, `ImageBuild`, `Service` pool) to `control` and `devex`.

### 4. `rvisor shell` (issue #356)

An interactive shell in an ephemeral sandbox, from any machine that can reach the API. The client speaks control's console transport: `GET /v1/sandboxes/<id>/attach?offset=<n>&kill_on_close=<0|1>` upgraded to `rvisor-console/1` (frames `[type: u8][len: u32 LE][payload]`: `Stdin`, `StdinEof`, `Resize` up; `Start`, `Output`, `Exit` down), and `GET /v1/sandboxes/<id>/output?offset=<n>`.

- **Commands:**
  - `rvisor shell --spec-digest <64-HEX>` (or `RVISOR_SPEC_DIGEST`): create a sandbox from a spec whose main process is a shell (waiting until it is ready), attach with `kill_on_close=1`, exit with the shell's status (`128 + N` after signal `N`), and terminate the sandbox on every way out but the shell's own exit (error, dropped stream, `SIGINT`/`SIGTERM`/`SIGHUP`/`SIGQUIT` to the client; the terminate goes over a fresh connection with short timeouts). Options: `--tier`, `--cpu-millis`, `--memory-mib`, `--no-tty`.
  - `rvisor attach <ID> [--offset N] [--kill-on-close] [--no-tty]`: the same console, no create, no terminate.
  - `rvisor output <ID> [--offset N] [--json]`: what the sandbox wrote, while it runs and after it exits.
  - Every verb also answers as `rvisor sandbox <verb>`.
- **Environment:** `RVISOR_API_URL`, `RVISOR_API_KEY` (and `RVISOR_API_KEY_FILE` once PR #380 is on `main`), `RVISOR_SPEC_DIGEST`.
- **Terminal:** with a terminal on stdin the local terminal goes raw (`rustix::termios`) for the session, its size is sent after the first `Start` and on every `SIGWINCH`, and it is restored on every way out, panics included. Without one (or with `--no-tty`) nothing is changed and the end of stdin is sent as `StdinEof`. The client exits as soon as `Exit` arrives; no key is needed. Unix only (Linux and macOS); on other targets `shell`/`attach` print an error.
- **SDKs:** `rvisor_sdk::Client::attach_console` → `ConsoleSession` (`recv`) + `ConsoleWriter` (`send_stdin`, `close_stdin`, `resize`, `shutdown`; `Clone`, frames written whole), `Client::sandbox_output`. Python: `Client.attach_console` / `Sandbox.attach` → `ConsoleSession`, `Sandbox.interact(kill_on_close=..., raw=...)` (stdlib `termios`/`tty`), `Client.sandbox_output` / `Sandbox.output`. `with rvisor.Sandbox(spec_digest=..., wait_ready=True) as sb: sys.exit(sb.interact(kill_on_close=True))` is `rvisor shell` in Python.
- **Stand-in server:** `rvisor local up --mode sim` serves `attach` and `output` in front of a scripted shell (`sim$ ` prompt, echo, `echo`, `exit N`, `signal N`, `flood KIB`, `drop`), which is what `crates/rvisor/tests/shell.rs` drives on a real pty.
- **Works today:** everything above against the sim, on Linux; `cargo check`/`clippy` for `aarch64-apple-darwin` pass, nothing has run on macOS.
- **Waits on:** control's API handler and worker relay (PR #396) for a real console; kernel's guest pty in the warden (keyed on the spec's `tty`) for raw-mode line editing, job control and window size (until then a shell over pipes works with `--no-tty`); storage's image path (PRs #392, #273) and a dynamically linked first program for `bash` in Ubuntu; control's create with `image`/`argv`/`tty` for `rvisor shell --image ubuntu` without a digest.

---

## Key Engineering Decisions & Reproducible Benchmarks

All x86-64 benchmark measurements below come from committed code runnable in one command in `--release` mode on `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64` (AMD Ryzen 9 9950X3D, 16 cores / 32 threads, ~78.5 GiB RAM, `rustc 1.100.0`, `Python 3.12.3`, `runsc release-20261123.2 --platform=systrap`), with exact commands, commits, spreads, verbatim outputs, and "Not Measured Here" recorded in each crate's `BENCHMARKS.md`:

### 1. Rust SDK HTTP/1.1 Keep-Alive Pooling ([`crates/rvisor-sdk/BENCHMARKS.md`](../../crates/rvisor-sdk/BENCHMARKS.md))
- **Command:** `cargo run --release -p rvisor-sdk --example bench_transport` (3 runs, Linux 6.18.58; directional match with earlier Linux 6.6.87 runs).
- **Headline:** Keep-alive pooling (bounded 16 idle sockets, `TCP_NODELAY`, single-write framing) is **1.89x–8.51x faster** than fresh TCP per request (`1T GET /healthz`: `10.8–47.2k req/s` vs `5.1–5.5k`; `1T POST /v1/sandboxes`: `8.6–11.1k req/s` vs `4.6–5.4k`; `4T GET`: `42.5–87.2k req/s` vs `15.9–20.2k`).
- **Decision:** Keep-alive pooling enabled by default in `rvisor-sdk` (~45 lines of `#![forbid(unsafe_code)]` stdlib Rust, zero external crates).

### 2. Python SDK Stdlib Transport ([`python/BENCHMARKS.md`](../../python/BENCHMARKS.md))
- **Command:** `PYTHONPATH=python/src python3 python/benchmarks/transport_bench.py --include-sdk --count 2000 --threads 8 --per-thread 500 --import-runs 15` (3 runs at `52e4ecd`, Linux 6.18.58).
- **Headline:** Production pooled `rvisor.transport.HttpTransport` achieves **3,925–4,366 req/s** (`p50 0.225–0.246 ms`, **1.54x–1.80x** over `urllib.request`) single-threaded and **2,665–3,171 req/s** (**1.36x–1.77x** over fresh TCP) at 8 threads, with `from rvisor import rvisor` cold import at **25.1–26.1 ms** and **0 external runtime packages**.
- **Decision:** Keep zero-dep pure-stdlib `http.client` pooled transport for `/v1/frontend` JSON; switch SDK hot path to binary `RVRP` (`rvisor-rpc`) once PR #185 merges.

### 3. Static Conformance Harness 3-Column Baseline & Live Arm64 Gate G1 Package I1 ([`crates/rvisor-conformance/BENCHMARKS.md`](../../crates/rvisor-conformance/BENCHMARKS.md))
- **Command:** `cargo xtask conform run --bins-dir target/conformance-bins/x86_64 --compare-runners all --runsc-platform systrap --jobs 16 --timeout 25` (at `5a188b5`, Linux 6.18.58, gVisor `bed29d1`).
- **Headline (`native` | `runsc release-20261123.2 --platform=systrap` | `rvisor`):**
  - Tier 0 (`g1-adjacent`, 9 bins, 60s): **9/9** (`200/201` subtests) native | **9/9** (`200/201` subtests, `+39–71 ms`/bin startup delta) `runsc` | *(pending x86-64 `rvisor-warden`, #172)*.
  - Full built suite (263 static ELFs, 25s): **194/263** (`9,677/11,597` subtests, `75.81s`) native | **173/263** (`9,009/10,671` subtests, `78.67s`) `runsc` | *(pending x86-64 `rvisor-warden`, #172)*.
- **Live Arm64 Gate G1 Package I1 (`acceptance_i1`, CI `ubuntu-24.04-arm`, PR #186 run `46269361142`):**
  - `spinloop`: `worker_start_to_create_ms = 11.15`, `create_to_ready_ms = 156.74`, `terminate_to_exit_ms = 111.67`.
  - `spinloop-raw-sigaction`: `worker_start_to_create_ms = 11.66`, `create_to_ready_ms = 156.36`, `terminate_to_exit_ms = 116.70`.

### 4. End-to-End Runtime, Join, and Drain Scoreboards ([`crates/rvisor-bench/BENCHMARKS.md`](../../crates/rvisor-bench/BENCHMARKS.md))
- **Commands:** `cargo xtask bench runtime` (3 runs at `8819dc8`, freestanding `~9.8 KiB` zero-libc 6-syscall static probe, Issue #200), `cargo xtask bench join --live` and `cargo xtask bench drain --sim --jobs 100` (3 runs at `1b90afc`, Linux 6.18.58).
- **Headline (`native` | `runsc release-20261123.2 --platform=systrap` | `rvisor`):**
  - Start-up p50: `0.20–0.21 ms` native | `31.68–32.15 ms` `runsc` (~159x native) | *(live on `aarch64` CI; pending x86-64 `rvisor-warden`, #172)*
  - Syscall (`getpid`, 200k iters): `76.90–81.89 ns/call` native | `2,124–2,154 ns/call` `runsc` (~27.6x native) | *(live on `aarch64` CI; pending #172)*
  - Page fault (4 KiB anon): `1.07–1.22 us` native (`mmap+fault=1.07–1.22`) | `2.04–2.14 us` `runsc` (`mmap+fault=2.17–2.26`) | *(live on `aarch64` CI; pending #172)*
  - Memory per sandbox (host process-tree `/proc/<pid>/smaps_rollup` PSS): `20.00 KiB` native (`12 KiB` anon) | `43.4–48.8 MiB` `runsc` (`8` procs, `12.5–13.4 MiB` anon) | *(live on `aarch64` CI; pending #172)*
  - Live Arm64 `rvisor-warden` runtime scoreboard (separate host: GitHub Actions `ubuntu-24.04-arm`, 4 CPUs, CI run `46275996415` at `0ce646b`, `PtracePlatform`): `3.64 ms` start-up p50 (`0.31 ms` native), `3,465 KiB` (~3.38 MiB, `2 procs`, `1,608 KiB` anon) host PSS (`20 KiB` native), `50,529.84 ns/call` `getpid` (`195.01 ns` native), `100.29 us/4KiB` page fault (`1.21 us` native).
  - Live loopback `null-worker` join (`shell_to_first_accept`): `0.93–1.37 ms` (median `1.03 ms`); simulated 100-job spot drain: `0` unaccounted jobs (`0.036–0.037 ms`).
- **Decision:** Use a freestanding zero-libc multi-arch (`x86_64` + `aarch64`) 6-syscall probe so the exact same `~9.8 KiB` binary runs under `native`, `runsc`, and Gate-G1 `rvisor-warden`, and measure sandbox memory via host process-tree `/proc/<pid>/smaps_rollup` PSS + `RssAnon`.

### 5. Issue #98 Edge Protocol Evaluation & Production `rvisor-rpc` Unified Framing
- **Eval (`crates/rvisor-sdk/eval/edge-proto/BENCHMARKS.md`, 3 trials at `4f86aa3`):** Both `cand-grpc` (`tonic`/`prost`/`grpcio`) and `cand-rvisor-rpc` (`RVRP`) passed `11/11` conformance in Rust & Python. `RVRP` uses `30` crates / `0` proc-macros / `0.00 MiB` Python wheels vs `113` crates / `6` proc-macros / `20.40 MiB` wheels for gRPC; `3.3–4.5x` lower CPU on 32x Rust mux `Get` (`50.8–52.6k/s` TLS) and `5.7–6.1x` faster on 16x Python TLS streaming (`34.8–35.9 MiB/s` vs `5.9–6.1 MiB/s`).
- **Production `rvisor-rpc` unified `RVRP` v2 vs `RVDT` v1 (`[contract]` PR #185, `crates/rvisor-rpc/BENCHMARKS.md`, 3 trials at `0ef4e821`, `64×256 B` batches):**
  - Header overhead: `32 B/RPC` (`RVRP` with `FLAG_NO_META`) vs `48 B/RPC` (`RVDT`) = **-16 B (-33%)**.
  - Single-stream sequential `Ring`/`Queue`: `RVRP-sync` against production `mio` `RvrpServer` stays within `2.2–6.6 us/RPC` (`77.7–81.0 us` vs `73.8–76.0 us`) of a bare blocking `RVDT-24B` loop.
  - 16-stream multiplexed `RingAppend` on 1 connection (`RVRP-mux16`): **42.4k–43.9k batches/s = 2.72M–2.81M items/s (~695–719 MB/s / ~663–686 MiB/s)** — **3.3x–3.4x** single-stream `RVDT-24B`.

### 6. `rvisor shell` Keystroke Echo ([`crates/rvisor/BENCHMARKS.md`](../../crates/rvisor/BENCHMARKS.md))
- **Command:** `cargo bench -p rvisor --bench shell_echo` (3 runs at `77b6b60`, loaded host).
- **Headline:** single-byte round trip through `rvisor shell` on a pty against the sim on loopback: p50 `61–118 us`, against `26–28 us` through the SDK alone and `10–20 us` for a pty's own echo. p99 spread `0.3–5.5 ms` follows the host's load.
- **Decision:** none between designs (only the thread-per-direction client was built); the client is not where a remote shell's echo latency comes from.

---

## Remaining Work & Next Steps

1. **Compute primitives HTTP/RPC wiring & Rust CLI (Issues #210, #212, #216):** As `control` lands `JobTier::Batch`, `JobKind::Function`/`Workflow`, cron triggers, `/v1/functions`, `/v1/workflows`, `/v1/services`, and `/v1/builds` on `main`, wire the Python SDK, `rvisor-sdk`, and `rvisor` CLI to those server-side endpoints alongside the live `rvisor-infra-data` execution layer.
2. **Adopt `rvisor-rpc` in SDKs, CLI, & `data` (PR #185 merged):** Coordinate with `data` on the 5 additive `rvisor-rpc` runtime hooks (`unix://`, `handle_unary_into` + lock hoisting, pipelined `FLAG_DURABLE` burst flush, non-spawning lazy parking, `max_connections`/read cap) and switch `rvisor-sdk`, `rvisor` CLI, and `python/` over to unified `RVRP` v2 binary framing as `rvisor-infra-api` / `rvisor-infra-data` expose `RVRP`.
3. **Populate the x86-64 `rvisor` column across `rvisor-conformance` and `rvisor-bench`:** As soon as x86-64 `rvisor-warden` (#172), live snapshot (#187), and live TCP (#191) land on `main`, run `cargo xtask conform --warden-bin ...` and `cargo xtask bench runtime --warden-bin ...` on Linux 6.18.58 and unify the 3-column (`native | runsc | rvisor`) storage (#140) and network (#192) workloads into `rvisor-bench`.
4. **M2–M4 incremental E2E expansion:** Un-skip `exec`, `snapshot`, and `fork` cases in `e2e/run_e2e.py` as `rvisor-infra-api` and `rvisor-warden` wire them.
