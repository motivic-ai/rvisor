# rvisor Python SDK

Zero-dependency Python 3.10+ SDK for the rvisor control plane (`Client`, HTTP/1.1 + `RVRP` v2) and data service (`DataClient`, `RVDT`).

Configure via `RVISOR_API_URL` and `RVISOR_API_KEY` (or `RVISOR_API_KEY_FILE`), or pass `url=` and `api_key=` to `Client`.

## Pause and resume a sandbox

`pause()` stops the sandbox after taking a durable snapshot and returns that snapshot.
Both resume forms keep the job ID. A retained handle resumes in place and keeps its client.

```python
from rvisor import Sandbox

sb = Sandbox()
sb.pause()
sb.resume()

job_id = sb.id
sb.pause()
resumed = Sandbox.resume(job_id)  # Also works in a later process.
```

## Function Pools

A function pool holds numbered revisions backed by per-revision queues (`/v1/functions*`, `/v1/internal/functions*`).

- `client.create_function(name, queue_object_id, *, image=..., spec_digest=..., target_concurrency=..., max_concurrency=..., ...)` — creates revision 1 (`max_concurrency >= target_concurrency`; defaults to `target_concurrency`). Returns `FunctionPool` with `revision`, `next_revision`, `max_concurrency`, and `revisions`.
- `client.list_functions(tenant_id=...)` / `client.get_function(name, tenant_id=...)` — list or fetch pools.
- `client.update_function(name, *, ..., max_concurrency=..., expected_revision=..., tenant_id=...)` — patches scaling or creates a new revision (changing `image`, `spec_digest`, or `queue_object_id` requires an unused `queue_object_id`). When `expected_revision` does not match the server's next revision (or the patch does not create a revision), raises `RevisionConflictError` (HTTP `409`, `.next_revision` populated when the response includes it).
- `client.get_function_status(name, tenant_id=...)` — returns `FunctionStatus` with per-revision `FunctionRevisionStatus` (`revision`, `current`, `desired`, `starting`, `ready`, `stopping`, and optional `sample: FunctionQueueSample | None`).
- `client.rollback_function(name, revision, tenant_id=...)` — switches current revision back to a retained revision (`POST /v1/functions/<name>/rollback`).
- `client.retire_function_revision(name, revision, tenant_id=...)` — stops replicas and forgets a non-current revision (`DELETE /v1/functions/<name>/revisions/<revision>`), returning `RetireFunctionRevisionResponse`.
- `client.delete_function(name, tenant_id=...)` — stops replicas and deletes the pool.
- Admin-only: `client.list_internal_functions()` (returns one `FunctionPool` item per retained revision with `current: bool`) and `client.scale_internal_function(tenant_id, name, revision, desired_replicas, sample)` (`POST /v1/internal/functions/scale`, returns `ScaleFunctionResponse`).

## Running Unit Tests

```sh
PYTHONDONTWRITEBYTECODE=1 PYTHONPATH=python/src python3 -m unittest discover -s python/tests -p 'test_*.py'
```
