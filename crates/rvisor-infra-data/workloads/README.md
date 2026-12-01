# `data_workloads` — Data Primitive Workloads, Adapter Contract, and Checker

Python 3.10+ standard-library-only package defining comparable and rvisor-only
data-primitive workloads, the thin adapter interface they run against, and a
standalone correctness checker over recorded JSONL operation histories.

## Adapter Contract (`data_workloads/ports.py`)

External adapters (including a Modal comparator adapter) implement `Adapter` and
the port protocols for the capabilities they advertise. All port payloads use
raw `bytes` and `str` keys so serialization never differs between runtimes.

### Capabilities (`Adapter.capabilities() -> frozenset[str]`)

- **Comparable ports** (implementable on Modal's public SDK in one call each):
  - `dict` (`DictPort`):
    - `put(key: str, value: bytes) -> None`
    - `get(key: str) -> bytes | None`
  - `queue` (`QueuePort`):
    - `put(item: bytes) -> None`
    - `put_many(items: Sequence[bytes]) -> None`
    - `get(timeout: float = 0.0) -> bytes | None`
    - `get_many(n: int, timeout: float = 0.0) -> list[bytes]`
    - **Removal semantics:** any item returned by `get` or `get_many` is removed
      from the queue. Adapters over claim/ack queues (such as `rvisor`) must
      claim and acknowledge before returning the item.
- **rvisor-only ports** (not required for comparable-only adapters):
  - `dict_cas` (`VersionedDictPort`, extending `DictPort` returned by `open_dict`):
    - `get_versioned(key: str) -> tuple[bytes, int] | None`
    - `cas(key: str, expected_version: int, value: bytes) -> tuple[bool, int]`
      (`expected_version == 0` requires the key to be absent)
  - `counter` (`CounterPort`): `add(delta: int) -> int`, `get() -> int`
  - `lock` (`LockPort`, distinct holder per `open_lock` call):
    `acquire(ttl: float, timeout: float) -> int | None`, `check() -> bool`,
    `release() -> None`
  - `ring` (`RingPort`): `append(item: bytes) -> int`,
    `read(reader: str, max_items: int) -> list[tuple[int, bytes]]`
    (raises `RingLagged` when behind `earliest_seq`),
    `seek_earliest(reader: str) -> int`
  - `future`: reserved capability name (`future_wakeup` is not implemented yet).

### Failure Exceptions: `Rejected` vs `Ambiguous`

- `Rejected`: the operation **definitely did not apply** and is safe to retry
  (for example: `NotLeader`, `Draining`, connection refused before sending
  request bytes, or an explicit server rejection that mutated nothing).
- `Ambiguous`: the operation **may or may not have applied** and must not be
  blindly retried for non-idempotent operations (for example: RPC timeout or
  connection loss after the request may have been sent).
  - For queue `get`/`get_many`, an adapter may pass `items=[...]` on `Ambiguous`
    when it knows the exact claimed payloads whose removal/ack is uncertain
    (`items=[]` if failure occurred before any removal could commit, or
    `items=None` when the potentially removed item(s) are unknown).

### Required Labels (`Adapter.labels() -> dict[str, str]`)

Every adapter returns at least:
- `runtime`: runtime identifier (e.g. `"memory"`, `"rvisor"`, `"modal"`)
- `consistency`: `"linearizable"` (or `"strong"` / `"serializable"`) when reads
  claim linearizability; `"stale_ok"` or `"eventual"` otherwise. The checker
  enforces per-client monotonic Dict reads whenever `consistency` claims
  linearizable reads.
- `durability`: durability mode (e.g. `"memory"`, `"buffered"`, `"fdatasync"`,
  `"raft"`).

## History Format (`data_workloads/history.py`)

One compact JSON object per line (JSONL). Optional metadata header lines have:

```json
{"type":"meta","workload":"dict_rw","adapter":"rvisor","labels":{"runtime":"rvisor","consistency":"linearizable","durability":"raft"}}
```

Operation lines contain:

```json
{"workload":"dict_rw","client":"dict-c0","op":"put","key":"k:0:0","value":1,"outcome":"ok","start_ns":1000,"end_ns":2000,"seq":0}
```

- `outcome` is always one of `"ok"`, `"rejected"`, or `"ambiguous"`.
- `start_ns` and `end_ns` are from that client's local `time.monotonic_ns()`.
  They are used only for latency and per-client local duration; the checker
  never compares timestamps across clients.

## Workloads and Invariants (`workloads.py`, `checker.py`)

Workloads expose both per-client functions (`run_*_client`) and per-operation
step classes (`*.step(recorder)`) for open-loop fleet drivers.

- **`dict_rw`** (comparable): each client owns a disjoint key range, writes
  strictly increasing integer versions (padded to `payload_bytes`), reads other
  clients' keys, and runs a final read phase after writers stop.
  - Invariants: reads only return versions written (`ok` or `ambiguous`);
    per-client reads of a key never go backward when labels claim linearizable
    reads; each key's final read equals its last `ok` write or a later
    `ambiguous` write.
- **`queue_mpmc`** (comparable): producers enqueue uniquely identified items
  (`put` and `put_many`); consumers remove items (`get` and `get_many`),
  followed by a drain phase after producers finish.
  - Invariants: every `ok` put is delivered once by the end of drain (unless
    covered by an ambiguous removal); an `ambiguous` put is delivered 0 or 1
    times; nothing is delivered that was never put. Per-producer order inversions
    are reported as a count, not a violation.
- **`counter_contend`** (rvisor-only): clients increment one counter, followed
  by a final read.
  - Invariants: values returned by `ok` adds are unique; final value lies within
    `[acked_sum, acked_sum + ambiguous_sum]`.
- **`lock_fencing`** (rvisor-only): clients contend for a short-TTL lock,
  occasionally stall past TTL, and write their fencing token to a Dict register
  via versioned read + CAS (refusing to write if the register already holds a
  higher token).
  - Invariants: each fencing token is granted to at most one client; accepted
    register writes (and observed register versions) have strictly increasing
    tokens in register-version order (zero stale tokens accepted). Reports
    `stale_writes_refused`, `lock_checks_expired`, and `lock_takeovers`.
- **`ring_fanout`** (rvisor-only): appenders write unique items while
  independent readers fetch with per-reader cursors (recovering via
  `seek_earliest` on `RingLagged`) and drain at the end.
  - Invariants: `ok` append sequence numbers are unique; each reader observes
    strictly increasing sequence numbers with the appended payload; sequence
    gaps are permitted only where the reader was reported as lagged.

## Commands

Run from the repository root with `PYTHONPATH=crates/rvisor-infra-data/workloads`
(and add `:python/src` when using `--adapter rvisor`):

```sh
# Self-test unit suite (reference adapter + all fault-injecting variants)
python3 -m unittest discover -s crates/rvisor-infra-data/workloads -p 'test_*.py' -v

# Run workloads against the in-process reference adapter
PYTHONPATH=crates/rvisor-infra-data/workloads \
  python3 -m data_workloads run --adapter memory --workloads all --clients 4 --ops 50 --out-dir /tmp/dw-out

# Run workloads against a live rvisor-infra-data cluster
PYTHONPATH=crates/rvisor-infra-data/workloads:python/src \
  python3 -m data_workloads run --adapter rvisor \
    --urls 127.0.0.1:4001,127.0.0.1:4002,127.0.0.1:4003 \
    --workloads all --clients 4 --ops 50 --out-dir /tmp/dw-rvisor

# Check recorded history files standalone (exit 0=clean, 1=violation, 2=bad input)
PYTHONPATH=crates/rvisor-infra-data/workloads \
  python3 -m data_workloads check /tmp/dw-out
```
