# rvisor End-to-End Test Suite (`e2e/`)

One unified end-to-end suite driven through the Python SDK (`python/src/rvisor/`), targeting either an ephemeral self-test control plane, a local Rust stack (`rvisor local up`), or any remote control plane selected by `RVISOR_API_URL` / `--client-env`.

## Quick Start

```bash
# Self-contained verification against an ephemeral loopback mock control plane
PYTHONPATH=python/src python3 e2e/run_e2e.py --self-test --tier all

# Against a live local stack (`rvisor local up --mode sim` or `--mode real`)
RVISOR_API_URL=http://127.0.0.1:<port> PYTHONPATH=python/src python3 e2e/run_e2e.py --tier all

# Real guests: `rvisor local up --worker real` seeds the musl `spinloop` fixture into the worker's
# blob dir and exports RVISOR_SPEC_DIGEST; every g1 create then boots it on rvisor-warden
cargo xtask e2e --local-stack --local-mode real --worker real --tier g1

# Exercise real SDK exec, stdout/stderr, workdir/env, shared sandbox state and exec + snapshot
cargo xtask e2e --local-stack --local-mode real --worker real --tier m2 --strict

# Track performance regressions across runs (+ optional native | runsc | rvisor table)
RVISOR_API_URL=http://127.0.0.1:<port> PYTHONPATH=python/src python3 e2e/run_e2e.py \
  --tier perf --runtime-bench --save baseline.json
```

## Tiers (14 Total)

`--tier all` runs the 10 default tiers below; the 4 named-only tiers (`remote`, `shell`, `fn`, `wf`) run when explicitly requested via `--tier <name>`.

### Default Tiers (`--tier all`)

| Tier | Coverage | Behavior when backend lacks capability |
|---|---|---|
| `g1` | Health, workers, create, cold-boot spec/image digests, spot/on-demand tiers, idempotent retry, get, list, terminate + wait (`exit_code == 0`, `exit_count == 1`), 404, context manager cleanup, `App`; with a seeded guest (`--worker real` or `RVISOR_SPEC_DIGEST`), boots it on `rvisor-warden` and reports `create_to_ready_ms` / `terminate_to_exit_ms`. | Must pass |
| `rpc` | `RVRP` v2 against `rvisor-infra-api --rpc-listen` via `RVISOR_RPC_URL`: `PING`, create/idempotent retry/get/list/terminate/wait on an RVRP-only client, HTTP<->RVRP consistency, `StreamExec`, bearer auth, 16 concurrent threads on one connection. | Clean `SKIP` without `RVISOR_RPC_URL` unless `--strict` |
| `frontend` | Dashboard/frontend read-only sandbox listing, detail views, pagination, and quota summaries. | Clean `SKIP` on `HTTP 501` unless `--strict` |
| `m2` | `sb.exec(...)`, `sb.exec(..., snapshot=True)`, guest stdout/stderr/workdir/env & shared state, exec timeout (`408 exec_timeout`) + slot recovery. | Clean `SKIP` on `HTTP 501` unless `--strict` |
| `m3` | `sb.snapshot(...)`, creating from a snapshot, `sb.fork()`, `Sandbox.resume(...)`, and Ubuntu guest state persistence across fork/restore. | Clean `SKIP` on `HTTP 501` unless `--strict` |
| `m5` | Aliases CRUD (`bind_alias` / `aliases.get` / rebind / unbind), tenancy/API key flows, quotas, and multi-tenant isolation. | Clean `SKIP` on `HTTP 501` unless `--strict` |
| `net` | Ingress routes, `auth_mode`, service bearer tokens, TLS certificates, ACME HTTP-01 challenge handling, and tenant isolation. | Clean `SKIP` on `HTTP 501` unless `--strict` |
| `data` | Distributed data plane primitives (`Dict`, `Queue`, `Lock`, `RLock`, `RWLock`, `Future`, leases/fencing) against `rvisor-infra-data` (`RVISOR_DATA_URL`). | Clean `SKIP` without data service unless `--strict` |
| `compute` | Functions, server/replica pools, workflows, cron triggers, batch tier, and compute lifecycle flows through the API and SDK. | Clean `SKIP` on `HTTP 501` unless `--strict` |
| `perf` | Create/terminate latency scoreboard (`p50`/`p95`/`p99`/`cycles/s`), `--save`/`--compare` diffs, optional 3-column `native \| runsc \| rvisor` comparison (`--runtime-bench`). | Must pass |

### Named-Only Tiers (`--tier <name>`)

| Tier | Coverage | Requirements |
|---|---|---|
| `remote` | Remote-target sandbox lifecycle, guest execution, and latency checks against an externally managed stack (`--api-url` / `--client-env`). | Requires external API URL and seeded `--spec-digest` |
| `shell` | Interactive PTY / shell attach, resize, stdin/stdout streaming, and clean exit (`RVISOR_SHELL_SPEC_DIGEST`). | Requires seeded shell guest image |
| `fn` | Deployed Python Function on a real stack: deployed by one process and invoked from fresh processes over the data plane. | Requires Python-enabled `ubuntu` image (`e2e/python_image.py`) and `RVISOR_DATA_URL` |
| `wf` | Deployed Python Workflow and step execution on a real stack across fresh processes. | Requires Python-enabled `ubuntu` image (`e2e/python_image.py`) and `RVISOR_DATA_URL` |

## GPU End-to-End Verification (`e2e/run_gpu_e2e.py`)

`e2e/run_gpu_e2e.py` is a standalone stdlib-only Python 3 suite that verifies the GPU path against real built binaries (`rvisor-warden-gpuio`, `rvisor-warden`, `rvisor-bench`) and an in-process scripted `RVGI` v6 driver/broker with no NVIDIA hardware or root required (runs on both `Linux (x86_64)` and `Linux (arm64)`):

```bash
# Build the required binaries
cargo build --bin rvisor-warden --bin rvisor-warden-gpuio --bin rvisor-bench

# Run the GPU E2E unit tests and black-box verification suite
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s e2e -p 'test_gpu_e2e.py' -v
PYTHONDONTWRITEBYTECODE=1 python3 e2e/run_gpu_e2e.py --json
```

Cases covered:
- `gpu.broker_cli_and_ready`: starts real `rvisor-warden-gpuio`, verifies `READY`, runs an `RVGI` v6 `Attach`/`Ping`/`Detach` cycle with clean exit `0` + socket cleanup, and checks `SIGTERM` teardown.
- `gpu.warden_cli_fail_closed`: verifies fail-closed GPU flag validation in `rvisor-warden` (missing `--gpu-broker`, missing `--nvidia-driver-layer`, refused `--snapshot-roundtrip`, invalid `--nvidia-gpu` syntax).
- `gpu.warden_live_broker_and_driver_layer`: stages a host-arch mock NVIDIA driver layer, runs `rvisor-warden` against a scripted `RVGI` v6 broker answering `NV_ESC_CARD_INFO`, and boots a static ELF64 guest verifying `/dev/nvidiactl`, `/dev/nvidia0`, `/dev/nvidia-uvm`, absence of unassigned `/dev/nvidia1`, and staged driver layer files.
- `gpu.bench_scoreboard_self_test`: runs `rvisor-bench gpu --self-test --save ... --json` and validates all three columns (`native`, `runsc`, `rvisor`) and virtual GPU isolation.
- `gpu.abi_extractor_self_test`: runs `crates/rvisor-warden-gpu/tools/extract_nvidia_abi.py --self-test`.
