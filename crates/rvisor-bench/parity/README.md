# Data-Primitive Parity Harness

Open-loop multi-process fleet driver and Modal comparator adapter for running
comparable data-primitive workloads (`dict_rw`, `queue_mpmc`, `queue_revisions`)
against `memory-shared` (test-only local reference), `modal`, and `rvisor`.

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
  - `test_parity.py`: unit tests against an in-memory fake `modal` module and
    end-to-end driver tests against `memory-shared`.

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
```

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

- **`dict_rw`**: `dict_phantom_value` (no unwritten values ever returned) is
  still enforced; `dict_non_monotonic_read` and `dict_stale_final_read` are
  skipped.
- **`queue_mpmc`** and **`queue_revisions`**: all queue invariants still apply
  (at-most-once / no duplicate delivery, no phantom delivery, no cross-queue
  delivery, and no dropped acknowledged puts beyond the ambiguous-get budget).
  Because `modal.Queue.get`/`get_many` remove items immediately without a
  claim/visibility-timeout phase, `visibility_timeout_s` is reported as `0.0`
  and any post-send failure maps to `Ambiguous(..., items=None)`.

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
