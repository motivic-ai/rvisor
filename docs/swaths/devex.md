# Devex Swath Status & Handbook

**Owns:** `rvisor` (CLI & local stack), `rvisor-sdk`, Python SDK (`python/`), unified end-to-end suite (`e2e/`), `rvisor-guest`, `rvisor-conformance`, `rvisor-bench`, `xtask`, CI (`.github/workflows/ci.yml`), and `docker/`.

---

## Status Summary (All Landed on `main`)

| Component | Package / Issue | Status | Merged PRs | Notes |
|---|---|---|---|---|
| `xtask` + CI + `docker/` | Step 0 / #8 / #24 / #53 | **Merged** | #15, #26, #31, #34, #72, #87 | Strict Rule 1/4/5/H1 checks (zero Rule 4 exemptions), Rust `1.100.0` toolchain alignment, incremental multi-arch musl gate fixtures (`arm64` + `x86_64`), `--release` `bench` & `conform`, `cargo xtask e2e` / `local-stack`, CI runs `xtask check`, workspace tests, Python SDK unit tests, `e2e --self-test`, and real N1+N2+N3+N5 `local smoke --mode real`. |
| `rvisor-guest` | Guest helper / #84 | **Merged** | #27, #89 | Zero-dep library & CLI for `/run/rvisor` (`events`, `maintenance`, `hold`, `meta`, `snapshot`, `fork`, `lifetime`) and `/sys/fs/cgroup` v2 limits (`26/26` tests; Linux + macOS clippy clean). |
| `rvisor-sdk` + `rvisor` CLI + Local Stack | I2 / #4 / #96 | **Merged** | #57, #114, #144 | Zero-dep HTTP/1.1 keep-alive Rust SDK (`crates/rvisor-sdk/BENCHMARKS.md`), `rvisor` CLI, `rvisor local up`/`smoke` (`--mode real` & `--mode sim`) with `SIGTERM`/`SIGINT` child reaping (`signal-hook`, Unix-only) and opportunistic `rvisor-infra-data` launch (`RVISOR_DATA_URL`). |
| Python SDK + Unified E2E Suite | I3 / #111 | **Merged** | #71, #144 | Zero-dep Modal-style Python 3.10+ SDK (`from rvisor import rvisor`, `App`, `Sandbox`, `Image`, `Secret`, `Volume`, plus binary `RVDT` v1 data primitives `Ring`, `Queue`, `Dict`, `Counter`, `Lock`, `RLock`, `RWLock`, `Future`) and tiered `e2e/run_e2e.py` (`g1`, `m2`, `m3`, `perf`, `data`). |
| `rvisor-conformance` | W4 + I1 / #6 | **Merged** | #73, #87 | Automated static gVisor syscall test builder (`263/263` static x86-64 ELFs + `10/10` helpers verified), tiered presets (`g1-adjacent`, `vfs-proc`, `threads-readiness-pty`), parallel 3-column runner (`native \| runsc \| rvisor`), baselines in `crates/rvisor-conformance/BENCHMARKS.md` and `NATIVE_BASELINE.md`. |
| `rvisor-bench` | N5 + Scoreboards / #4 / #51 / #96 | **Merged** | #29, #90, #114 | `null-worker` (including direct inbound `--listen` `TerminateRequest` listener), `loadgen` (case-insensitive `--tier`), `join --live`, `drain --sim`, 3-column `runtime` (`native \| runsc \| rvisor` with host process-tree `/proc/<pid>/smaps_rollup` PSS), scoped JSON `--compare`, recorded 3-run baselines in `crates/rvisor-bench/BENCHMARKS.md`. |
| Binary Edge Protocol Eval | #98 | **Eval Merged** | #151 | Standalone reproducible eval workspace (`crates/rvisor-sdk/eval/edge-proto/`) comparing HTTP/1.1+JSON vs gRPC (`tonic`/`prost`/`grpcio`) vs `rvisor-rpc` (`RVRP`) with shared 11-property Rust + Python conformance suite and 3-trial Linux 6.18.58 `BENCHMARKS.md`. Recommends `RVRP` binary framing + moving JSON to `/v1/frontend`. |

---

## Developer Commands & Interfaces Other Swaths Can Rely On

### 1. Repository Tooling (`cargo xtask`)
- `cargo xtask check`: enforces Rule 1 strict kernel DAG + Rule H1 boundary, Rule 4 `#![forbid(unsafe_code)]` allowlist (zero exemptions), Rule 5 `[workspace.dependencies]`, `rust-toolchain.toml` / CI / Dockerfile alignment, `cargo fmt --check`, `cargo check --workspace --all-targets`, and `cargo clippy --workspace --all-targets -- -D warnings`.
- `cargo xtask fixtures [--arch arm64|x86_64|all]`: atomically and incrementally builds static musl gate fixtures (`aarch64-linux-musl/spinloop`, `spinloop-raw-sigaction`, `x86_64-linux-musl/spinloop`, with deterministic `ready\n` emission).
- `cargo xtask test <crate> [filter...]` / `cargo xtask linux-test <crate> [filter...]`: auto-builds fixtures, sets `RVISOR_FIXTURES_DIR` and `RVISOR_X86_64_FIXTURES_DIR`, and runs `-- --include-ignored`.
- `cargo xtask bench <name> [args...]`: always builds and runs `rvisor-bench` in `--release` mode (`runtime`, `join --live`, `drain --sim`, `null-worker`, `loadgen`).
- `cargo xtask conform [args...]`: builds and runs `rvisor-conformance` in `--release` mode.
- `cargo xtask e2e [args...]` / `cargo xtask local-stack [args...]`: runs Python SDK unit tests (`python/tests/`) + `e2e/run_e2e.py`, or launches the local control-plane stack via `rvisor local up`.

### 2. Local Stack & SDK Environment Contract
- **Control-plane URL:** `RVISOR_API_URL` (fallbacks `RVISOR_GATEWAY_URL`, `RVISOR_PLATFORM_GATEWAY_URL`) and optional `RVISOR_API_KEY` (`Authorization: Bearer <key>`).
- **Data-service URL:** `RVISOR_DATA_URL` (`host:port`, `tcp://`, `rvdt://`, or `unix://`) — emitted automatically by `rvisor local up` when `rvisor-infra-data` is built and available, while remaining strictly optional for control-plane-only apps.
- **Job tiers:** `on-demand` (`JobTier::OnDemand`, Python `JobTier.ON_DEMAND`) and `spot` (`JobTier::Spot`, Python `JobTier.SPOT`); `"general"` is rejected everywhere.
- **Real local stack smoke (wired in CI):** `rvisor local smoke --mode real --worker null --strict-g1` exercises real `rvisor-infra-log` + `rvisor-infra-api` + `rvisor-infra-scheduler` + `rvisor-bench null-worker` end-to-end and cleans up all child processes cleanly on `SIGTERM`/`SIGINT`.

### 3. Conformance & Scoreboard Seams for Other Swaths
- **Kernel (`#6`):** `cargo xtask conform run --bins-dir target/conformance-bins/x86_64 --preset g1-adjacent --compare-runners all --warden-bin target/release/rvisor-warden` populates the `rvisor` column side-by-side with `native` and `runsc`.
- **Storage (`#140`):** `crates/rvisor-image/tests/storage_runsc_bench.rs` and `crates/rvisor-image/BENCHMARKS.md` are tracked for promotion into `rvisor-bench`'s unified 3-column end-to-end scoreboard once `rvisor-warden` freezes its guest rootfs (`RVIM`/pager), shared volume (`rvisor-warden-volume`), and cold-boot spec CLI flags.
- **Data (`#111`):** Python SDK data primitives (`python/src/rvisor/data.py`, `data_client.py`), opportunistic `rvisor-infra-data` startup (`crates/rvisor/src/local.rs`), and `e2e/run_e2e.py --tier data` landed in PR #144.

---

## Key Engineering Decisions & Reproducible Benchmarks

All benchmark measurements below come from committed code runnable in one command in `--release` mode on `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64` (AMD Ryzen 9 9950X3D, 16 cores / 32 threads, ~78.5 GiB RAM, `rustc 1.100.0`, `Python 3.12.3`, `runsc release-20261123.2 --platform=systrap`), with exact commands, commits, spreads, verbatim outputs, and "Not Measured Here" recorded in each crate's `BENCHMARKS.md`:

### 1. Rust SDK HTTP/1.1 Keep-Alive Pooling ([`crates/rvisor-sdk/BENCHMARKS.md`](../../crates/rvisor-sdk/BENCHMARKS.md))
- **Command:** `cargo run --release -p rvisor-sdk --example bench_transport` (3 runs, Linux 6.18.58; directional match with earlier Linux 6.6.87 runs).
- **Headline:** Keep-alive pooling (bounded 16 idle sockets, `TCP_NODELAY`, single-write framing) is **1.89x–8.51x faster** than fresh TCP per request (`1T GET /healthz`: `10.8–47.2k req/s` vs `5.1–5.5k`; `1T POST /v1/sandboxes`: `8.6–11.1k req/s` vs `4.6–5.4k`; `4T GET`: `42.5–87.2k req/s` vs `15.9–20.2k`).
- **Decision:** Keep-alive pooling enabled by default in `rvisor-sdk` (~45 lines of `#![forbid(unsafe_code)]` stdlib Rust, zero external crates).

### 2. Python SDK Stdlib Transport ([`python/BENCHMARKS.md`](../../python/BENCHMARKS.md))
- **Command:** `PYTHONPATH=python/src python3 python/benchmarks/transport_bench.py --include-sdk --count 2000 --threads 8 --per-thread 500 --import-runs 15` (3 runs at `52e4ecd`, Linux 6.18.58).
- **Headline:** Production pooled `rvisor.transport.HttpTransport` achieves **3,925–4,366 req/s** (`p50 0.225–0.246 ms`, **1.54x–1.80x** over `urllib.request`) single-threaded and **2,665–3,171 req/s** (**1.36x–1.77x** over fresh TCP) at 8 threads, with `from rvisor import rvisor` cold import at **25.1–26.1 ms** and **0 external runtime packages**.
- **Decision:** Keep zero-dep pure-stdlib `http.client` pooled transport for HTTP/JSON; migrate SDK hot path to binary `RVRP` per Issue #98 below.

### 3. Static Conformance Harness 3-Column Baseline ([`crates/rvisor-conformance/BENCHMARKS.md`](../../crates/rvisor-conformance/BENCHMARKS.md))
- **Command:** `cargo xtask conform run --bins-dir target/conformance-bins/x86_64 --compare-runners all --runsc-platform systrap --jobs 16 --timeout 25` (at `5a188b5`, Linux 6.18.58, gVisor `bed29d1`).
- **Headline (`native` | `runsc release-20261123.2 --platform=systrap` | `rvisor`):**
  - Tier 0 (`g1-adjacent`, 9 bins, 60s): **9/9** (`200/201` subtests) native | **9/9** (`200/201` subtests, `+39–71 ms`/bin startup delta) `runsc` | *(pending `rvisor-warden` R8)*.
  - Full built suite (263 static ELFs, 25s): **194/263** (`9,677/11,597` subtests, `75.81s`) native | **173/263** (`9,009/10,671` subtests, `78.67s`) `runsc` | *(pending R8)*.

### 4. End-to-End Runtime, Join, and Drain Scoreboards ([`crates/rvisor-bench/BENCHMARKS.md`](../../crates/rvisor-bench/BENCHMARKS.md))
- **Commands:** `cargo xtask bench runtime`, `cargo xtask bench join --live`, `cargo xtask bench drain --sim --jobs 100` (3 runs at `1b90afc`, Linux 6.18.58).
- **Headline (`native` | `runsc release-20261123.2 --platform=systrap` | `rvisor`):**
  - Start-up p50: `0.37–0.38 ms` native | `34.30–35.39 ms` `runsc` (~91x native) | *(pending R8)*
  - Syscall (`getpid`, 200k iters): `85.3–88.5 ns/call` native | `2,187–2,239 ns/call` `runsc` (~25x native) | *(pending R8)*
  - Page fault (4 KiB anon): `1.16–1.32 us` native | `2.19–2.30 us` `runsc` (~1.85x native) | *(pending R8)*
  - Memory per sandbox (host process-tree `/proc/<pid>/smaps_rollup` PSS): `724–728 KiB` native (`56–60 KiB` anon) | `48.5–49.9 MiB` `runsc` (`8` procs, `12.7–13.1 MiB` anon) | *(pending R8)*
  - Live loopback `null-worker` join (`shell_to_first_accept`): `0.93–1.37 ms` (median `1.03 ms`); simulated 100-job spot drain: `0` unaccounted jobs (`0.036–0.037 ms`).
- **Decision:** Measure sandbox memory via host process-tree `/proc/<pid>/smaps_rollup` PSS + `RssAnon` (avoiding both guest-only blindness and cross-process shared-page double counting).

### 5. Issue #98 Edge Protocol Evaluation: HTTP/1.1+JSON vs gRPC vs `RVRP` ([`crates/rvisor-sdk/eval/edge-proto/BENCHMARKS.md`](../../crates/rvisor-sdk/eval/edge-proto/BENCHMARKS.md))
- **Command:** `cd crates/rvisor-sdk/eval/edge-proto && ./run.sh` (3 trials at `4f86aa3`, Linux 6.18.58).
- **Conformance gate:** Both `cand-grpc` (`tonic 0.13.1` / `prost 0.13.5` / `grpcio 1.85.4`) and `cand-rvisor-rpc` (`RVRP` over `mio` + `rustls` TLS 1.3 + pure-stdlib Python) passed **11/11** behavioral conformance properties in **both** Rust and Python before measurements counted.
- **Headline (3-trial min–max spread, plain / TLS 1.3):**
  - Build & packaging: `RVRP` = `30` crates, **`0` proc-macros**, `11.99 s` clean compile, `2.26 MiB` stripped binary, **`0.00 MiB` Python wheels**; `gRPC` = `113` crates, **`6` proc-macros**, `23.44 s` clean compile, `4.52 MiB` stripped binary, **`20.40 MiB` Python runtime wheels** (`+7.83 MiB` `grpc_tools`) + `protoc`.
  - Rust 32x mux `Get` (1 conn, 2,000 calls): `RVRP` **`52.6–53.2k/s`** plain / **`50.8–52.6k/s`** TLS (**`34.1–36.2 us/call` CPU**) vs `gRPC` `34.3–41.2k/s` plain / `41.4–42.7k/s` TLS (`117.5–154.5 us/call` CPU — **3.3–4.5x less CPU**).
  - Rust 32x stream (1 conn): `RVRP` **`288–345 MiB/s`** plain / **`202–309 MiB/s`** TLS (**`8.1–12.2 us/chunk`**) vs `gRPC` `191–220` / `187–192 MiB/s` (`17.7–20.4 us/chunk`).
  - Python 16x stream (1 conn, TLS 1.3): pure-stdlib `RVRP` **`34.8–35.9 MiB/s`** (**`33.1–34.3 us/chunk`**) vs `grpcio` `5.9–6.1 MiB/s` (`221.8–229.5 us/chunk` — **5.7–6.1x faster, 6.5–6.9x less CPU**).
  - Wire bytes: `RVRP` wins single-item RPCs (`Create` `203 B`, `Get` `146 B`, `Terminate` `97 B` plain); proto3 varint+zero-elision wins `List(100)` (`3,433 B` vs `7,276 B`).
- **Recommendation:** Adopt `RVRP` binary framing with single-source zero-dep Rust+Python codegen for the SDK edge protocol, and move HTTP/JSON to `/v1/frontend` (accepting ~3.3k lines transport + ~0.9k lines codegen maintenance and TCP/TLS-passthrough proxy compatibility rather than L7 HTTP/2 gRPC proxies).

---

## Remaining Work & Next Steps

1. **Issue #98 implementation (once orchestrator/control/data confirm `RVRP`):** Promote the `RVRP` framing & single-source schema codegen from `crates/rvisor-sdk/eval/edge-proto/` into production crates, move JSON to `/v1/frontend`, and switch `rvisor-sdk`, `rvisor` CLI, and `python/` control-plane calls over to `RVRP` (keeping zero Python wheels and zero proc-macros).
2. **Populate the `rvisor` column across `rvisor-conformance` and `rvisor-bench`:** As soon as `rvisor-warden` (Package R8) merges onto `main`, run `cargo xtask conform --warden-bin ...` and `cargo xtask bench runtime --warden-bin ...` (and integrate storage's 3-column guest workloads from Issue #140 once warden mount flags freeze).
3. **M2–M4 incremental E2E expansion:** Un-skip `exec`, `snapshot`, and `fork` cases in `e2e/run_e2e.py` as `rvisor-infra-api` and `rvisor-warden` wire them, and add a real-warden local smoke job alongside the `null-worker` CI job.
