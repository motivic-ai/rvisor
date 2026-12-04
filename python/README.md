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

## Sandbox Tunnels

A sandbox can expose up to 16 of its ports at public URLs (`/v1/sandboxes/<id>/tunnels*`):

- `sb.tunnel(port, *, public=False) -> Tunnel` — get or create a tunnel on `port` (`PUT /v1/sandboxes/<id>/tunnels/<port>`). Defaults to bearer-token auth (`auth="token"`); pass `public=True` for unauthenticated exposure (`auth="public"`, `token=None`). Does not wait for the guest to listen on `port`.
- `sb.tunnels() -> list[Tunnel]` — list active tunnels on `sb` (`GET /v1/sandboxes/<id>/tunnels`).
- `sb.untunnel(port) -> bool` — stop whatever tunnel is currently on `port` (`DELETE /v1/sandboxes/<id>/tunnels/<port>`). Returns `False` quietly when nothing is on `port`.
- `Tunnel` exposes `url`, `hostname`, `token`, `port`, `tunnel_id`, `auth`, `generation`, and `created_at_unix_ms`. A handle may be shared between threads; read `.info` to observe several fields consistently. Its secret `token` is never printed by `repr`, `str`, logs, or exceptions.
  - `t.stop() -> bool` — deletes by this handle's own `tunnel_id`; returns `False` quietly when the tunnel is already gone or replaced.
  - `t.rotate()` — rotates the token from `(t.tunnel_id, t.generation)` to `generation + 1` and updates `t` in place.
  - `t.refresh()` — re-reads the port and updates `t` in place, or raises `TunnelGoneError` when the port has no tunnel or holds another `tunnel_id`.
- Low-level equivalents live on `Client`: `create_tunnel`, `list_tunnels`, `get_tunnel`, `delete_tunnel`, `rotate_tunnel`. Exceeding a limit (16 tunnels per sandbox, or 16,384 server-wide) raises `TunnelLimitError` (`409 too_many_tunnels`).

### Concurrency and Races

- **Lost response:** Every tunnel call is end-to-end idempotent. If the socket drops after the server has acted — whether on a fresh connection or a reused keep-alive connection — the SDK automatically retries once on a fresh socket and converges to the same tunnel, removal result, or `generation + 1` token.
- **Two clients:** Calling `sb.tunnel(port)` concurrently from two callers with the same exposure returns the same `tunnel_id`, `url`, and `token` (the first gets HTTP `201`, the second `200`). If the exposures differ (`public=False` vs `public=True`), the second call raises `TunnelConflictError` carrying `.current` (`tunnel_id`, `auth`) and leaves the existing tunnel untouched.
- **Stale handle:** If tunnel A is stopped and a new tunnel B is later created on the same port, A's `stop()` sends `?tunnel_id=<A>`, returns `False`, and leaves B live. Calling A's `refresh()` raises `TunnelGoneError` instead of silently adopting B. Use `sb.untunnel(port)` when you intentionally want to remove whoever owns the port.
- **Rotation:** `rotate()` sends `{"tunnel_id": t.tunnel_id, "from_generation": t.generation}`: a retried rotation sees the tunnel already at `n + 1` and returns it unchanged, whereas rotating from a stale generation raises `TunnelGenerationConflictError` (HTTP `409 tunnel_generation_conflict`, carrying `.current` with `tunnel_id` and `generation`), rotating a public tunnel raises `TunnelNotTokenAuthError` (HTTP `409 tunnel_not_token_auth`), and rotating a stopped or deleted tunnel raises `TunnelGoneError`. Another holder picks up the new token by calling `t2.refresh()`.

## Running Unit Tests

```sh
PYTHONDONTWRITEBYTECODE=1 PYTHONPATH=python/src python3 -m unittest discover -s python/tests -p 'test_*.py'
```
