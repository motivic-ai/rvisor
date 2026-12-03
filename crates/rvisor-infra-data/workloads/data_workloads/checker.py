"""Correctness checker over crash-safe JSONL operation histories.

Streams one or more JSONL history files in two passes, pairs `start` and `end`
records by `(workload, client, seq)`, treats any unmatched `start` record as
`ambiguous`, verifies per-workload invariants without comparing timestamps across
clients, and emits a JSON summary with counts, violations, and p50/p95/p99 latencies
(both from actual `start_ns` and from `intended_ns` when present). Operation
round trips include client harness overhead such as flushing the start record.
"""

from __future__ import annotations

from array import array
from collections import defaultdict, deque
from pathlib import Path
from typing import Any, Iterable, Iterator, Mapping, Sequence

from .history import (
    BadHistoryError,
    OUTCOME_AMBIGUOUS,
    OUTCOME_OK,
    OUTCOME_REJECTED,
    _is_int,
    _validate_record,
    iter_history_file,
)
from .workloads import (
    WORKLOAD_COUNTER_CONTEND,
    WORKLOAD_DICT_HOT,
    WORKLOAD_DICT_RW,
    WORKLOAD_FUTURE_WAKEUP,
    WORKLOAD_LOCK_FENCING,
    WORKLOAD_QUEUE_MPMC,
    WORKLOAD_QUEUE_REVISIONS,
    WORKLOAD_RING_FANOUT,
)

MAX_EXAMPLES_PER_VIOLATION = 5
LINEARIZABLE_CONSISTENCY_LABELS: frozenset[str] = frozenset({"linearizable", "strong", "serializable"})


def is_linearizable_reads(labels: Mapping[str, str]) -> bool:
    raw = labels.get("consistency")
    if raw is None or not str(raw).strip():
        raise BadHistoryError("missing required meta header or labels.consistency")
    return str(raw).strip().lower() in LINEARIZABLE_CONSISTENCY_LABELS


def _percentile_ms(samples: array, pct: float) -> float:
    n = len(samples)
    if n == 0:
        return 0.0
    idx = max(0, min(n - 1, int(round((pct / 100.0) * (n - 1)))))
    return round(samples[idx] / 1_000_000.0, 4)


def _summarize_latencies(lat_map: dict[str, array]) -> dict[str, dict[str, float | int]]:
    out: dict[str, dict[str, float | int]] = {}
    for op in sorted(lat_map):
        samples = array("Q", sorted(lat_map[op]))
        out[op] = {
            "count": len(samples),
            "p50_ms": _percentile_ms(samples, 50.0),
            "p95_ms": _percentile_ms(samples, 95.0),
            "p99_ms": _percentile_ms(samples, 99.0),
        }
    return out


def _parse_producer_seq(item_id: str) -> tuple[str, int] | None:
    if ":" not in item_id:
        return None
    prod, seq_str = item_id.rsplit(":", 1)
    try:
        return prod, int(seq_str)
    except ValueError:
        return None


class _ViolationTracker:
    def __init__(self, max_examples: int = MAX_EXAMPLES_PER_VIOLATION) -> None:
        self._max = max_examples
        self._counts: dict[str, int] = {}
        self._examples: dict[str, list[dict[str, Any]]] = {}

    def add(self, kind: str, detail: str, record: Mapping[str, Any] | None = None) -> None:
        self._counts[kind] = self._counts.get(kind, 0) + 1
        ex = self._examples.setdefault(kind, [])
        if len(ex) < self._max:
            entry: dict[str, Any] = {"detail": detail}
            if record is not None:
                entry["record"] = dict(record)
            ex.append(entry)

    @property
    def total(self) -> int:
        return sum(self._counts.values())

    def to_list(self) -> list[dict[str, Any]]:
        return [{"kind": k, "count": self._counts[k], "examples": self._examples[k]} for k in sorted(self._counts)]


class _WorkloadStats:
    def __init__(self) -> None:
        self.labels: dict[str, str] = {}
        self.adapter = ""
        self.outcomes = {OUTCOME_OK: 0, OUTCOME_REJECTED: 0, OUTCOME_AMBIGUOUS: 0}
        self.ok_before_mark = 0
        self.ok_after_mark = 0
        self.by_op: dict[str, dict[str, int]] = {}
        self.latencies_ns: dict[str, array] = {}
        self.intended_latencies_ns: dict[str, array] = {}
        self.client_min_start: dict[str, int] = {}
        self.client_max_end: dict[str, int] = {}

    def observe_op(self, rec: Mapping[str, Any]) -> None:
        op, outcome, client = str(rec["op"]), str(rec["outcome"]), str(rec["client"])
        start_ns, end_ns, intended_ns = int(rec["start_ns"]), rec.get("end_ns"), rec.get("intended_ns")
        self.outcomes[outcome] = self.outcomes.get(outcome, 0) + 1
        op_counts = self.by_op.setdefault(op, {OUTCOME_OK: 0, OUTCOME_REJECTED: 0, OUTCOME_AMBIGUOUS: 0})
        op_counts[outcome] = op_counts.get(outcome, 0) + 1

        if outcome == OUTCOME_OK:
            if rec.get("after_mark"):
                self.ok_after_mark += 1
            else:
                self.ok_before_mark += 1
            if end_ns is not None:
                self.latencies_ns.setdefault(op, array("Q")).append(int(end_ns) - start_ns)
                if intended_ns is not None:
                    self.intended_latencies_ns.setdefault(op, array("Q")).append(max(0, int(end_ns) - int(intended_ns)))

        if client not in self.client_min_start or start_ns < self.client_min_start[client]:
            self.client_min_start[client] = start_ns
        span_end = start_ns if end_ns is None else int(end_ns)
        if client not in self.client_max_end or span_end > self.client_max_end[client]:
            self.client_max_end[client] = span_end

    def duration_s(self) -> float:
        spans = (self.client_max_end[c] - s for c, s in self.client_min_start.items())
        return max(spans, default=0) / 1_000_000_000.0


# ---------------------------------------------------------------------------
# Per-Workload Invariant Trackers
# ---------------------------------------------------------------------------


class _DictTracker:
    """Invariant tracker for `dict_rw`."""

    def __init__(self) -> None:
        self.valid_versions: dict[str, set[int]] = defaultdict(set)
        self.last_acked: dict[str, int] = {}
        self.ambig_versions: dict[str, set[int]] = defaultdict(set)
        self.key_writer: dict[str, str] = {}
        self.final_reads: list[tuple[str, int | None, dict[str, Any]]] = []
        self.max_observed: dict[str, int] = {}
        self.client_max_read: dict[tuple[str, str], int] = {}
        self.linearizable = False

    def configure(self, labels: Mapping[str, str]) -> None:
        self.linearizable = is_linearizable_reads(labels)

    def observe(self, rec: Mapping[str, Any], vt: _ViolationTracker) -> None:
        del vt
        op, outcome = str(rec["op"]), str(rec["outcome"])
        key, value = rec.get("key"), rec.get("value")
        if op == "put":
            k = str(key)
            client = str(rec["client"])
            prev_writer = self.key_writer.get(k)
            if prev_writer is None:
                self.key_writer[k] = client
            elif prev_writer != client:
                raise BadHistoryError(
                    f"dict_rw key {k!r} written by multiple clients: {prev_writer!r} and {client!r}"
                )
            if not _is_int(value) or value < 1:
                raise BadHistoryError(f"dict_rw put value must be an int >= 1, got {value!r}")
            if outcome == OUTCOME_OK:
                self.valid_versions[k].add(value)
                if k not in self.last_acked or value > self.last_acked[k]:
                    self.last_acked[k] = value
            elif outcome == OUTCOME_AMBIGUOUS:
                self.valid_versions[k].add(value)
                self.ambig_versions[k].add(value)
        elif op == "final_get" and outcome == OUTCOME_OK:
            if value is not None and not _is_int(value):
                raise BadHistoryError(f"dict_rw final_get value must be int or None, got {value!r}")
            self.final_reads.append((str(key), value, dict(rec)))

    def observe_pass2(self, rec: Mapping[str, Any], vt: _ViolationTracker) -> None:
        op, client, k, val = str(rec["op"]), str(rec["client"]), str(rec["key"]), rec.get("value")
        if op == "put":
            if self.linearizable:
                prev = self.client_max_read.get((client, k))
                if prev is None or val > prev:
                    self.client_max_read[(client, k)] = val
            return
        if op not in ("get", "final_get"):
            return
        if val is not None:
            if not _is_int(val):
                raise BadHistoryError(f"dict_rw {op} value must be int or None, got {val!r}")
            if val not in self.valid_versions.get(k, ()):
                vt.add("dict_phantom_value", f"key {k!r} unwritten version {val}", rec)
            elif op == "get":
                prev_obs = self.max_observed.get(k)
                if prev_obs is None or val > prev_obs:
                    self.max_observed[k] = val
        if self.linearizable:
            obs = 0 if val is None else val
            prev = self.client_max_read.get((client, k))
            if prev is not None and obs < prev:
                vt.add("dict_non_monotonic_read", f"{client!r} read {k!r}={obs} after {prev}", rec)
            elif prev is None or obs > prev:
                self.client_max_read[(client, k)] = obs

    def finalize(self, vt: _ViolationTracker) -> None:
        if not self.linearizable:
            return
        for k, val, rec in self.final_reads:
            la = self.last_acked.get(k)
            ambigs = self.ambig_versions.get(k, set())
            min_expected = max(la or 0, self.max_observed.get(k, 0))
            if min_expected == 0:
                ok_final = val is None or val in ambigs
            else:
                ok_final = val is not None and val >= min_expected and val in self.valid_versions.get(k, ())
            if not ok_final:
                expected_desc = min_expected if min_expected > 0 else None
                vt.add(
                    "dict_stale_final_read",
                    f"final read of {k!r} returned {val!r}, expected >= {expected_desc!r}",
                    rec,
                )

    def metrics_dict(self) -> dict[str, Any]:
        return {
            "keys_written": len(self.valid_versions),
            "final_reads": len(self.final_reads),
            "linearizable_checked": self.linearizable,
        }


def _find_cycle(adj: Mapping[str, set[str]]) -> list[str] | None:
    """Return one directed cycle `[v0, v1, ..., v0]` in `adj`, or `None` if acyclic.

    O(V + E) when acyclic; the witness path also sorts the residual nodes so the report is deterministic.
    """
    nodes: set[str] = set(adj.keys())
    for nbrs in adj.values():
        nodes.update(nbrs)
    if not nodes:
        return None
    in_deg: dict[str, int] = {n: 0 for n in nodes}
    for u, nbrs in adj.items():
        for v in nbrs:
            if u == v:
                return [u, u]
            in_deg[v] += 1
    q = deque(n for n, d in in_deg.items() if d == 0)
    visited = 0
    while q:
        u = q.popleft()
        visited += 1
        for v in adj.get(u, ()):
            in_deg[v] -= 1
            if in_deg[v] == 0:
                q.append(v)
    if visited == len(nodes):
        return None
    remaining = {n for n, d in in_deg.items() if d > 0}
    pred: dict[str, str] = {}
    for u in sorted(remaining):
        for v in adj.get(u, ()):
            if v in remaining and v not in pred:
                pred[v] = u
    cur = min(remaining)
    seen_idx: dict[str, int] = {}
    path: list[str] = []
    while cur not in seen_idx:
        seen_idx[cur] = len(path)
        path.append(cur)
        cur = pred[cur]
    cycle = path[seen_idx[cur] :]
    cycle.reverse()
    cycle.append(cycle[0])
    return cycle


class _DictHotTracker:
    """Sound invariant tracker for `dict_hot` (multi-writer contending hot keys, no cross-client clocks).

    Each key is an independent atomic read/write register whose puts all carry unique string
    values (duplicate put values on the same key raise `BadHistoryError`).

    Rules checked (every rule is sound on any linearizable store and never compares timestamps
    across clients):

    1. **No phantom values (`dict_phantom_value`) — every consistency label:**
       An `ok` `get` or `final_get` of key `k` may return only `None` or a value from a `put`
       to `k` whose outcome was `ok` or `ambiguous` (including unmatched `start` records).
       Under non-linearizable labels (`stale_ok` / `eventual`), `None` is always legal.
       *Can miss:* any staleness or reordering among values that were actually written to `k`.

    2. **Per-client monotonic reads & read-your-own-writes (`dict_non_monotonic_read`) —
       linearizable labels only:**
       Within one client `c` on key `k` (ordered by `c`'s `seq`):
       - Once `c` completes an `ok` `put` or non-`None` `ok` `get`, a later `ok` read by `c`
         must not return `None`.
       - `c` must not read a value written by `c` itself at a strictly later `seq`.
       - For any writer `w`, if `c` has seen or completed `w`'s `ok` write ordinal `m` (or an
         `ambiguous` write by `w` that started after `m` `ok` writes of `w`), a later `ok` read
         by `c` must not return an earlier `ok` write by `w` (ordinal `< m`, or `<= m` after an
         ambiguous write started after `m`).
       *Can miss:* stale reads of another writer's earlier value when `c` never observed a later
       value from that writer, and cross-client inversions between different writers (caught by
       Rule 3).

    3. **Acyclic write-order graph (`dict_write_order_cycle`) — linearizable labels only:**
       Builds a per-key directed graph `u -> v` of write-order constraints proven solely from
       same-client program order (`ok` op completion before the same client's later op start):
       - Same-writer `ok` put chains (`u -> v` for consecutive `ok` puts by one writer, plus
         `prev_ok -> a` for any observed `ambiguous` put `a` started after `prev_ok`).
       - Same-client `put`/`get`/`final_get` transitions (`last_val -> val` whenever `val !=
         last_val`, or `last_val -> put_val` including self-loops for `put`).
       Any cycle means no linearizable total order of writes exists.
       *Can miss:* an isolated stale Phase-1 read by another client that never collides with a
       causal chain back to the overwriting write (requires comparable cross-client clocks).

    4. **Final-read agreement and freshness (`dict_final_read_disagreement`,
       `dict_stale_final_read`) — linearizable labels only:**
       Every `final_get` starts after all Phase-1 `ok` puts and `ok` gets have ended (while
       `ambiguous` puts may still commit in flight). Letting `P1_cert(k)` be `ok` puts to `k`
       plus valid values returned by Phase-1 `ok` gets:
       - If `P1_cert(k)` is non-empty, `final_get` must not return `None`.
       - All `final_get`s returning values in `P1_cert(k) | {None}` must agree (at most one
         distinct pre-Phase-2 value; an unobserved `ambiguous` put committing between two
         `final_get`s remains legal).
       - No `final_get` may return a value `v` that has a directed path in the write-order
         graph to any other value in `P1_cert(k)` (in particular, any `ok` write certainly
         overwritten by a later `ok` write in its own writer's sequence).
       *Can miss:* a lost `ambiguous` put that never became visible, or an `ambiguous` put
       that timed out before a later `ok` put by the same writer and committed late.
    """

    def __init__(self) -> None:
        self.linearizable = False
        self.valid_values: dict[str, set[str]] = defaultdict(set)
        self.ok_puts: dict[str, set[str]] = defaultdict(set)
        self.seen_put_values: dict[str, set[str]] = defaultdict(set)
        self.puts_by_writer_key: dict[tuple[str, str], list[tuple[int, str, str]]] = defaultdict(list)
        self.put_rank: dict[tuple[str, str], tuple[str, int, str, int]] = {}
        self.p1_observed: dict[str, set[str]] = defaultdict(set)
        self.any_observed: dict[str, set[str]] = defaultdict(set)
        self.certainly_applied: dict[str, set[str]] = {}
        self.p1_cert: dict[str, set[str]] = {}
        self.final_reads: dict[str, list[tuple[str | None, dict[str, Any]]]] = defaultdict(list)
        self.adj: dict[str, dict[str, set[str]]] = defaultdict(lambda: defaultdict(set))
        self.client_last_val: dict[tuple[str, str], tuple[int, str]] = {}
        self.client_writer_rank: dict[tuple[str, str, str], tuple[int, int]] = {}

    def observe(self, rec: Mapping[str, Any], vt: _ViolationTracker) -> None:
        del vt
        op, outcome = str(rec["op"]), str(rec["outcome"])
        key, value = rec.get("key"), rec.get("value")
        if key is None:
            raise BadHistoryError(f"dict_hot {op} record missing key: {rec!r}")
        k = str(key)
        if op == "put":
            if not isinstance(value, str) or not value:
                raise BadHistoryError(f"dict_hot put value must be a non-empty str, got {value!r}")
            if value in self.seen_put_values[k]:
                raise BadHistoryError(f"dict_hot duplicate put value {value!r} for key {k!r}")
            self.seen_put_values[k].add(value)
            if outcome in (OUTCOME_OK, OUTCOME_AMBIGUOUS):
                self.valid_values[k].add(value)
                self.puts_by_writer_key[(str(rec["client"]), k)].append((int(rec["seq"]), value, outcome))
                if outcome == OUTCOME_OK:
                    self.ok_puts[k].add(value)
        elif op in ("get", "final_get") and outcome == OUTCOME_OK:
            if value is not None and not isinstance(value, str):
                raise BadHistoryError(f"dict_hot {op} value must be str or None, got {value!r}")
            if value is not None:
                self.any_observed[k].add(value)
                if op == "get":
                    self.p1_observed[k].add(value)
            if op == "final_get":
                self.final_reads[k].append((value, dict(rec)))

    def configure(self, labels: Mapping[str, str]) -> None:
        self.linearizable = is_linearizable_reads(labels)
        all_keys = (
            set(self.valid_values.keys())
            | set(self.any_observed.keys())
            | set(self.final_reads.keys())
        )
        for k in all_keys:
            valid = self.valid_values.get(k, set())
            ok = self.ok_puts.get(k, set())
            self.certainly_applied[k] = ok | (self.any_observed.get(k, set()) & valid)
            self.p1_cert[k] = ok | (self.p1_observed.get(k, set()) & valid)

        for (writer, k), puts in self.puts_by_writer_key.items():
            puts.sort(key=lambda item: item[0])
            ok_ord = 0
            prev_ok_val: str | None = None
            cert = self.certainly_applied.get(k, set())
            for op_seq, val, outcome in puts:
                if outcome == OUTCOME_OK:
                    ok_ord += 1
                    self.put_rank[(k, val)] = (writer, op_seq, outcome, ok_ord)
                    if self.linearizable and prev_ok_val is not None:
                        self.adj[k][prev_ok_val].add(val)
                    prev_ok_val = val
                else:
                    self.put_rank[(k, val)] = (writer, op_seq, outcome, ok_ord)
                    if self.linearizable and prev_ok_val is not None and val in cert:
                        self.adj[k][prev_ok_val].add(val)

    def observe_pass2(self, rec: Mapping[str, Any], vt: _ViolationTracker) -> None:
        op, outcome = str(rec["op"]), str(rec["outcome"])
        client, k, val = str(rec["client"]), str(rec["key"]), rec.get("value")
        op_seq = int(rec["seq"])

        if op == "put":
            if not self.linearizable:
                return
            if outcome == OUTCOME_OK:
                info = self.put_rank.get((k, val))
                if info is not None:
                    writer, _, _, ord_num = info
                    ckw = (client, k, writer)
                    prev_r = self.client_writer_rank.get(ckw)
                    cur_r = (ord_num, 0)
                    if prev_r is None or cur_r > prev_r:
                        self.client_writer_rank[ckw] = cur_r
                last = self.client_last_val.get((client, k))
                if last is not None and op_seq > last[0]:
                    self.adj[k][last[1]].add(val)
                if last is None or op_seq > last[0]:
                    self.client_last_val[(client, k)] = (op_seq, val)
            elif outcome == OUTCOME_AMBIGUOUS and val in self.certainly_applied.get(k, ()):
                last = self.client_last_val.get((client, k))
                if last is not None and op_seq > last[0]:
                    self.adj[k][last[1]].add(val)
            return

        if op not in ("get", "final_get") or outcome != OUTCOME_OK:
            return

        if val is not None and val not in self.valid_values.get(k, ()):
            vt.add("dict_phantom_value", f"key {k!r} unwritten value {val!r}", rec)
            return

        if not self.linearizable:
            return

        last = self.client_last_val.get((client, k))
        if val is None:
            if last is not None and op_seq > last[0]:
                vt.add(
                    "dict_non_monotonic_read",
                    f"{client!r} read {k!r}=None after {last[1]!r}",
                    rec,
                )
            return

        info = self.put_rank.get((k, val))
        if info is not None:
            writer, put_seq, put_outcome, ord_num = info
            if writer == client and put_seq > op_seq:
                vt.add(
                    "dict_non_monotonic_read",
                    f"{client!r} read own future put {val!r} at seq {op_seq} before put seq {put_seq}",
                    rec,
                )
            ckw = (client, k, writer)
            prev_r = self.client_writer_rank.get(ckw)
            if put_outcome == OUTCOME_OK:
                cur_r = (ord_num, 0)
                if prev_r is not None and cur_r < prev_r:
                    vt.add(
                        "dict_non_monotonic_read",
                        f"{client!r} read {k!r}={val!r} (writer {writer!r} ok#{ord_num}) after rank {prev_r}",
                        rec,
                    )
                elif prev_r is None or cur_r > prev_r:
                    self.client_writer_rank[ckw] = cur_r
            else:
                amb_r = (ord_num, 1)
                if prev_r is None or amb_r > prev_r:
                    self.client_writer_rank[ckw] = amb_r

        if last is not None and op_seq > last[0] and val != last[1]:
            self.adj[k][last[1]].add(val)
        if last is None or op_seq > last[0]:
            self.client_last_val[(client, k)] = (op_seq, val)

    def finalize(self, vt: _ViolationTracker) -> None:
        if not self.linearizable:
            return
        all_keys = sorted(
            set(self.adj.keys()) | set(self.final_reads.keys()) | set(self.p1_cert.keys())
        )
        for k in all_keys:
            g = self.adj.get(k, {})
            cycle = _find_cycle(g)
            if cycle is not None:
                vt.add(
                    "dict_write_order_cycle",
                    f"key {k!r} write-order cycle: {' -> '.join(cycle)}",
                    {"key": k, "cycle": cycle},
                )

            freads = self.final_reads.get(k, ())
            if not freads:
                continue

            p1 = self.p1_cert.get(k, set())
            rev: dict[str, list[str]] = defaultdict(list)
            for u, nbrs in g.items():
                for v in nbrs:
                    rev[v].append(u)
            can_reach_p1: set[str] = set(p1)
            q_rev = deque(p1)
            while q_rev:
                cur = q_rev.popleft()
                for prev_node in rev.get(cur, ()):
                    if prev_node not in can_reach_p1:
                        can_reach_p1.add(prev_node)
                        q_rev.append(prev_node)

            pre_p2_seen: dict[str | None, dict[str, Any]] = {}
            for val, rec in freads:
                if val is None:
                    pre_p2_seen.setdefault(None, rec)
                    if p1:
                        vt.add(
                            "dict_stale_final_read",
                            f"final read of {k!r} returned None after completed/observed writes",
                            rec,
                        )
                elif val in self.valid_values.get(k, ()):
                    if val in p1:
                        pre_p2_seen.setdefault(val, rec)
                    overwritten_by = next(
                        (nxt for nxt in sorted(g.get(val, ())) if nxt != val and nxt in can_reach_p1),
                        None,
                    )
                    if overwritten_by is not None:
                        vt.add(
                            "dict_stale_final_read",
                            f"final read of {k!r} returned {val!r}, overwritten before final reads (via {overwritten_by!r})",
                            rec,
                        )

            if len(pre_p2_seen) > 1:
                vals_desc = sorted(("None" if v is None else repr(v)) for v in pre_p2_seen)
                example_rec = next(iter(pre_p2_seen.values()))
                vt.add(
                    "dict_final_read_disagreement",
                    f"final reads of {k!r} disagreed on pre-phase-2 values: {', '.join(vals_desc)}",
                    example_rec,
                )

    def metrics_dict(self) -> dict[str, Any]:
        return {
            "keys_written": len(self.valid_values),
            "final_reads": sum(len(v) for v in self.final_reads.values()),
            "linearizable_checked": self.linearizable,
        }


class _QueueTracker:
    """Per-queue invariant state shared by `queue_mpmc` and `queue_revisions`."""

    def __init__(self) -> None:
        self.acked_puts: set[str] = set()
        self.ambig_puts: set[str] = set()
        self.delivered_count: dict[str, int] = defaultdict(int)
        self.delivered_examples: dict[str, dict[str, Any]] = {}
        self.ambig_get_known: set[str] = set()
        self.ambig_get_known_examples: dict[str, dict[str, Any]] = {}
        self.ambig_get_unknown_budget = 0
        self.excused_missing = 0
        self.consumer_prod_max: dict[tuple[str, str], int] = {}
        self.order_inversions = 0

    def observe(
        self, rec: Mapping[str, Any], vt: _ViolationTracker, *, on_put: Any = None, on_del: Any = None
    ) -> None:
        op, outcome, client = str(rec["op"]), str(rec["outcome"]), str(rec["client"])
        key, value, meta = rec.get("key"), rec.get("value"), rec.get("meta") or {}

        if op in ("put", "put_many"):
            if op == "put":
                item_ids = [str(key if key is not None else value)]
            else:
                if not isinstance(value, list):
                    raise BadHistoryError(f"put_many value must be list, got {value!r}")
                item_ids = [str(x) for x in value]
            if outcome in (OUTCOME_OK, OUTCOME_AMBIGUOUS):
                target = self.acked_puts if outcome == OUTCOME_OK else self.ambig_puts
                for iid in item_ids:
                    target.add(iid)
                    if on_put is not None:
                        on_put(iid)
        elif op in ("get", "get_many"):
            if outcome == OUTCOME_OK:
                if op == "get":
                    delivered_ids = [] if value is None else [str(value)]
                else:
                    if not isinstance(value, list):
                        raise BadHistoryError(f"get_many value must be list, got {value!r}")
                    delivered_ids = [str(x) for x in value]
                for iid in delivered_ids:
                    self.delivered_count[iid] += 1
                    if self.delivered_count[iid] == 1:
                        self.delivered_examples[iid] = dict(rec)
                    elif self.delivered_count[iid] == 2:
                        vt.add("queue_duplicate_delivery", f"item {iid!r} delivered more than once", rec)
                    if on_del is not None:
                        on_del(iid, rec)
                    parsed = _parse_producer_seq(iid)
                    if parsed is not None:
                        ckey = (client, parsed[0])
                        prev_max = self.consumer_prod_max.get(ckey)
                        if prev_max is not None and parsed[1] < prev_max:
                            self.order_inversions += 1
                        elif prev_max is None or parsed[1] > prev_max:
                            self.consumer_prod_max[ckey] = parsed[1]
            elif outcome == OUTCOME_AMBIGUOUS:
                claimed = meta.get("claimed_items")
                if claimed is None:
                    max_items = meta.get("max_items", 1)
                    if not _is_int(max_items) or max_items < 0:
                        raise BadHistoryError(f"queue max_items must be non-negative int, got {max_items!r}")
                    self.ambig_get_unknown_budget += int(max_items)
                else:
                    if not isinstance(claimed, list):
                        raise BadHistoryError(f"claimed_items must be list or None, got {claimed!r}")
                    for x in claimed:
                        iid = str(x)
                        self.ambig_get_known.add(iid)
                        self.ambig_get_known_examples.setdefault(iid, dict(rec))

    def finalize(self, vt: _ViolationTracker, *, label: str = "", check_phantoms: bool = True) -> None:
        all_puts = self.acked_puts | self.ambig_puts
        if check_phantoms:
            for iid in self.delivered_count:
                if iid not in all_puts:
                    vt.add("queue_phantom_delivery", f"item {iid!r} was never put{label}", self.delivered_examples.get(iid))
            for iid in sorted(self.ambig_get_known):
                if iid not in all_puts:
                    vt.add(
                        "queue_phantom_delivery",
                        f"ambiguous claimed item {iid!r} was never put{label}",
                        self.ambig_get_known_examples.get(iid),
                    )
        missing = [iid for iid in self.acked_puts if self.delivered_count.get(iid, 0) == 0 and iid not in self.ambig_get_known]
        self.excused_missing = min(len(missing), self.ambig_get_unknown_budget)
        if len(missing) > self.ambig_get_unknown_budget:
            for iid in sorted(missing)[: len(missing) - self.ambig_get_unknown_budget]:
                vt.add("queue_dropped_item", f"acked put {iid!r} never delivered{label}", {"item_id": iid})

    def metrics_dict(self) -> dict[str, int]:
        return {
            "acked_puts": len(self.acked_puts),
            "ambiguous_puts": len(self.ambig_puts),
            "unique_delivered": len(self.delivered_count),
            "order_inversions": self.order_inversions,
            "ambig_get_unknown_budget": self.ambig_get_unknown_budget,
            "excused_missing": self.excused_missing,
        }


class _QueueRevisionsTracker:
    """Invariant tracker for `queue_revisions` across revision queues."""

    def __init__(self) -> None:
        self.trackers: dict[str, _QueueTracker] = defaultdict(_QueueTracker)
        self.put_queue: dict[str, str] = {}
        self.global_delivered: dict[str, int] = defaultdict(int)
        self.delivered_from: list[tuple[str, str, dict[str, Any]]] = []

    def observe(self, rec: Mapping[str, Any], vt: _ViolationTracker) -> None:
        meta = rec.get("meta") or {}
        qname = str(meta.get("queue", ""))
        if not qname:
            raise BadHistoryError(f"queue_revisions record missing meta.queue: {rec!r}")

        def _on_del(iid: str, r: Mapping[str, Any], q: str = qname) -> None:
            self.delivered_from.append((q, iid, dict(r)))
            self.global_delivered[iid] += 1
            if self.global_delivered[iid] == 2 and self.trackers[q].delivered_count[iid] < 2:
                vt.add("queue_duplicate_delivery", f"item {iid!r} delivered across multiple queues", r)

        self.trackers[qname].observe(
            rec, vt, on_put=lambda iid, q=qname: self.put_queue.__setitem__(iid, q), on_del=_on_del
        )

    def finalize(self, vt: _ViolationTracker) -> None:
        for q_del, iid, rec in self.delivered_from:
            q_put = self.put_queue.get(iid)
            if q_put is None:
                vt.add("queue_phantom_delivery", f"item {iid!r} from {q_del!r} never put", rec)
            elif q_put != q_del:
                vt.add("queue_wrong_queue_delivery", f"item {iid!r} put to {q_put!r} delivered from {q_del!r}", rec)
        for qname, tracker in sorted(self.trackers.items()):
            for iid in sorted(tracker.ambig_get_known):
                q_put = self.put_queue.get(iid)
                ex = tracker.ambig_get_known_examples.get(iid)
                if q_put is None:
                    vt.add("queue_phantom_delivery", f"ambiguous claimed item {iid!r} from {qname!r} never put", ex)
                elif q_put != qname:
                    vt.add(
                        "queue_wrong_queue_delivery",
                        f"ambiguous claimed item {iid!r} put to {q_put!r} claimed from {qname!r}",
                        ex,
                    )
            tracker.finalize(vt, label=f" on queue {qname!r}", check_phantoms=False)

    def metrics_dict(self) -> dict[str, Any]:
        per_q = {qn: tr.metrics_dict() for qn, tr in sorted(self.trackers.items())}
        return {
            "acked_puts": sum(m["acked_puts"] for m in per_q.values()),
            "ambiguous_puts": sum(m["ambiguous_puts"] for m in per_q.values()),
            "unique_delivered": sum(m["unique_delivered"] for m in per_q.values()),
            "order_inversions": sum(m["order_inversions"] for m in per_q.values()),
            "ambig_get_unknown_budget": sum(m["ambig_get_unknown_budget"] for m in per_q.values()),
            "excused_missing": sum(m["excused_missing"] for m in per_q.values()),
            "queues": per_q,
        }


class _CounterTracker:
    """Invariant tracker for `counter_contend`."""

    def __init__(self) -> None:
        self.acked_sum = 0
        self.ambig_pos_sum = 0
        self.ambig_neg_sum = 0
        self.total_pos_deltas = 0
        self.total_neg_deltas = 0
        self.has_pos_delta = False
        self.has_neg_delta = False
        self.has_zero_delta = False
        self.min_add_val: int | None = None
        self.max_add_val: int | None = None
        self.seen_add_vals: set[int] = set()
        self.client_last_add: dict[str, int] = {}
        self.final_reads: list[tuple[int, dict[str, Any]]] = []

    @property
    def non_decreasing(self) -> bool:
        return not self.has_neg_delta and (self.has_pos_delta or self.has_zero_delta)

    @property
    def non_increasing(self) -> bool:
        return not self.has_pos_delta and (self.has_neg_delta or self.has_zero_delta)

    def observe(self, rec: Mapping[str, Any], vt: _ViolationTracker) -> None:
        del vt
        op, outcome = str(rec["op"]), str(rec["outcome"])
        value, meta = rec.get("value"), rec.get("meta") or {}
        if op == "add":
            delta_raw = meta.get("delta", 1)
            if not _is_int(delta_raw):
                raise BadHistoryError(f"counter_contend add delta must be int, got {delta_raw!r}")
            delta = int(delta_raw)
            if outcome == OUTCOME_OK:
                if not _is_int(value):
                    raise BadHistoryError(f"counter_contend add ok value must be int, got {value!r}")
                self._record_delta_sign(delta)
                self.acked_sum += delta
                if delta > 0:
                    self.total_pos_deltas += delta
                elif delta < 0:
                    self.total_neg_deltas += delta
                if self.min_add_val is None or value < self.min_add_val:
                    self.min_add_val = value
                if self.max_add_val is None or value > self.max_add_val:
                    self.max_add_val = value
            elif outcome == OUTCOME_AMBIGUOUS:
                self._record_delta_sign(delta)
                if delta > 0:
                    self.ambig_pos_sum += delta
                    self.total_pos_deltas += delta
                elif delta < 0:
                    self.ambig_neg_sum += delta
                    self.total_neg_deltas += delta
        elif op == "final_get" and outcome == OUTCOME_OK:
            if not _is_int(value):
                raise BadHistoryError(f"counter_contend final_get value must be int, got {value!r}")
            self.final_reads.append((value, dict(rec)))

    def _record_delta_sign(self, delta: int) -> None:
        if delta > 0:
            self.has_pos_delta = True
        elif delta < 0:
            self.has_neg_delta = True
        else:
            self.has_zero_delta = True

    def observe_pass2(self, rec: Mapping[str, Any], vt: _ViolationTracker) -> None:
        if str(rec["op"]) != "add":
            return
        client = str(rec["client"])
        meta = rec.get("meta") or {}
        delta = int(meta.get("delta", 1))
        val = int(rec["value"])

        lo_add = self.total_neg_deltas + (delta if delta > 0 else 0)
        hi_add = self.total_pos_deltas + (delta if delta < 0 else 0)
        if not (lo_add <= val <= hi_add):
            vt.add(
                "counter_add_out_of_range",
                f"add({delta}) returned {val} outside achievable [{lo_add}, {hi_add}]",
                rec,
            )

        if (self.non_decreasing and delta > 0) or (self.non_increasing and delta < 0):
            if val in self.seen_add_vals:
                vt.add("counter_duplicate_add_value", f"duplicate counter add value {val}", rec)
            else:
                self.seen_add_vals.add(val)

        if self.non_decreasing or self.non_increasing:
            prev = self.client_last_add.get(client)
            if prev is not None:
                if (self.non_decreasing and val < prev + delta) or (
                    self.non_increasing and val > prev + delta
                ):
                    vt.add("counter_non_monotonic_add", f"{client!r} add({delta}) returned {val} after {prev}", rec)
            self.client_last_add[client] = val

    def finalize(self, vt: _ViolationTracker) -> None:
        lo = self.acked_sum + self.ambig_neg_sum
        hi = self.acked_sum + self.ambig_pos_sum
        if self.non_decreasing and self.max_add_val is not None:
            lo = max(lo, self.max_add_val)
        if self.non_increasing and self.min_add_val is not None:
            hi = min(hi, self.min_add_val)
        for final_val, rec in self.final_reads:
            if not (lo <= final_val <= hi):
                vt.add("counter_final_out_of_range", f"final counter {final_val} outside [{lo}, {hi}]", rec)

    def metrics_dict(self) -> dict[str, Any]:
        return {
            "acked_sum": self.acked_sum,
            "ambiguous_min_sum": self.acked_sum + self.ambig_neg_sum,
            "ambiguous_max_sum": self.acked_sum + self.ambig_pos_sum,
            "final_values": [v for v, _ in self.final_reads],
        }


class _LockTracker:
    """Invariant tracker for `lock_fencing`."""

    def __init__(self) -> None:
        self.granted_tokens: dict[int, str] = {}
        self.accepted_by_ver: dict[int, tuple[int, dict[str, Any]]] = {}
        self.observed_by_ver: dict[int, tuple[int, dict[str, Any]]] = {}
        self.client_max_token: dict[str, int] = {}
        self.stale_writes_refused = 0
        self.checks_expired = 0
        self.takeover_tokens: set[tuple[str, int]] = set()

    def _bump_client_token(self, client: str, token: int) -> None:
        prev = self.client_max_token.get(client)
        if prev is None or token > prev:
            self.client_max_token[client] = token

    def observe(self, rec: Mapping[str, Any], vt: _ViolationTracker) -> None:
        op, outcome, client = str(rec["op"]), str(rec["outcome"]), str(rec["client"])
        value = rec.get("value")
        if outcome != OUTCOME_OK:
            return

        if op == "acquire" and value is not None:
            if not _is_int(value):
                raise BadHistoryError(f"lock_fencing acquire token must be int, got {value!r}")
            if value in self.granted_tokens:
                vt.add("lock_duplicate_token", f"token {value} granted twice", rec)
            else:
                self.granted_tokens[value] = client
            prev = self.client_max_token.get(client)
            if prev is not None and value <= prev:
                vt.add(
                    "lock_token_non_monotonic",
                    f"{client!r} acquired token {value} after seeing token {prev}",
                    rec,
                )
            self._bump_client_token(client, value)
        elif op == "reg_cas":
            if not isinstance(value, dict):
                raise BadHistoryError(f"lock_fencing reg_cas value must be dict, got {value!r}")
            if value.get("swapped"):
                raw_ver, raw_tok = value.get("new_version"), value.get("token")
                if not _is_int(raw_ver) or not _is_int(raw_tok):
                    raise BadHistoryError(f"lock_fencing reg_cas new_version/token must be int, got {value!r}")
                ver, tok = int(raw_ver), int(raw_tok)
                if ver in self.accepted_by_ver:
                    vt.add("lock_duplicate_register_version", f"register v{ver} claimed twice", rec)
                else:
                    self.accepted_by_ver[ver] = (tok, dict(rec))
                prev_obs = self.observed_by_ver.get(ver)
                if prev_obs is not None and prev_obs[0] != tok:
                    vt.add("lock_register_inconsistent_version", f"v{ver} tokens {prev_obs[0]} vs {tok}", rec)
                else:
                    self.observed_by_ver[ver] = (tok, dict(rec))
                self._bump_client_token(client, tok)
            elif _is_int(value.get("token")):
                self._bump_client_token(client, int(value["token"]))
        elif op == "reg_read" and value is not None:
            if not isinstance(value, dict):
                raise BadHistoryError(f"lock_fencing reg_read value must be dict, got {value!r}")
            raw_ver, raw_tok = value.get("version"), value.get("token")
            if not _is_int(raw_ver) or not _is_int(raw_tok):
                raise BadHistoryError(f"lock_fencing reg_read version/token must be int, got {value!r}")
            ver, tok = int(raw_ver), int(raw_tok)
            prev_obs = self.observed_by_ver.get(ver)
            if prev_obs is not None and prev_obs[0] != tok:
                vt.add("lock_register_inconsistent_version", f"v{ver} read tokens {prev_obs[0]} vs {tok}", rec)
            else:
                self.observed_by_ver[ver] = (tok, dict(rec))
            self._bump_client_token(client, tok)
        elif op == "reg_refused":
            self.stale_writes_refused += 1
            if isinstance(value, dict):
                if _is_int(value.get("token")):
                    self.takeover_tokens.add((client, int(value["token"])))
                    self._bump_client_token(client, int(value["token"]))
                if _is_int(value.get("register_token")):
                    self._bump_client_token(client, int(value["register_token"]))
        elif op == "check":
            if isinstance(value, dict):
                valid = value.get("valid")
                tok = value.get("token")
                if valid is False:
                    self.checks_expired += 1
                    if _is_int(tok):
                        self.takeover_tokens.add((client, int(tok)))
                elif valid is True and _is_int(tok):
                    max_seen = self.client_max_token.get(client)
                    if max_seen is not None and int(tok) < max_seen:
                        vt.add(
                            "lock_stale_check_valid",
                            f"{client!r} check returned valid=True for stale token {tok} < {max_seen}",
                            rec,
                        )

    def finalize(self, vt: _ViolationTracker) -> None:
        for mapping, skip_if_both_accepted in ((self.accepted_by_ver, False), (self.observed_by_ver, True)):
            prev_tok: int | None = None
            prev_ver: int | None = None
            for ver in sorted(mapping):
                tok, rec = mapping[ver]
                if prev_tok is not None and tok <= prev_tok:
                    if not (skip_if_both_accepted and ver in self.accepted_by_ver and prev_ver in self.accepted_by_ver):
                        vt.add(
                            "lock_stale_token_accepted",
                            f"register v{ver} token {tok} <= v{prev_ver} token {prev_tok}",
                            rec,
                        )
                prev_tok, prev_ver = tok, ver

    def metrics_dict(self) -> dict[str, int]:
        return {
            "tokens_granted": len(self.granted_tokens),
            "register_writes_accepted": len(self.accepted_by_ver),
            "stale_writes_refused": self.stale_writes_refused,
            "lock_checks_expired": self.checks_expired,
            "lock_takeovers": len(self.takeover_tokens),
        }


class _FutureTracker:
    def __init__(self) -> None:
        self.resolves: dict[str, list[Mapping[str, Any]]] = defaultdict(list)
        self.resolve_starts: dict[tuple[str, int], tuple[int, int]] = {}
        self.observed: dict[str, set[str]] = defaultdict(set)
        self.acknowledged: dict[str, Mapping[str, Any]] = {}
        self.candidates: dict[tuple[str, str], list[Mapping[str, Any]]] = {}
        self.clock_domains: dict[str, str | None] = {}
        self.resolved_before_final: set[str] = set()
        self.final_reads: set[tuple[str, str]] = set()
        self.pending_polls: list[tuple[Mapping[str, Any], tuple[int, int]]] = []
        self.first_resolved: dict[tuple[str, str], dict[int, tuple[int, int]]] = defaultdict(dict)
        self.first_timeout: dict[tuple[str, str], tuple[int, int]] = {}
        self.fanout: dict[str, int] = {}
        self.counts: dict[int, dict[str, int]] = {}
        self.latencies: dict[int, dict[str, array]] = defaultdict(dict)

    def observe(self, rec: Mapping[str, Any], vt: _ViolationTracker) -> None:
        key, op, outcome, value = rec["key"], rec["op"], rec["outcome"], rec["value"]
        count = rec["meta"].get("waiter_count")
        if not isinstance(key, str) or not key or not _is_int(count) or count < 1:
            raise BadHistoryError("future_wakeup requires a round key and positive meta.waiter_count")
        if self.fanout.setdefault(key, count) != count:
            raise BadHistoryError(f"inconsistent waiter_count for {key!r}")
        counts = self.counts.setdefault(count, dict(successful_wakeups=0, timeouts=0, errors=0, late_wakes=0))
        client = rec["client"]
        domain = rec["meta"].get("clock_domain")
        if rec.get("conflicting_clock_domains") or (
            isinstance(domain, str) and domain and self.clock_domains.setdefault(client, domain) != domain
        ):
            self.clock_domains[client] = None
        if op == "create":
            return
        if op not in ("resolve", "wait", "final_read"):
            raise BadHistoryError(f"unexpected future_wakeup operation {op!r}")
        if op == "resolve" or (outcome == OUTCOME_OK and value is not None):
            if not isinstance(value, str) or len(value) % 2 or any(c not in "0123456789abcdef" for c in value):
                raise BadHistoryError(f"future_wakeup {op} requires lowercase hex bytes")
        if op == "resolve":
            if outcome != OUTCOME_REJECTED:
                self.resolves[key].append(rec)
        elif op == "final_read":
            ck = (client, key)
            if ck in self.final_reads:
                raise BadHistoryError(f"duplicate final_read by {client!r} for {key!r}")
            self.final_reads.add(ck)
        elif op == "wait":
            if rec["end_ns"] is not None:
                self.latencies[count].setdefault("wait_duration_ms", array("Q")).append(
                    rec["end_ns"] - rec["start_ns"]
                )
            if outcome != OUTCOME_OK:
                counts["errors"] += 1
            elif value is None:
                counts["timeouts"] += 1
                ck = (rec["client"], key)
                end = (rec["end_ns"], rec["seq"])
                self.first_timeout[ck] = min(self.first_timeout.get(ck, end), end)
        if op in ("wait", "final_read") and outcome == OUTCOME_OK and value is not None:
            self.observed[key].add(value)

    def prepare_reads(self, vt: _ViolationTracker) -> None:
        for key, resolves in self.resolves.items():
            acks = [rec for rec in resolves if rec["outcome"] == OUTCOME_OK]
            for rec in acks[1:]:
                vt.add("future_double_resolve", f"two acknowledged resolves for {key!r}", rec)
            if acks:
                self.resolved_before_final.add(key)
            candidates = acks or resolves
            if len(acks) == 1:
                self.acknowledged[key] = acks[0]
            values = {rec["value"] for rec in candidates}
            matching = values & self.observed[key]
            # With conflicting candidate deliveries, no observation can be chosen as the winner.
            if len(matching) == 1 and (not acks or len(values) == 1):
                value = matching.pop()
                self.candidates[key, value] = [rec for rec in candidates if rec["value"] == value]

    def observe_pass2(self, rec: dict[str, Any], vt: _ViolationTracker) -> None:
        start_record, end_record = rec.pop("record_positions")
        op, key, value = rec["op"], rec["key"], rec["value"]
        client = rec["client"]
        ck = (client, key)
        if op == "resolve":
            self._record_local_resolution(ck, rec["end_ns"], end_record)
            return
        if op not in ("wait", "final_read"):
            return
        count = self.fanout[key]
        counts = self.counts[count]
        if value is None:
            if op == "final_read" or rec["meta"].get("timeout_s") == 0:
                self.pending_polls.append((rec, start_record))
            return
        if not any(self._can_explain(write, rec, end_record) for write in self.candidates.get((key, value), ())):
            vt.add("future_wrong_value", f"{key!r} has no consistent resolve for the returned bytes", rec)
            if op == "wait":
                counts["errors"] += 1
            return
        self._record_local_resolution(ck, rec["end_ns"], end_record)
        if op == "final_read":
            prior = self.first_timeout.get(ck)
            if prior is not None and prior < (rec["start_ns"], rec["seq"]):
                counts["late_wakes"] += 1
            return
        counts["successful_wakeups"] += 1
        self.resolved_before_final.add(key)
        candidate = self.acknowledged.get(key)
        if candidate is not None:
            domain = rec["meta"].get("clock_domain")
            if (domain and domain == candidate["meta"].get("clock_domain")
                    and self.clock_domains.get(client) == domain == self.clock_domains.get(candidate["client"])):
                elapsed = rec["end_ns"] - candidate["start_ns"]
                if elapsed >= 0:
                    self.latencies[count].setdefault("resolve_to_wake_ms", array("Q")).append(elapsed)

    def _can_explain(self, write: Mapping[str, Any], read: Mapping[str, Any], end_record: tuple[int, int]) -> bool:
        client = read["client"]
        if write["client"] != client:
            return True
        if self.clock_domains.get(client, "") is not None:
            return write["start_ns"] <= read["end_ns"]
        stream, position = self.resolve_starts[client, write["seq"]]
        return stream != end_record[0] or position < end_record[1]

    def _record_local_resolution(self, ck: tuple[str, str], end_ns: int, end_record: tuple[int, int]) -> None:
        stream, position = end_record
        earliest = self.first_resolved[ck]
        end = (end_ns, position)
        # Pass 2 visits completions in record order, after pass 1 has reconciled every clock.
        first = earliest.setdefault(stream, end)
        if self.clock_domains.get(ck[0], "") is not None and end < first:
            earliest[stream] = end

    def finalize(self, vt: _ViolationTracker) -> None:
        for rec, (stream, position) in self.pending_polls:
            key, client = rec["key"], rec["client"]
            if rec["op"] == "final_read":
                # All primary waits and the resolver finish before the driver's final-read barrier.
                resolved = key in self.resolved_before_final
            else:
                earliest = self.first_resolved[client, key]
                if self.clock_domains.get(client, "") is None:
                    end_record = earliest.get(stream)
                    resolved = end_record is not None and end_record[1] < position
                else:
                    start = rec["start_ns"]
                    resolved = any(
                        end < start or (end == start and source == stream and end_position < position)
                        for source, (end, end_position) in earliest.items()
                    )
            if resolved:
                vt.add("future_missed_wake", f"{key!r} was resolved before {rec['op']}", rec)

    def metrics_dict(self) -> dict[str, Any]:
        by_count = {}
        for count, counts in sorted(self.counts.items()):
            samples = _summarize_latencies(self.latencies[count])
            row = {**counts, "wait_duration_ms": samples.get("wait_duration_ms"),
                   "resolve_to_wake_ms": samples.get("resolve_to_wake_ms")}
            if row["resolve_to_wake_ms"] is None:
                row["resolve_to_wake_reason"] = (
                    "no successful wait paired with an acknowledged resolve on a shared monotonic clock"
                )
            by_count[str(count)] = row
        return {"by_waiter_count": by_count}


class _RingTracker:
    """Invariant tracker for `ring_fanout`."""

    def __init__(self) -> None:
        self.acked_appends: dict[int, str] = {}
        self.ambig_appends: set[str] = set()
        self.appender_last_seq: dict[str, int] = {}
        self.readers: set[str] = set()
        self.reader_last_op_seq: dict[str, int] = {}
        self.reader_drained: dict[str, bool] = {}

        self.prev_seq: dict[str, int] = {}
        self.high_seq: dict[str, int] = {}
        self.expected_after_seek: dict[str, int | None] = {}
        self.last_seek: dict[str, int] = {}
        self.lag_earliest: dict[str, int] = {}
        self.server_ambiguous_budget: dict[str, int] = {}
        self.server_ambiguous_unbounded: set[str] = set()
        self.seen_ambig_seq: dict[int, str] = {}
        self.seen_ambig_item_seq: dict[str, int] = {}
        self.lag_events = 0
        self.entries_read = 0
        self.ring_redelivered = 0

    @staticmethod
    def _reader_name(rec: Mapping[str, Any]) -> str:
        key = rec.get("key")
        return str(key) if key is not None else str(rec["client"])

    def observe(self, rec: Mapping[str, Any], vt: _ViolationTracker) -> None:
        op, outcome, client = str(rec["op"]), str(rec["outcome"]), str(rec["client"])
        key, value = rec.get("key"), rec.get("value")
        if op == "append":
            item_id = str(key)
            if outcome == OUTCOME_OK:
                if not _is_int(value):
                    raise BadHistoryError(f"ring_fanout append ok value must be int, got {value!r}")
                if value in self.acked_appends:
                    vt.add("ring_duplicate_append_seq", f"ring seq {value} assigned twice", rec)
                else:
                    self.acked_appends[value] = item_id
                prev_app = self.appender_last_seq.get(client)
                if prev_app is not None and value <= prev_app:
                    vt.add(
                        "ring_append_not_monotonic",
                        f"{client!r} append seq {value} <= previous {prev_app}",
                        rec,
                    )
                self.appender_last_seq[client] = value
            elif outcome == OUTCOME_AMBIGUOUS:
                self.ambig_appends.add(item_id)
        elif op in ("read", "seek_earliest"):
            reader = self._reader_name(rec)
            self.readers.add(reader)
            meta = rec.get("meta") or {}
            op_seq = int(rec["seq"])
            if op_seq >= self.reader_last_op_seq.get(reader, -1):
                self.reader_last_op_seq[reader] = op_seq
                self.reader_drained[reader] = (
                    op == "read"
                    and outcome == OUTCOME_OK
                    and rec.get("end_ns") is not None
                    and meta.get("drain") is True
                    and isinstance(value, list)
                    and len(value) == 0
                )
            if op == "read":
                raw_max = meta.get("max_items")
                if raw_max is not None and (not _is_int(raw_max) or raw_max < 0):
                    raise BadHistoryError(f"ring max_items must be non-negative int, got {raw_max!r}")
                if outcome == OUTCOME_AMBIGUOUS and meta.get("cursor_mode") == "server":
                    if raw_max is None or raw_max == 0:
                        self.server_ambiguous_unbounded.add(reader)
                    else:
                        self.server_ambiguous_budget[reader] = (
                            self.server_ambiguous_budget.get(reader, 0) + int(raw_max)
                        )

    def observe_pass2(self, rec: Mapping[str, Any], vt: _ViolationTracker) -> None:
        op = str(rec["op"])
        if op == "seek_earliest":
            reader, val = self._reader_name(rec), rec.get("value")
            if not _is_int(val):
                raise BadHistoryError(f"ring_fanout seek_earliest value must be int, got {val!r}")
            seek_pos = int(val)
            prev_seek = self.last_seek.get(reader)
            if prev_seek is not None and seek_pos < prev_seek:
                vt.add(
                    "ring_seek_regression",
                    f"{reader!r} seek_earliest returned {seek_pos} after {prev_seek}",
                    rec,
                )
            self.last_seek[reader] = seek_pos if prev_seek is None else max(prev_seek, seek_pos)
            self.expected_after_seek[reader] = seek_pos
            return
        if op != "read":
            return

        reader, val = self._reader_name(rec), rec.get("value")
        cursor_mode = str((rec.get("meta") or {}).get("cursor_mode", "client"))
        if isinstance(val, dict) and val.get("lagged"):
            self.expected_after_seek[reader] = None
            self.lag_events += 1
            earliest = val.get("earliest_seq")
            if _is_int(earliest):
                self.lag_earliest[reader] = max(self.lag_earliest.get(reader, earliest), earliest)
            return
        if not isinstance(val, list):
            raise BadHistoryError(f"ring_fanout read value must be list or lagged dict, got {val!r}")
        if not val:
            return

        batch_prev: int | None = None
        for pair in val:
            if not isinstance(pair, list) or len(pair) != 2 or not _is_int(pair[0]):
                raise BadHistoryError(f"ring read entry must be [int, id], got {pair!r}")
            seq, item_id = int(pair[0]), str(pair[1])
            self.entries_read += 1

            if batch_prev is not None:
                if seq <= batch_prev:
                    vt.add("ring_seq_not_increasing", f"{reader!r} saw {seq} after {batch_prev}", rec)
                elif seq > batch_prev + 1:
                    vt.add("ring_seq_gap", f"{reader!r} in-batch gap {batch_prev} -> {seq}", rec)
            else:
                max_seek = self.last_seek.get(reader)
                seek_cur = self.expected_after_seek.get(reader)
                if max_seek is not None and seq < max_seek:
                    vt.add(
                        "ring_seq_not_increasing",
                        f"{reader!r} saw {seq} before seek_earliest cursor {max_seek}",
                        rec,
                    )
                elif seek_cur is not None:
                    if cursor_mode != "server" and seq > seek_cur:
                        vt.add(
                            "ring_seq_gap",
                            f"{reader!r} gap after seek_earliest {seek_cur} -> {seq}",
                            rec,
                        )
                else:
                    prev = self.prev_seq.get(reader)
                    if prev is not None and cursor_mode != "server":
                        if seq <= prev:
                            vt.add("ring_seq_not_increasing", f"{reader!r} saw {seq} after {prev}", rec)
                        elif seq > prev + 1:
                            vt.add("ring_seq_gap", f"{reader!r} gap {prev} -> {seq} without lag", rec)

            high = self.high_seq.get(reader)
            if cursor_mode == "server" and high is not None and seq <= high:
                self.ring_redelivered += 1
            self.high_seq[reader] = seq if high is None else max(high, seq)
            batch_prev = seq
            self.prev_seq[reader] = seq

            if seq in self.acked_appends:
                if self.acked_appends[seq] != item_id:
                    vt.add(
                        "ring_payload_mismatch",
                        f"seq {seq} expected {self.acked_appends[seq]!r}, got {item_id!r}",
                        rec,
                    )
            elif item_id not in self.ambig_appends:
                vt.add("ring_phantom_item", f"{reader!r} read seq {seq} {item_id!r} never appended", rec)
            else:
                seen_id = self.seen_ambig_seq.get(seq)
                if seen_id is not None and seen_id != item_id:
                    vt.add("ring_payload_mismatch", f"ambiguous seq {seq} {seen_id!r} vs {item_id!r}", rec)
                else:
                    self.seen_ambig_seq[seq] = item_id
                seen_seq = self.seen_ambig_item_seq.get(item_id)
                if seen_seq is not None and seen_seq != seq:
                    vt.add(
                        "ring_duplicate_ambiguous_append",
                        f"ambiguous append {item_id!r} appeared at seq {seen_seq} and {seq}",
                        rec,
                    )
                else:
                    self.seen_ambig_item_seq[item_id] = seq

        self.expected_after_seek[reader] = None

    def finalize(self, vt: _ViolationTracker) -> None:
        if not self.acked_appends:
            return
        min_acked = min(self.acked_appends)
        max_acked = max(self.acked_appends)
        for reader in sorted(self.readers):
            if not self.reader_drained.get(reader, False) or reader in self.server_ambiguous_unbounded:
                continue
            high = self.high_seq.get(reader)
            budget = self.server_ambiguous_budget.get(reader, 0)
            if budget == 0:
                if high is None or high < max_acked:
                    vt.add(
                        "ring_dropped_append",
                        f"reader {reader!r} drained at high_seq={high!r}, below highest acked seq {max_acked}",
                        {"reader": reader, "high_seq": high, "max_acked_seq": max_acked},
                    )
            else:
                floors = [
                    f
                    for f in (
                        None if high is None else high + 1,
                        self.last_seek.get(reader),
                        self.lag_earliest.get(reader),
                    )
                    if f is not None
                ]
                next_unread = max(floors, default=min_acked)
                short_by = max_acked - next_unread + 1
                if short_by > budget:
                    vt.add(
                        "ring_dropped_append",
                        f"reader {reader!r} drained at high_seq={high!r} (next_unread={next_unread}), "
                        f"short of highest acked seq {max_acked} by {short_by} > ambiguous budget {budget}",
                        {
                            "reader": reader,
                            "high_seq": high,
                            "next_unread": next_unread,
                            "max_acked_seq": max_acked,
                            "short_by": short_by,
                            "ambiguous_budget": budget,
                        },
                    )

    def metrics_dict(self) -> dict[str, int]:
        return {
            "acked_appends": len(self.acked_appends),
            "ambiguous_appends": len(self.ambig_appends),
            "entries_read": self.entries_read,
            "lag_events": self.lag_events,
            "ring_redelivered": self.ring_redelivered,
        }


# ---------------------------------------------------------------------------
# Streaming History Pairing & Orchestration
# ---------------------------------------------------------------------------


def _iter_raw_records(
    sources: Sequence[str | Path] | Iterable[Mapping[str, Any]], *, is_records: bool
) -> Iterator[tuple[int, Mapping[str, Any]]]:
    if is_records:
        for idx, rec in enumerate(sources):  # type: ignore[union-attr]
            if not isinstance(rec, Mapping):
                raise BadHistoryError(f"record #{idx} must be a mapping")
            _validate_record(dict(rec), f"record #{idx}")
            yield 0, rec
        return
    for stream, path in enumerate(sources):
        for rec in iter_history_file(path):  # type: ignore[arg-type]
            yield stream, rec


def _iter_resolved_ops(
    sources: Any, *, is_records: bool, locate_futures: bool = False,
    resolve_starts: dict[tuple[str, int], tuple[int, int]] | None = None,
) -> Iterator[tuple[str, dict[str, Any]]]:
    """Stream `('meta', rec)` and resolved `('op', rec)` from `start`/`end` records."""
    pending: dict[tuple[str, str, int], dict[str, Any]] = {}
    completed: set[tuple[str, str, int]] = set()
    for position, (stream, raw) in enumerate(_iter_raw_records(sources, is_records=is_records)):
        rtype = raw.get("type")
        if rtype == "meta":
            yield "meta", dict(raw)
        elif rtype == "start":
            op_id = (str(raw["workload"]), str(raw["client"]), int(raw["seq"]))
            if op_id in pending or op_id in completed:
                raise BadHistoryError(f"duplicate start record for {op_id}")
            pending[op_id] = dict(raw)
            if resolve_starts is not None and op_id[0] == WORKLOAD_FUTURE_WAKEUP and raw["op"] == "resolve":
                resolve_starts[op_id[1], op_id[2]] = (stream, position)
            if locate_futures and op_id[0] == WORKLOAD_FUTURE_WAKEUP:
                pending[op_id]["start_record"] = (stream, position)
        elif rtype == "end":
            op_id = (str(raw["workload"]), str(raw["client"]), int(raw["seq"]))
            start = pending.pop(op_id, None)
            if start is None:
                raise BadHistoryError(f"end record without matching start for {op_id}")
            completed.add(op_id)
            start_ns, end_ns = int(start["start_ns"]), int(raw["end_ns"])
            if end_ns < start_ns:
                raise BadHistoryError(f"end_ns < start_ns for {op_id} ({end_ns} < {start_ns})")
            start_meta, end_meta = start.get("meta") or {}, raw.get("meta") or {}
            rec = {
                "workload": start["workload"],
                "client": start["client"],
                "seq": start["seq"],
                "op": start["op"],
                "key": raw["key"] if ("key" in raw and raw["key"] is not None) else start.get("key"),
                "value": raw["value"] if "value" in raw else start.get("value"),
                "outcome": raw["outcome"],
                "start_ns": start_ns,
                "end_ns": end_ns,
                "intended_ns": start.get("intended_ns"),
                "after_mark": bool(raw.get("after_mark", False)),
            }
            if op_id[0] == WORKLOAD_FUTURE_WAKEUP and "clock_domain" in end_meta:
                domains = {name for name in (start_meta.get("clock_domain"), end_meta.get("clock_domain"))
                           if isinstance(name, str) and name}
                if len(domains) == 2:
                    rec["conflicting_clock_domains"] = True
                elif domains:
                    # An empty end declaration cannot erase the operation's clock.
                    end_meta = {**end_meta, "clock_domain": domains.pop()}
            rec["meta"] = {**start_meta, **end_meta}
            if locate_futures and op_id[0] == WORKLOAD_FUTURE_WAKEUP:
                rec["record_positions"] = (start["start_record"], (stream, position))
            yield "op", rec

    for start in pending.values():
        meta = {**(start.get("meta") or {}), "incomplete": True}
        yield "op", {
            "workload": start["workload"],
            "client": start["client"],
            "seq": start["seq"],
            "op": start["op"],
            "key": start.get("key"),
            "value": start.get("value"),
            "outcome": OUTCOME_AMBIGUOUS,
            "start_ns": int(start["start_ns"]),
            "end_ns": None,
            "intended_ns": start.get("intended_ns"),
            "after_mark": False,
            "meta": meta,
        }


def check_history_records(
    records: Sequence[Mapping[str, Any]], *, default_labels: Mapping[str, str] | None = None
) -> dict[str, Any]:
    return _check_impl(records, is_records=True, default_labels=default_labels)


def check_history_files(
    paths: Sequence[str | Path], *, default_labels: Mapping[str, str] | None = None
) -> dict[str, Any]:
    if not paths:
        raise BadHistoryError("at least one history file path is required")
    return _check_impl(paths, is_records=False, default_labels=default_labels)


def _check_impl(
    sources: Any, *, is_records: bool, default_labels: Mapping[str, str] | None
) -> dict[str, Any]:
    stats_by_wl: dict[str, _WorkloadStats] = {}
    violations_by_wl: dict[str, _ViolationTracker] = defaultdict(_ViolationTracker)
    global_labels: dict[str, str] = dict(default_labels or {})
    global_adapter = ""

    def get_stats(wl: str) -> _WorkloadStats:
        st = stats_by_wl.get(wl)
        if st is None:
            st = _WorkloadStats()
            st.labels.update(global_labels)
            st.adapter = global_adapter
            stats_by_wl[wl] = st
        return st

    trackers: dict[str, Any] = {
        WORKLOAD_DICT_RW: _DictTracker(),
        WORKLOAD_DICT_HOT: _DictHotTracker(),
        WORKLOAD_QUEUE_MPMC: _QueueTracker(),
        WORKLOAD_QUEUE_REVISIONS: _QueueRevisionsTracker(),
        WORKLOAD_COUNTER_CONTEND: _CounterTracker(),
        WORKLOAD_LOCK_FENCING: _LockTracker(),
        WORKLOAD_RING_FANOUT: _RingTracker(),
        WORKLOAD_FUTURE_WAKEUP: _FutureTracker(),
    }

    # Pass 1: metadata, counts, latencies, writes, single-pass checks
    total_records = 0
    for kind, rec in _iter_resolved_ops(sources, is_records=is_records,
                                        resolve_starts=trackers[WORKLOAD_FUTURE_WAKEUP].resolve_starts):
        if kind == "meta":
            wl = str(rec.get("workload", ""))
            adapter_name = str(rec.get("adapter", ""))
            labels = {str(k): str(v) for k, v in (rec.get("labels") or {}).items()}
            if wl:
                st = get_stats(wl)
                st.labels.update(labels)
                if adapter_name:
                    st.adapter = adapter_name
            else:
                global_labels.update(labels)
                if adapter_name:
                    global_adapter = adapter_name
                for st in stats_by_wl.values():
                    for k, v in labels.items():
                        st.labels.setdefault(k, v)
                    if adapter_name and not st.adapter:
                        st.adapter = adapter_name
            continue

        total_records += 1
        wl = str(rec["workload"])
        get_stats(wl).observe_op(rec)
        tracker = trackers.get(wl)
        if tracker is not None:
            tracker.observe(rec, violations_by_wl[wl])

    if total_records == 0:
        raise BadHistoryError("history contained zero operation records")

    if WORKLOAD_DICT_RW in stats_by_wl:
        trackers[WORKLOAD_DICT_RW].configure(stats_by_wl[WORKLOAD_DICT_RW].labels)
    if WORKLOAD_DICT_HOT in stats_by_wl:
        trackers[WORKLOAD_DICT_HOT].configure(stats_by_wl[WORKLOAD_DICT_HOT].labels)

    if WORKLOAD_FUTURE_WAKEUP in stats_by_wl:
        trackers[WORKLOAD_FUTURE_WAKEUP].prepare_reads(violations_by_wl[WORKLOAD_FUTURE_WAKEUP])

    # Pass 2: validate reads/returns against full Pass 1 state
    pass2_wls = {
        wl
        for wl in (WORKLOAD_DICT_RW, WORKLOAD_DICT_HOT, WORKLOAD_COUNTER_CONTEND, WORKLOAD_RING_FANOUT, WORKLOAD_FUTURE_WAKEUP)
        if wl in stats_by_wl
    }
    if pass2_wls:
        for kind, rec in _iter_resolved_ops(sources, is_records=is_records, locate_futures=True):
            if kind != "op":
                continue
            wl = str(rec["workload"])
            if wl not in pass2_wls:
                continue
            if rec["outcome"] == OUTCOME_OK or (
                wl == WORKLOAD_DICT_HOT and rec["outcome"] == OUTCOME_AMBIGUOUS
            ):
                trackers[wl].observe_pass2(rec, violations_by_wl[wl])

    # Post-pass final invariant checks
    for wl in stats_by_wl:
        tracker = trackers.get(wl)
        if tracker is not None:
            tracker.finalize(violations_by_wl[wl])

    # Build JSON summary
    workloads_out: dict[str, Any] = {}
    total_violations = 0
    for wl in sorted(stats_by_wl):
        st, vt = stats_by_wl[wl], violations_by_wl[wl]
        total_violations += vt.total
        dur_s = st.duration_s()
        ok_ops = st.outcomes.get(OUTCOME_OK, 0)
        tracker = trackers.get(wl)
        metrics = tracker.metrics_dict() if tracker is not None else {}

        entry: dict[str, Any] = {
            "adapter": st.adapter,
            "labels": dict(st.labels),
            "outcomes": dict(st.outcomes),
            "ok_before_mark": st.ok_before_mark,
            "ok_after_mark": st.ok_after_mark,
            "ops_by_type": {k: dict(v) for k, v in sorted(st.by_op.items())},
            "duration_s": round(dur_s, 4),
            "throughput_ops_s": round(ok_ops / dur_s, 2) if dur_s > 0.0 else 0.0,
            "latency_ms": _summarize_latencies(st.latencies_ns),
            "metrics": metrics,
            "violation_count": vt.total,
            "violations": vt.to_list(),
        }
        if st.intended_latencies_ns:
            entry["intended_latency_ms"] = _summarize_latencies(st.intended_latencies_ns)
        workloads_out[wl] = entry

    return {
        "ok": total_violations == 0,
        "total_violations": total_violations,
        "total_records": total_records,
        "workloads": workloads_out,
    }
