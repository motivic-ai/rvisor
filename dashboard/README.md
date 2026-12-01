# rvisor Dashboard Prototype

A read-only React + TypeScript inventory dashboard prototype for inspecting `rvisor-infra-api`'s `/v1/frontend/*` JSON routes at scale (100,000+ sandboxes).

The app is built with Vite into `dashboard/dist/` and paired with a Python 3.10+ standard-library development server (`dev_server.py`) that serves the built bundle and either proxies read-only `/v1/*` requests to a local API or generates deterministic synthetic cluster data.

## Stack and Pinned Dependencies

All package versions in `package.json` are pinned without ranges. React tracks the current supported release listed on the [official React versions page](https://react.dev/versions). No UI kit, CSS framework, state library, router library, or data-fetching library is used.

| Package | Version | Role |
|---|---|---|
| `react` | `19.3.1` | Core UI component library on the current supported release ([react.dev/versions](https://react.dev/versions)). |
| `react-dom` | `19.3.1` | Browser DOM renderer paired with `react`. |
| `@tanstack/react-virtual` | `3.14.31` | Fixed-height row windowing so 100,000+ sandboxes keep only the visible slice mounted in the DOM. |
| `vite` | `8.4.0` | Development server (with `/v1` proxy) and production bundler emitting `dashboard/dist/`. |
| `@vitejs/plugin-react` | `6.3.0` | Official Vite plugin for React JSX compilation and Fast Refresh. |
| `typescript` | `7.0.2` | Static type-checker run by `npm run build` (`tsc --noEmit`). |
| `@types/react` | `19.3.3` | TypeScript declarations for `react`. |
| `@types/react-dom` | `19.3.0` | TypeScript declarations for `react-dom`. |
| `vitest` | `5.1.2` | Single-run unit test runner integrated with Vite (`npm test`). |
| `jsdom` | `29.1.1` | DOM test environment for Vitest component and polling tests (latest line compatible with Node 22.13+). |

## Read-Only Surface and Authentication

The browser page issues same-origin relative `GET` requests only:

- `GET /v1/frontend/sandboxes` — sandbox inventory and summary counts
- `GET /v1/frontend/sandboxes/<shard>:<sequence>` — full detail for one sandbox
- `GET /v1/frontend/sandboxes/<shard>:<sequence>/metrics` — measured CPU counter and memory time-series for one sandbox (`t0`, `t1`, and optional `attempt` query parameters)
- `GET /v1/frontend/workers` — cluster worker list (returns `403` for tenant keys, rendered as "Not permitted")
- `GET /v1/frontend/quotas` — tenant tier quota configuration and active usage

The page never holds, accepts, or transmits an API key. A same-origin proxy in front of it injects `Authorization: Bearer ...` and enforces read-only (`GET`/`HEAD`) access.

## Detail Pane Metrics Charts

Opening a sandbox in the detail pane queries `/v1/frontend/sandboxes/<shard>:<sequence>/metrics` for the active `t0`/`t1` window and renders two responsive plain-SVG charts: CPU usage in cores (derived from consecutive `cpu_usec_total` counter deltas, breaking segments on gaps longer than `2 * interval_ms` or counter resets) with the requested CPU line, and memory usage (`memory_bytes` plus a lighter `memory_peak_bytes` series, scaled to MiB or GiB by range) with the requested memory line. Responses must contain at most 720 points in strictly ascending `t_unix_ms` order within JavaScript `Date` bounds, with safe non-negative integer counters, gauges, and requested limits (`<= 2^53 - 1`) and a positive safe integer `interval_ms`; responses with corrupt points, out-of-order or duplicate timestamps, out-of-range numbers, or an `attempt` that differs from the requested attempt are refused as invalid rather than repaired or partially drawn. Metrics poll at `max(5s, interval_ms)` only while the detail pane is open and the document is visible, cancel on close or selection change, stop asking for the rest of the page's life after a `501` (showing the one-sentence notice immediately on subsequent selections), keep `App` and `SandboxGrid` rendering isolated, and render a single plain-sentence notice for `no_samples` reasons or `404`/`501`/failed responses.

## Building

Install dependencies and build `dashboard/dist/` from inside `dashboard/`:

```sh
cd dashboard
npm install
npm run build
```

`npm run build` runs `tsc --noEmit` followed by `vite build` and writes static assets to `dashboard/dist/`.

## Running

### Against a local `rvisor-infra-api` stack

Build `dashboard/dist/` first, then start `dev_server.py` with the upstream API URL and bearer key via environment variables (or a key file):

```sh
RVISOR_API_URL=http://127.0.0.1:8080 \
RVISOR_API_KEY_FILE=/path/to/api.key \
python3 dashboard/dev_server.py
```

`RVISOR_API_KEY` is also accepted instead of `RVISOR_API_KEY_FILE`. Without `--synthetic`, `RVISOR_API_URL` must be an `http://` or `https://` URL with a host (otherwise `dev_server.py` exits with status `2`). The server binds `127.0.0.1` on an ephemeral port (`--port 0` by default), prints the listening URL to stdout, serves the built bundle from `dashboard/dist/`, decodes each request path once before routing, rejects `/v1/` paths containing `.`/`..` segments, backslashes, or encoded slashes with `400`, forwards only `GET` and `HEAD` requests under `/v1/*`, rejects every other HTTP method on all paths with `405 Method Not Allowed`, never follows upstream `3xx` redirects (returning `502 {"error":"upstream_redirect"}`), bounds upstream response reads by `--max-upstream-bytes` (`502 {"error":"upstream_too_large"}`) and `--upstream-deadline-seconds` (`504 {"error":"upstream_timeout"}`), and never logs or returns the bearer key.

### Synthetic mode (100,000 sandboxes with live churn)

```sh
python3 dashboard/dev_server.py --synthetic 100000 --churn 100
```

Options:

- `--synthetic N` — generate `N` sandboxes in the exact JSON shapes emitted by `/v1/frontend/*`.
- `--churn R` — apply `R` deterministic creation/transition/exit events per second.
- `--seed S` — seed for deterministic initial state and churn (default `1`).
- `--shards K` — shard count (default `4`).
- `--host` / `--port` — bind address and port (default `127.0.0.1` and `0`).
- `--max-upstream-bytes BYTES` — maximum upstream proxy response size in bytes (default `67108864`, 64 MiB).
- `--upstream-deadline-seconds SECONDS` — total upstream proxy request deadline in seconds (default `30`).

### Vite dev server with hot reload

Run `dev_server.py` (in synthetic or proxy mode) in one terminal, then point Vite's `/v1` proxy at its listening URL via `RVISOR_DEV_SERVER_URL`:

```sh
cd dashboard
RVISOR_DEV_SERVER_URL=http://127.0.0.1:<port> npm run dev
```

## Testing

Run the frontend unit tests (Vitest, single run):

```sh
cd dashboard
npm test
```

Run the Python `dev_server.py` unit tests:

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s dashboard -v
```

## URL-State Format

All view state lives in the URL query string (nothing is stored in `localStorage`). Copying a URL reproduces the same view, and browser Back/Forward navigate cleanly across view changes, selections, filters, and sort orders.

| Parameter | Default | Values |
|---|---|---|
| `view` | `sandboxes` | `sandboxes`, `workers`, `quotas` |
| `q` | empty | Case-insensitive substring filter matching `job_id` or `state` |
| `states` | all enabled | Comma-separated subset of `running,pending,placed,stopped,exited`, or `none` |
| `sort` | `id:asc` | `id:asc`, `id:desc`, `state:asc`, `state:desc` |
| `id` | none | Selected sandbox `job_id` (`<shard>:<sequence>`) shown in the detail pane |
| `t0`, `t1` | none | Absolute RFC 3339 UTC timestamps (e.g. `2026-12-01T10:00:00Z`) bounding the metrics query window in the detail pane |

Example:

```text
/?q=running&states=running,pending&sort=state:asc&id=0:42&t0=2026-12-01T10:00:00Z&t1=2026-12-01T11:00:00Z
```

## Instrumentation Hooks (`window.__dash`)

Always-on, low-overhead instrumentation is exposed on `window.__dash` for browser benchmarks:

- `window.__dash.rows()` — number of data row elements currently mounted in the virtualized list DOM.
- `window.__dash.total()` — total number of sandboxes in the in-memory store.
- `window.__dash.visibleRange()` — `{ start, end }` index bounds of the currently mounted window in the filtered/sorted list.
- `window.__dash.firstPainted` — `Map<string, number>` mapping each live sandbox `job_id` to epoch milliseconds (`performance.timeOrigin + performance.now()`) of the animation frame after the row model first contained that id. Entries for sandboxes that leave the store are deleted from this map and from the pending animation-frame set, so `firstPainted.size` stays bounded by `total()`.
- `window.__dash.polls` — array (capped to the last 1,000 entries) of `{ sent, received, applied, painted, bytes, status }` with epoch-millisecond timestamps and raw HTTP response byte counts.
- `window.__dash.events` — array (capped to the last 5,000 entries) of `{ name, duration, startTime }` collected from `PerformanceObserver` (`type: "event"`, `durationThreshold: 16`) where supported.
- `window.__dash.longTasks` — array (capped to the last 5,000 entries) of `{ name, duration, startTime }` collected from `PerformanceObserver` (`type: "longtask"`) where supported.
- `window.__dash.renders` — total count of memoized row component renders since page load.

## Not Implemented Yet

This is a read-only inventory prototype. The following capabilities are intentionally absent:

- Project and environment scoping
- Server-side cursor pagination against the control API
- Live or historical sandbox logs
- Interactive console or exec terminal
- Configuration history and diffs
- User sign-in, session management, or RBAC administration
- Any mutating actions (create, terminate, pause, resume, quota edits)
