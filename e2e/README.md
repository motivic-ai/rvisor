# rvisor End-to-End Test Suite (`e2e/`)

One unified end-to-end suite driven strictly through the Python SDK (`from rvisor import rvisor`), targeting any local stack or remote control plane selected by `RVISOR_API_URL`.

## Quick Start

```bash
# Self-contained verification against an ephemeral loopback mock control plane
PYTHONPATH=python/src python3 e2e/run_e2e.py --self-test --tier all

# Against a live local stack (`rvisor local up --mode sim` or `--mode real`)
RVISOR_API_URL=http://127.0.0.1:<port> PYTHONPATH=python/src python3 e2e/run_e2e.py --tier all

# Track performance regressions across runs (+ optional native | runsc | rvisor table)
RVISOR_API_URL=http://127.0.0.1:<port> PYTHONPATH=python/src python3 e2e/run_e2e.py \
  --tier perf --runtime-bench --save /tmp/baseline.json
```

## Tiers

| Tier | Coverage | Behavior on G1-only server (`HTTP 501`) |
|---|---|---|
| `g1` | Health, workers, create, cold-boot spec/image digests, spot/general tiers, idempotent retry, get, list, terminate + wait (`exit_code == 0`, `exit_count == 1`), 404, context manager cleanup, `rvisor.App()` | Must pass |
| `m2` | `sb.exec(...)`, `sb.exec(..., snapshot=True)` | Clean `SKIP` unless `--strict` |
| `m3` | `sb.snapshot(...)`, `rvisor.Sandbox(image=snap)`, `sb.fork()`, `rvisor.Sandbox.resume(...)` | Clean `SKIP` unless `--strict` |
| `perf` | Create/terminate latency scoreboard (`p50`/`p95`/`p99`/`cycles/s`), `--save`/`--compare` diffs, optional 3-column `native \| runsc \| rvisor` comparison (`--runtime-bench`) | Must pass |
