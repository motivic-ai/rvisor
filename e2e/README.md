# rvisor End-to-End Test Suite (`e2e/`)

One unified end-to-end suite driven strictly through the Python SDK (`from rvisor import rvisor`), targeting any local stack or remote control plane selected by `RVISOR_API_URL`.

## Quick Start

```bash
# Self-contained verification against an ephemeral loopback mock control plane
PYTHONPATH=python/src python3 e2e/run_e2e.py --self-test --tier all

# Against a live local stack (`rvisor local up --mode sim` or `--mode real`)
RVISOR_API_URL=http://127.0.0.1:<port> PYTHONPATH=python/src python3 e2e/run_e2e.py --tier all

# Real guests: `rvisor local up --worker real` seeds the musl `spinloop` fixture into the worker's
# blob dir and exports RVISOR_SPEC_DIGEST; every g1 create then boots it on rvisor-warden
cargo xtask e2e --local-stack --local-mode real --worker real --tier g1

# Track performance regressions across runs (+ optional native | runsc | rvisor table)
RVISOR_API_URL=http://127.0.0.1:<port> PYTHONPATH=python/src python3 e2e/run_e2e.py \
  --tier perf --runtime-bench --save baseline.json
```

## Tiers

| Tier | Coverage | Behavior on G1-only server (`HTTP 501`) |
|---|---|---|
| `g1` | Health, workers, create, cold-boot spec/image digests, spot/on-demand tiers, idempotent retry, get, list, terminate + wait (`exit_code == 0`, `exit_count == 1`), 404, context manager cleanup, `rvisor.App()`; with a seeded guest (`--worker real` or `RVISOR_SPEC_DIGEST`), every create boots it and `real_guest_ready_sigterm_exit0` prints `create_to_ready_ms` / `terminate_to_exit_ms` | Must pass |
| `rpc` | `RVRP` v2 against `rvisor-infra-api --rpc-listen` via `RVISOR_RPC_URL`: `PING`, create/idempotent retry/get/list/terminate/wait on an RVRP-only client, HTTP<->RVRP consistency, `StreamExec`, bearer auth, 16 threads on one connection | Clean `SKIP` without `RVISOR_RPC_URL` unless `--strict` |
| `m2` | `sb.exec(...)`, `sb.exec(..., snapshot=True)` | Clean `SKIP` unless `--strict` |
| `m3` | `sb.snapshot(...)`, `rvisor.Sandbox(image=snap)`, `sb.fork()`, `rvisor.Sandbox.resume(...)` | Clean `SKIP` unless `--strict` |
| `perf` | Create/terminate latency scoreboard (`p50`/`p95`/`p99`/`cycles/s`), `--save`/`--compare` diffs, optional 3-column `native \| runsc \| rvisor` comparison (`--runtime-bench`) | Must pass |
