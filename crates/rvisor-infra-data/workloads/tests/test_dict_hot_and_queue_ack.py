"""Unit and property tests for `dict_hot` and `RvisorAdapter(queue_ack="auto")`."""

from __future__ import annotations

import contextlib
import io
import json
import random
import tempfile
import time
import unittest
from pathlib import Path
from typing import Any

from data_workloads.__main__ import main as cli_main
from data_workloads.checker import check_history_records
from data_workloads.history import (
    BadHistoryError,
    InMemoryRecorder,
    OUTCOME_AMBIGUOUS,
    OUTCOME_OK,
    OUTCOME_REJECTED,
)
from data_workloads.memory import MemoryAdapter
from data_workloads.ports import Ambiguous, Rejected
from data_workloads.rvisor_adapter import RvisorAdapter
from data_workloads.workloads import (
    DictHotClient,
    QueueConsumerClient,
    WORKLOAD_DICT_HOT,
    WORKLOAD_QUEUE_MPMC,
    WorkloadConfig,
    encode_item_payload,
    run_workload_threaded,
)

from tests.test_checker import _PairBuilder, _StubSdk, _violation_kinds


def _hot_meta(consistency: str = "linearizable") -> dict[str, Any]:
    return {
        "type": "meta",
        "workload": WORKLOAD_DICT_HOT,
        "adapter": "test",
        "labels": {"runtime": "test", "consistency": consistency, "durability": "memory"},
    }


class DictHotRuleTests(unittest.TestCase):
    """Hand-written violation and suspicious-but-legal histories for every `dict_hot` rule."""

    # --- Rule 1: dict_phantom_value ---

    def test_rule1_phantom_value_flagged_under_all_consistency_labels(self) -> None:
        for consistency in ("linearizable", "eventual", "stale_ok"):
            b = _PairBuilder()
            recs = [
                _hot_meta(consistency),
                *b.op(WORKLOAD_DICT_HOT, "c0", "put", "hk:0", "c0:hk:0:1"),
                *b.op(WORKLOAD_DICT_HOT, "c1", "get", "hk:0", "phantom:1"),
            ]
            summary = check_history_records(recs)
            self.assertFalse(summary["ok"], msg=f"consistency={consistency}")
            self.assertIn("dict_phantom_value", _violation_kinds(summary, WORKLOAD_DICT_HOT))

        # Value from a rejected put is also a phantom.
        b = _PairBuilder()
        recs_rej = [
            _hot_meta("eventual"),
            *b.op(WORKLOAD_DICT_HOT, "c0", "put", "hk:0", "c0:hk:0:1", OUTCOME_REJECTED),
            *b.op(WORKLOAD_DICT_HOT, "c1", "get", "hk:0", "c0:hk:0:1"),
        ]
        s_rej = check_history_records(recs_rej)
        self.assertFalse(s_rej["ok"])
        self.assertIn("dict_phantom_value", _violation_kinds(s_rej, WORKLOAD_DICT_HOT))

        # Value written only to hk:1 read from hk:0 is a phantom on hk:0.
        b = _PairBuilder()
        recs_cross = [
            _hot_meta("linearizable"),
            *b.op(WORKLOAD_DICT_HOT, "c0", "put", "hk:1", "c0:hk:1:1"),
            *b.op(WORKLOAD_DICT_HOT, "c1", "get", "hk:0", "c0:hk:1:1"),
        ]
        s_cross = check_history_records(recs_cross)
        self.assertFalse(s_cross["ok"])
        self.assertIn("dict_phantom_value", _violation_kinds(s_cross, WORKLOAD_DICT_HOT))

    def test_rule1_legal_ambiguous_and_none_reads(self) -> None:
        # Reading an ambiguous put (and unmatched start) is legal.
        b = _PairBuilder()
        recs = [
            _hot_meta("linearizable"),
            *b.op(WORKLOAD_DICT_HOT, "c0", "put", "hk:0", "c0:1", OUTCOME_AMBIGUOUS),
            b.start(WORKLOAD_DICT_HOT, "c1", "put", "hk:0", "c1:1", start_ns=2000),
            *b.op(WORKLOAD_DICT_HOT, "c2", "get", "hk:0", None),
            *b.op(WORKLOAD_DICT_HOT, "c2", "get", "hk:0", "c0:1"),
            *b.op(WORKLOAD_DICT_HOT, "c2", "final_get", "hk:0", "c1:1"),
        ]
        self.assertTrue(check_history_records(recs)["ok"])

        # Under eventual/stale_ok, None is always legal even after ok puts.
        for consistency in ("eventual", "stale_ok"):
            b2 = _PairBuilder()
            recs_ev = [
                _hot_meta(consistency),
                *b2.op(WORKLOAD_DICT_HOT, "c0", "put", "hk:0", "c0:1"),
                *b2.op(WORKLOAD_DICT_HOT, "c0", "get", "hk:0", None),
                *b2.op(WORKLOAD_DICT_HOT, "c0", "final_get", "hk:0", None),
            ]
            self.assertTrue(check_history_records(recs_ev)["ok"])

    # --- Rule 2: dict_non_monotonic_read ---

    def test_rule2_non_monotonic_reads_flagged_linearizable_skipped_eventual(self) -> None:
        # 2a: rollback to None after own ok put.
        b = _PairBuilder()
        r_none_after_put = [
            *b.op(WORKLOAD_DICT_HOT, "c0", "put", "hk:0", "c0:1"),
            *b.op(WORKLOAD_DICT_HOT, "c0", "get", "hk:0", None),
        ]
        s = check_history_records([_hot_meta("linearizable"), *r_none_after_put])
        self.assertIn("dict_non_monotonic_read", _violation_kinds(s, WORKLOAD_DICT_HOT))
        self.assertTrue(check_history_records([_hot_meta("eventual"), *r_none_after_put])["ok"])

        # 2a: rollback to None after earlier non-None get.
        b = _PairBuilder()
        r_none_after_get = [
            *b.op(WORKLOAD_DICT_HOT, "c0", "put", "hk:0", "c0:1"),
            *b.op(WORKLOAD_DICT_HOT, "c1", "get", "hk:0", "c0:1"),
            *b.op(WORKLOAD_DICT_HOT, "c1", "get", "hk:0", None),
        ]
        s = check_history_records([_hot_meta("linearizable"), *r_none_after_get])
        self.assertIn("dict_non_monotonic_read", _violation_kinds(s, WORKLOAD_DICT_HOT))

        # 2b: client reads writer's earlier ok put after reading a later ok put.
        b = _PairBuilder()
        r_writer_reg = [
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:2"),
            *b.op(WORKLOAD_DICT_HOT, "r0", "get", "hk:0", "w0:2"),
            *b.op(WORKLOAD_DICT_HOT, "r0", "get", "hk:0", "w0:1"),
        ]
        s = check_history_records([_hot_meta("linearizable"), *r_writer_reg])
        self.assertIn("dict_non_monotonic_read", _violation_kinds(s, WORKLOAD_DICT_HOT))
        self.assertTrue(check_history_records([_hot_meta("stale_ok"), *r_writer_reg])["ok"])

        # 2b: client completes two ok puts, then reads its own overwritten first put.
        b = _PairBuilder()
        r_self_overwritten = [
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:2"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "get", "hk:0", "w0:1"),
        ]
        s = check_history_records([_hot_meta("linearizable"), *r_self_overwritten])
        self.assertIn("dict_non_monotonic_read", _violation_kinds(s, WORKLOAD_DICT_HOT))

        # 2b: reading an ambiguous put started after w0:1, then reading w0:1.
        b = _PairBuilder()
        r_amb_then_old = [
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:2", OUTCOME_AMBIGUOUS),
            *b.op(WORKLOAD_DICT_HOT, "r0", "get", "hk:0", "w0:2"),
            *b.op(WORKLOAD_DICT_HOT, "r0", "get", "hk:0", "w0:1"),
        ]
        s = check_history_records([_hot_meta("linearizable"), *r_amb_then_old])
        self.assertIn("dict_non_monotonic_read", _violation_kinds(s, WORKLOAD_DICT_HOT))

        # 2c: reading own future put before put seq.
        b = _PairBuilder()
        r_future = [
            *b.op(WORKLOAD_DICT_HOT, "c0", "get", "hk:0", "c0:1"),
            *b.op(WORKLOAD_DICT_HOT, "c0", "put", "hk:0", "c0:1"),
        ]
        s = check_history_records([_hot_meta("linearizable"), *r_future])
        self.assertIn("dict_non_monotonic_read", _violation_kinds(s, WORKLOAD_DICT_HOT))
        self.assertIn("dict_write_order_cycle", _violation_kinds(s, WORKLOAD_DICT_HOT))

    def test_rule2_suspicious_but_legal_histories(self) -> None:
        # Concurrent writes from w0 and w1 observed in either order (all clients agree).
        for first, second in (("w0:1", "w1:1"), ("w1:1", "w0:1")):
            b = _PairBuilder()
            recs = [
                _hot_meta("linearizable"),
                *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:1"),
                *b.op(WORKLOAD_DICT_HOT, "w1", "put", "hk:0", "w1:1"),
                *b.op(WORKLOAD_DICT_HOT, "r0", "get", "hk:0", first),
                *b.op(WORKLOAD_DICT_HOT, "r0", "get", "hk:0", second),
                *b.op(WORKLOAD_DICT_HOT, "r1", "get", "hk:0", first),
                *b.op(WORKLOAD_DICT_HOT, "r1", "get", "hk:0", second),
                *b.op(WORKLOAD_DICT_HOT, "r0", "final_get", "hk:0", second),
                *b.op(WORKLOAD_DICT_HOT, "r1", "final_get", "hk:0", second),
            ]
            self.assertTrue(check_history_records(recs)["ok"])

        # Ambiguous put after ok put did NOT apply -> reading earlier ok put is legal.
        b = _PairBuilder()
        recs_no_apply = [
            _hot_meta("linearizable"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:2", OUTCOME_AMBIGUOUS),
            *b.op(WORKLOAD_DICT_HOT, "w0", "get", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "final_get", "hk:0", "w0:1"),
        ]
        self.assertTrue(check_history_records(recs_no_apply)["ok"])

        # Delayed in-flight ambiguous put commits AFTER a later ok put by the same writer.
        b = _PairBuilder()
        recs_late_amb = [
            _hot_meta("linearizable"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:1", OUTCOME_AMBIGUOUS),
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:2", OUTCOME_OK),
            *b.op(WORKLOAD_DICT_HOT, "w0", "get", "hk:0", "w0:2"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "get", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "final_get", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "w1", "final_get", "hk:0", "w0:1"),
        ]
        self.assertTrue(check_history_records(recs_late_amb)["ok"])

        # Read concurrent with writes: r0 reads None, then w0:1 (even though w0 also wrote w0:2),
        # with wildly skewed cross-client timestamps.
        b = _PairBuilder()
        recs_conc = [
            _hot_meta("linearizable"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:1", start_ns=100, end_ns=200),
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:2", start_ns=300, end_ns=400),
            *b.op(WORKLOAD_DICT_HOT, "r0", "get", "hk:0", None, start_ns=9_000_000, end_ns=9_000_100),
            *b.op(WORKLOAD_DICT_HOT, "r0", "get", "hk:0", "w0:1", start_ns=9_000_200, end_ns=9_000_300),
            *b.op(WORKLOAD_DICT_HOT, "r0", "final_get", "hk:0", "w0:2", start_ns=9_000_400, end_ns=9_000_500),
        ]
        self.assertTrue(check_history_records(recs_conc)["ok"])

    # --- Rule 3: dict_write_order_cycle ---

    def test_rule3_write_order_cycle_flagged(self) -> None:
        # Cross-client inversion: r0 sees w0:1 -> w1:1, r1 sees w1:1 -> w0:1.
        b = _PairBuilder()
        recs_inv = [
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "w1", "put", "hk:0", "w1:1"),
            *b.op(WORKLOAD_DICT_HOT, "r0", "get", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "r0", "get", "hk:0", "w1:1"),
            *b.op(WORKLOAD_DICT_HOT, "r1", "get", "hk:0", "w1:1"),
            *b.op(WORKLOAD_DICT_HOT, "r1", "get", "hk:0", "w0:1"),
        ]
        s = check_history_records([_hot_meta("linearizable"), *recs_inv])
        self.assertFalse(s["ok"])
        self.assertIn("dict_write_order_cycle", _violation_kinds(s, WORKLOAD_DICT_HOT))
        self.assertTrue(check_history_records([_hot_meta("eventual"), *recs_inv])["ok"])

        # Same-client overwrite of another writer: c0 reads w1:1, completes ok put c0:1, then reads w1:1.
        b = _PairBuilder()
        recs_ov = [
            *b.op(WORKLOAD_DICT_HOT, "w1", "put", "hk:0", "w1:1"),
            *b.op(WORKLOAD_DICT_HOT, "c0", "get", "hk:0", "w1:1"),
            *b.op(WORKLOAD_DICT_HOT, "c0", "put", "hk:0", "c0:1"),
            *b.op(WORKLOAD_DICT_HOT, "c0", "get", "hk:0", "w1:1"),
        ]
        s_ov = check_history_records([_hot_meta("linearizable"), *recs_ov])
        self.assertIn("dict_write_order_cycle", _violation_kinds(s_ov, WORKLOAD_DICT_HOT))

        # 3-cycle across 3 clients: a -> b -> c -> a.
        b = _PairBuilder()
        recs_3 = [
            _hot_meta("linearizable"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "a"),
            *b.op(WORKLOAD_DICT_HOT, "w1", "put", "hk:0", "b"),
            *b.op(WORKLOAD_DICT_HOT, "w2", "put", "hk:0", "c"),
            *b.op(WORKLOAD_DICT_HOT, "r0", "get", "hk:0", "a"),
            *b.op(WORKLOAD_DICT_HOT, "r0", "get", "hk:0", "b"),
            *b.op(WORKLOAD_DICT_HOT, "r1", "get", "hk:0", "b"),
            *b.op(WORKLOAD_DICT_HOT, "r1", "get", "hk:0", "c"),
            *b.op(WORKLOAD_DICT_HOT, "r2", "get", "hk:0", "c"),
            *b.op(WORKLOAD_DICT_HOT, "r2", "get", "hk:0", "a"),
        ]
        s_3 = check_history_records(recs_3)
        self.assertIn("dict_write_order_cycle", _violation_kinds(s_3, WORKLOAD_DICT_HOT))

    def test_rule3_suspicious_but_legal_interleaving(self) -> None:
        # Alternating writes w0:1 -> w1:1 -> w0:2 -> w1:2 with consistent readers.
        b = _PairBuilder()
        recs = [
            _hot_meta("linearizable"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "w1", "put", "hk:0", "w1:1"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:2"),
            *b.op(WORKLOAD_DICT_HOT, "w1", "put", "hk:0", "w1:2"),
            *b.op(WORKLOAD_DICT_HOT, "r0", "get", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "r0", "get", "hk:0", "w1:1"),
            *b.op(WORKLOAD_DICT_HOT, "r0", "get", "hk:0", "w0:2"),
            *b.op(WORKLOAD_DICT_HOT, "r1", "get", "hk:0", "w1:1"),
            *b.op(WORKLOAD_DICT_HOT, "r1", "get", "hk:0", "w1:2"),
            *b.op(WORKLOAD_DICT_HOT, "r0", "final_get", "hk:0", "w1:2"),
            *b.op(WORKLOAD_DICT_HOT, "r1", "final_get", "hk:0", "w1:2"),
        ]
        self.assertTrue(check_history_records(recs)["ok"])

    # --- Rule 4: dict_final_read_disagreement & dict_stale_final_read ---

    def test_rule4_final_read_violations_flagged(self) -> None:
        # 4a: final_get returns None after an ok put.
        b = _PairBuilder()
        r_none = [
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "final_get", "hk:0", None),
        ]
        s = check_history_records([_hot_meta("linearizable"), *r_none])
        self.assertIn("dict_stale_final_read", _violation_kinds(s, WORKLOAD_DICT_HOT))
        self.assertTrue(check_history_records([_hot_meta("eventual"), *r_none])["ok"])

        # 4a: final_get returns None after an ambiguous put that was observed in Phase 1.
        b = _PairBuilder()
        r_amb_obs_none = [
            _hot_meta("linearizable"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:1", OUTCOME_AMBIGUOUS),
            *b.op(WORKLOAD_DICT_HOT, "r0", "get", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "r1", "final_get", "hk:0", None),
        ]
        s = check_history_records(r_amb_obs_none)
        self.assertIn("dict_stale_final_read", _violation_kinds(s, WORKLOAD_DICT_HOT))

        # 4b: final_gets disagree on two ok puts.
        b = _PairBuilder()
        r_disagree = [
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "w1", "put", "hk:0", "w1:1"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "final_get", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "w1", "final_get", "hk:0", "w1:1"),
        ]
        s = check_history_records([_hot_meta("linearizable"), *r_disagree])
        self.assertIn("dict_final_read_disagreement", _violation_kinds(s, WORKLOAD_DICT_HOT))
        self.assertTrue(check_history_records([_hot_meta("stale_ok"), *r_disagree])["ok"])

        # 4b: final_gets disagree between ok put and an ambiguous put ALREADY observed in Phase 1.
        b = _PairBuilder()
        r_disagree_p1 = [
            _hot_meta("linearizable"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "w1", "put", "hk:0", "w1:1", OUTCOME_AMBIGUOUS),
            *b.op(WORKLOAD_DICT_HOT, "r0", "get", "hk:0", "w1:1"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "final_get", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "w1", "final_get", "hk:0", "w1:1"),
        ]
        s = check_history_records(r_disagree_p1)
        self.assertIn("dict_final_read_disagreement", _violation_kinds(s, WORKLOAD_DICT_HOT))

        # 4c: final_get returns value overwritten in its own writer's ok sequence.
        b = _PairBuilder()
        r_stale_own = [
            _hot_meta("linearizable"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:2"),
            *b.op(WORKLOAD_DICT_HOT, "r0", "final_get", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "r1", "final_get", "hk:0", "w0:1"),
        ]
        s = check_history_records(r_stale_own)
        self.assertIn("dict_stale_final_read", _violation_kinds(s, WORKLOAD_DICT_HOT))

        # 4c: final_get returns value overwritten transitively by another writer before Phase 2.
        b = _PairBuilder()
        r_stale_trans = [
            _hot_meta("linearizable"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "w1", "get", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "w1", "put", "hk:0", "w1:1"),
            *b.op(WORKLOAD_DICT_HOT, "r0", "final_get", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "r1", "final_get", "hk:0", "w0:1"),
        ]
        s = check_history_records(r_stale_trans)
        self.assertIn("dict_stale_final_read", _violation_kinds(s, WORKLOAD_DICT_HOT))

    def test_rule4_suspicious_but_legal_final_reads(self) -> None:
        # Unobserved ambiguous put commits between two final_gets -> legal!
        b = _PairBuilder()
        recs = [
            _hot_meta("linearizable"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "w1", "put", "hk:0", "w1:1", OUTCOME_AMBIGUOUS),
            *b.op(WORKLOAD_DICT_HOT, "w0", "final_get", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "w1", "final_get", "hk:0", "w1:1"),
        ]
        self.assertTrue(check_history_records(recs)["ok"])

        # Only unobserved ambiguous put: one final_get sees None, another sees w0:1 -> legal!
        b = _PairBuilder()
        recs2 = [
            _hot_meta("linearizable"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:1", OUTCOME_AMBIGUOUS),
            *b.op(WORKLOAD_DICT_HOT, "r0", "final_get", "hk:0", None),
            *b.op(WORKLOAD_DICT_HOT, "r1", "final_get", "hk:0", "w0:1"),
        ]
        self.assertTrue(check_history_records(recs2)["ok"])

        # Unmatched start (SIGKILL mid-put) accepted in both resolutions.
        b = _PairBuilder()
        base = [
            _hot_meta("linearizable"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:1"),
            b.start(WORKLOAD_DICT_HOT, "w1", "put", "hk:0", "w1:1", start_ns=3000),
        ]
        self.assertTrue(check_history_records(base + b.op(WORKLOAD_DICT_HOT, "r0", "final_get", "hk:0", "w0:1"))["ok"])
        self.assertTrue(check_history_records(base + b.op(WORKLOAD_DICT_HOT, "r0", "final_get", "hk:0", "w1:1"))["ok"])

    def test_rule4_retried_final_get_counts_only_the_ok_attempt(self) -> None:
        b = _PairBuilder()
        base = [
            _hot_meta("linearizable"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:1"),
            *b.op(WORKLOAD_DICT_HOT, "r0", "final_get", "hk:0", None, OUTCOME_REJECTED),
            *b.op(WORKLOAD_DICT_HOT, "r0", "final_get", "hk:0", None, OUTCOME_AMBIGUOUS),
        ]
        self.assertTrue(check_history_records(base + b.op(WORKLOAD_DICT_HOT, "r0", "final_get", "hk:0", "w0:1"))["ok"])
        s = check_history_records(base + b.op(WORKLOAD_DICT_HOT, "r0", "final_get", "hk:0", None))
        self.assertIn("dict_stale_final_read", _violation_kinds(s, WORKLOAD_DICT_HOT))

    def test_keys_are_checked_independently(self) -> None:
        # w0's newest put on hk:0 is read before its oldest on hk:1; r0 and r1 see the two keys in opposite orders.
        b = _PairBuilder()
        legal = [
            _hot_meta("linearizable"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:1", "w0:hk:1:1"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:hk:0:1"),
            *b.op(WORKLOAD_DICT_HOT, "w0", "put", "hk:0", "w0:hk:0:2"),
            *b.op(WORKLOAD_DICT_HOT, "r0", "get", "hk:0", "w0:hk:0:2"),
            *b.op(WORKLOAD_DICT_HOT, "r0", "get", "hk:1", "w0:hk:1:1"),
            *b.op(WORKLOAD_DICT_HOT, "r1", "get", "hk:1", "w0:hk:1:1"),
            *b.op(WORKLOAD_DICT_HOT, "r1", "get", "hk:0", "w0:hk:0:2"),
            *b.op(WORKLOAD_DICT_HOT, "r0", "final_get", "hk:0", "w0:hk:0:2"),
            *b.op(WORKLOAD_DICT_HOT, "r0", "final_get", "hk:1", "w0:hk:1:1"),
        ]
        self.assertTrue(check_history_records(legal)["ok"])

        # A rollback on hk:1 is reported for hk:1 and leaves hk:0 clean.
        s = check_history_records(legal + b.op(WORKLOAD_DICT_HOT, "r0", "final_get", "hk:1", None))
        violations = s["workloads"][WORKLOAD_DICT_HOT]["violations"]
        self.assertTrue(violations)
        self.assertTrue(all("hk:1" in json.dumps(v) and "hk:0" not in json.dumps(v) for v in violations), msg=json.dumps(violations))

    def test_bad_history_errors(self) -> None:
        # Missing meta / consistency.
        b = _PairBuilder()
        with self.assertRaises(BadHistoryError):
            check_history_records(b.op(WORKLOAD_DICT_HOT, "c0", "put", "hk:0", "c0:1"))

        # Duplicate put value on same key.
        b = _PairBuilder()
        with self.assertRaises(BadHistoryError):
            check_history_records(
                [
                    _hot_meta("linearizable"),
                    *b.op(WORKLOAD_DICT_HOT, "c0", "put", "hk:0", "dup"),
                    *b.op(WORKLOAD_DICT_HOT, "c1", "put", "hk:0", "dup"),
                ]
            )

        # Empty or non-string put value.
        b = _PairBuilder()
        with self.assertRaises(BadHistoryError):
            check_history_records(
                [_hot_meta("linearizable"), *b.op(WORKLOAD_DICT_HOT, "c0", "put", "hk:0", "")]
            )

    def test_workload_client_payload_and_memory_runner(self) -> None:
        adapter = MemoryAdapter()
        cfg = WorkloadConfig(
            name_prefix="hot",
            num_clients=4,
            ops_per_client=25,
            payload_bytes=64,
            hot_keys=1,
            seed=42,
        )
        rec = InMemoryRecorder(
            workload=WORKLOAD_DICT_HOT, adapter=adapter.name, labels=adapter.labels()
        )
        run_workload_threaded(WORKLOAD_DICT_HOT, adapter, cfg, rec)
        summary = check_history_records(rec.records)
        self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))
        info = summary["workloads"][WORKLOAD_DICT_HOT]
        self.assertEqual(info["violation_count"], 0)
        self.assertIn("put", info["ops_by_type"])
        self.assertIn("get", info["ops_by_type"])
        self.assertIn("final_get", info["ops_by_type"])
        self.assertIn("put", info["latency_ms"])
        self.assertIn("get", info["latency_ms"])
        self.assertIn("final_get", info["latency_ms"])
        self.assertEqual(info["metrics"]["keys_written"], 1)
        self.assertEqual(info["metrics"]["final_reads"], 4)

        # Multi-key (hot_keys=8) and payload size verification.
        adapter8 = MemoryAdapter()
        cfg8 = WorkloadConfig(
            name_prefix="hot8",
            num_clients=4,
            ops_per_client=30,
            payload_bytes=256,
            hot_keys=8,
            seed=99,
        )
        rec8 = InMemoryRecorder(
            workload=WORKLOAD_DICT_HOT, adapter=adapter8.name, labels=adapter8.labels()
        )
        run_workload_threaded(WORKLOAD_DICT_HOT, adapter8, cfg8, rec8)
        summary8 = check_history_records(rec8.records)
        self.assertTrue(summary8["ok"], msg=json.dumps(summary8, indent=2))
        self.assertEqual(summary8["workloads"][WORKLOAD_DICT_HOT]["metrics"]["final_reads"], 32)
        d = adapter8.open_dict("hot8:dict_hot")
        for slot in range(8):
            raw = d.get(f"hk:{slot}")
            if raw is not None:
                self.assertEqual(len(raw), 256)

        # CLI accepts --hot-keys and rejects --hot-keys 0.
        buf_out, buf_err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(buf_out), contextlib.redirect_stderr(buf_err):
            rc_bad = cli_main(["run", "--adapter", "memory", "--workloads", "dict_hot", "--hot-keys", "0"])
        self.assertEqual(rc_bad, 2)

        with tempfile.TemporaryDirectory(prefix="dw-hot-cli-") as tmp:
            buf_out, buf_err = io.StringIO(), io.StringIO()
            with contextlib.redirect_stdout(buf_out), contextlib.redirect_stderr(buf_err):
                rc_ok = cli_main(
                    [
                        "run",
                        "--adapter", "memory",
                        "--workloads", "dict_hot",
                        "--hot-keys", "4",
                        "--clients", "3",
                        "--ops", "15",
                        "--out-dir", tmp,
                    ]
                )
            self.assertEqual(rc_ok, 0, msg=buf_err.getvalue())
            self.assertIn("RESULT workload=dict_hot", buf_out.getvalue())


def _simulate_linearizable_dict_hot(
    seed: int,
    *,
    bug: str | None = None,
) -> tuple[list[dict[str, Any]], int]:
    """Generate one history from an in-memory linearizable register model with random interleavings.

    Every client has its own skewed monotonic clock. Operations are split into separate
    invoke, linearize, and respond steps so concurrent puts/gets interleave arbitrarily.
    Ambiguous puts (and SIGKILLed unmatched starts) may either never linearize, linearize
    before response, or remain in flight and linearize later (even between final_gets).

    Optional injected bugs:
    - `"phantom_value"`: one `ok` `get` returns an unwritten value.
    - `"stale_read_once"`: one `ok` `get` (after a random warm-up) returns a randomly chosen
      strictly earlier overwritten value instead of the current register state.
    - `"stale_read_25pct"`: each `ok` `get` with an older value available has a 25% chance
      of returning a strictly earlier value (stale replica model).
    - `"lost_write_once"`: one `ok` `put` (after a random warm-up) returns `ok` without
      updating the register state.
    - `"lost_write_25pct"`: each `ok` `put` has a 25% chance of returning `ok` without
      updating the register state (dropped-write model).

    Returns `(records, faults_injected)`.
    """
    rng = random.Random(seed)
    n_clients = rng.randint(2, 5)
    n_keys = rng.randint(1, 3)
    keys = [f"hk:{i}" for i in range(n_keys)]
    clients = [f"c{i}" for i in range(n_clients)]
    clock_offset = {c: rng.randint(-10_000_000_000, 10_000_000_000) for c in clients}
    # Ensure each client's monotonic clock stays non-negative and advances.
    clock_base = {c: 20_000_000_000 + clock_offset[c] for c in clients}

    b = _PairBuilder()
    records: list[dict[str, Any]] = [_hot_meta("linearizable")]

    reg: dict[str, str | None] = {k: None for k in keys}
    past_values: dict[str, list[str | None]] = {k: [] for k in keys}
    next_kseq: dict[tuple[str, str], int] = {(c, k): 1 for c in clients for k in keys}
    remaining_ops: dict[str, int] = {c: rng.randint(8, 22) for c in clients}
    killed: set[str] = set()
    # Active in-flight op per client: dict with op details.
    in_flight: dict[str, dict[str, Any]] = {}
    # Delayed in-flight ambiguous puts still on the wire after client timed out or died.
    wire_puts: list[tuple[str, str]] = []

    faults_injected = 0
    total_budget = sum(remaining_ops.values())
    once_target_step = rng.randint(max(1, total_budget // 4), max(1, (3 * total_budget) // 4))
    lin_steps = 0
    t_global = 1_000_000

    def c_now(c: str) -> int:
        nonlocal t_global
        t_global += rng.randint(10, 500)
        return clock_base[c] + t_global

    def apply_put(k: str, v: str) -> None:
        if reg[k] != v:
            past_values[k].append(reg[k])
        reg[k] = v

    # Phase 1: interleave invokes, linearizations, responses, and delayed wire commits.
    while any(remaining_ops[c] > 0 for c in clients if c not in killed) or in_flight:
        actions: list[tuple[str, Any]] = []
        for c in clients:
            if c in killed:
                continue
            if c not in in_flight and remaining_ops[c] > 0:
                actions.append(("invoke", c))
            elif c in in_flight:
                op = in_flight[c]
                if not op["linearized"] and op["plan"] in ("ok", "amb_in_op"):
                    actions.append(("linearize", c))
                if op["linearized"] or op["plan"] in ("rejected", "amb_never", "amb_wire", "kill_never", "kill_wire"):
                    actions.append(("respond", c))
        if wire_puts:
            actions.append(("wire_commit", None))

        kind, target = rng.choice(actions)
        if kind == "wire_commit":
            idx = rng.randrange(len(wire_puts))
            k, v = wire_puts.pop(idx)
            apply_put(k, v)
        elif kind == "invoke":
            c = target
            k = rng.choice(keys)
            is_put = rng.random() < 0.5
            r = rng.random()
            if r < 0.78:
                plan = "ok"
            elif r < 0.86:
                plan = "rejected"
            elif r < 0.91:
                plan = "amb_in_op"
            elif r < 0.94:
                plan = "amb_never"
            elif r < 0.97:
                plan = "amb_wire"
            elif len(killed) + 1 < n_clients:
                plan = "kill_wire" if rng.random() < 0.5 else "kill_never"
            else:
                plan = "ok"

            if is_put:
                kseq = next_kseq[(c, k)]
                next_kseq[(c, k)] = kseq + 1
                val = f"{c}:{k}:{kseq}"
                s_rec = b.start(WORKLOAD_DICT_HOT, c, "put", k, val, start_ns=c_now(c))
            else:
                val = None
                s_rec = b.start(WORKLOAD_DICT_HOT, c, "get", k, None, start_ns=c_now(c))
            records.append(s_rec)
            remaining_ops[c] -= 1
            in_flight[c] = {
                "op": "put" if is_put else "get",
                "key": k,
                "val": val,
                "seq": s_rec["seq"],
                "plan": plan,
                "linearized": False,
                "ret": None,
            }
        elif kind == "linearize":
            c = target
            op = in_flight[c]
            k = op["key"]
            lin_steps += 1
            if op["op"] == "put":
                drop = (
                    (bug == "lost_write_once" and faults_injected == 0 and lin_steps >= once_target_step and op["plan"] == "ok")
                    or (bug == "lost_write_25pct" and op["plan"] == "ok" and rng.random() < 0.25)
                )
                if drop:
                    faults_injected += 1
                else:
                    apply_put(k, op["val"])
            else:
                if bug == "phantom_value" and faults_injected == 0 and op["plan"] == "ok":
                    faults_injected += 1
                    op["ret"] = f"phantom:{seed}"
                elif (
                    op["plan"] == "ok"
                    and past_values[k]
                    and (
                        (bug == "stale_read_once" and faults_injected == 0 and lin_steps >= once_target_step)
                        or (bug == "stale_read_25pct" and rng.random() < 0.25)
                    )
                ):
                    faults_injected += 1
                    op["ret"] = rng.choice(past_values[k])
                else:
                    op["ret"] = reg[k]
            op["linearized"] = True
        elif kind == "respond":
            c = target
            op = in_flight.pop(c)
            plan = op["plan"]
            if plan in ("kill_wire", "kill_never"):
                killed.add(c)
                if plan == "kill_wire" and op["op"] == "put":
                    wire_puts.append((op["key"], op["val"]))
                continue
            if plan == "ok":
                outcome = OUTCOME_OK
            elif plan == "rejected":
                outcome = OUTCOME_REJECTED
            else:
                outcome = OUTCOME_AMBIGUOUS
                if plan == "amb_wire" and op["op"] == "put":
                    wire_puts.append((op["key"], op["val"]))
            e_rec: dict[str, Any] = {
                "type": "end",
                "workload": WORKLOAD_DICT_HOT,
                "client": c,
                "seq": op["seq"],
                "outcome": outcome,
                "end_ns": c_now(c),
                "key": op["key"],
            }
            if op["op"] == "get" and outcome == OUTCOME_OK:
                e_rec["value"] = op["ret"]
            elif op["op"] == "put":
                e_rec["value"] = op["val"]
            records.append(e_rec)

    # Phase 2: surviving clients perform final_get on every key; delayed wire puts may still commit!
    surviving = [c for c in clients if c not in killed]
    final_tasks = [(c, k) for c in surviving for k in keys]
    rng.shuffle(final_tasks)
    for c, k in final_tasks:
        while wire_puts and rng.random() < 0.25:
            wk, wv = wire_puts.pop(rng.randrange(len(wire_puts)))
            apply_put(wk, wv)
        t0 = c_now(c)
        val = reg[k]
        t1 = c_now(c)
        records.extend(b.op(WORKLOAD_DICT_HOT, c, "final_get", k, val, start_ns=t0, end_ns=t1))

    return records, faults_injected


class DictHotPropertyTests(unittest.TestCase):
    """Seeded property tests: 0 false positives on linearizable model, measured detection on bugs."""

    SOUNDNESS_SEEDS = 2000
    BUG_SEEDS = 500

    def test_linearizable_model_never_flagged(self) -> None:
        for seed in range(self.SOUNDNESS_SEEDS):
            recs, _ = _simulate_linearizable_dict_hot(seed, bug=None)
            summary = check_history_records(recs)
            self.assertTrue(
                summary["ok"],
                msg=f"false positive on linearizable seed={seed}: {json.dumps(summary['workloads'][WORKLOAD_DICT_HOT]['violations'], indent=2)}",
            )

    def test_injected_bugs_detected(self) -> None:
        rates: dict[str, tuple[int, int]] = {}
        for bug_name in (
            "phantom_value",
            "stale_read_once",
            "stale_read_25pct",
            "lost_write_once",
            "lost_write_25pct",
        ):
            detected = 0
            injected_runs = 0
            for seed in range(self.BUG_SEEDS):
                recs, n_faults = _simulate_linearizable_dict_hot(10_000 + seed, bug=bug_name)
                if n_faults == 0:
                    continue
                injected_runs += 1
                summary = check_history_records(recs)
                if not summary["ok"]:
                    detected += 1
            rates[bug_name] = (detected, injected_runs)

        # Phantom value must be caught on 100% of runs where it fired.
        self.assertGreater(rates["phantom_value"][1], int(self.BUG_SEEDS * 0.95), msg=str(rates))
        self.assertEqual(rates["phantom_value"][0], rates["phantom_value"][1], msg=str(rates))
        # Lower bounds on the fixed seeds; the measured counts are in the README ("What a green `dict_hot` row means").
        self.assertGreater(rates["stale_read_once"][0], int(rates["stale_read_once"][1] * 0.40), msg=str(rates))
        self.assertGreater(rates["stale_read_25pct"][0], int(rates["stale_read_25pct"][1] * 0.85), msg=str(rates))
        self.assertGreater(rates["lost_write_once"][0], int(rates["lost_write_once"][1] * 0.10), msg=str(rates))
        self.assertGreater(rates["lost_write_25pct"][0], int(rates["lost_write_25pct"][1] * 0.50), msg=str(rates))


class RvisorQueueAutoAckTests(unittest.TestCase):
    """Unit tests for `RvisorAdapter(queue_ack=...)` mapping, labels, drain, and checker budget."""

    def _make_adapter(self, **kwargs: object) -> tuple[_StubSdk, RvisorAdapter]:
        sdk = _StubSdk()
        adapter = RvisorAdapter(
            ["127.0.0.1:4001", "127.0.0.1:4002", "127.0.0.1:4003"],
            sdk=sdk,
            **kwargs,  # type: ignore[arg-type]
        )
        return sdk, adapter

    def test_invalid_queue_ack_rejected(self) -> None:
        sdk = _StubSdk()
        with self.assertRaises(ValueError):
            RvisorAdapter(["127.0.0.1:4001"], queue_ack="bogus", sdk=sdk)

    def test_labels_and_visibility_timeout_explicit_vs_auto(self) -> None:
        _, exp = self._make_adapter(queue_visibility_timeout=7.5, queue_ack="explicit")
        self.assertEqual(exp.labels()["queue_removal"], "claim_ack")
        self.assertEqual(exp.open_queue("q").visibility_timeout_s, 7.5)

        _, auto = self._make_adapter(queue_visibility_timeout=7.5, queue_ack="auto")
        self.assertEqual(auto.labels()["queue_removal"], "one_call")
        self.assertEqual(auto.open_queue("q").visibility_timeout_s, 0.0)

    def test_auto_ack_one_call_and_error_mapping(self) -> None:
        sdk, adapter = self._make_adapter(queue_visibility_timeout=5.0, queue_ack="auto")
        q = adapter.open_queue("q")
        self.assertEqual(q.visibility_timeout_s, 0.0)

        seen_calls: list[tuple[int, float, bool]] = []
        ack_calls: list[tuple[int, ...]] = []

        m1, m2 = sdk._Msg(b"p1", 0), sdk._Msg(b"p2", 0)

        def _ok_get_many(n: int, timeout: float, auto_ack: bool, consumer: str) -> list[Any]:
            seen_calls.append((n, timeout, auto_ack))
            return [m1] if n == 1 else [m1, m2]

        def _fail_ack(*dids: int) -> int:
            ack_calls.append(dids)
            raise AssertionError("ack() must never be called in queue_ack='auto' mode")

        sdk.queue_get_many_fn = _ok_get_many
        sdk.queue_ack_fn = _fail_ack

        self.assertEqual(q.get(timeout=0.05), b"p1")
        self.assertEqual(q.get_many(2, timeout=0.1), [b"p1", b"p2"])
        self.assertEqual(q.get_many(0, timeout=0.1), [])
        self.assertEqual(ack_calls, [])
        self.assertEqual(seen_calls, [(1, 0.05, True), (2, 0.1, True)])

        # NotLeaderError -> Rejected and updates target to hinted leader.
        sdk.queue_get_many_fn = lambda n, t, aa, c: (_ for _ in ()).throw(
            sdk.NotLeaderError("not leader", leader_addr="127.0.0.1:4003")
        )
        with self.assertRaises(Rejected):
            q.get(timeout=0.05)
        self.assertEqual(adapter._current_target()[0], 2)

        # DrainingError -> Rejected and rotates target.
        sdk.queue_get_many_fn = lambda n, t, aa, c: (_ for _ in ()).throw(sdk.DrainingError("draining"))
        with self.assertRaises(Rejected):
            q.get_many(2, timeout=0.05)
        self.assertNotEqual(adapter._current_target()[0], 2)

        # Pre-send connect failure (non-idempotent) -> Rejected.
        sdk.queue_get_many_fn = lambda n, t, aa, c: (_ for _ in ()).throw(
            sdk.TransportError("failed to connect to RVDT server rvdt://127.0.0.1:4001: connection refused")
        )
        with self.assertRaises(Rejected):
            q.get_many(2, timeout=0.05)

        # Generic server-side DataError -> Rejected.
        sdk.queue_get_many_fn = lambda n, t, aa, c: (_ for _ in ()).throw(sdk.DataError("invalid arg"))
        with self.assertRaises(Rejected):
            q.get(timeout=0.05)

        # DataTimeoutError -> Ambiguous with items=None (unknown removed items).
        sdk.queue_get_many_fn = lambda n, t, aa, c: (_ for _ in ()).throw(sdk.DataTimeoutError("timeout"))
        with self.assertRaises(Ambiguous) as cm_to:
            q.get(timeout=0.05)
        self.assertIsNone(cm_to.exception.items)

        with self.assertRaises(Ambiguous) as cm_to2:
            q.get_many(3, timeout=0.05)
        self.assertIsNone(cm_to2.exception.items)

        # Post-send TransportError -> Ambiguous with items=None.
        sdk.queue_get_many_fn = lambda n, t, aa, c: (_ for _ in ()).throw(
            sdk.TransportError("connection reset by peer")
        )
        with self.assertRaises(Ambiguous) as cm_tr:
            q.get_many(2, timeout=0.05)
        self.assertIsNone(cm_tr.exception.items)

    def test_auto_ack_drain_does_not_wait_out_visibility_timeout(self) -> None:
        sdk, adapter = self._make_adapter(queue_visibility_timeout=10.0, queue_ack="auto")
        calls = 0

        def _get_many(n: int, timeout: float, auto_ack: bool, consumer: str) -> list[Any]:
            nonlocal calls
            calls += 1
            if calls == 1:
                raise sdk.DataTimeoutError("lost reply")
            return []

        sdk.queue_get_many_fn = _get_many
        cfg = WorkloadConfig(
            name_prefix="auto-drain",
            num_clients=2,
            queue_get_timeout_s=0.01,
            queue_visibility_timeout_s=10.0,
            drain_idle_rounds=2,
            drain_timeout_s=5.0,
        )
        rec = InMemoryRecorder(
            workload=WORKLOAD_QUEUE_MPMC, adapter=adapter.name, labels=adapter.labels()
        )
        cons = QueueConsumerClient(adapter, cfg, "q-c0", 0)
        outcome, count = cons.step(rec, timeout=0.01)
        self.assertEqual((outcome, count), (OUTCOME_AMBIGUOUS, 0))
        self.assertFalse(cons.saw_ambiguous_claim)

        t0 = time.monotonic()
        cons.drain(rec)
        elapsed = time.monotonic() - t0
        self.assertLess(elapsed, 2.0, "auto-ack drain must not wait out visibility timeout")

    def test_checker_ambiguous_budget_explicit_vs_auto(self) -> None:
        # Claim/ack mode: ambiguous claim (claimed_items=[]) adds 0 budget -> missing item is flagged.
        b = _PairBuilder()
        recs_claim_fail = [
            {
                "type": "meta",
                "workload": WORKLOAD_QUEUE_MPMC,
                "adapter": "rvisor",
                "labels": {"runtime": "rvisor", "consistency": "linearizable", "durability": "raft", "queue_removal": "claim_ack"},
            },
            *b.op(WORKLOAD_QUEUE_MPMC, "q-p0", "put", "q-p0:0", "q-p0:0"),
            *b.op(
                WORKLOAD_QUEUE_MPMC, "q-c0", "get", None, None, OUTCOME_AMBIGUOUS,
                start_meta={"max_items": 1}, meta={"claimed_items": []},
            ),
        ]
        s_cf = check_history_records(recs_claim_fail)
        self.assertFalse(s_cf["ok"])
        self.assertIn("queue_dropped_item", _violation_kinds(s_cf, WORKLOAD_QUEUE_MPMC))
        m_cf = s_cf["workloads"][WORKLOAD_QUEUE_MPMC]["metrics"]
        self.assertEqual((m_cf["ambig_get_unknown_budget"], m_cf["excused_missing"]), (0, 0))

        # One-call mode: ambiguous get_many (claimed_items=None, max_items=2) excuses up to 2 missing items, not 3.
        b2 = _PairBuilder()
        base_auto = [
            {
                "type": "meta",
                "workload": WORKLOAD_QUEUE_MPMC,
                "adapter": "rvisor",
                "labels": {"runtime": "rvisor", "consistency": "linearizable", "durability": "raft", "queue_removal": "one_call"},
            },
            *b2.op(WORKLOAD_QUEUE_MPMC, "q-p0", "put", "q-p0:0", "q-p0:0"),
            *b2.op(WORKLOAD_QUEUE_MPMC, "q-p0", "put", "q-p0:1", "q-p0:1"),
            *b2.op(
                WORKLOAD_QUEUE_MPMC, "q-c0", "get_many", None, None, OUTCOME_AMBIGUOUS,
                start_meta={"max_items": 2}, meta={"claimed_items": None},
            ),
        ]
        s_auto = check_history_records(base_auto)
        self.assertTrue(s_auto["ok"])
        m = s_auto["workloads"][WORKLOAD_QUEUE_MPMC]["metrics"]
        self.assertEqual((m["ambig_get_unknown_budget"], m["excused_missing"]), (2, 2))
        over = base_auto + b2.op(WORKLOAD_QUEUE_MPMC, "q-p0", "put", "q-p0:2", "q-p0:2")
        s_over = check_history_records(over)
        self.assertFalse(s_over["ok"])
        self.assertIn("queue_dropped_item", _violation_kinds(s_over, WORKLOAD_QUEUE_MPMC))

    def test_cli_queue_ack_validation(self) -> None:
        buf_out, buf_err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(buf_out), contextlib.redirect_stderr(buf_err):
            rc = cli_main(["run", "--adapter", "memory", "--queue-ack", "invalid"])
        self.assertEqual(rc, 2)


if __name__ == "__main__":
    unittest.main()
