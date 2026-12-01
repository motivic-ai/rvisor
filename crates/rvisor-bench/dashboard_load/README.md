# Dashboard Read-Path Load Harness

Synthetic load harness for the rvisor dashboard read-only JSON routes (`/v1/frontend/*`) before cursor pagination exists.

## What It Measures

`load.py` drives a live `rvisor-infra-api` instance using environment credentials (`RVISOR_API_URL`, and `RVISOR_API_KEY` or `RVISOR_API_KEY_FILE`):

- Seeds `--resources N` live sandboxes (and optionally creates + terminates `--history H` exited sandboxes beforehand) via the Python SDK (`python/src/rvisor`). Transient HTTP 503 and transport errors during seeding/history creation are retried up to 5 times with exponential backoff (reusing the same `request_id` and `Idempotency-Key`); non-retryable errors abort immediately, and retryable errors abort once retries are exhausted.
- Runs `--viewers K` open-loop viewer threads for `--duration S` seconds over dedicated keep-alive `http.client` connections (one connection per viewer, no silent retries on transport errors). Each poll tick sends all of its HTTP requests first, keeping the raw list body, and parses/checks the list body only after the poll's last HTTP response has been read:
  - `GET /v1/frontend/sandboxes` (full unpaginated list + summary)
  - `GET /v1/frontend/workers` (admin key only; skipped with a recorded reason on HTTP 403)
  - `--detail-per-poll D` reads of `GET /v1/frontend/sandboxes/<id>` selected from a seeded RNG
- Runs open-loop write churn at `--event-rate R` events/s (alternating create and terminate so the live count stays near `N`, falling back to create if no live sandboxes exist), with an optional midpoint burst (`R * B` for `T` seconds). Churn requests are never retried by the harness; the Python SDK transport may still retry once on a fresh connection if a reused keep-alive socket fails for idempotent requests.
- Records exact HTTP/1.1 wire bytes (status line + headers + body), error counts, harness CPU over the measurement window, dropped polls (`dropped_polls`), seeding retry/failure counts, achieved vs. intended churn rate, exited entries observed on the first checked list read, consistency violations, interruption status, and cleanup completion (including `cleanup_in_doubt`) into a JSONL file.
- On normal exit, errors, Ctrl-C (`SIGINT`), and `SIGTERM`, cleanup terminates every known sandbox and resolves any in-doubt creates by re-sending with the same `request_id`/`Idempotency-Key` and terminating the returned `job_id` (with bounded attempts; a second `SIGINT`/`SIGTERM` during cleanup does not abort cleanup). Any create that remains unresolved is counted in `cleanup_in_doubt` and sets `cleanup_all_terminated` to `false`. `load.py` exits `130` on `SIGINT` and `143` on `SIGTERM` (recording `interrupted: true` and the signal name), and exits `1` on HTTP 401 authentication failures (viewer reads or churn), seeding/runtime errors, or incomplete cleanup.

### Poll Timing and Latency Definitions

One poll sends all of its HTTP requests first (`sandboxes_list`, `workers_list`, `sandbox_detail`), keeping the raw list body, and parses and checks the list body only after the last request of the poll has been read.

- **First request of a poll (`sandboxes_list`)** records `intended_send_s` (the scheduled tick `t_start + phase + poll * interval`), `actual_send_s`, `done_s`, `lateness_s` (`max(0, actual_send_s - intended_send_s)`), **actual-send latency** (`actual_latency_s = done_s - actual_send_s`), and **intended-send latency** (`intended_latency_s = done_s - intended_send_s`). When the API responds slower than `--interval`, a viewer keeps its original schedule instead of shifting forward, so intended-send latency captures accumulated backpressure (coordinated omission) alongside service time.
- **Dependent requests (`workers_list`, `sandbox_detail`)** run sequentially after the list read on the same connection; they record `actual_send_s`, `done_s`, `actual_latency_s`, and `poll_offset_s` (`actual_send_s - intended_send_s`) instead of `intended_send_s`, `lateness_s`, and `intended_latency_s`. `report.py` prints `-` in the intended columns for dependent requests.
- Rates (`req/vm`, `B/vm`, and `churn_achieved_rate_per_s`) use the measurement window (`window_s`, capped at `--duration` and excluding the thread-drain tail). A poll whose intended time falls inside the window is started if the viewer reaches it before the window ends; ticks not reached by then are dropped and counted (`dropped_polls` in the completion record, printed on its own line by `report.py`). A request that was started inside the window is counted even if it finishes after the window ends; dependent requests within an already-started poll proceed unless stop has been signaled.

## Running Against a Null-Worker Stack

Start a local control plane with null workers (which accept jobs without launching guest wardens) in one terminal:

```sh
rvisor local up --mode real --worker null --workers 4 --capacity 1024 --env-file ./rvisor-local.env
```

In another terminal, load the API URL (and set `RVISOR_API_KEY` or `RVISOR_API_KEY_FILE` if the API enforces bearer auth) and run one cell:

```sh
set -a
. ./rvisor-local.env
set +a

PYTHONDONTWRITEBYTECODE=1 PYTHONPATH=python/src python3 crates/rvisor-bench/dashboard_load/load.py \
  --resources 1000 \
  --history 10000 \
  --viewers 10 \
  --duration 30 \
  --interval 2.0 \
  --detail-per-poll 2 \
  --event-rate 10 \
  --burst-factor 10 \
  --burst-seconds 5 \
  --seed 1 \
  --out cell.jsonl
```

Render a per-file fixed-width summary table (pass multiple files to print one table per file without averaging across files):

```sh
PYTHONDONTWRITEBYTECODE=1 python3 crates/rvisor-bench/dashboard_load/report.py cell.jsonl
```

Run the self-contained fake-API test suite:

```sh
PYTHONDONTWRITEBYTECODE=1 PYTHONPATH=python/src python3 -m unittest discover -s crates/rvisor-bench/dashboard_load -v
```

## Independent Axes and First Grid

| Axis | Flag(s) | Proposed First Grid |
|---|---|---|
| Live resources | `--resources N` | `1000`, `10000`, `100000` |
| Exited history | `--history H` | `10000`, `1000000` |
| Concurrent viewers | `--viewers K` | `1`, `10`, `100` |
| Churn rate | `--event-rate R` | `10`, `100`, `1000` events/s |
| Midpoint burst | `--burst-factor B --burst-seconds T` | `10x` for `5 s` |

**Harness note:** List send lateness grows whenever a response takes longer than `--interval` (each viewer uses one connection) or when the harness is short of CPU. The `harness: cpu ... (% of one core)` line tells the two apart, since a single Python interpreter cannot use much more than one core. A row with harness CPU near 100% is harness-limited and must be rerun with fewer checked viewers (`--check-viewers C`, which parses and checks list bodies only on the first `C` viewers while the rest still time reads and count wire bytes).

**Seeding concurrency note:** `--seed-concurrency` defaults to `16`. A long seed at high concurrency has drawn HTTP 503 from a live control plane. Seeding retries those with backoff and counts them (`seed_retries`), and a lower value such as `--seed-concurrency 4` or `8` reduces them for large cells (high `--resources` or `--history`).

**Capacity note:** Large cells need enough total null-worker capacity to hold all live sandboxes plus churn headroom (`workers * capacity >= N` plus peak concurrent creates). `rvisor local up` allows up to `--workers 16`, so raise `--capacity` accordingly for large cells (for example, `--workers 16 --capacity 8192` for `N = 100000`).

## Running the First Grid

`grid.sh` runs nine cells around the baseline (10,000 live sandboxes, 10 viewers, 100 events/s, no history), one axis at a time, three runs each, with a fresh null-worker stack per run. Linux only.

```sh
cargo build --release -p rvisor -p rvisor-infra-api -p rvisor-infra-scheduler -p rvisor-infra-data -p rvisor-bench
crates/rvisor-bench/dashboard_load/grid.sh target/release ./dashboard-grid          # all cells, 3 runs
crates/rvisor-bench/dashboard_load/grid.sh target/release ./dashboard-grid 1 base   # one run of one cell
python3 crates/rvisor-bench/dashboard_load/report.py ./dashboard-grid/*.jsonl
```

It prints one start and one end line per run with the exit status of `load.py`, skips a run whose output file ends with a finished, uninterrupted measurement, and on `SIGINT` or `SIGTERM` stops the load first (so it terminates what it created) and then the stack. Each run reads only its own stack's `RVISOR_*` settings, whatever the caller's environment holds. `report.py` prints the median of each route for the two halves of the window beside the whole-window figures, because the burst starts at the middle. The two 100,000 cells take about 20 minutes each; a full grid is about an hour per run of all cells. The first record is in `crates/rvisor-bench/BENCHMARKS.md`.

## Consistency Check Scope

On every checked `GET /v1/frontend/sandboxes` HTTP 200 response, the harness checks:

- Any sandbox created by this run whose create completed strictly before the list request was sent (`create_done_s < actual_send_s`) and whose terminate had not started when the response finished reading (`term_start_s is None` or `term_start_s > done_s`) MUST appear exactly once among non-exited entries.
- No `job_id` may appear more than once in `sandboxes` (live or exited).
- Sandboxes whose create or terminate overlaps the `[actual_send_s, done_s]` window are in flux and may be present or absent.

**What this proves:** Single-response completeness and uniqueness under concurrent churn — catching dropped live records, stale shard-fanout omissions, and duplicate emission within one full-list response.

**What this cannot prove before cursor pagination exists:** Cross-page stability (records skipped or duplicated across consecutive page fetches as resources are created, terminated, or reordered between pages, or cursor invalidation), because `GET /v1/frontend/sandboxes` currently returns all records in one unpaginated response.

## Out of Scope Here

This harness measures HTTP API read-path cost and list consistency only. Browser-side cost (JavaScript JSON parsing, state reconciliation, DOM layout/paint, frame drops, and UI bundle overhead) is not measured here; the browser pass is a later change.
