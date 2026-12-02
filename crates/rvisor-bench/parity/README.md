# Data-Primitive Parity Harness

Open-loop multi-process fleet driver, paired sweep runner, and Modal comparator
adapter for running comparable data-primitive workloads (`dict_rw`, `dict_hot`,
`queue_mpmc`, `queue_revisions`) against `memory-shared` (test-only local
reference), `modal`, and `rvisor`.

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
  - `shared_memory_adapter.py`: test-only linearizable Unix-socket Dict/Queue
    adapter for unit tests and local dry runs without external services.
  - `sweep.py`: paired sweep runner that invokes `driver.py` as a child process
    once per `(scenario, rung, repeat, provider)`, alternates provider order
    across repeats, climbs offered-load ladders, and writes `runs.jsonl` and
    `table.md`.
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

# Paired sweep dry run against two memory-shared providers
PYTHONDONTWRITEBYTECODE=1 python3 -B crates/rvisor-bench/parity/sweep.py \
  --provider mem-a=memory-shared \
  --provider mem-b=memory-shared \
  --scenarios D1,Q1 --repeats 3 --duration 1 --out ./parity-sweep-dry

# Paired sweep against live rvisor and hosted Modal
PYTHONDONTWRITEBYTECODE=1 python3 -B crates/rvisor-bench/parity/sweep.py \
  --provider rvisor:--urls=127.0.0.1:4001,127.0.0.1:4002,127.0.0.1:4003 \
  --provider modal:--modal-environment=main \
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

The declarative scenario table in `sweep.py` covers `D1`–`D4`, `Q1`, `Q2`, and
`Q5` from issue #1874 (`Q1` and `Q2` run both `--queue-ack explicit` and
`--queue-ack auto` on `rvisor`, while single-mode providers such as `modal` and
`memory-shared` run once in their native `auto` / `one_call` mode). `Q3` and
`Q4` are not yet expressible by `driver.py` / `sweep.py` and are always listed
under `## Not Run` in `table.md`.

For each rung, all repeats (`seeds 1..N`) finish before the next rung starts,
and which provider runs first alternates from repeat to repeat. For ladder
scenarios (`D2`, `D4`, `Q2`), per-client rate doubles on each rung up to
`--max-rungs` (default `8`) and stops after the first rung at which either
provider's:

1. median achieved steps/s across clean repeats is below **95%** of offered
   steps/s (`clients * rate`), **or**
2. median scheduled-step p99 (`intended_latency_p99_ms`) exceeds one client's
   arrival interval (`1000 / rate_per_client` ms), **or**
3. zero clean (`exit=0`) repeats completed.

That stopping rung is marked as `first not sustained` and the prior rung as
`last sustained`.

### `table.md` Columns and Exit Statuses

- **Rung**: 1-based rung number (or `rung (rep R, seed S)` for individual non-zero runs).
- **Provider**: provider name, with queue removal mode `(explicit/claim_ack)` or `(auto/one_call)` on queue scenarios.
- **Offered steps/s**: total offered rate `clients * rate` with `clients×rate`.
- **Achieved steps/s (med, min–max)**: median and min–max range of `achieved_rate` across clean (`exit=0`) repeats.
- **Sched p99 / interval ms**: median scheduled-step p99 (`intended_latency_p99_ms`) beside one client's arrival interval (`1000 / rate` ms).
- **Op latency ms (p50/p99/max)**: per-operation latency (`p50` median, `p99` median, and `max` across clean repeats) where reported by the driver.
- **Rejected / Ambiguous**: total rejected and ambiguous operations across clean repeats.
- **Checker (labels)**: total checker `violations` with `consistency` and `durability` labels beside it (plus `excused_missing` on queue scenarios when reported).
- **Repeats**: clean repeats over total repeats (`k/N`); non-zero runs appear on their own rows with their exit status and are never dropped or averaged into clean repeats.
- **Status**: `sustained`, `first not sustained (...)` / `not sustained (...)`, or the non-zero exit status.

`sweep.py` exits `0` only when every driver run exited `0` with zero violations,
`1` on any non-zero driver exit, violation, timeout, or signal interruption, and
`2` on bad arguments or a non-empty `--out` directory.

Optional spot-loss testing kills one client process mid-run with `SIGKILL`:

```sh
PYTHONDONTWRITEBYTECODE=1 python3 crates/rvisor-bench/parity/driver.py \
  --adapter memory-shared --workload queue_mpmc --clients 4 --rate 40 --duration 3 \
  --kill-client 0 --kill-after 1.0
```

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
| `3` | Incomplete run: pre-run setup failure (socket bind, provider auth, object creation), a non-killed client crashed or exceeded its hard wall-clock limit, a `drain()` or `final_read()` timed out (`TimeoutError` is treated as incomplete, never as loss), or the driver received `SIGINT`/`SIGTERM`. |

## Not Measured Yet

No live Modal or live rvisor parity runs have been executed or recorded yet.
This directory currently provides the adapter, open-loop driver, and offline
test coverage only.
