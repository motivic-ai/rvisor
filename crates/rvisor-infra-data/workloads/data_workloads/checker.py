"""Correctness checker over recorded JSONL operation histories.

Reads one or more JSONL history files in two streaming passes (so multi-million-record
histories fit easily in memory and client files can be provided in any order), verifies
per-workload invariants without ever comparing timestamps across clients, and produces
a JSON summary with counts, violations, throughput, and p50/p95/p99 latencies.
"""

from __future__ import annotations

from array import array
from collections import defaultdict
from pathlib import Path
from typing import Any, Iterable, Mapping, Sequence

from .history import (
    BadHistoryError,
    OUTCOME_AMBIGUOUS,
    OUTCOME_OK,
    OUTCOME_REJECTED,
    iter_history_file,
)
from .workloads import (
    WORKLOAD_COUNTER_CONTEND,
    WORKLOAD_DICT_RW,
    WORKLOAD_LOCK_FENCING,
    WORKLOAD_QUEUE_MPMC,
    WORKLOAD_RING_FANOUT,
)

MAX_EXAMPLES_PER_VIOLATION = 5
LINEARIZABLE_CONSISTENCY_LABELS: frozenset[str] = frozenset(
    {"linearizable", "strong", "serializable"}
)


def is_linearizable_reads(labels: Mapping[str, str]) -> bool:
    """Return True when adapter labels claim linearizable reads."""
    cons = str(labels.get("consistency", "")).strip().lower()
    return cons in LINEARIZABLE_CONSISTENCY_LABELS


def _percentile_ms(samples: array, pct: float) -> float:
    n = len(samples)
    if n == 0:
        return 0.0
    idx = int(round((pct / 100.0) * (n - 1)))
    idx = max(0, min(n - 1, idx))
    return round(samples[idx] / 1_000_000.0, 4)


def _parse_producer_seq(item_id: str) -> tuple[str, int] | None:
    if ":" not in item_id:
        return None
    prod, seq_str = item_id.rsplit(":", 1)
    try:
        return prod, int(seq_str)
    except ValueError:
        return None


class _ViolationTracker:
    """Groups violations by kind, keeping total count and up to N examples per kind."""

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
        return [
            {
                "kind": kind,
                "count": self._counts[kind],
                "examples": self._examples[kind],
            }
            for kind in sorted(self._counts)
        ]


class _WorkloadStats:
    """Counts, latencies, and per-client local monotonic spans for one workload."""

    def __init__(self) -> None:
        self.labels: dict[str, str] = {}
        self.adapter: str = ""
        self.outcomes: dict[str, int] = {
            OUTCOME_OK: 0,
            OUTCOME_REJECTED: 0,
            OUTCOME_AMBIGUOUS: 0,
        }
        self.by_op: dict[str, dict[str, int]] = {}
        self.latencies_ns: dict[str, array] = {}
        # Strictly per-client min_start and max_end (never compared across clients).
        self.client_min_start: dict[str, int] = {}
        self.client_max_end: dict[str, int] = {}

    def observe_op(self, rec: Mapping[str, Any]) -> None:
        op = str(rec["op"])
        outcome = str(rec["outcome"])
        client = str(rec["client"])
        start_ns = int(rec["start_ns"])
        end_ns = int(rec["end_ns"])

        self.outcomes[outcome] = self.outcomes.get(outcome, 0) + 1
        op_counts = self.by_op.get(op)
        if op_counts is None:
            op_counts = {OUTCOME_OK: 0, OUTCOME_REJECTED: 0, OUTCOME_AMBIGUOUS: 0}
            self.by_op[op] = op_counts
        op_counts[outcome] = op_counts.get(outcome, 0) + 1

        dur = end_ns - start_ns
        if outcome == OUTCOME_OK:
            arr = self.latencies_ns.get(op)
            if arr is None:
                arr = array("Q")
                self.latencies_ns[op] = arr
            arr.append(dur)

        prev_min = self.client_min_start.get(client)
        if prev_min is None or start_ns < prev_min:
            self.client_min_start[client] = start_ns
        prev_max = self.client_max_end.get(client)
        if prev_max is None or end_ns > prev_max:
            self.client_max_end[client] = end_ns

    def duration_s(self) -> float:
        max_span_ns = 0
        for client, min_s in self.client_min_start.items():
            span = self.client_max_end[client] - min_s
            if span > max_span_ns:
                max_span_ns = span
        return max_span_ns / 1_000_000_000.0

    def latency_summary(self) -> dict[str, dict[str, float | int]]:
        out: dict[str, dict[str, float | int]] = {}
        for op in sorted(self.latencies_ns):
            samples = array("Q", sorted(self.latencies_ns[op]))
            out[op] = {
                "count": len(samples),
                "p50_ms": _percentile_ms(samples, 50.0),
                "p95_ms": _percentile_ms(samples, 95.0),
                "p99_ms": _percentile_ms(samples, 99.0),
            }
        return out


def _iter_all_sources(
    sources: Sequence[str | Path] | Iterable[Mapping[str, Any]],
    *,
    is_records: bool,
) -> Iterable[Mapping[str, Any]]:
    if is_records:
        for rec in sources:  # type: ignore[union-attr]
            yield rec  # type: ignore[misc]
        return
    for path in sources:  # type: ignore[union-attr]
        yield from iter_history_file(path)  # type: ignore[arg-type]


def check_history_records(
    records: Sequence[Mapping[str, Any]],
    *,
    default_labels: Mapping[str, str] | None = None,
) -> dict[str, Any]:
    """Check an in-memory sequence of history records and return the JSON summary dict."""
    return _check_impl(records, is_records=True, default_labels=default_labels)


def check_history_files(
    paths: Sequence[str | Path],
    *,
    default_labels: Mapping[str, str] | None = None,
) -> dict[str, Any]:
    """Check one or more JSONL history files (streaming in 2 passes) and return summary dict."""
    if not paths:
        raise BadHistoryError("at least one history file path is required")
    return _check_impl(paths, is_records=False, default_labels=default_labels)


def _check_impl(
    sources: Any,
    *,
    is_records: bool,
    default_labels: Mapping[str, str] | None,
) -> dict[str, Any]:
    stats_by_wl: dict[str, _WorkloadStats] = {}
    violations_by_wl: dict[str, _ViolationTracker] = defaultdict(_ViolationTracker)
    global_labels: dict[str, str] = dict(default_labels or {})
    global_adapter = ""

    def get_stats(wl: str) -> _WorkloadStats:
        st = stats_by_wl.get(wl)
        if st is None:
            st = _WorkloadStats()
            if global_labels:
                st.labels.update(global_labels)
            if global_adapter:
                st.adapter = global_adapter
            stats_by_wl[wl] = st
        return st

    # ---- Per-workload state collected during Pass 1 ----
    # dict_rw
    dict_valid_versions: dict[str, set[int]] = defaultdict(set)
    dict_last_acked: dict[str, int] = {}
    dict_ambig_versions: dict[str, set[int]] = defaultdict(set)
    dict_final_reads: list[tuple[str, int | None, dict[str, Any]]] = []
    dict_has_records = False

    # queue_mpmc
    q_acked_puts: set[str] = set()
    q_ambig_puts: set[str] = set()
    q_delivered_count: dict[str, int] = defaultdict(int)
    q_delivered_examples: dict[str, dict[str, Any]] = {}
    q_ambig_get_known: set[str] = set()
    q_ambig_get_unknown_budget = 0
    q_consumer_prod_max: dict[tuple[str, str], int] = {}
    q_order_inversions = 0
    q_has_records = False

    # counter_contend
    ctr_seen_add_vals: set[int] = set()
    ctr_acked_sum = 0
    ctr_ambig_pos_sum = 0
    ctr_ambig_neg_sum = 0
    ctr_final_reads: list[tuple[int, dict[str, Any]]] = []
    ctr_has_records = False

    # lock_fencing
    lock_granted_tokens: dict[int, str] = {}
    lock_accepted_by_ver: dict[int, tuple[int, dict[str, Any]]] = {}
    lock_observed_by_ver: dict[int, tuple[int, dict[str, Any]]] = {}
    lock_stale_writes_refused = 0
    lock_checks_expired = 0
    lock_takeover_tokens: set[tuple[str, int]] = set()
    lock_has_records = False

    # ring_fanout
    ring_acked_appends: dict[int, str] = {}
    ring_ambig_appends: set[str] = set()
    ring_has_records = False

    # ------------------------------------------------------------------
    # Pass 1: metadata, counts, latencies, writes, and single-pass checks
    # ------------------------------------------------------------------
    total_records = 0
    for rec in _iter_all_sources(sources, is_records=is_records):
        if rec.get("type") == "meta":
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
        op = str(rec["op"])
        outcome = str(rec["outcome"])
        client = str(rec["client"])
        key = rec.get("key")
        value = rec.get("value")
        meta = rec.get("meta") or {}

        st = get_stats(wl)
        st.observe_op(rec)

        if wl == WORKLOAD_DICT_RW:
            dict_has_records = True
            if op == "put":
                k = str(key)
                if not isinstance(value, int):
                    raise BadHistoryError(f"dict_rw put value must be int, got {value!r}")
                if outcome == OUTCOME_OK:
                    dict_valid_versions[k].add(value)
                    prev = dict_last_acked.get(k)
                    if prev is None or value > prev:
                        dict_last_acked[k] = value
                elif outcome == OUTCOME_AMBIGUOUS:
                    dict_valid_versions[k].add(value)
                    dict_ambig_versions[k].add(value)
            elif op == "final_get" and outcome == OUTCOME_OK:
                if value is not None and not isinstance(value, int):
                    raise BadHistoryError(
                        f"dict_rw final_get value must be int or None, got {value!r}"
                    )
                dict_final_reads.append((str(key), value, dict(rec)))

        elif wl == WORKLOAD_QUEUE_MPMC:
            q_has_records = True
            if op == "put":
                item_id = str(key if key is not None else value)
                if outcome == OUTCOME_OK:
                    q_acked_puts.add(item_id)
                elif outcome == OUTCOME_AMBIGUOUS:
                    q_ambig_puts.add(item_id)
            elif op == "put_many":
                if not isinstance(value, list):
                    raise BadHistoryError(
                        f"queue_mpmc put_many value must be list, got {value!r}"
                    )
                for raw_id in value:
                    item_id = str(raw_id)
                    if outcome == OUTCOME_OK:
                        q_acked_puts.add(item_id)
                    elif outcome == OUTCOME_AMBIGUOUS:
                        q_ambig_puts.add(item_id)
            elif op in ("get", "get_many"):
                if outcome == OUTCOME_OK:
                    delivered_ids: list[str]
                    if op == "get":
                        delivered_ids = [] if value is None else [str(value)]
                    else:
                        if not isinstance(value, list):
                            raise BadHistoryError(
                                f"queue_mpmc get_many value must be list, got {value!r}"
                            )
                        delivered_ids = [str(x) for x in value]
                    for item_id in delivered_ids:
                        q_delivered_count[item_id] += 1
                        if q_delivered_count[item_id] == 1:
                            q_delivered_examples[item_id] = dict(rec)
                        elif q_delivered_count[item_id] == 2:
                            violations_by_wl[WORKLOAD_QUEUE_MPMC].add(
                                "queue_duplicate_delivery",
                                f"item {item_id!r} delivered more than once",
                                rec,
                            )
                        parsed = _parse_producer_seq(item_id)
                        if parsed is not None:
                            prod, pseq = parsed
                            ckey = (client, prod)
                            prev_max = q_consumer_prod_max.get(ckey)
                            if prev_max is not None and pseq < prev_max:
                                q_order_inversions += 1
                            elif prev_max is None or pseq > prev_max:
                                q_consumer_prod_max[ckey] = pseq
                elif outcome == OUTCOME_AMBIGUOUS:
                    claimed = meta.get("claimed_items")
                    if claimed is None:
                        q_ambig_get_unknown_budget += int(meta.get("max_items", 1))
                    else:
                        for item_id in claimed:
                            q_ambig_get_known.add(str(item_id))

        elif wl == WORKLOAD_COUNTER_CONTEND:
            ctr_has_records = True
            if op == "add":
                delta = int(meta.get("delta", 1))
                if outcome == OUTCOME_OK:
                    if not isinstance(value, int):
                        raise BadHistoryError(
                            f"counter_contend add ok value must be int, got {value!r}"
                        )
                    if value in ctr_seen_add_vals:
                        violations_by_wl[WORKLOAD_COUNTER_CONTEND].add(
                            "counter_duplicate_add_value",
                            f"acknowledged counter add returned duplicate value {value}",
                            rec,
                        )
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
                    raise BadHistoryError(
                        f"counter_contend final_get value must be int, got {value!r}"
                    )
                ctr_final_reads.append((value, dict(rec)))

        elif wl == WORKLOAD_LOCK_FENCING:
            lock_has_records = True
            if op == "acquire" and outcome == OUTCOME_OK and value is not None:
                if not isinstance(value, int):
                    raise BadHistoryError(
                        f"lock_fencing acquire token must be int, got {value!r}"
                    )
                if value in lock_granted_tokens:
                    violations_by_wl[WORKLOAD_LOCK_FENCING].add(
                        "lock_duplicate_token",
                        f"fencing token {value} granted twice (first={lock_granted_tokens[value]!r}, second={client!r})",
                        rec,
                    )
                else:
                    lock_granted_tokens[value] = client
            elif op == "reg_cas" and outcome == OUTCOME_OK:
                if not isinstance(value, dict):
                    raise BadHistoryError(
                        f"lock_fencing reg_cas value must be dict, got {value!r}"
                    )
                if value.get("swapped"):
                    ver = int(value["new_version"])
                    tok = int(value["token"])
                    if ver in lock_accepted_by_ver:
                        violations_by_wl[WORKLOAD_LOCK_FENCING].add(
                            "lock_duplicate_register_version",
                            f"register version {ver} claimed by multiple accepted CAS writes",
                            rec,
                        )
                    else:
                        lock_accepted_by_ver[ver] = (tok, dict(rec))
                    prev_obs = lock_observed_by_ver.get(ver)
                    if prev_obs is not None and prev_obs[0] != tok:
                        violations_by_wl[WORKLOAD_LOCK_FENCING].add(
                            "lock_register_inconsistent_version",
                            f"register version {ver} saw conflicting tokens {prev_obs[0]} vs {tok}",
                            rec,
                        )
                    else:
                        lock_observed_by_ver[ver] = (tok, dict(rec))
            elif op == "reg_read" and outcome == OUTCOME_OK and value is not None:
                if not isinstance(value, dict):
                    raise BadHistoryError(
                        f"lock_fencing reg_read value must be dict or None, got {value!r}"
                    )
                ver = int(value["version"])
                tok = int(value["token"])
                prev_obs = lock_observed_by_ver.get(ver)
                if prev_obs is not None and prev_obs[0] != tok:
                    violations_by_wl[WORKLOAD_LOCK_FENCING].add(
                        "lock_register_inconsistent_version",
                        f"register version {ver} read conflicting tokens {prev_obs[0]} vs {tok}",
                        rec,
                    )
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

        elif wl == WORKLOAD_RING_FANOUT:
            ring_has_records = True
            if op == "append":
                item_id = str(key)
                if outcome == OUTCOME_OK:
                    if not isinstance(value, int):
                        raise BadHistoryError(
                            f"ring_fanout append ok value must be int, got {value!r}"
                        )
                    if value in ring_acked_appends:
                        violations_by_wl[WORKLOAD_RING_FANOUT].add(
                            "ring_duplicate_append_seq",
                            f"ring sequence {value} assigned twice ({ring_acked_appends[value]!r} and {item_id!r})",
                            rec,
                        )
                    else:
                        ring_acked_appends[value] = item_id
                elif outcome == OUTCOME_AMBIGUOUS:
                    ring_ambig_appends.add(item_id)

    if total_records == 0:
        raise BadHistoryError("history contained zero operation records")

    # ------------------------------------------------------------------
    # Pass 2: validate reads against full write sets (`dict_rw` & `ring_fanout`)
    # ------------------------------------------------------------------
    dict_linearizable = (
        dict_has_records
        and is_linearizable_reads(stats_by_wl[WORKLOAD_DICT_RW].labels)
    )
    dict_client_max_read: dict[tuple[str, str], int] = {}
    ring_prev_seq: dict[str, int] = {}
    ring_lagged_ok: dict[str, bool] = {}
    ring_seen_ambig_seq: dict[int, str] = {}
    ring_lag_events = 0
    ring_entries_read = 0

    if dict_has_records or ring_has_records:
        for rec in _iter_all_sources(sources, is_records=is_records):
            if rec.get("type") == "meta":
                continue
            wl = str(rec["workload"])
            op = str(rec["op"])
            outcome = str(rec["outcome"])
            if outcome != OUTCOME_OK:
                continue

            if wl == WORKLOAD_DICT_RW and op in ("get", "final_get"):
                client = str(rec["client"])
                k = str(rec["key"])
                val = rec.get("value")
                if val is not None:
                    if not isinstance(val, int):
                        raise BadHistoryError(
                            f"dict_rw {op} value must be int or None, got {val!r}"
                        )
                    if val not in dict_valid_versions.get(k, ()):
                        violations_by_wl[WORKLOAD_DICT_RW].add(
                            "dict_phantom_value",
                            f"read key {k!r} returned unwritten version {val}",
                            rec,
                        )
                if dict_linearizable:
                    obs = 0 if val is None else val
                    ck = (client, k)
                    prev = dict_client_max_read.get(ck)
                    if prev is not None and obs < prev:
                        violations_by_wl[WORKLOAD_DICT_RW].add(
                            "dict_non_monotonic_read",
                            f"client {client!r} read key {k!r} version {obs} after already reading {prev}",
                            rec,
                        )
                    elif prev is None or obs > prev:
                        dict_client_max_read[ck] = obs

            elif wl == WORKLOAD_RING_FANOUT and op == "read":
                reader = str(rec["key"])
                val = rec.get("value")
                if isinstance(val, dict) and val.get("lagged"):
                    ring_lagged_ok[reader] = True
                    ring_lag_events += 1
                    continue
                if not isinstance(val, list):
                    raise BadHistoryError(
                        f"ring_fanout read value must be list or lagged dict, got {val!r}"
                    )
                for pair in val:
                    if not isinstance(pair, list) or len(pair) != 2:
                        raise BadHistoryError(
                            f"ring_fanout read entry must be [seq, item_id], got {pair!r}"
                        )
                    seq = int(pair[0])
                    item_id = str(pair[1])
                    ring_entries_read += 1
                    prev = ring_prev_seq.get(reader)
                    if prev is not None:
                        if seq <= prev:
                            violations_by_wl[WORKLOAD_RING_FANOUT].add(
                                "ring_seq_not_increasing",
                                f"reader {reader!r} saw non-increasing seq {seq} after {prev}",
                                rec,
                            )
                        elif seq > prev + 1 and not ring_lagged_ok.get(reader, False):
                            violations_by_wl[WORKLOAD_RING_FANOUT].add(
                                "ring_seq_gap",
                                f"reader {reader!r} saw gap from seq {prev} to {seq} without lag",
                                rec,
                            )
                    ring_prev_seq[reader] = seq
                    ring_lagged_ok[reader] = False

                    if seq in ring_acked_appends:
                        expected_id = ring_acked_appends[seq]
                        if expected_id != item_id:
                            violations_by_wl[WORKLOAD_RING_FANOUT].add(
                                "ring_payload_mismatch",
                                f"seq {seq} expected payload {expected_id!r}, got {item_id!r}",
                                rec,
                            )
                    else:
                        if item_id not in ring_ambig_appends:
                            violations_by_wl[WORKLOAD_RING_FANOUT].add(
                                "ring_phantom_item",
                                f"reader {reader!r} read seq {seq} item {item_id!r} that was never appended",
                                rec,
                            )
                        else:
                            seen_id = ring_seen_ambig_seq.get(seq)
                            if seen_id is not None and seen_id != item_id:
                                violations_by_wl[WORKLOAD_RING_FANOUT].add(
                                    "ring_payload_mismatch",
                                    f"ambiguous seq {seq} had conflicting payloads {seen_id!r} vs {item_id!r}",
                                    rec,
                                )
                            else:
                                ring_seen_ambig_seq[seq] = item_id

    # ------------------------------------------------------------------
    # Post-pass final invariant checks
    # ------------------------------------------------------------------

    if dict_has_records:
        v_dict = violations_by_wl[WORKLOAD_DICT_RW]
        for k, val, rec in dict_final_reads:
            la = dict_last_acked.get(k)
            ambigs = dict_ambig_versions.get(k, set())
            if la is None:
                ok_final = (val is None) or (val in ambigs)
            else:
                ok_final = (val == la) or (val is not None and val > la and val in ambigs)
            if not ok_final:
                v_dict.add(
                    "dict_stale_final_read",
                    f"final read of key {k!r} returned {val!r}, expected {la!r} or later ambiguous {sorted(a for a in ambigs if la is None or a > la)}",
                    rec,
                )

    if q_has_records:
        v_q = violations_by_wl[WORKLOAD_QUEUE_MPMC]
        all_puts = q_acked_puts | q_ambig_puts
        for item_id in q_delivered_count:
            if item_id not in all_puts:
                v_q.add(
                    "queue_phantom_delivery",
                    f"delivered item {item_id!r} was never put",
                    q_delivered_examples.get(item_id),
                )
        unaccounted_missing = [
            item_id
            for item_id in q_acked_puts
            if q_delivered_count.get(item_id, 0) == 0
            and item_id not in q_ambig_get_known
        ]
        if len(unaccounted_missing) > q_ambig_get_unknown_budget:
            excess = len(unaccounted_missing) - q_ambig_get_unknown_budget
            for item_id in sorted(unaccounted_missing)[:excess]:
                v_q.add(
                    "queue_dropped_item",
                    f"acknowledged put {item_id!r} was never delivered by end of drain",
                    {"item_id": item_id},
                )

    if ctr_has_records:
        v_ctr = violations_by_wl[WORKLOAD_COUNTER_CONTEND]
        lo = ctr_acked_sum + ctr_ambig_neg_sum
        hi = ctr_acked_sum + ctr_ambig_pos_sum
        for final_val, rec in ctr_final_reads:
            if not (lo <= final_val <= hi):
                v_ctr.add(
                    "counter_final_out_of_range",
                    f"final counter value {final_val} outside [{lo}, {hi}] (acked_sum={ctr_acked_sum})",
                    rec,
                )

    if lock_has_records:
        v_lock = violations_by_wl[WORKLOAD_LOCK_FENCING]
        prev_tok: int | None = None
        prev_ver: int | None = None
        for ver in sorted(lock_accepted_by_ver):
            tok, rec = lock_accepted_by_ver[ver]
            if prev_tok is not None and tok <= prev_tok:
                v_lock.add(
                    "lock_stale_token_accepted",
                    f"accepted register write at version {ver} had token {tok} <= prior token {prev_tok} at version {prev_ver}",
                    rec,
                )
            prev_tok = tok
            prev_ver = ver

        # Also check monotonicity across the full set of observed register versions
        # (catches stale writes even if the offending CAS itself had an ambiguous outcome).
        prev_obs_tok: int | None = None
        prev_obs_ver: int | None = None
        for ver in sorted(lock_observed_by_ver):
            tok, rec = lock_observed_by_ver[ver]
            if prev_obs_tok is not None and tok <= prev_obs_tok:
                # Avoid duplicate violation entry if already flagged by accepted writes check.
                if ver not in lock_accepted_by_ver or prev_obs_ver not in lock_accepted_by_ver:
                    v_lock.add(
                        "lock_stale_token_accepted",
                        f"observed register version {ver} had token {tok} <= prior token {prev_obs_tok} at version {prev_obs_ver}",
                        rec,
                    )
            prev_obs_tok = tok
            prev_obs_ver = ver

    # ------------------------------------------------------------------
    # Build JSON summary
    # ------------------------------------------------------------------
    workloads_out: dict[str, Any] = {}
    total_violations = 0
    for wl in sorted(stats_by_wl):
        st = stats_by_wl[wl]
        vt = violations_by_wl[wl]
        total_violations += vt.total
        dur_s = st.duration_s()
        ok_ops = st.outcomes.get(OUTCOME_OK, 0)
        throughput = round(ok_ops / dur_s, 2) if dur_s > 0.0 else 0.0

        metrics: dict[str, Any] = {}
        if wl == WORKLOAD_QUEUE_MPMC:
            metrics = {
                "acked_puts": len(q_acked_puts),
                "ambiguous_puts": len(q_ambig_puts),
                "unique_delivered": len(q_delivered_count),
                "order_inversions": q_order_inversions,
            }
        elif wl == WORKLOAD_DICT_RW:
            metrics = {
                "keys_written": len(dict_valid_versions),
                "final_reads": len(dict_final_reads),
                "linearizable_checked": dict_linearizable,
            }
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
            }

        workloads_out[wl] = {
            "adapter": st.adapter,
            "labels": dict(st.labels),
            "outcomes": dict(st.outcomes),
            "ops_by_type": {k: dict(v) for k, v in sorted(st.by_op.items())},
            "duration_s": round(dur_s, 4),
            "throughput_ops_s": throughput,
            "latency_ms": st.latency_summary(),
            "metrics": metrics,
            "violation_count": vt.total,
            "violations": vt.to_list(),
        }

    return {
        "ok": total_violations == 0,
        "total_violations": total_violations,
        "total_records": total_records,
        "workloads": workloads_out,
    }
