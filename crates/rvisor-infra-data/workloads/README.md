# `data_workloads` — Data Primitive Workloads, Adapter Contract, and Checker

Python 3.10+ standard-library-only package defining comparable and rvisor-only
data-primitive workloads, the thin adapter interface they run against, and a
standalone correctness checker over crash-safe JSONL operation histories.

## Adapter Contract (`data_workloads/ports.py`)

External comparable adapters (including a Modal comparator adapter) implement
`Adapter` (`open_dict`, `open_queue`) and the port protocols for the
capabilities they advertise; rvisor-only adapters additionally satisfy
`CounterAdapter`, `LockAdapter`, `RingAdapter`, `FutureAdapter`, and `FullAdapter`. All port
payloads use raw `bytes` and `str` keys so serialization never differs between
runtimes.

### Capabilities (`Adapter.capabilities() -> frozenset[str]`)

- **Comparable ports** (implementable on Modal's public SDK in one call each):
  - `dict` (`DictPort`): `put(key, value) -> None`, `get(key) -> bytes | None`
  - `queue` (`QueuePort`): `put(item)`, `put_many(items)`,
    `get(timeout=0.0) -> bytes | None`, `get_many(n, timeout=0.0) -> list[bytes]`
    - **Removal semantics:** any item returned by `get` or `get_many` is removed
      from the queue. `RvisorAdapter` supports two removal modes, controlled by
      `queue_ack="explicit" | "auto"` (CLI: `--queue-ack {explicit,auto}`,
      default `explicit`) and recorded in `labels()["queue_removal"]`:
      - **`explicit` (`queue_removal="claim_ack"`, default):** `get` /
        `get_many` claims (`auto_ack=False`) and then acknowledges before
        returning the item (two round trips). A timeout or disconnect during
        the claim raises `Ambiguous(..., items=[])` (0 ambiguous-removal budget
        in the checker because an unacknowledged claim redelivers after the
        visibility timeout); a timeout or disconnect during the ack raises
        `Ambiguous(..., items=claimed_payloads)` (budget limited to those exact
        payloads). Because the server may hold an unacknowledged claim in
        flight on a live leader without the client knowing its payload, the
        consumer records `saw_ambiguous_claim` and extends `drain()` past
        `visibility_timeout_s` before declaring the queue idle so any in-flight
        claim expires and re-queues instead of causing a false-positive
        `queue_dropped_item`.
      - **`auto` (`queue_removal="one_call"`):** `get` / `get_many` removes in
        one call with `auto_ack=True`, matching one-call queues such as
        `modal.Queue.get`. A timeout or disconnect after the request may have
        left the client raises `Ambiguous(..., items=None)` because the server
        may have removed and permanently discarded up to `max_items` items
        whose payloads the client never learned; the checker credits up to
        `max_items` toward its ambiguous-removal budget (the same accounting
        as for `ModalAdapter`). The budget is not tied to particular items, so
        it also excuses an acknowledged put lost for any other reason: the
        summary's queue metrics report `ambig_get_unknown_budget` and
        `excused_missing` (acknowledged puts never delivered and excused by the
        budget), and a green row with `excused_missing` above zero is green
        only up to that many items. `visibility_timeout_s` reports `0.0` in this
        mode, and `drain()` does not wait out a visibility timeout because
        auto-acknowledged removals leave no claim to expire.
- **rvisor-only ports**:
  - `dict_cas` (`VersionedDictPort`, extending `DictPort`):
    `get_versioned(key) -> tuple[bytes, int] | None`,
    `cas(key, expected_version, value) -> tuple[bool, int]`
  - `counter` (`CounterPort`): `add(delta) -> int`, `get() -> int`
  - `lock` (`LockPort`, distinct holder per `open_lock`):
    `acquire(ttl, timeout) -> int | None`, `check() -> bool`, `release() -> None`
  - `ring` (`RingPort`): `append(item) -> int`,
    `read(reader, max_items, timeout=0.0, *, server_cursor=False) -> list[tuple[int, bytes]]`
    (raises `RingLagged` when behind `earliest_seq`),
    `seek_earliest(reader) -> int`
  - `future` (`FutureAdapter`): `create_future() -> (handle_bytes, control)` creates
    a fresh write-once future. The resolver keeps the control and calls
    `control.resolve(value: bytes)`. Send only the serialized read handle to
    a waiter, which calls `open_future(handle_bytes).wait(timeout)`. A finite
    timeout is in seconds, with zero for a single read. The result is the
    original bytes (including empty bytes) or `None`. With a positive timeout,
    `None` means the SDK deadline expired, possibly before the SDK sent an await to the
    service. With a zero timeout, `None` means the service answered pending.
    rvisor uses `Future(codec="bytes")`, `FutureHandle.serialize/deserialize`,
    `FutureHandle.get` and `FutureControl.result`. An already-resolved
    rejection leaves the original bytes intact. A lost resolve reply is
    ambiguous. A failed read is recorded separately from an SDK wait deadline.

### Failure Exceptions: `Rejected` vs `Ambiguous`

- `Rejected`: the operation **definitely did not apply** and is safe to retry.
- `Ambiguous`: the operation **may or may not have applied** and must not be
  blindly retried for non-idempotent operations. For queue `get`/`get_many`,
  `items` carries known claimed payloads (`[]` before ack, or `None` if unknown).

### Required Labels (`Adapter.labels() -> dict[str, str]`)

Every adapter returns at least `runtime`, `consistency` (`"linearizable"` /
`"strong"` / `"serializable"` enables linearizable Dict checks for `dict_rw`
and `dict_hot`; `"stale_ok"` / `"eventual"` disables them while still checking
`dict_phantom_value`), and `durability`. `RvisorAdapter` also sets
`queue_removal` (`"claim_ack"` for `queue_ack="explicit"`, `"one_call"` for
`queue_ack="auto"`). Checking a `dict_rw` or `dict_hot` history that omits the
`meta` header or `labels.consistency` fails with exit status `2` (bad input)
rather than silently downgrading consistency checks.

## Crash-Safe History Format (`data_workloads/history.py`)

One compact JSON object per line (JSONL), flushed to the OS (`flush()`, not
`fsync`) on every record so a client killed with `SIGKILL` loses at most the
final partial line:

```json
{"type":"meta","workload":"dict_rw","adapter":"rvisor","labels":{"runtime":"rvisor","consistency":"linearizable","durability":"raft"}}
{"type":"start","workload":"dict_rw","client":"dict-c0","seq":0,"op":"put","key":"k:0:0","value":1,"start_ns":1000,"intended_ns":950}
{"type":"end","workload":"dict_rw","client":"dict-c0","seq":0,"outcome":"ok","end_ns":2000}
```

- Every `start` record carries everything needed to treat the operation as
  `ambiguous` (`workload`, `client`, per-client `seq`, `op`, `key`, intended
  `value`, `start_ns`, optional `intended_ns`, and op metadata such as `delta`,
  `max_items`, or `queue`).
- A `start` record with no matching `end` record is treated as `ambiguous` by
  the checker (accepted in both resolutions: applied or not applied).
- A truncated partial JSON line is tolerated **only** as the final non-empty
  line of a file; malformed JSON earlier in a file fails with exit status `2`.
- `outcome` on `end` records is `"ok"`, `"rejected"`, or `"ambiguous"`.
- `start_ns`, `end_ns`, and `intended_ns` come from that client's local
  `time.monotonic_ns()`. Correctness checks use client-local order and explicit workload
  phase barriers. The checker reports `latency_ms` (from `start_ns`) plus `intended_latency_ms` (from
  `intended_ns`) whenever `intended_ns` is recorded.

## Workloads and Invariants (`workloads.py`, `checker.py`)

Every client exposes a `.step(recorder, ..., intended_ns=None)` method. Steps
that can block (`QueueConsumerClient`, `QueueRevisionsConsumerClient`,
`LockFencingClient`, `RingReaderClient`, `FutureWaiterClient`) accept `timeout` from the caller, and
no step ever waits on another client.

- **`dict_rw`** (comparable): disjoint per-client keys (`k:{client_index}:{slot}`),
  strictly increasing versions, cross-client reads, final read phase.
  - Driver requirements: `client_index` must be unique across processes (two
    different clients putting the same key is rejected as a bad history with
    exit status `2`), versions start at 1 (a put of a lower value is a bad
    history), and final reads (`final_read()`) must start after every client
    has finished its puts and gets.
  - Invariants: reads only return written (`ok` or `ambiguous`) versions
    (`dict_phantom_value`, enforced under every consistency label); under
    linearizable labels, per-client monotonic reads (including
    read-your-own-writes), no rollback below any version observed by a `get`,
    and final reads match at least `max(last_acked, max_observed_get)` (or an
    ambiguous write when no `ok` write or `get` observed a version). Under
    non-linearizable labels (`stale_ok` / `eventual`), `dict_stale_final_read`
    and `dict_non_monotonic_read` are skipped.
- **`dict_hot`** (comparable): contending multi-writer/multi-reader hot-key
  workload over `DictPort` only (`put`, `get`; no versions or CAS). Every client
  puts to and gets from the same small set of keys `hk:0`..`hk:{hot_keys-1}`
  (`--hot-keys`, default `1`), writing a run-unique value `"{client_id}:{key}:{kseq}"`
  padded to `payload_bytes`, followed by a final-read phase (`final_get` on
  every hot key after all writers stop).
  - Driver requirements: values written to a given key must be non-empty
    strings unique across the run (duplicate `put` values on the same key fail
    with exit status `2`), and `final_read()` must start after every writer has
    finished its Phase-1 puts and gets.
  - Invariants (all sound without cross-client clocks):
    - *Unwritten value (`dict_phantom_value`, every consistency label):* every
      `ok` `get` or `final_get` returns either `None` (legal under every label
      when non-linearizable, and under linearizable labels before any client
      has completed a put or read a non-`None` value on that key) or a value
      from an `ok` or `ambiguous` `put` to that key (a `rejected` put or a
      put to another key is a violation).
    - *Per-client monotonic reads (`dict_non_monotonic_read`, linearizable
      only):* along each client's own `seq` order on key `k`, once the client
      has completed an `ok` `put` or observed a non-`None` value on `k`, it may
      never later read `None`; it may never read one of its own later puts
      (`put_seq > op_seq`); and once it has seen (or completed) a value `v`
      from writer `w`, it may never later read an `ok` put from `w` that
      finished before `v` started (delayed `ambiguous` puts from `w` remain
      allowed to apply late).
    - *Acyclic write order (`dict_write_order_cycle`, linearizable only):*
      the directed write-order graph per key induced by same-writer sequential
      puts and same-client consecutive observations/writes (for each client's
      `seq`-ordered ops on `k`: `w`'s `ok` puts in order, `prev_ok -> observed_ambig`,
      and `last_seen_or_put -> next_seen_or_put`; a `get` adds the edge only
      when the two values differ, a `put` always, so reading one's own later
      put also closes a one-node cycle) must be acyclic. Catches cross-client
      disagreement on the order of concurrent writes (e.g., client A sees
      `x -> y` while client B sees `y -> x`).
    - *Final-read agreement and freshness (`dict_final_read_disagreement`,
      `dict_stale_final_read`, linearizable only):* letting
      `P1_cert(k)` be the set of values on `k` whose write was `ok` or was
      observed by a Phase-1 `get`, if `P1_cert(k)` is non-empty no `final_get`
      may return `None`; all `final_get` values that lie in `P1_cert(k) | {None}`
      must agree (an `ambiguous` put unobserved during Phase 1 may still commit
      on the wire between two `final_get`s); and no `final_get` may return a
      value that has a directed path in the write-order graph to another value
      already in `P1_cert(k)` (so a final read cannot return a value known to
      be overwritten before Phase 2, including one superseded in its own
      writer's sequence).
    - *What a green `dict_hot` row means, by label:*
      - Under `stale_ok` / `eventual`, only `dict_phantom_value` runs. A green
        row says every value read was one written to that key. It says nothing
        about ordering, freshness, lost acknowledged writes or agreement of the
        final reads. In a paired table, a green `eventual` row and a green
        `linearizable` row are not the same claim.
      - Under `linearizable`, all four rules run, and these still pass:
        - A cross-client real-time violation that closes no cycle. Timestamps
          are never compared across clients, so if client A completes
          `put(k, v1)` then `put(k, v2)` (or client B completes `put(k, v2)`
          strictly after A's `put(k, v1)` ended) and a client C that has never
          touched `k` reads `v1` once, nothing is flagged. Seeing it needs one
          shared monotonic clock (all clients on one host, or a bounded-skew
          clock recorded in the history) or a causal order recorded by the
          driver.
        - An acknowledged `put` that was silently dropped and then overwritten
          by another client before the dropping client read the key and before
          the final phase. On a hot key that is the usual case: other writers
          cover the gap. A dropped write is seen when it is the last write to
          the key, or when a read follows it closely enough to show an older
          value.
        - Among final reads: two `final_get`s that return two different
          `ambiguous` puts no Phase-1 `get` observed (each may have committed
          late), and an `ambiguous` put that never became visible.
      - Measured on the model in `tests/test_dict_hot_and_queue_ack.py`
        (`DictHotPropertyTests.test_injected_bugs_detected`, fixed seeds, runs
        in which the fault fired): a value from another key 500 of 500; one
        stale read 269 of 388; a quarter of reads stale 413 of 465; one dropped
        acknowledged put 85 of 390; a quarter of acknowledged puts dropped 245
        of 473. These describe that model's short histories, not a service:
        longer runs with more readers see more, a write-heavy key sees less.
- **`queue_mpmc`** (comparable): producers put unique items (`put`/`put_many`);
  consumers remove (`get`/`get_many`) and drain.
  - Invariants: every `ok` put delivered once (unless covered by an ambiguous
    removal); `ambiguous` put delivered 0 or 1 times; no phantom deliveries
    (including in `claimed_items` on ambiguous gets).
- **`queue_revisions`** (comparable): two queues `fnq:<name>@1` and
  `fnq:<name>@2`; producers put to `@1` then switch to `@2`, while consumers
  drain both. A consumer stays on one queue until a read there comes back
  empty, then moves to the other.
  - Invariants: `queue_mpmc` invariants hold per queue, and no item put to one
    queue is ever delivered (or claimed) from the other.
- **`counter_contend`** (rvisor-only): concurrent increments + final read.
  - Invariants: every `ok` add return value lies within achievable delta bounds;
    the final value lies within
    `[acked_sum + ambig_neg_sum, acked_sum + ambig_pos_sum]`. When no negative
    delta is observed (symmetrically, no positive delta): `ok` returns of adds
    with a non-zero delta are unique, a client's `add(delta)` returns at least
    its previous return plus `delta`, and the final value does not roll back
    past the extreme observed `add` value.
- **`lock_fencing`** (rvisor-only): short-TTL lock contention with stalls past
  TTL, versioned-CAS register writes refusing stale tokens, and a final register
  read per client.
  - Invariants: fencing tokens are unique and monotonic per client; `check()`
    never returns `valid=True` for a token older than one the client already
    observed; accepted and observed register versions have strictly increasing
    tokens.
- **`ring_fanout`** (rvisor-only): unique appends + independent readers
  recovering via `seek_earliest` on `RingLagged`.
  - Driver requirement: end every ring reader with `drain()` after all appenders
    have stopped (`RingReaderClient.drain()` marks its reads with
    `meta={"drain": True}`). A reader whose last operation is rejected,
    ambiguous, unfinished, a lag report, or not an empty drain read is simply
    not checked for `ring_dropped_append`.
  - Invariants: per-appender monotonic append sequences; ambiguous appends may
    appear at most at one sequence number; entries within one read are
    consecutive; a reader's `seek_earliest` positions never go backwards, and
    no read in either cursor mode returns a sequence number below the reader's
    highest `seek_earliest` position; every reader that finishes with an `ok`
    empty drain read observes the highest acknowledged sequence number (in
    `server` cursor mode, up to the ambiguous-read budget below).
  - In `client` cursor mode only: reads continue exactly where the previous
    read ended, and the first non-empty read after `seek_earliest -> c` does
    not skip past `c`. In `server` cursor mode neither is checked between
    reads, because a leader change resets the stored cursor to the earliest
    retained entry without a lag report; reads still cannot return a sequence
    number below the reader's highest `seek_earliest` position. In `server`
    cursor mode, ambiguous reads (including unmatched `start` records) excuse
    `ring_dropped_append` by at most the sum of their `meta.max_items`
    (counting from the highest of `high_seq + 1`, the reader's highest
    `seek_earliest` position and the highest `earliest_seq` of its lag reports, or
    the lowest acknowledged sequence when none exists, through the highest
    acknowledged sequence,
    never cleared by later acknowledged reads because a timed-out fetch can
    execute late; an ambiguous read with `max_items` omitted or `0` remains
    unboundedly exempt for older histories and unbounded reads).
  - Default `cursor_mode="client"` tracks cursors client-side across failover;
    `cursor_mode="server"` uses the server-stored cursor (`from_seq=u64::MAX`,
    not replicated across Raft failover) and counts post-failover re-deliveries
    in `ring_redelivered` (reported, not a violation).

- **`future_wakeup`**: one resolver creates a fresh future for each round.
  Each of N waiters starts a bounded read. Once all N start records are
  flushed, the resolver writes round-specific bytes. This establishes client
  invocation order. A public waiter cannot report when the service parks its RPC.
  - `--waiter-counts 1,8,64` selects the fanouts (default `1`).
    Each `--ops` iteration visits each count once. `--duration` and the mark
    options bound the run as for the other workloads. `--future-wait-timeout`
    sets the wait deadline in seconds (default `5`). A failed create leaves
    a recorded attempt and no usable handle for that round. The loopback
    integration uses 25 s waits at fanouts 1, 8 and 64 and requires all 73
    successful primary deliveries within 5 s of the acknowledged resolve's start
    in each round. The fixture checks the 73 deliveries and 73 latency samples
    first, so an expired wait that returns pending fails the delivery count.
    It then checks that every wait had more than 5 s remaining when the
    acknowledged resolve started. A shorter window, including exactly 5 s,
    makes the client-completion timing check inconclusive. A descheduled
    caller can miss the client completion deadline even after receiving the bytes.
    The fixture cannot count parked RPCs or attribute a return to a notification.
    For direct, committed and replayed resolves, the Future service unit tests
    observe a plain await or a registered subscriber parked before resolving.
    The waiter must return within 5 s of resolve invocation and by a 10 s
    deadline set before spawning it. Its own timer runs for 30 s. Missing the
    outer deadline fails the test as an inconclusive schedule.
    A separate loopback pending control expects eight primary timeouts.
  - The history key identifies the round. Each start carries
    `meta.waiter_count` and `meta.clock_domain`. The `resolve` start and
    successful `wait` / `final_read` ends carry the entire byte string in
    lowercase hex. Primary wait starts also record `meta.timeout_s`. An `ok`
    primary wait with JSON `null` counts as a timeout.
    The exported capability stays out of the histories. `run` records its
    argument vector and client placement in the header's `extra` object.
    The rvisor Future row records durable resolves even with `--no-durable`
    (the multi-endpoint durability label is `raft`).
  - An acknowledged resolve fixes the only legal value. Two acknowledged
    resolves violate `future_double_resolve`, even for identical bytes. If
    only ambiguous resolves exist (including unmatched starts), the future may
    stay pending or expose one of their values. Returning any other bytes, a
    rejected resolve's value alone, or two different values for a future
    violates `future_wrong_value`. When ambiguous candidates explain conflicting
    observations, all those observations count as wrong. A delivery needs a
    candidate write of the returned bytes in that round. An acknowledgement
    rules out ambiguous writes, even ones with identical bytes. The checker
    excludes a write the reader started strictly after the read returned.
    Either the start or end record can name the clock. An omitted or empty
    name leaves the other record's declaration in effect. Local timestamps
    are comparable, even across streams or without a name, unless the client
    declares two distinct nonempty names anywhere in its Future records.
    On a consistent clock, equal ticks leave a candidate write possible.
    With consistent clock names, overlapping timestamps remain inconclusive
    regardless of record order. With conflicting names, the checker excludes
    the reader's own candidate only if its read end record precedes the write
    start record in the same stream.
  - The checker tests candidates per delivery. With several matching ambiguous
    writes, the writer's identity can remain uncertain. Two clients can each
    read the same bytes before attempting their own write. Both reads can pass
    because each could be explained by the other client's write, although no
    single winner explains both. Conversely, an individually impossible read
    of one candidate value can make a separately explainable read of a
    different candidate value count as wrong too.
  - A positive primary deadline may expire before the SDK sends an await.
    A successful zero-timeout primary poll that returns pending is a service
    observation. It violates `future_missed_wake` only if that client's valid
    value read or acknowledged resolve for the round ended before the poll
    started. On a consistent clock, the evidence end tick must be strictly
    earlier, or the ticks must tie and the end record precede the poll start
    in the same stream. With conflicting names, only an earlier end record
    in the poll's own stream proves a miss.
    Record order is evidence only inside one stream. An end and a start in
    different files are never ordered by it, even when a third record sits
    between them: a recorder numbers each client's starts from zero, a client
    can open a fresh recorder, and neither the primary missed-wake check nor
    the candidate-write check uses sequence numbers to order an end and a
    start. On a tie or with conflicting clock names, these checks can miss a
    violation when this split is the only evidence of order.
    A flattened record list or concatenated file must preserve each
    client's original record order, including the ends of overlapping operations.
    The driver below passes each expected history as a separate path.
  - After the resolver and all primary waits finish, each timed-out waiter can
    make one zero-timeout `final_read`. A pending reply violates
    `future_missed_wake` if a resolve was acknowledged or any primary wait
    delivered valid bytes for that round. A valid primary delivery proves the
    value was visible before the final reads. In a round with a sole candidate
    write, a valid delivery identifies the winner even if the resolve reply was
    lost. Different clients' final reads have no relative ordering.
  - A valid final read counts as one late wake when the waiter's earliest
    timeout ended before it started. Equal ticks are decided by sequence
    number, so on a tie a final read recorded by a fresh recorder, whose
    numbers start again, can go uncounted. The count is a metric, not a
    violation.
    The checker rejects a second final read by the same waiter in the same
    round as bad history. The history cannot say whether the original deadline
    expired before the resolve or how long the service had the read parked.
  - `summary.json` and `check` report `metrics.by_waiter_count`. Each bucket
    gives successful value deliveries, timeouts, errors (rejected, ambiguous,
    unfinished or incorrect waits), and late wakes on follow-up. Follow-ups
    never add a second successful delivery. The usual per-operation
    `latency_ms` reports client operation round trips, including the resolve.
    These durations include harness overhead such as the synchronous start-record
    flush and the wait readiness callback.
    `wait_duration_ms` gives p50/p95/p99 for all completed waits on the
    waiter's monotonic clock. `resolve_to_wake_ms` uses **resolve invocation
    to wait return**, since the waiter can return before the resolve reply.
    It includes only valid primary deliveries paired with an acknowledged resolve
    when both operations explicitly name the same nonempty clock domain.
    Conflicting domain declarations by either client suppress its samples.
    Sample counts accompany the percentiles.
    An empty resolve-to-wake cell includes its reason.
  - The hosted-provider cell stays empty pending devex confirmation of a
    comparable public standalone, independently resolvable future. The
    repository's comparator currently exposes Dict and Queue.

### Scheduling future rounds across processes

Use `run_workload_threaded("future_wakeup", adapter, cfg, recorder)` for one
process. A fleet driver can schedule the following steps independently. Give
each process its own history file and globally unique client IDs. Import
`future_labels` from `data_workloads.workloads` and pass
`labels=future_labels(adapter)` to each role's recorder for the effective
Future durability. Include the driver command and placement in
`HistoryRecorder(..., extra={...})`. Supply the same
`WorkloadConfig(future_clock_domain=...)` only for processes known to share
a monotonic clock. The default label is unique to one process.

1. Construct `FutureResolverClient(adapter, cfg, client_id, round_index, waiter_count)`
   with a fresh round index. Call `create(recorder, intended_ns=...)`. If it
   returns bytes, send `(resolver.key, waiter_count, handle)` to the waiters
   through the driver's control channel.
2. Each `FutureWaiterClient(adapter, cfg, client_id, key, waiter_count, handle)`
   calls `step(recorder, timeout=..., intended_ns=..., started=...)`. The
   optional callback signals readiness just after the wait start record is
   flushed and immediately before the adapter call. The step returns
   `(outcome, bytes_or_none)`.
3. After all start signals arrive, call `resolver.step(recorder, intended_ns=...)`
   once. It returns the recorded outcome. Wait for the resolver and **all
   primary waits** to finish before calling
   `waiter.final_read(recorder, intended_ns=...)` on each timed-out waiter.
   Run `python3 -m data_workloads check HISTORIES...` over the expected list of history files for both roles. A driver reports an
   incomplete collection before interpreting a clean result or a violation.
   A glob can silently omit a missing resolver or waiter file.

## Open-Loop Driver Example

An external driver controls the arrival schedule on each client's monotonic
clock and passes `intended_ns` (and `timeout` for blocking steps):

```python
import time
from data_workloads.history import HistoryRecorder
from data_workloads.memory import MemoryAdapter
from data_workloads.workloads import (
    QueueConsumerClient,
    QueueProducerClient,
    WorkloadConfig,
)

adapter = MemoryAdapter()
cfg = WorkloadConfig(name_prefix="openloop", num_clients=2, payload_bytes=64)
prod = QueueProducerClient(adapter, cfg, "q-p0", 0)
cons = QueueConsumerClient(adapter, cfg, "q-c0", 0)

interval_ns = 10_000_000  # 100 ops/s
next_send_ns = time.monotonic_ns()
with HistoryRecorder("/tmp/openloop.jsonl", workload="queue_mpmc", adapter=adapter.name, labels=adapter.labels()) as rec:
    for _ in range(20):
        now_ns = time.monotonic_ns()
        if next_send_ns > now_ns:
            time.sleep((next_send_ns - now_ns) / 1e9)
        prod.step(rec, intended_ns=next_send_ns)
        cons.step(rec, timeout=0.05, intended_ns=next_send_ns)
        next_send_ns += interval_ns
    cons.drain(rec)
```

## Commands

Run from the repository root with `PYTHONDONTWRITEBYTECODE=1` and
`PYTHONPATH=crates/rvisor-infra-data/workloads` (add `:python/src` for rvisor):

```sh
# Self-test unit suite (reference adapter + all fault-injecting variants)
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s crates/rvisor-infra-data/workloads -p 'test_*.py' -v

# Run workloads against the in-process reference adapter (prints RESULT lines)
PYTHONDONTWRITEBYTECODE=1 PYTHONPATH=crates/rvisor-infra-data/workloads \
  python3 -m data_workloads run --adapter memory --workloads all --clients 4 --ops 50 --out-dir /tmp/dw-out

# Run workloads against a live rvisor-infra-data cluster
PYTHONDONTWRITEBYTECODE=1 PYTHONPATH=crates/rvisor-infra-data/workloads:python/src \
  python3 -m data_workloads run --adapter rvisor \
    --urls 127.0.0.1:4001,127.0.0.1:4002,127.0.0.1:4003 \
    --workloads all --ring-cursor-mode both --clients 2 --duration 12 --out-dir /tmp/dw-rvisor

# One round each at 1, 8 and 64 waiters against a live service (RVISOR_DATA_URL set)
PYTHONPATH=crates/rvisor-infra-data/workloads:python/src python3 -m data_workloads run \
  --adapter rvisor --workloads future_wakeup --waiter-counts 1,8,64 --ops 1 --out-dir /tmp/dw-future

# Check recorded history files standalone (exit 0=clean, 1=violation, 2=bad input)
PYTHONDONTWRITEBYTECODE=1 PYTHONPATH=crates/rvisor-infra-data/workloads \
  python3 -m data_workloads check /tmp/dw-out
```

### Incomplete runs

A drain ends when `drain_idle_rounds` reads in a row come back empty. It gives
up when `--drain-timeout` seconds (default 20; keep it above a second, since
the empty reads that end a drain also take time) pass without progress, however
long the whole drain takes. Progress is a queue item this drain has not been
handed before, or a ring read that goes past the highest sequence number this
drain has seen, so a service that hands out the same thing forever does not
keep a drain alive. A server-cursor ring reader whose stored cursor a leader
change has reset reads the retained entries again; those reads count as
progress while they keep moving forward, for up to three such resets in one
drain. Anything else is retried after a short pause. After an ambiguous queue
claim the drain waits out the
visibility timeout once more, and no longer than that however many claims stay
ambiguous. A drain also stops after `drain_cap_s` (30 minutes) in any case, and
a final read gives up after `final_read_timeout_s`. Each of these raises
`WorkloadIncomplete`.

`run` then still checks every history, prints every `RESULT` line with
`incomplete=1` on the workloads that gave up, lists them under `incomplete` in
`summary.json` (whose `ok` is then `false`) and on standard error. What an
incomplete workload left behind is not told apart from what was lost: its
`violations` count, and a later `check` of its history, may report
`queue_dropped_item` or `ring_dropped_append` for items that were only never
read. The exit status is `1` if a workload that completed has a violation,
otherwise `3` if any workload is incomplete, otherwise `0`.

### Across hosts

`cross_host_run.py` starts one `rvisor-infra-data` node on each of three or more
hosts over ssh, runs `data_workloads run` with the selected workloads from
another host, kills the leader with `SIGKILL` after `--kill-after` seconds of
load, writes the mark file and lets the run go on for `--after-kill` seconds:

```sh
python3 crates/rvisor-infra-data/workloads/cross_host_run.py \
    --node USER@NODE1=ADDR1 --node USER@NODE2=ADDR2 --node USER@NODE3=ADDR3 \
    --client USER@CLIENT --node-bin PATH/rvisor-infra-data --src PATH/CHECKOUT
```

What it needs:

- Non-interactive ssh (`BatchMode`) from the machine it runs on to every host,
  and Linux with `python3` on every host, the node hosts included: the script
  starts, inspects and stops everything through a small Python helper it sends
  over ssh.
- `ADDR`, the IPv4 address the other hosts reach that node at.
- The service binary, built beforehand (`cargo build --release -p rvisor-infra-data`)
  and copied to the same path on every node host, and a checkout of this
  repository on the client host.

Ports are picked free on each node just before it starts; a node that then fails
to bind ends the run with exit status 2.

Exit status: that of `data_workloads run` (0, 1 or 3, as above) when the run
happened as described: every node was up, the leader was killed while the
workloads ran, and every workload has acknowledged operations before the kill
and, in a clean run, after it. Anything else is exit status 2: a bad argument, a
failed ssh, a node or the client not running when the leader is to be killed, a
client that ended some other way or left no summary, the script interrupted or
sent `SIGTERM`.

On every exit the script stops what it started, by the pid and start time it
recorded for each process, and removes the nodes' `state` directories. It leaves
a run directory under `--work-dir` on each host: `pid`, `stdout.log`,
`stderr.log` and, for a node that was not killed, `exit` for each node, and
those plus `mark` and `hist/` (the histories and `summary.json`) for the client.
It does not delete them.

`tests/python_workloads.rs` runs the script in CI with an `ssh` stand-in that
runs each command on the same machine: a clean run, a node binary that does not
exist, and `SIGTERM` part-way. `tests/test_cross_host_run.py` covers the
arguments and the exit status.

This is the three-node leader-kill test of `tests/python_workloads.rs` with a
real network between the members and `fdatasync` on each member's own disk. It
is a correctness run: a handful of closed-loop Python clients does not load the
service, so its operation counts are not throughput figures. Open-loop load,
many client processes and the comparison with another runtime belong to the
parity driver in `crates/rvisor-bench/parity`.

#### Recorded run (evidence that the run is clean across hosts; nothing was decided from it)

- **Command**, with the four destinations and three addresses filled in and the defaults otherwise
  (four clients per workload, 120 s of load, the leader killed, 180 s more, `fdatasync`,
  `--drain-timeout 60`):
  ```sh
  python3 crates/rvisor-infra-data/workloads/cross_host_run.py \
      --node USER@NODE1=ADDR1 --node USER@NODE2=ADDR2 --node USER@NODE3=ADDR3 \
      --client USER@CLIENT --node-bin PATH/rvisor-infra-data --src PATH/CHECKOUT --work-dir DIR
  ```
- **Commit:** `506a502e`, a commit of pull request #1602's branch on `58867ebd` of `main` (the
  pull request is squashed when it merges, so the id is found through the pull request). The
  script and the checkout on the client host were at that commit. The node binary was a
  `--release` build made at `61f5f3e9`, an earlier commit of the same branch, with
  `rustc 1.100.0 (0ef1bc386 2026-11-09)`, one checksum on the three node hosts; nothing the
  binary is built from differs between the two commits (they differ in this directory and in
  `tests/python_workloads.rs`). Later commits of the pull request change this file and
  `tests/test_cross_host_run.py` only.
- **Machines:** the script ran on an arm64 macOS laptop (Python 3.14). The four hosts are x86-64
  virtual machines in one cloud region, Ubuntu 24.04.5, Python 3.12.3, reaching each other over
  an overlay network. Nodes: 96 vCPU `Intel(R) Xeon(R) 6975P-C` with 743 GiB, and two with
  64 vCPU `Intel(R) Xeon(R) Platinum 8488C` and about 248 GiB. Client: 192 vCPU
  `Intel(R) Xeon(R) 6975P-C` with 371 GiB. All four are shared with other builds and tests
  (1-minute load averages of 4 to 9 on the node hosts when the run started).
- **Result:** exit status 0. All six workloads ran for about 304 s with no violation and none
  incomplete; the leader was killed 124 s after the workloads started and another node led
  afterwards. The 19 or 20 rejected and 2 to 4 ambiguous operations per workload are the ones in
  flight around the kill. `ring_redelivered` is the server-cursor reader being handed retained
  entries again after the leader change (#1440). Earlier runs of the same shape with earlier
  forms of the script were also clean; they are not recorded here.
- **Not shown by it:** throughput (see above), behaviour under a partition or a slow disk, more
  than one fault, arm64 hosts.

```text
15:25:24 3 nodes started; leader is node 1
15:25:25 workloads started on the client host; 120s until the leader is killed
15:27:29 killed the leader, node 1, and wrote the mark
RESULT workload=dict_rw consistency=linearizable durability=raft runtime=rvisor rvisor_consistency=regional ok=78649 rejected=20 ambiguous=4 violations=0 incomplete=0 ok_before_mark=35255 ok_after_mark=43394 duration_s=303.6744
RESULT workload=queue_mpmc consistency=linearizable durability=raft runtime=rvisor rvisor_consistency=regional ok=39248 rejected=20 ambiguous=4 violations=0 incomplete=0 ok_before_mark=17450 ok_after_mark=21798 duration_s=304.0787 order_inversions=0
RESULT workload=queue_revisions consistency=linearizable durability=raft runtime=rvisor rvisor_consistency=regional ok=39258 rejected=20 ambiguous=4 violations=0 incomplete=0 ok_before_mark=17447 ok_after_mark=21811 duration_s=304.4461 order_inversions=0
RESULT workload=counter_contend consistency=linearizable durability=raft runtime=rvisor rvisor_consistency=regional ok=39232 rejected=20 ambiguous=4 violations=0 incomplete=0 ok_before_mark=17454 ok_after_mark=21778 duration_s=303.6662
RESULT workload=lock_fencing consistency=linearizable durability=raft runtime=rvisor rvisor_consistency=regional ok=19282 rejected=19 ambiguous=2 violations=0 incomplete=0 ok_before_mark=7946 ok_after_mark=11336 duration_s=303.9632 stale_writes_refused=786 lock_takeovers=1208
RESULT workload=ring_fanout consistency=linearizable durability=raft runtime=rvisor rvisor_consistency=regional ok=200104 rejected=20 ambiguous=4 violations=0 incomplete=0 ok_before_mark=85486 ok_after_mark=114618 duration_s=303.6722 ring_redelivered=17386 lag_events=0
histories and summary.json: <work-dir>/data-workloads-run-351ab357/client/hist on the client host
15:30:41 workloads finished with exit status 0; leader is now node 2
```
