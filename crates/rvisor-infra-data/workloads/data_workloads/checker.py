"""Correctness checker over crash-safe JSONL operation histories.

Streams one or more JSONL history files in two passes, pairs `start` and `end`
records by `(workload, client, seq)`, treats any unmatched `start` record as
`ambiguous`, verifies per-workload invariants without comparing timestamps across
clients, and emits a JSON summary with counts, violations, and p50/p95/p99 latencies
(both from actual `start_ns` and from `intended_ns` when present).
"""

from __future__ import annotations

from array import array
from collections import defaultdict
from pathlib import Path
from typing import Any, Iterable, Iterator, Mapping, Sequence

from .history import (
    BadHistoryError,
    OUTCOME_AMBIGUOUS,
    OUTCOME_OK,
    OUTCOME_REJECTED,
    _validate_record,
    iter_history_file,
)
from .workloads import (
    WORKLOAD_COUNTER_CONTEND,
    WORKLOAD_DICT_RW,
    WORKLOAD_LOCK_FENCING,
    WORKLOAD_QUEUE_MPMC,
    WORKLOAD_QUEUE_REVISIONS,
    WORKLOAD_RING_FANOUT,
)

MAX_EXAMPLES_PER_VIOLATION = 5
LINEARIZABLE_CONSISTENCY_LABELS: frozenset[str] = frozenset({"linearizable", "strong", "serializable"})


def is_linearizable_reads(labels: Mapping[str, str]) -> bool:
    return str(labels.get("consistency", "")).strip().lower() in LINEARIZABLE_CONSISTENCY_LABELS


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


class _QueueTracker:
    """Per-queue invariant state shared by `queue_mpmc` and `queue_revisions`."""

    def __init__(self) -> None:
        self.acked_puts: set[str] = set()
        self.ambig_puts: set[str] = set()
        self.delivered_count: dict[str, int] = defaultdict(int)
        self.delivered_examples: dict[str, dict[str, Any]] = {}
        self.ambig_get_known: set[str] = set()
        self.ambig_get_unknown_budget = 0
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
                    self.ambig_get_unknown_budget += int(meta.get("max_items", 1))
                else:
                    self.ambig_get_known.update(str(x) for x in claimed)

    def finalize(self, vt: _ViolationTracker, *, label: str = "", check_phantoms: bool = True) -> None:
        all_puts = self.acked_puts | self.ambig_puts
        if check_phantoms:
            for iid in self.delivered_count:
                if iid not in all_puts:
                    vt.add("queue_phantom_delivery", f"item {iid!r} was never put{label}", self.delivered_examples.get(iid))
        missing = [iid for iid in self.acked_puts if self.delivered_count.get(iid, 0) == 0 and iid not in self.ambig_get_known]
        if len(missing) > self.ambig_get_unknown_budget:
            for iid in sorted(missing)[: len(missing) - self.ambig_get_unknown_budget]:
                vt.add("queue_dropped_item", f"acked put {iid!r} never delivered{label}", {"item_id": iid})

    def metrics_dict(self) -> dict[str, int]:
        return {
            "acked_puts": len(self.acked_puts),
            "ambiguous_puts": len(self.ambig_puts),
            "unique_delivered": len(self.delivered_count),
            "order_inversions": self.order_inversions,
        }


def _iter_raw_records(
    sources: Sequence[str | Path] | Iterable[Mapping[str, Any]], *, is_records: bool
) -> Iterator[Mapping[str, Any]]:
    if is_records:
        for idx, rec in enumerate(sources):  # type: ignore[union-attr]
            if not isinstance(rec, Mapping):
                raise BadHistoryError(f"record #{idx} must be a mapping")
            _validate_record(dict(rec), f"record #{idx}")
            yield rec
        return
    for path in sources:  # type: ignore[union-attr]
        yield from iter_history_file(path)  # type: ignore[arg-type]


def _iter_resolved_ops(sources: Any, *, is_records: bool) -> Iterator[tuple[str, dict[str, Any]]]:
    """Stream `('meta', rec)` and resolved `('op', rec)` from `start`/`end` records."""
    pending: dict[tuple[str, str, int], dict[str, Any]] = {}
    for raw in _iter_raw_records(sources, is_records=is_records):
        rtype = raw.get("type")
        if rtype == "meta":
            yield "meta", dict(raw)
        elif rtype == "start":
            op_id = (str(raw["workload"]), str(raw["client"]), int(raw["seq"]))
            if op_id in pending:
                raise BadHistoryError(f"duplicate start record for {op_id}")
            pending[op_id] = dict(raw)
        elif rtype == "end":
            op_id = (str(raw["workload"]), str(raw["client"]), int(raw["seq"]))
            start = pending.pop(op_id, None)
            if start is None:
                raise BadHistoryError(f"end record without matching start for {op_id}")
            start_ns, end_ns = int(start["start_ns"]), int(raw["end_ns"])
            if end_ns < start_ns:
                raise BadHistoryError(f"end_ns < start_ns for {op_id} ({end_ns} < {start_ns})")
            meta = {**(start.get("meta") or {}), **(raw.get("meta") or {})}
            yield "op", {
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
                "meta": meta,
            }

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

    # Per-workload Pass 1 state
    dict_valid_versions: dict[str, set[int]] = defaultdict(set)
    dict_last_acked: dict[str, int] = {}
    dict_ambig_versions: dict[str, set[int]] = defaultdict(set)
    dict_final_reads: list[tuple[str, int | None, dict[str, Any]]] = []

    q_tracker = _QueueTracker()
    qrev_trackers: dict[str, _QueueTracker] = defaultdict(_QueueTracker)
    qrev_put_queue: dict[str, str] = {}
    qrev_global_delivered: dict[str, int] = defaultdict(int)
    qrev_delivered_from: list[tuple[str, str, dict[str, Any]]] = []

    ctr_seen_add_vals: set[int] = set()
    ctr_acked_sum = ctr_ambig_pos_sum = ctr_ambig_neg_sum = 0
    ctr_final_reads: list[tuple[int, dict[str, Any]]] = []

    lock_granted_tokens: dict[int, str] = {}
    lock_accepted_by_ver: dict[int, tuple[int, dict[str, Any]]] = {}
    lock_observed_by_ver: dict[int, tuple[int, dict[str, Any]]] = {}
    lock_stale_writes_refused = lock_checks_expired = 0
    lock_takeover_tokens: set[tuple[str, int]] = set()

    ring_acked_appends: dict[int, str] = {}
    ring_ambig_appends: set[str] = set()

    # Pass 1: metadata, counts, latencies, writes, single-pass checks
    total_records = 0
    for kind, rec in _iter_resolved_ops(sources, is_records=is_records):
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
        wl, op, outcome, client = str(rec["workload"]), str(rec["op"]), str(rec["outcome"]), str(rec["client"])
        key, value, meta = rec.get("key"), rec.get("value"), rec.get("meta") or {}
        get_stats(wl).observe_op(rec)

        if wl == WORKLOAD_DICT_RW:
            if op == "put":
                k = str(key)
                if not isinstance(value, int):
                    raise BadHistoryError(f"dict_rw put value must be int, got {value!r}")
                if outcome == OUTCOME_OK:
                    dict_valid_versions[k].add(value)
                    if k not in dict_last_acked or value > dict_last_acked[k]:
                        dict_last_acked[k] = value
                elif outcome == OUTCOME_AMBIGUOUS:
                    dict_valid_versions[k].add(value)
                    dict_ambig_versions[k].add(value)
            elif op == "final_get" and outcome == OUTCOME_OK:
                if value is not None and not isinstance(value, int):
                    raise BadHistoryError(f"dict_rw final_get value must be int or None, got {value!r}")
                dict_final_reads.append((str(key), value, dict(rec)))

        elif wl == WORKLOAD_QUEUE_MPMC:
            q_tracker.observe(rec, violations_by_wl[WORKLOAD_QUEUE_MPMC])

        elif wl == WORKLOAD_QUEUE_REVISIONS:
            qname = str(meta.get("queue", ""))
            if not qname:
                raise BadHistoryError(f"queue_revisions record missing meta.queue: {rec!r}")
            vt_qr = violations_by_wl[WORKLOAD_QUEUE_REVISIONS]

            def _on_del(iid: str, r: Mapping[str, Any], q: str = qname) -> None:
                qrev_delivered_from.append((q, iid, dict(r)))
                qrev_global_delivered[iid] += 1
                if qrev_global_delivered[iid] == 2 and qrev_trackers[q].delivered_count[iid] < 2:
                    vt_qr.add("queue_duplicate_delivery", f"item {iid!r} delivered across multiple queues", r)

            qrev_trackers[qname].observe(
                rec, vt_qr, on_put=lambda iid, q=qname: qrev_put_queue.__setitem__(iid, q), on_del=_on_del
            )

        elif wl == WORKLOAD_COUNTER_CONTEND:
            if op == "add":
                delta = int(meta.get("delta", 1))
                if outcome == OUTCOME_OK:
                    if not isinstance(value, int):
                        raise BadHistoryError(f"counter_contend add ok value must be int, got {value!r}")
                    if value in ctr_seen_add_vals:
                        violations_by_wl[wl].add("counter_duplicate_add_value", f"duplicate counter add value {value}", rec)
                    else:
                        ctr_seen_add_vals.add(value)
                    ctr_acked_sum += delta
                elif outcome == OUTCOME_AMBIGUOUS:
                    if delta >= 0:
                        ctr_ambig_pos_sum += delta
                    else:
                        ctr_ambig_neg_sum += delta
            elif op == "final_get" and outcome == OUTCOME_OK:
                if not isinstance(value, int):
                    raise BadHistoryError(f"counter_contend final_get value must be int, got {value!r}")
                ctr_final_reads.append((value, dict(rec)))

        elif wl == WORKLOAD_LOCK_FENCING:
            vt_lk = violations_by_wl[wl]
            if op == "acquire" and outcome == OUTCOME_OK and value is not None:
                if not isinstance(value, int):
                    raise BadHistoryError(f"lock_fencing acquire token must be int, got {value!r}")
                if value in lock_granted_tokens:
                    vt_lk.add("lock_duplicate_token", f"token {value} granted twice", rec)
                else:
                    lock_granted_tokens[value] = client
            elif op == "reg_cas" and outcome == OUTCOME_OK:
                if not isinstance(value, dict):
                    raise BadHistoryError(f"lock_fencing reg_cas value must be dict, got {value!r}")
                if value.get("swapped"):
                    ver, tok = int(value["new_version"]), int(value["token"])
                    if ver in lock_accepted_by_ver:
                        vt_lk.add("lock_duplicate_register_version", f"register v{ver} claimed twice", rec)
                    else:
                        lock_accepted_by_ver[ver] = (tok, dict(rec))
                    prev_obs = lock_observed_by_ver.get(ver)
                    if prev_obs is not None and prev_obs[0] != tok:
                        vt_lk.add("lock_register_inconsistent_version", f"v{ver} tokens {prev_obs[0]} vs {tok}", rec)
                    else:
                        lock_observed_by_ver[ver] = (tok, dict(rec))
            elif op == "reg_read" and outcome == OUTCOME_OK and value is not None:
                if not isinstance(value, dict):
                    raise BadHistoryError(f"lock_fencing reg_read value must be dict, got {value!r}")
                ver, tok = int(value["version"]), int(value["token"])
                prev_obs = lock_observed_by_ver.get(ver)
                if prev_obs is not None and prev_obs[0] != tok:
                    vt_lk.add("lock_register_inconsistent_version", f"v{ver} read tokens {prev_obs[0]} vs {tok}", rec)
                else:
                    lock_observed_by_ver[ver] = (tok, dict(rec))
            elif op == "reg_refused" and outcome == OUTCOME_OK:
                lock_stale_writes_refused += 1
                if isinstance(value, dict) and isinstance(value.get("token"), int):
                    lock_takeover_tokens.add((client, int(value["token"])))
            elif op == "check" and outcome == OUTCOME_OK:
                if isinstance(value, dict) and value.get("valid") is False:
                    lock_checks_expired += 1
                    if isinstance(value.get("token"), int):
                        lock_takeover_tokens.add((client, int(value["token"])))

        elif wl == WORKLOAD_RING_FANOUT and op == "append":
            item_id = str(key)
            if outcome == OUTCOME_OK:
                if not isinstance(value, int):
                    raise BadHistoryError(f"ring_fanout append ok value must be int, got {value!r}")
                if value in ring_acked_appends:
                    violations_by_wl[wl].add("ring_duplicate_append_seq", f"ring seq {value} assigned twice", rec)
                else:
                    ring_acked_appends[value] = item_id
            elif outcome == OUTCOME_AMBIGUOUS:
                ring_ambig_appends.add(item_id)

    if total_records == 0:
        raise BadHistoryError("history contained zero operation records")

    # Pass 2: validate reads against full write sets (`dict_rw` & `ring_fanout`)
    dict_has = WORKLOAD_DICT_RW in stats_by_wl
    ring_has = WORKLOAD_RING_FANOUT in stats_by_wl
    dict_linearizable = dict_has and is_linearizable_reads(stats_by_wl[WORKLOAD_DICT_RW].labels)
    dict_client_max_read: dict[tuple[str, str], int] = {}
    ring_prev_seq: dict[str, int] = {}
    ring_high_seq: dict[str, int] = {}
    ring_lagged_ok: dict[str, bool] = {}
    ring_seen_ambig_seq: dict[int, str] = {}
    ring_lag_events = ring_entries_read = ring_redelivered = 0

    if dict_has or ring_has:
        for kind, rec in _iter_resolved_ops(sources, is_records=is_records):
            if kind != "op" or rec["outcome"] != OUTCOME_OK:
                continue
            wl, op = str(rec["workload"]), str(rec["op"])

            if wl == WORKLOAD_DICT_RW and op in ("get", "final_get"):
                client, k, val = str(rec["client"]), str(rec["key"]), rec.get("value")
                if val is not None:
                    if not isinstance(val, int):
                        raise BadHistoryError(f"dict_rw {op} value must be int or None, got {val!r}")
                    if val not in dict_valid_versions.get(k, ()):
                        violations_by_wl[wl].add("dict_phantom_value", f"key {k!r} unwritten version {val}", rec)
                if dict_linearizable:
                    obs = 0 if val is None else val
                    prev = dict_client_max_read.get((client, k))
                    if prev is not None and obs < prev:
                        violations_by_wl[wl].add("dict_non_monotonic_read", f"{client!r} read {k!r}={obs} after {prev}", rec)
                    elif prev is None or obs > prev:
                        dict_client_max_read[(client, k)] = obs

            elif wl == WORKLOAD_RING_FANOUT and op == "read":
                reader, val = str(rec["key"]), rec.get("value")
                cursor_mode = str((rec.get("meta") or {}).get("cursor_mode", "client"))
                if isinstance(val, dict) and val.get("lagged"):
                    ring_lagged_ok[reader] = True
                    ring_lag_events += 1
                    continue
                if not isinstance(val, list):
                    raise BadHistoryError(f"ring_fanout read value must be list or lagged dict, got {val!r}")
                vt_ring = violations_by_wl[wl]
                batch_prev: int | None = None
                for pair in val:
                    if not isinstance(pair, list) or len(pair) != 2:
                        raise BadHistoryError(f"ring read entry must be [seq, id], got {pair!r}")
                    seq, item_id = int(pair[0]), str(pair[1])
                    ring_entries_read += 1

                    if batch_prev is not None:
                        if seq <= batch_prev:
                            vt_ring.add("ring_seq_not_increasing", f"{reader!r} saw {seq} after {batch_prev}", rec)
                        elif seq > batch_prev + 1:
                            vt_ring.add("ring_seq_gap", f"{reader!r} in-batch gap {batch_prev} -> {seq}", rec)
                    else:
                        prev = ring_prev_seq.get(reader)
                        if prev is not None:
                            if seq <= prev and cursor_mode != "server":
                                vt_ring.add("ring_seq_not_increasing", f"{reader!r} saw {seq} after {prev}", rec)
                            elif seq > prev + 1 and not ring_lagged_ok.get(reader, False):
                                vt_ring.add("ring_seq_gap", f"{reader!r} gap {prev} -> {seq} without lag", rec)

                    high = ring_high_seq.get(reader)
                    if cursor_mode == "server" and high is not None and seq <= high:
                        ring_redelivered += 1
                    ring_high_seq[reader] = seq if high is None else max(high, seq)
                    batch_prev = seq
                    ring_prev_seq[reader] = seq
                    ring_lagged_ok[reader] = False

                    if seq in ring_acked_appends:
                        if ring_acked_appends[seq] != item_id:
                            vt_ring.add("ring_payload_mismatch", f"seq {seq} expected {ring_acked_appends[seq]!r}, got {item_id!r}", rec)
                    elif item_id not in ring_ambig_appends:
                        vt_ring.add("ring_phantom_item", f"{reader!r} read seq {seq} {item_id!r} never appended", rec)
                    else:
                        seen_id = ring_seen_ambig_seq.get(seq)
                        if seen_id is not None and seen_id != item_id:
                            vt_ring.add("ring_payload_mismatch", f"ambiguous seq {seq} {seen_id!r} vs {item_id!r}", rec)
                        else:
                            ring_seen_ambig_seq[seq] = item_id

    # Post-pass final invariant checks
    if dict_has:
        vt = violations_by_wl[WORKLOAD_DICT_RW]
        for k, val, rec in dict_final_reads:
            la, ambigs = dict_last_acked.get(k), dict_ambig_versions.get(k, set())
            ok_final = (val is None or val in ambigs) if la is None else (val == la or (val is not None and val > la and val in ambigs))
            if not ok_final:
                vt.add("dict_stale_final_read", f"final read of {k!r} returned {val!r}, expected {la!r}", rec)

    if WORKLOAD_QUEUE_MPMC in stats_by_wl:
        q_tracker.finalize(violations_by_wl[WORKLOAD_QUEUE_MPMC])

    if WORKLOAD_QUEUE_REVISIONS in stats_by_wl:
        vt_qr = violations_by_wl[WORKLOAD_QUEUE_REVISIONS]
        for q_del, iid, rec in qrev_delivered_from:
            q_put = qrev_put_queue.get(iid)
            if q_put is None:
                vt_qr.add("queue_phantom_delivery", f"item {iid!r} from {q_del!r} never put", rec)
            elif q_put != q_del:
                vt_qr.add("queue_wrong_queue_delivery", f"item {iid!r} put to {q_put!r} delivered from {q_del!r}", rec)
        for qname, tracker in sorted(qrev_trackers.items()):
            tracker.finalize(vt_qr, label=f" on queue {qname!r}", check_phantoms=False)

    if WORKLOAD_COUNTER_CONTEND in stats_by_wl:
        vt = violations_by_wl[WORKLOAD_COUNTER_CONTEND]
        lo, hi = ctr_acked_sum + ctr_ambig_neg_sum, ctr_acked_sum + ctr_ambig_pos_sum
        for final_val, rec in ctr_final_reads:
            if not (lo <= final_val <= hi):
                vt.add("counter_final_out_of_range", f"final counter {final_val} outside [{lo}, {hi}]", rec)

    if WORKLOAD_LOCK_FENCING in stats_by_wl:
        vt = violations_by_wl[WORKLOAD_LOCK_FENCING]
        for mapping, skip_if_both_accepted in ((lock_accepted_by_ver, False), (lock_observed_by_ver, True)):
            prev_tok: int | None = None
            prev_ver: int | None = None
            for ver in sorted(mapping):
                tok, rec = mapping[ver]
                if prev_tok is not None and tok <= prev_tok:
                    if not (skip_if_both_accepted and ver in lock_accepted_by_ver and prev_ver in lock_accepted_by_ver):
                        vt.add("lock_stale_token_accepted", f"register v{ver} token {tok} <= v{prev_ver} token {prev_tok}", rec)
                prev_tok, prev_ver = tok, ver

    # Build JSON summary
    workloads_out: dict[str, Any] = {}
    total_violations = 0
    for wl in sorted(stats_by_wl):
        st, vt = stats_by_wl[wl], violations_by_wl[wl]
        total_violations += vt.total
        dur_s = st.duration_s()
        ok_ops = st.outcomes.get(OUTCOME_OK, 0)

        metrics: dict[str, Any] = {}
        if wl == WORKLOAD_QUEUE_MPMC:
            metrics = q_tracker.metrics_dict()
        elif wl == WORKLOAD_QUEUE_REVISIONS:
            per_q = {qn: tr.metrics_dict() for qn, tr in sorted(qrev_trackers.items())}
            metrics = {
                "acked_puts": sum(m["acked_puts"] for m in per_q.values()),
                "ambiguous_puts": sum(m["ambiguous_puts"] for m in per_q.values()),
                "unique_delivered": sum(m["unique_delivered"] for m in per_q.values()),
                "order_inversions": sum(m["order_inversions"] for m in per_q.values()),
                "queues": per_q,
            }
        elif wl == WORKLOAD_DICT_RW:
            metrics = {"keys_written": len(dict_valid_versions), "final_reads": len(dict_final_reads), "linearizable_checked": dict_linearizable}
        elif wl == WORKLOAD_COUNTER_CONTEND:
            metrics = {
                "acked_sum": ctr_acked_sum,
                "ambiguous_min_sum": ctr_acked_sum + ctr_ambig_neg_sum,
                "ambiguous_max_sum": ctr_acked_sum + ctr_ambig_pos_sum,
                "final_values": [v for v, _ in ctr_final_reads],
            }
        elif wl == WORKLOAD_LOCK_FENCING:
            metrics = {
                "tokens_granted": len(lock_granted_tokens),
                "register_writes_accepted": len(lock_accepted_by_ver),
                "stale_writes_refused": lock_stale_writes_refused,
                "lock_checks_expired": lock_checks_expired,
                "lock_takeovers": len(lock_takeover_tokens),
            }
        elif wl == WORKLOAD_RING_FANOUT:
            metrics = {
                "acked_appends": len(ring_acked_appends),
                "ambiguous_appends": len(ring_ambig_appends),
                "entries_read": ring_entries_read,
                "lag_events": ring_lag_events,
                "ring_redelivered": ring_redelivered,
            }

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
