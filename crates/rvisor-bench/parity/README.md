# Data-Primitive Parity Harness

Open-loop multi-process fleet driver, paired sweep runner, and Modal comparator
adapter for running comparable data-primitive workloads (`dict_rw`, `dict_hot`,
`queue_mpmc`, `queue_revisions`) against `memory-shared` (test-only local
reference), `modal`, and `rvisor`. The driver also runs `future_wakeup` against
`memory-shared` and `rvisor`; see "`future_wakeup`" below.

## Split with `crates/rvisor-infra-data/workloads`

- `crates/rvisor-infra-data/workloads` (owned by the data swath) defines the
  adapter contract (`data_workloads/ports.py`), the workloads
  (`data_workloads/workloads.py`), the crash-safe JSONL recorder
  (`data_workloads/history.py`), the correctness checker
  (`data_workloads/checker.py`), and `RvisorAdapter`
  (`data_workloads/rvisor_adapter.py`).
- `crates/rvisor-bench/parity` (owned by the devex swath) implements:
  - `modal_adapter.py`: `ModalAdapter` over `modal.Dict` and `modal.Queue`
    (`capabilities() == {"dict", "queue"}` only; `modal` is imported lazily).
  - `driver.py`: the open-loop multi-process driver (one OS process per client,
    fixed `t0 + phase + k / rate` arrival grid without shifting late sends,
    pipe-coordinated final-read and drain phases, optional mid-run `SIGKILL`
    spot-loss injection, and `RESULT` summary output).
  - `shared_memory_adapter.py`: test-only linearizable Unix-socket
    Dict/Queue/Future adapter for unit tests and local dry runs without external
    services.
  - `sweep.py`: paired sweep runner that invokes `driver.py` as a child process
    once per `(scenario, rung, repeat, provider)`, alternates provider order
    across repeats, climbs offered-load ladders, and writes `sweep.json`,
    `runs.jsonl` and `table.md`.
  - `test_parity.py`, `test_sweep.py`: unit tests against an in-memory fake
    `modal` module, end-to-end driver tests, and sweep tests against
    `memory-shared`.

## Commands

Run from the repository root with Python standard library only:

```sh
# Unit and end-to-end tests
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s crates/rvisor-bench/parity -p 'test_*.py' -v

# Local multi-process dry run against the test-only memory-shared adapter
PYTHONDONTWRITEBYTECODE=1 python3 crates/rvisor-bench/parity/driver.py \
  --adapter memory-shared --workload dict_rw --clients 4 --rate 50 --duration 3

PYTHONDONTWRITEBYTECODE=1 python3 crates/rvisor-bench/parity/driver.py \
  --adapter memory-shared --workload queue_mpmc --clients 4 --rate 50 --duration 3

# Modal comparator run (requires an installed, authenticated provider client)
PYTHONDONTWRITEBYTECODE=1 python3 crates/rvisor-bench/parity/driver.py \
  --adapter modal --workload dict_rw --clients 4 --rate 10 --duration 10 --out ./parity-modal-out

# Live rvisor run (requires a running rvisor-infra-data cluster and python/src)
PYTHONDONTWRITEBYTECODE=1 python3 crates/rvisor-bench/parity/driver.py \
  --adapter rvisor --urls 127.0.0.1:4001,127.0.0.1:4002,127.0.0.1:4003 \
  --workload queue_mpmc --clients 4 --rate 50 --duration 10 --out ./parity-rvisor-out

# One resolver and 1, 8 and 64 waiters, each in its own process, against live rvisor
PYTHONDONTWRITEBYTECODE=1 python3 crates/rvisor-bench/parity/driver.py \
  --adapter rvisor --urls 127.0.0.1:4001,127.0.0.1:4002,127.0.0.1:4003 \
  --workload future_wakeup --out ./parity-future-out

# Paired sweep dry run against two memory-shared providers
PYTHONDONTWRITEBYTECODE=1 python3 -B crates/rvisor-bench/parity/sweep.py \
  --provider mem-a=memory-shared \
  --provider mem-b=memory-shared \
  --scenarios D1,Q1 --repeats 3 --duration 1 --out ./parity-sweep-dry

# Paired sweep against live rvisor and hosted Modal
PYTHONDONTWRITEBYTECODE=1 python3 -B crates/rvisor-bench/parity/sweep.py \
  --provider rvisor:--urls=127.0.0.1:4001,127.0.0.1:4002,127.0.0.1:4003 \
  --provider modal:--modal-environment=ENVIRONMENT \
  --scenarios D1,D2,D3,D4,Q1,Q2,Q5 --repeats 3 --duration 8 --out ./parity-sweep-live
```

## Paired Sweep (`sweep.py`)

`sweep.py` runs `driver.py` as a child process for each `(scenario, rung,
repeat, provider)` without importing any provider code itself.

### Provider Specification

Pass `--provider` twice using `[NAME=]ADAPTER[:--FLAG[=VAL]...]`. Arguments are
split only on `:` immediately followed by `--`, so colons inside `host:port` or
`rvdt://host:port` and commas inside `--urls=a:1,b:2,c:3` stay intact, and the
whole token survives `sh`, `bash`, and `zsh` without quoting.

### Scenarios and Stop Rule

The scenario table in `sweep.py` is the data lead's from issue #1874: `D1`–`D4`,
`Q1`, `Q2` and `Q5` run. `Q1`, `Q2` and `Q5` run both `--queue-ack explicit` and
`--queue-ack auto` on `rvisor`; a provider with one removal mode (`modal`,
`memory-shared`) runs once, in its `auto` / `one_call` mode. `Q3` and `Q4` cannot
be expressed by `driver.py` yet and are always listed under `## Not Run`.
Scenarios run in table order whatever order `--scenarios` names them in.

For each rung, all repeats (`seeds 1..N`) finish before the next rung starts,
and which provider runs first alternates from repeat to repeat. In a ladder
(`D2`, `D4`, `Q2`) the per-client rate doubles on each rung, up to
`--max-rungs`, and the ladder stops after the first rung at which, for either
provider:

1. any repeat failed (see "A clean run" below), **or**
2. the median over repeats of ok steps/s (`ok_rate`) is below **95%** of
   offered steps/s (`clients * rate`), **or**
3. the median over repeats of each run's scheduled-step p99
   (`intended_latency_p99_ms`) exceeds one client's arrival interval
   (`1000 / rate_per_client` ms).

A step is *achieved* when it starts on schedule, whatever became of it, and
*ok* when the provider answered it with success. The rate rule reads ok steps:
a provider that starts every step on time and refuses most of them keeps its
achieved rate and does not keep up. The p99 is over ok steps only, so alone it
would pass a run with none.

That rung is `first not sustained` and the one before it `last sustained`. A
rung with a failed repeat is never sustained, so it cannot be a provider's
last sustained rung and cannot give `D3` its rate.

A run at the top of a ladder may be killed by the sweep's per-run timeout
while it is still draining, and its row then says `timed out` with no rates:
the driver's drain timeout is a no-progress timeout, and the sweep's default
per-run limit is the duration plus twice the drain timeout plus 120 s. The
rung is not sustained either way; `--run-timeout` raises the limit when the
numbers are wanted.

A rung that the sweep did not finish (it was interrupted or killed between
repeats) is `not judged (stopped after k of N repeats)` when the table is
rendered: it is neither sustained nor a provider's first not sustained rung.
A rung with more records than the sweep's repeats (two sweeps' `runs.jsonl`
joined) is refused by `--render` with exit `2`.

`D3` runs at the highest `D2` rate that both providers sustained at 16 clients.
If `D2` ran and no rung was sustained by both, `D3` is a `## Not Run` row with
that reason. If `D2` is not in the sweep, `D3` runs at a rate the sweep chose.

**Chosen by the sweep.** Issue #1874 leaves these open; `table.md` prints the
same list under its header so nobody takes them for the scenario author's:

- 5 steps/s per client as "light" (`D1`, `Q1`, `Q5`) and as the first rung of every ladder
- 95% of offered as the lowest rate of ok steps that counts as keeping up
- 8 rungs as the default cap of a ladder (`--max-rungs`)
- 8 s of offered work per run as the default (`--duration`)
- 10 steps/s per client for `D3` when `D2` is not in the sweep
- the median over a rung's repeats as the figure the stop rule reads

**Not reported**, though the issue asks for them, and listed under
`## Not Reported` in every table: `Q2`'s backlog at the end of a step and its
drain time, `Q5`'s first read after the revision switch, and p99.9 per
operation. `driver.py` does not record them.

### A clean run

One rule decides it, for the table, the ladder and the exit status: the driver
exited `0` within the timeout and printed exactly one `RESULT` line that has
`achieved_rate`, `ok_rate`, `intended_latency_p99_ms`, `ok`, `rejected`,
`ambiguous` and `violations` as finite numbers, with `violations=0`, and, on a
queue scenario, the `queue_ack` the row is labelled with. Any other run is a
failed run: it gets its own row with the reason (`exit=3`,
`exit=1 (violations=2)`, `exit=0 (2 RESULT lines)`, `timed out`, ...), it is
never averaged into the clean repeats, and it is never dropped.

**Objects left behind.** The driver deletes the hosted side's dicts and queues
after each run and deletes nothing on `rvisor`, so the `rvisor` runs of a sweep
accumulate in the data service: one dict or queue per run (two queues for
`Q5`), plus the backlog of any queue run that failed. `table.md` says how many
under its header. Restart the data service between sweeps if that matters to
the comparison.

### Output Files

- `sweep.json`: what was asked for (providers with their extra arguments,
  scenarios, repeats, duration, rung cap, threshold, timeouts, Python version),
  when it started and ended, whether it was interrupted, its exit status, and
  any series it skipped with the reason. Written at the start and completed at
  the end, so a sweep that was killed leaves one without an end time.
- `runs.jsonl`: one record per driver run, in run order, with the load it was
  given, its `RESULT` fields, per-operation latencies from its `summary.json`
  and `problem` (`null` for a clean run).
- `runs/`: each run's own output directory.
- `table.md`: rendered from `sweep.json` and `runs.jsonl` and from nothing
  else. `sweep.py --render DIR` rewrites it from those two files without
  running anything.

### `table.md` Columns and Exit Statuses

- **Rung**: 1-based rung number, or `rung (rep R, seed S)` on the row of one failed run.
- **Provider**: provider name, with queue removal mode `(explicit/claim_ack)` or `(auto/one_call)` on queue scenarios.
- **Offered steps/s**: total offered rate `clients * rate`, with `clients×rate`.
- **Achieved steps/s (median of runs, min–max)**: over the clean repeats' `achieved_rate`, the steps that started.
- **Ok steps/s (median of runs, min–max)**: over the clean repeats' `ok_rate`, the scheduled steps that ended ok. The stop rule reads this one.
- **Sched p99, median of runs / interval ms**: the median over clean repeats of each run's scheduled-step p99, beside one client's arrival interval. It is not a percentile of the pooled samples: the driver reports each run's percentiles, not its samples.
- **Op latency ms (median of runs' p50 / median of runs' p99 / max of runs' max)**: per operation, the same way.
- **Rejected (sum, share) / Ambiguous (sum, share)**: operations over clean repeats, and their share of all operations that ended.
- **Checker (labels)**: total checker `violations` with the `consistency` and `durability` labels beside it (plus `excused_missing` on queue scenarios when reported).
- **Clean repeats**: clean repeats over repeats run (`k/N`), or `failed` on a failed run's own row.
- **Status**: `sustained`, `first not sustained (...)` / `not sustained (...)` with every reason, `not judged (...)` for a rung cut short, or the failed run's reason.

`sweep.py` exits `0` only when every run was clean, `1` when any run was not or
the sweep was interrupted, and `2` on bad arguments or a non-empty `--out`
directory. A provider's extra arguments may not set what the sweep pairs
(`--seed`, `--clients`, `--rate`, `--duration`, `--payload-bytes`, `--hot-keys`,
`--queue-ack`, `--workload`) or what would break a run's isolation or timing
(`--namespace`, `--out`, `--drain-timeout`, `--kill-client`, `--kill-after`,
`--workloads-dir`); such a spec is refused with exit `2`.

Optional spot-loss testing kills one client process mid-run with `SIGKILL`:

```sh
PYTHONDONTWRITEBYTECODE=1 python3 crates/rvisor-bench/parity/driver.py \
  --adapter memory-shared --workload queue_mpmc --clients 4 --rate 40 --duration 3 \
  --kill-client 0 --kill-after 1.0
```

## `future_wakeup`

`--workload future_wakeup` runs data's Future workload with the roles in
separate processes, as "Scheduling future rounds across processes" in
`crates/rvisor-infra-data/workloads/README.md` describes. It is not on the
arrival grid: `--clients`, `--rate` and `--duration` do not apply.

The driver starts one resolver process and as many waiter processes as the
largest of `--waiter-counts` (default `1,8,64`). For each count, in order and
`--rounds` times over, a round is:

1. the resolver creates a future and its handle goes to the first N waiters
   over the driver's pipes;
2. each waiter waits on the handle for up to `--future-wait-timeout` seconds
   (default 30) and signals the driver when its wait's start record is flushed;
3. once every start signal has arrived, the resolver resolves;
4. once the resolver and every wait have returned, each waiter that timed out
   reads the future once more without blocking.

A round has one deadline: the wait timeout, twice `--timeout` and the
hard-timeout margin. A client that has not answered by then, or that exits,
ends the run with exit `3`.

**Histories.** One file per process (`client-0.jsonl` is the resolver), with
client ids `future-resolver` and `future-wN`. Each file's first record carries
the driver's command, the placement, and the round-trip times below. Every
process is on the driver's host, so they share a monotonic clock and the driver
gives them one clock domain; the checker then reports `resolve_to_wake_ms`. The
driver has no way to start a client on another host.

**Completeness before a result.** The driver passes the checker the list of
files it expects, not a directory. A missing file, or a waiter count with a
different number of waits in the histories than the rounds ran, is reported as
`incomplete collection` with exit `3`, and no `RESULT` line is printed.

**Round-trip time.** With `--adapter rvisor` the driver first sends each node
of `--urls` one `Ping` to connect and then `--rtt-pings` more (default 100),
and prints `RTT node=I pings=N p50_us=… p99_us=… max_us=…` per node. It is the
round trip of the data protocol's `Ping` from the driver's process over one
connection, so it includes the SDK's framing in Python. `--placement TEXT`
adds where the service's nodes run to the recorded placement; the driver knows
only its own host.

**Output.** One `RESULT` line with the labels, the outcome counts, the
checker's `violations`, and `successful_wakeups`, `timeouts`, `errors` and
`late_wakes` summed over the waiter counts; then one `FANOUT waiters=N` line
per count with those four fields, `wait_duration` and `resolve_to_wake` as
`_n`, `_p50_ms`, `_p95_ms`, `_p99_ms`. `resolve_to_wake_n=0` means the cell is
empty; `summary.json` holds the checker's reason. `summary.json` (with `--out`)
also has the command, placement, round-trip times and clock domain under
`driver`.

**No `modal` column.** `--adapter modal --workload future_wakeup` is refused
with exit `2`. The provider's public Python SDK reference, as read on
3 December 2026, lists no future or promise object. The nearest thing is the
handle of a function call (`FunctionCall`): another process can look it up by
id and wait for it, but its value is what the function returns, and no method
of the handle sets it. That is a function invocation, not a value one client
hands to waiters, so the cell stays empty.

`sweep.py` has no `future_wakeup` scenario.

## Modal Column Labels and Applicable Checks

`ModalAdapter.labels()` emits:

- `runtime=modal`
- `durability=provider`
- `consistency=eventual`

Because the provider documents no linearizable read guarantee we can cite,
`consistency=eventual` is intentionally outside the checker's linearizable label
set (`linearizable`, `strong`, `serializable`). In `data_workloads.checker`:

- **`dict_rw`** and **`dict_hot`**: under `consistency=eventual` (Modal), only
  `dict_phantom_value` (every value read was one written to that key) is
  enforced; ordering, freshness, lost acknowledged writes, write-order
  acyclicity (`dict_write_order_cycle`), and final-read agreement/freshness
  (`dict_non_monotonic_read`, `dict_final_read_disagreement`,
  `dict_stale_final_read`) are skipped and checked only under linearizable
  labels (such as `rvisor`). In a paired table, a green `eventual` row and a
  green `linearizable` row are not the same claim (see
  `crates/rvisor-infra-data/workloads/README.md`, "What a green `dict_hot` row
  means, by label").
- **`queue_mpmc`** and **`queue_revisions`**: all queue invariants still apply
  (at-most-once / no duplicate delivery, no phantom delivery, no cross-queue
  delivery, and no dropped acknowledged puts beyond the ambiguous-get budget).
  Because `modal.Queue.get`/`get_many` remove items immediately without a
  claim/visibility-timeout phase, `visibility_timeout_s` is reported as `0.0`
  and any post-send failure maps to `Ambiguous(..., items=None)`. A green
  one-call queue row (`auto` / `one_call`) is green only up to `excused_missing`
  items (reported alongside the row when present).

## Modal Provider Objects, Teardown, and `SIGKILL` Recovery

When `--adapter modal` runs, the driver picks a namespace (`--namespace NS` or a
random `rvp-<8hex>`), prints `NAMESPACE <ns>` before creating anything, and the
owner process creates every provider object required by `--workload` before
starting client processes (workers open with `create_if_missing=False` and never
create objects). Each workload object name is mapped by
`map_object_name(namespace, raw_name)` (`<ns>-<prefix>-<12hex>`, capped at 63
characters):

| `--workload` | Provider objects created |
|---|---|
| `dict_rw` | 1 `modal.Dict` for `parity:dict_rw` |
| `dict_hot` | 1 `modal.Dict` for `parity:dict_hot` |
| `queue_mpmc` | 1 `modal.Queue` for `parity:queue_mpmc` |
| `queue_revisions` | 2 `modal.Queue` objects for `fnq:parity@1` and `fnq:parity@2` |

The driver prints one `CREATED <name>` line to stdout for each object it creates
before spawning clients, and prints `DELETED <name>` or `LEFT <name>: <reason>`
for each during teardown.

- **Normal exit, client failure, `SIGINT`, and `SIGTERM`**: the driver runs
  teardown, reaps all client processes, and deletes every object it created.
- **`SIGKILL` of the driver**: `SIGKILL` skips the driver's teardown handler, so
  the provider objects listed under `CREATED ` remain in the workspace (client
  processes observe parent EOF / reparenting and exit on their own).
- **Cleanup command**: delete leftovers for a namespace without listing by
  recomputing the object names for the chosen `--workload`:

```sh
PYTHONDONTWRITEBYTECODE=1 python3 crates/rvisor-bench/parity/driver.py \
  --cleanup-namespace <NAMESPACE> --adapter modal --workload <WORKLOAD> \
  [--modal-environment <ENV>]
```

This prints `NAMESPACE <ns>` followed by `DELETED <name>` or `NOT_FOUND <name>`
for each object and exits `0` (or `LEFT <name>: <reason>` and exits `3` on a
provider delete error).

## Exit Statuses

| Status | Meaning |
|---|---|
| `0` | Clean run (all surviving clients finished and the checker reported zero violations), or successful `--cleanup-namespace`. |
| `1` | Completed run with one or more correctness violations reported by the checker. |
| `2` | Bad CLI arguments (including killing the sole consumer of a queue workload), missing adapter dependency, non-empty `--out` directory, or malformed history (`BadHistoryError`). |
| `3` | Incomplete run: pre-run setup failure (socket bind, provider auth, object creation), a non-killed client crashed or exceeded its hard wall-clock limit, a `drain()` or `final_read()` timed out (`TimeoutError` is treated as incomplete, never as loss), a `future_wakeup` client missed its round's deadline or the collected histories are not the whole run, or the driver received `SIGINT`/`SIGTERM`. |

## Not Measured Yet

No live Modal or live rvisor parity runs have been executed or recorded yet.
This directory currently provides the adapter, open-loop driver, and offline
test coverage only.
