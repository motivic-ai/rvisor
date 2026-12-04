# `eval_arena` — Multi-Sandbox Speculative Branching & Data Arena

End-to-end Python SDK demo exercising rvisor's core sandbox lifecycle and distributed data primitives in one runnable application:

- **Control-plane health, binary version & fleet inspection:** `Client.health()`, `Client.version()`, `Client.list_workers()`.
- **Cold boot & workspace seeding:** Boots a template sandbox (auto-selecting `RVISOR_SHELL_SPEC_DIGEST`, `RVISOR_SPEC_DIGEST`, or `RVISOR_UBUNTU_IMAGE_ID`), populates `/tmp/arena/` via `sb.exec()`, and inspects `sb.output()`.
- **Warm snapshot & parallel speculative branching:** Takes a live `fork` snapshot, runs `sb.fork(tier="spot", request_id=...)` (verifying idempotent retry semantics) alongside parallel `Sandbox.clone(...)` contestants on `on-demand` and `spot` tiers, and proves strict CoW filesystem isolation across siblings.
- **Stop → Resume:** Pauses the winning branch (`sb.pause()`), verifies `state == "stopped"` and `last_snapshot`, resumes in-place (`Sandbox.resume(job_id)` keeping the same `job_id`), and verifies guest files survived intact.
- **Tunnels & Aliases:** Exposes port `8080` (`sb.tunnel(8080)`), verifies `rvst_...` Bearer token issuance, rotates the token (`generation: 1 -> 2`), binds a tenant alias (`sb.bind_alias(...)`), and tears everything down cleanly.
- **All six `rvisor-infra-data` primitives** (automatically exercised when `RVISOR_DATA_URL` is set): `Lock` (fencing token), `Queue` (dispatch, ack, `QueueStats`), `Dict` (CAS + multi-key atomic transaction), `Counter` (atomic increment + CAS), `Ring` (append-only audit stream), and `Future` (async completion barrier).

## Run

```bash
# 1. Source the env file written by `rvisor local up --env-file ...`
source /tmp/rvisor-demo/stack.env

# 2. Run the arena (3 parallel branches, all checks + timings)
PYTHONPATH=python/src python3 examples/eval_arena/app.py --branches 3 --require-data

# Machine-readable JSON output
PYTHONPATH=python/src python3 examples/eval_arena/app.py --branches 3 --json
```
