# Dashboard Read-Path Load Harness

Synthetic load harness for the rvisor dashboard read-only JSON routes (`/v1/frontend/*`), supporting both full and cursor-paginated sandbox listing, per-second write/read diagnostics, error classification, off-path in-doubt create resolution, optional metrics reads, and churn calibration. No new benchmark result is recorded by this change.

## What It Measures

`load.py` drives a live `rvisor-infra-api` instance using environment credentials (`RVISOR_API_URL`, and `RVISOR_API_KEY` or `RVISOR_API_KEY_FILE`):

- Seeds `--resources N` live sandboxes (and optionally creates + terminates `--history H` exited sandboxes beforehand) via the Python SDK (`python/src/rvisor`). Transient HTTP 503 and transport errors during seeding/history creation are retried up to 5 times with exponential backoff (reusing the same `request_id` and `Idempotency-Key`); non-retryable errors abort immediately, and retryable errors abort once retries are exhausted.
- Runs `--viewers K` open-loop viewer threads for `--duration S` seconds over dedicated keep-alive `http.client` connections (one connection per viewer, no silent retries on transport errors). Each poll tick sends all of its HTTP requests first and parses/checks list bodies only after the poll's last HTTP response has been read (except in `paged` mode for every page that may have a successor within `--pages-per-poll`, i.e. `page_idx + 1 < pages_per_poll`, including a page whose `next_cursor` turns out to be `null`, where `next_cursor` is extracted to decide whether to fetch the next page):
  - `GET /v1/frontend/sandboxes` in `--list-mode full` (default, unpaginated list + summary), or `GET /v1/frontend/sandboxes?limit=<L>[&cursor=<tok>]` for up to `--pages-per-poll P` pages in `--list-mode paged`
  - `GET /v1/frontend/workers` (admin key only; skipped with a recorded reason on HTTP 403)
  - `--detail-per-poll D` reads of `GET /v1/frontend/sandboxes/<id>` selected from a seeded RNG
  - `--metrics-per-poll M` (default `0`) reads of `GET /v1/frontend/sandboxes/<id>/metrics?t0=<unix ms>&t1=<unix ms>` selected like detail reads; on HTTP 404 or 405 at the first read, records `route_skip` with `"metrics route not available"` once and sends no further metrics reads in that run
- Runs open-loop write churn at `--event-rate R` events/s (alternating create and terminate so the live count stays near `N`, falling back to create if no live sandboxes exist), with an optional midpoint burst via `--burst-factor B` or `--burst-rate R` (mutually exclusive) for `--burst-seconds T` seconds. Churn requests are never retried on the timing path; the Python SDK transport may still retry once on a fresh connection if a reused keep-alive socket fails for idempotent requests.
- With `--resolve-in-doubt`, resolves in-doubt churn creates (creates whose answer was lost or non-definitively failed) off the timing path on a dedicated background thread using its own SDK client connection, re-sending the same `request_id` / `Idempotency-Key`; only after resolution completes may a recovered sandbox be chosen for a terminate. Without `--resolve-in-doubt` (the default), in-doubt creates are resolved at cleanup only.
- Records exact HTTP/1.1 wire bytes (status line + headers + body), separated error breakdowns and bounded structured samples, a per-second series for the entire run, harness CPU over the measurement window, dropped polls (`dropped_polls`), seeding retry/failure counts, achieved vs. intended churn rate, exited entries observed on the first checked list read, consistency violations and paged anomalies, in-doubt resolution records, interruption status, and cleanup completion into a JSONL file.
- On normal exit, errors, Ctrl-C (`SIGINT`), and `SIGTERM`, cleanup terminates every known sandbox and acts as a backstop to resolve any remaining in-doubt creates (with bounded attempts; a second `SIGINT`/`SIGTERM` during cleanup does not abort cleanup). Any create that remains unresolved is counted in `cleanup_in_doubt` and sets `cleanup_all_terminated` to `false`. `load.py` exits `130` on `SIGINT` and `143` on `SIGTERM` (recording `interrupted: true` and the signal name), and exits `1` on HTTP 401 authentication failures, seeding/runtime errors, or incomplete cleanup.

### Poll Timing and Latency Definitions

- **First request of a poll (`sandboxes_list`, page 0 in `paged` mode)** records `intended_send_s` (the scheduled tick `t_start + phase + poll * interval`), `actual_send_s`, `done_s`, `lateness_s` (`max(0, actual_send_s - intended_send_s)`), **actual-send latency** (`actual_latency_s = done_s - actual_send_s`), and **intended-send latency** (`intended_latency_s = done_s - intended_send_s`). When the API responds slower than `--interval`, a viewer keeps its original schedule instead of shifting forward, so intended-send latency captures accumulated backpressure (coordinated omission) alongside service time.
- **Dependent requests (subsequent pages `page > 0`, `workers_list`, `sandbox_detail`, `sandbox_metrics`)** run sequentially on the same connection; they record `actual_send_s`, `done_s`, `actual_latency_s`, and `poll_offset_s` (`actual_send_s - intended_send_s`) instead of `intended_send_s`, `lateness_s`, and `intended_latency_s`. `report.py` prints `-` in the intended columns for dependent requests.
- Rates (`req/vm`, `B/vm`, and `churn_achieved_rate_per_s`) use the measurement window (`window_s`, capped at `--duration` and excluding the thread-drain tail). A poll whose intended time falls inside the window is started if the viewer reaches it before the window ends; ticks not reached by then are dropped and counted (`dropped_polls`).

## New Flags

Running `load.py` with only the flags of the first grid sends the same HTTP requests (method, path, query, and body in order) as the harness that recorded it (commit `d52ae792`, #1401) for viewer-only runs, churn-only runs, and churn-only runs with failing creates, while adding the new diagnostic fields to the JSONL output. `test_old_flags_match_main_request_sequence` holds this by running that commit's `load.py` beside this one; it needs the repository's history and skips in a shallow clone.

| Flag | Default | Meaning |
|---|---|---|
| `--list-mode {full,paged}` | `full` | `full` calls unpaginated `GET /v1/frontend/sandboxes`; `paged` passes `limit` and follows `next_cursor`. |
| `--page-limit L` | `100` | Page size (`limit=L`) in `paged` mode (matches `DEFAULT_PAGE_LIMIT = 100` in `rvisor-infra-api`). |
| `--pages-per-poll P` | `1` | Maximum pages to follow per poll via `cursor=<next_cursor>` in `paged` mode. |
| `--burst-rate R` | none | Absolute churn rate (events/s) during the midpoint burst window; mutually exclusive with `--burst-factor`. |
| `--metrics-per-poll M` | `0` | Number of `GET /v1/frontend/sandboxes/<id>/metrics?t0=<ms>&t1=<ms>` reads per poll (`60 000 ms` window). Disabled once on `404`/`405` at the first read. |
| `--resolve-in-doubt` | off | Resolve in-doubt churn creates off the timing path during the run on a dedicated SDK client connection (default: resolve at cleanup only). |
| `--calibrate` | off | Run with zero viewers, ramping churn rate in steps until achieved rate `< 90%` of intended or any write fails; records held rate `min(intended, achieved)` alongside intended rate, prints failing step and its per-second series, and cleans up created sandboxes. Exited sandboxes from earlier calibration steps remain in history during later steps. |
| `--calibrate-start R` | `50.0` | Starting churn rate (events/s) for `--calibrate`. |
| `--calibrate-step S` | `50.0` | Churn rate increment (events/s) per step for `--calibrate`. |
| `--calibrate-seconds T` | `5.0` | Duration (seconds) per step for `--calibrate`. |

## New Output Records and Fields

All timestamps `*_s` are monotonic seconds (`float`); latencies in per-second series are in milliseconds (`float` or `null`).

- **`type: "request"` additions:**
  - `error_code` (string, omitted on 2xx): for HTTP errors, the JSON error body's `error.code` or string `error` when it matches `[A-Za-z0-9_.-]{1,64}`, otherwise `"(other)"`, or `"(none)"` when there is no JSON error body.
  - `transport_error_kind` (string, omitted if absent): one of `refused`, `reset`, `timed_out`, `closed_without_answer`, `other`.
  - `page` (int, 0-based, `paged` mode only on `sandboxes_list`): page position within the poll; `bytes` and `actual_latency_s` are recorded per page and summarized per page position by `report.py`.
  - `route: "sandbox_metrics"`: metrics reads when `--metrics-per-poll > 0`.
- **`type: "churn"` additions:**
  - `status` (int, HTTP status or `0` on transport error, omitted on success), `error_code` (string, omitted if absent), `transport_error_kind` (string, omitted if absent), `calibrate_step` (int, 0-based, `--calibrate` runs only).
- **`type: "second"` (one record per second covering the measurement window and any drain tail):**
  - `second` (int, 0-based second since `measure_start_s`)
  - `creates_sent`, `creates_completed`, `creates_failed` (counts in that second)
  - `terminates_sent`, `terminates_completed`, `terminates_failed` (counts in that second)
  - `churn_in_flight` (count of churn requests sent before the end of that second and not yet completed)
  - `churn_backlog` (count: intended churn sends scheduled before `min(measure_start_s + second + 1, measure_end_s)` minus actual churn sends before `measure_start_s + second + 1`, clamped at `0`)
  - `viewer_completed` (count of viewer HTTP requests completing in that second)
  - `viewer_p50_ms`, `viewer_max_ms` (ms, `float` or `null` if `viewer_completed == 0`)
- **`type: "in_doubt_resolved"`:**
  - `request_id` (string), `job_id` (string or `null`), `why` (string reason: `http_<status>:<code>` or `transport:<kind>`), `attempts` (int resolution attempts), `sandbox_existed` (`bool` or `null`: `true` on HTTP 200 dedup, `false` on HTTP 201 or definitive 4xx), `resolved_by` (`"background"` or `"cleanup"`), `second` (int run second, or `null` at cleanup).
- **`type: "calibrate_step"` (`--calibrate` runs only):**
  - `step` (int, 0-based), `intended_rate_per_s` (events/s), `intended_events` (count), `achieved_rate_per_s` (events/s), `succeeded` (count), `failed` (count), `window_s` (s), `passed` (`bool`), `reason` (`null`, `"write_failed"`, `"achieved_below_90pct"`, or `"write_failed_and_achieved_below_90pct"`), `series` (per-second records for that step).
- **`type: "complete"` additions:**
  - `error_breakdown`: `{"viewer": {<route>: ...}, "churn": {<route>: ...}, "cleanup": {<route>: ...}}`. The cleanup routes record the last failure to resolve an in-doubt create (`resolve`) or terminate a sandbox (`terminate`). Their HTTP and transport counts together equal `cleanup_errors`. Each route holds `by_status` (HTTP status -> count), `by_code` (`code` -> count), `by_status_code` (`"<status>:<code>"` -> count), `by_transport` (transport kind -> count), and `samples` (first 5 samples per distinct `<status>:<code>` or `transport:<kind>`). Nothing derived from a raw HTTP error response body or from `str(exc)` of an API error is written anywhere (`request.error`, `churn.error`, `complete.error`, `in_doubt_resolved.why`, anomaly samples, `error_breakdown` samples, `load.py` stdout/stderr, or `report.py`); an SDK validation error on a `2xx` create body (such as `ValueError`) is recorded as a client-side exception whose text passes through the same filter. Each HTTP error carries `{second, status, code, message}`, where `status` is `int`, `code` is the JSON error body's `error.code` or string `error` matching `[A-Za-z0-9_.-]{1,64}` (otherwise `"(other)"`, or `"(none)"` when there is no JSON error body; a `code` equal to the API key or containing an API key of at least 8 characters is also `"(other)"`), and `message` is the JSON error body's `message` string (or `""`). Each transport or other exception carries `{second, kind, exception, message}` (transport kind, exception class name, and `str(exc)`). Every `message` passes through one filter: replace `Bearer <non-space>` and `Basic <non-space>` with `<scheme> [redacted]`, remove every occurrence of the resolved API key when it is at least 8 characters long, replace control characters other than space with a space, and cut to 300 characters (dropping any partial `[redacted]` marker).
  - `in_doubt_total` (count of churn creates that became in-doubt), `in_doubt_resolved_during_run` (count resolved on the background thread), `cleanup_resolved_in_doubt` (count the cleanup backstop still had to resolve).
  - `paged_anomalies` (`--list-mode paged` only): `{counts: {cursor_refused, repeated_entry, skipped_entry}, samples: {...}}` (first 5 samples per anomaly kind).
  - `calibrate` (`--calibrate` only): `{last_held_rate_per_s, last_held_intended_rate_per_s, steps_passed, failing_step}`, where `last_held_rate_per_s` is `min(intended, achieved)` of the last passing step.

## What the First Grid Could Not Tell Apart

The first recorded grid (issue #1588) left four open questions that this change directly separates:

1. **Reads slowed to ~150 ms whenever the write path had a backlog:** `"type": "second"` records per-second `churn_backlog`, `churn_in_flight`, `viewer_p50_ms`, and `viewer_max_ms`, and `report.py` compares read latency in seconds with a backlog against seconds without.
2. **The write path topped out near 200 events/s:** `--calibrate` (`"type": "calibrate_step"` and `complete.calibrate`) measures the highest write rate held at >=90% with zero failures and prints the failing step's per-second series, while `"type": "second"` tracks per-second `creates_*`, `terminates_*`, `churn_in_flight`, and `churn_backlog` during full runs.
3. **Some cells saw `503` (lumped together with dropped connections and other errors):** `complete.error_breakdown` separates viewer and churn errors per route by HTTP status, JSON `error.code` (e.g. `log_unavailable`), and transport error kind (`refused`, `reset`, `timed_out`, `closed_without_answer`), keeping up to five structured samples per code with the run second, and `"type": "in_doubt_resolved"` records whether lost create answers had committed.
4. **Two runs were slow from their first second:** `"type": "second"` and `report.py`'s compact series view (first-half vs. second-half completed events/s, `max_backlog` and its second, `backlog_secs`, and `first_backlog`) distinguish a run backlogged from second `0` from one that only backlogged during the midpoint burst.

## Running Against a Null-Worker Stack

Start a local control plane with null workers in one terminal:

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

Render a per-file fixed-width summary table (including error breakdown, per-second backlog view, and per-page stats when present):

```sh
PYTHONDONTWRITEBYTECODE=1 python3 crates/rvisor-bench/dashboard_load/report.py cell.jsonl
```

Run the self-contained fake-API test suite:

```sh
PYTHONDONTWRITEBYTECODE=1 PYTHONPATH=python/src python3 -m unittest discover -s crates/rvisor-bench/dashboard_load -v
```

## Independent Axes, First Grid, and Calibrate Stage

| Axis | Flag(s) | First Grid (Fixed) | Calibrated Grid (`grid.sh --calibrate`, rate `C`) |
|---|---|---|---|
| Live resources | `--resources N` | `1000`, `10000`, `100000` | same `N`; `0.50 * C` steady, `1.25 * C` burst |
| Exited history | `--history H` | `10000`, `100000` | same `H`; `0.50 * C` steady, `1.25 * C` burst |
| Concurrent viewers | `--viewers K` | `1`, `10`, `100` | same `K`; `0.50 * C` steady, `1.25 * C` burst |
| Low churn (`rate-10`) | `--event-rate` / `--burst-rate` | `10/s`, `10x` burst | `0.10 * C` steady, `0.50 * C` burst |
| Baseline churn (`base`) | `--event-rate` / `--burst-rate` | `100/s`, `10x` burst | `0.50 * C` steady, `1.25 * C` burst |
| High churn (`rate-1000`) | `--event-rate` / `--burst-rate` | `1000/s`, `10x` burst | `1.25 * C` steady, `1.50 * C` burst |

**Harness note:** List send lateness grows whenever a response takes longer than `--interval` (each viewer uses one connection) or when the harness is short of CPU. The `harness: cpu ... (% of one core)` line tells the two apart; use `--check-viewers C` to reduce harness CPU on high-viewer runs.

**Seeding concurrency note:** `--seed-concurrency` defaults to `16`. Lowering it (e.g. `4` or `8`) reduces `seed_retries` on large cells.

**Capacity note:** Large cells need enough total null-worker capacity to hold all live sandboxes plus churn headroom (`workers * capacity >= N` plus peak concurrent creates).

### Running `grid.sh`

`grid.sh` runs nine cells around the baseline, one axis at a time, three runs each, with a fresh null-worker stack per run. Linux only for live runs (`setsid`, `timeout`).

```sh
cargo build --release -p rvisor -p rvisor-infra-api -p rvisor-infra-scheduler -p rvisor-infra-data -p rvisor-bench
crates/rvisor-bench/dashboard_load/grid.sh target/release ./dashboard-grid                  # recorded fixed grid
crates/rvisor-bench/dashboard_load/grid.sh --calibrate target/release ./dashboard-grid      # calibrate first, then scaled cells
crates/rvisor-bench/dashboard_load/grid.sh --dry-run --calibrate target/release ./out 1     # print planned commands only
python3 crates/rvisor-bench/dashboard_load/report.py ./dashboard-grid/*.jsonl
```

Without `--calibrate`, `grid.sh` runs the exact recorded fixed grid (`--burst-factor 10 --burst-seconds 5`, without `--resolve-in-doubt`). With `--calibrate` (optional `--calibrate-start`, `--calibrate-step`, `--calibrate-seconds`), stage 0 runs `load.py --calibrate --resolve-in-doubt` once against a fresh stack into `<out>/calibrate.jsonl`, reads `last_held_rate_per_s` (`C`, the achieved held rate `min(intended, achieved)` of the last passing step), and passes `--resolve-in-doubt`, `--event-rate`, and `--burst-rate` as the fractions in the table above. With `--dry-run --calibrate`, `grid.sh` reads `last_held_rate_per_s` from a finished `<out>/calibrate.jsonl` if present, or uses `--dry-run-rate R` (default `200`) to print the scaled commands without starting a stack. A finished `<cell>.<rep>.jsonl` (`auth_errors: 0`, `cleanup_all_terminated: true`, `interrupted: false`, `error: null`) or `calibrate.jsonl` (additionally requiring `calibrate.last_held_rate_per_s > 0`) is skipped on restart. The first recorded grid lives in `crates/rvisor-bench/BENCHMARKS.md`; no new result is recorded by this change.

For every stack it starts, `grid.sh` passes `--log-dir <out>/<cell>.<rep>.logs` (or `<out>/calibrate.logs` for `--calibrate`) to `rvisor local up` and writes the `rvisor local up` command's own output to `stack.log` in that same directory, keeping each stack process's `<name>.out` and `<name>.err` alongside the run's JSONL after the temporary state directory is removed. The directory is created with mode `0700`. A finished run is skipped and its logs are not touched; a run that is repeated (a cell or the calibration stage that did not finish) first renames its earlier log directory to `<name>.logs.prev1`, `.prev2` and so on, so the logs of a stalled attempt survive the retry. These processes print little at their default settings.

## Consistency Check Scope

- **Full mode (`--list-mode full`):** On every checked `GET /v1/frontend/sandboxes` HTTP 200 response, any sandbox whose create completed strictly before `actual_send_s` and whose terminate had not started before `done_s` must appear exactly once among non-exited entries, and no `job_id` may appear more than once (live or exited).
- **Paged mode (`--list-mode paged`):** Across the fetched pages of one poll, checks for repeated `job_id`s across or within pages (`repeated_entry`), live sandboxes unchanged across `[first_send, last_done]` missing within the covered `(sequence, shard)` range or full walk (`skipped_entry`), and cursors refused by the API (`cursor_refused`, HTTP 400/410 or `invalid_cursor` / `cursor_unavailable`). Counts and the first five samples of each anomaly are recorded in `complete.paged_anomalies`.

## Out of Scope Here

This harness measures HTTP API read-path cost and list consistency only. Browser-side cost (JavaScript JSON parsing, state reconciliation, DOM layout/paint, frame drops, and UI bundle overhead) is not measured here; the browser pass is a later change.

## Output Tailer (`tail.py`)

`tail.py` is a standard-library-only open-loop reader for `GET /v1/sandboxes/<id>/output?offset=<next>` that feeds `ChatterChecker` (`chatter_check.py`) to verify stream continuity and measure read latency. It opens one HTTP/1.1 keep-alive connection (`http.client`, no SDK, no silent retry: a failed read is recorded without advancing the offset, and the next poll reconnects) and reads credentials from the same environment variables as `load.py` (`RVISOR_API_URL`, and `RVISOR_API_KEY` or `RVISOR_API_KEY_FILE`; the key is never written to any output).

```sh
PYTHONDONTWRITEBYTECODE=1 python3 crates/rvisor-bench/dashboard_load/tail.py \
  job-0000000000000001 --duration 30 --interval 0.5 [--from-offset N] [--stall-after S --stall-for T] [--out tail.jsonl]
```

Polls are scheduled open-loop at `t_start + k * interval`. When a response runs past the next tick, that poll is sent late without shifting later ticks. With `--stall-after S --stall-for T`, the tailer stops reading once for `T` seconds starting `S` seconds in; polls falling in the stall window are counted as skipped (`polls_skipped`), not late (`polls_late`), so a worker's bounded ring can advance past the reader and exercise gap reporting.

With `--from-offset N`, the tailer attaches mid-stream at byte `N` and constructs `ChatterChecker(start_offset=None)` instead of `start_offset=0`. That tells the checker not to assume the stream began at offset 0 (so the first served offset is accepted whether it equals `N` or advances past `N` via a gap, and any leading partial line at `offset > 0` is discarded to the first newline instead of flagging a false `unreported_jump` or `parse_error`; if `N` is ahead of the worker's current end and the worker clamps back, the tailer still records `served_before_asked` while the checker syncs to the clamped offset).

Exit status is `0` when the checker is `ok` and there were no route violations, `1` otherwise, and `2` for usage or configuration errors (an API URL that carries a user name or password is one; it is refused and never printed). A run ended by `SIGINT` or `SIGTERM` still writes its `complete` record, with `interrupted: true`, and exits `130` or `143`.

### Recorded JSONL Fields

Each poll emits one `type: "read"` record:

- `type`: `"read"`
- `poll`: 0-based open-loop schedule index (`k`; skipped stall polls leave gaps in `poll`)
- `intended_send_s`: scheduled monotonic send time (`t_start + poll * interval`)
- `actual_send_s`: monotonic time immediately before sending the request
- `done_s`: monotonic time immediately after reading the response or catching an error
- `lateness_s`: `max(0, actual_send_s - intended_send_s)`
- `late`: boolean, `true` when the tailer reached this poll after `intended_send_s` or sent at least one interval late
- `actual_latency_s`: `max(0, done_s - actual_send_s)`
- `intended_latency_s`: `max(0, done_s - intended_send_s)`
- `offset_asked`: byte offset requested in `?offset=`
- `offset_served`: integer from `X-Rvisor-Output-Offset` (`null` on error or invalid header)
- `bytes`: bytes given to the checker (`0` on error, and `0` for a body dropped because `X-Rvisor-Output-Offset` was missing or not a number); these sum to the end record's `bytes`
- `offset_next`: integer from `X-Rvisor-Output-Next` (`null` on error or invalid header)
- `status`: HTTP status code (`0` on transport error)
- `error_kind`: `null` on HTTP 200; otherwise a low-cardinality kind (`http_<status>`, `connection_closed`, `timeout`, `connection_refused`, `http_error`, `os_error`, `transport_error`)
- `error`: `null` on HTTP 200. For an HTTP error: the status, the shape-checked error code when present, and the server's message filtered (control characters stripped, API key redacted). For a transport error: the exception's class name and, where there is one, the `errno` symbol or the TLS library's reason code (`ConnectionRefusedError: ECONNREFUSED`, `SSLCertVerificationError: CERTIFICATE_VERIFY_FAILED`); none of the exception's own text is kept, since it can quote the host or the path

At the end of the run, `tail.py` emits one `type: "complete"` record:

- `type`: `"complete"`
- `ok`: `true` iff `checker.ok` is `true` and `route_violations_total == 0`
- `interrupted`: `true` when a signal ended the run before `--duration`
- `polls_sent`: total HTTP reads attempted
- `polls_skipped`: polls skipped due to `--stall-after` / `--stall-for`
- `polls_late`: polls recorded with `late: true`
- `failed_by_kind`: map of `error_kind` to count for non-200 and transport-failed polls
- `bytes`: total output bytes given to the checker (a body whose offset header could not be read is not counted; it is asked for again)
- `gaps_told`: `{"count": N, "bytes": B}` for reads where `offset_served > offset_asked`
- `route_violations_total`: total route violations seen
- `route_violations`: map of violation kind to `{"count": N, "samples": [...]}` (up to 5 samples per kind)
- `read_latency_ms`: `{"count": N, "p50": ..., "p99": ..., "max": ...}` from `actual_latency_s * 1000` across sent polls
- `checker`: full `ChatterChecker.summary()` object

### Gaps and Route Violations

- **Gap:** On HTTP 200, when `X-Rvisor-Output-Offset` (`served`) is strictly greater than `offset_asked`, the server has told the reader that bytes `[asked, served)` are gone. The tailer records the gap in `gaps_told`, calls `checker.gap(asked, served)`, and then calls `checker.feed(served, data, received_unix_ms)`. If a server instead serves later bytes while labelling them with `offset_asked` (a silent join), no gap is recorded and `ChatterChecker` flags the discontinuity (`offset_mismatch` / `checksum_mismatch` / `parse_error`).
- **Route violation:** A protocol invariant broken by an HTTP 200 answer, recorded by kind in `route_violations`:
  - `served_before_asked`: `offset_served < offset_asked` (bytes are still fed to the checker at `offset_served` so the checker reports any overlap or backwards step).
  - `next_mismatch`: `offset_next != offset_served + bytes` (bytes are still fed at `offset_served`).
  - `invalid_offset_header` / `invalid_next_header`: missing or non-u64 `X-Rvisor-Output-Offset` / `X-Rvisor-Output-Next` header on HTTP 200. The value recorded with the violation passes the same filter as error text.

  Whatever `X-Rvisor-Output-Next` says, the next read asks from the end of what was given to the checker (`offset_served + bytes`), so a wrong header, or a body that ended early on a connection without a length, can neither skip bytes nor feed any twice. A body that arrives without a usable offset header cannot be placed: it is dropped and the same offset is asked again.

### What `tail.py` Cannot Tell Today

- **No gap reason:** `GET /v1/sandboxes/<id>/output` returns only `X-Rvisor-Output-Offset` and `X-Rvisor-Output-Next`; it does not state why a gap occurred (ring eviction vs. another cause).
- **No end-of-stream signal:** `Console::read` (`crates/rvisor-worker/src/console.rs`) returns only `(offset, bytes)`, `ConsoleReadResponse` carries no EOF, exit, or total-length field, and `handle_output` (`crates/rvisor-infra-api/src/console.rs`) emits no completion header. An empty `200 OK` at the current offset after exit is indistinguishable from a live sandbox that is temporarily quiet. `tail.py` therefore ends on `--duration` only (or `SIGINT`/`SIGTERM`) and calls `checker.finish(complete=False)`.
- **No "not yet" answer:** Asking past the worker's current end (`offset > inner.end`) is clamped back to `inner.end` by `Console::read`, returning `200 OK` with an empty body and `X-Rvisor-Output-Offset < offset_asked` (recorded as `served_before_asked`). A reader gets there with `--from-offset` beyond the end, or when the attempt it follows was replaced by a new one whose console starts again at 0.
- **A new attempt is not announced:** once the new attempt has written past the offset the reader is at, the route serves the new attempt's bytes at that offset (no gap), or from a later offset (a gap), and nothing says they belong to another attempt. Only the checker can notice, from the lines themselves.
- **No measurements yet:** Nothing has been measured against a live stack with `tail.py` yet.
