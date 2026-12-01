# Dashboard Read-Path Load Harness

Synthetic load harness for the rvisor dashboard read-only JSON routes (`/v1/frontend/*`) before cursor pagination exists.

## What It Measures

`load.py` drives a live `rvisor-infra-api` instance using environment credentials (`RVISOR_API_URL`, and `RVISOR_API_KEY` or `RVISOR_API_KEY_FILE`):

- Seeds `--resources N` live sandboxes (and optionally creates + terminates `--history H` exited sandboxes beforehand) via the Python SDK (`python/src/rvisor`).
- Runs `--viewers K` open-loop viewer threads for `--duration S` seconds over dedicated keep-alive `http.client` connections (one connection per viewer). Each poll tick requests:
  - `GET /v1/frontend/sandboxes` (full unpaginated list + summary)
  - `GET /v1/frontend/workers` (admin key only; skipped with a recorded reason on HTTP 403)
  - `--detail-per-poll D` reads of `GET /v1/frontend/sandboxes/<id>` selected from a seeded RNG
- Runs open-loop write churn at `--event-rate R` events/s (alternating create and terminate so the live count stays near `N`), with an optional midpoint burst (`R * B` for `T` seconds).
- Records exact HTTP/1.1 wire bytes (status line + headers + body), error counts, achieved vs. intended churn rate, exited entries observed on the first list read, consistency violations, and cleanup completion into a JSONL file.
- Always terminates every sandbox it created on normal exit, errors, and Ctrl-C.

### Two Latency Definitions

Every measured request records two latencies on `time.monotonic()`:

1. **Actual-send latency (`done_s - actual_send_s`)**: service + network time from when the viewer actually wrote the request to when the response body finished reading.
2. **Intended-send latency (`done_s - intended_send_s`)**: open-loop latency measured from when the poll tick was *scheduled* to fire (`t_start + phase + poll * interval`).

When the API responds slower than `--interval`, a closed-loop client hides queueing delay by shifting the next poll forward. Here, a viewer that falls behind keeps its original schedule (without sleeping a full interval after a late response), so intended-send latency captures the accumulated backpressure (coordinated omission) alongside service time.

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

**Harness note:** every viewer thread parses each list body to run the consistency check. With many viewers or large lists that parsing competes for one interpreter, and the harness, not the API, falls behind its schedule. `--check-viewers C` parses on the first `C` viewers only; the others still time each read and count its bytes. `report.py` prints the list reads' send lateness (actual send minus intended send) so a row whose lateness is not small against its latency can be recognised as harness-limited and discarded.

**Capacity note:** Large cells need enough total null-worker capacity to hold all live sandboxes plus churn headroom (`workers * capacity >= N` plus peak concurrent creates). `rvisor local up` allows up to `--workers 16`, so raise `--capacity` accordingly for large cells (for example, `--workers 16 --capacity 8192` for `N = 100000`).

## Consistency Check Scope

On every `GET /v1/frontend/sandboxes` response, the harness checks:

- Any sandbox created by this run whose create completed strictly before the list request was sent (`create_done_s < actual_send_s`) and whose terminate had not started when the response finished reading (`term_start_s is None` or `term_start_s > done_s`) MUST appear exactly once among non-exited entries.
- No `job_id` may appear more than once in `sandboxes`.
- Sandboxes whose create or terminate overlaps the `[actual_send_s, done_s]` window are in flux and may be present or absent.

**What this proves:** Single-response completeness and uniqueness under concurrent churn — catching dropped live records, stale shard-fanout omissions, and duplicate emission within one full-list response.

**What this cannot prove before cursor pagination exists:** Cross-page stability (records skipped or duplicated across consecutive page fetches as resources are created, terminated, or reordered between pages, or cursor invalidation), because `GET /v1/frontend/sandboxes` currently returns all records in one unpaginated response.

## Out of Scope Here

This harness measures HTTP API read-path cost and list consistency only. Browser-side cost (JavaScript JSON parsing, state reconciliation, DOM layout/paint, frame drops, and UI bundle overhead) is not measured here; the browser pass is a later change.
