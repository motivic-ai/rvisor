"""Unit tests for `data_workloads` reference adapter, fault variants, and checker."""

from __future__ import annotations

import contextlib
import io
import json
from pathlib import Path
import tempfile
import unittest

from data_workloads import (
    ALL_WORKLOADS,
    CounterClient,
    DictRwClient,
    FaultyMemoryAdapter,
    HistoryRecorder,
    InMemoryRecorder,
    LockFencingClient,
    MemoryAdapter,
    OUTCOME_AMBIGUOUS,
    OUTCOME_OK,
    OUTCOME_REJECTED,
    QueueConsumerClient,
    QueueProducerClient,
    RingAppenderClient,
    RingReaderClient,
    WORKLOAD_COUNTER_CONTEND,
    WORKLOAD_DICT_RW,
    WORKLOAD_LOCK_FENCING,
    WORKLOAD_QUEUE_MPMC,
    WORKLOAD_RING_FANOUT,
    WorkloadConfig,
    check_history_files,
    check_history_records,
    run_workload_threaded,
)
from data_workloads.__main__ import main as cli_main
from data_workloads.memory import (
    FAULT_ACCEPT_STALE_FENCING_TOKEN,
    FAULT_DICT_NON_MONOTONIC_READ,
    FAULT_DICT_UNWRITTEN_VALUE,
    FAULT_DROP_ACKED_QUEUE_ITEM,
    FAULT_DUPLICATE_QUEUE_DELIVERY,
    FAULT_LOCK_DUPLICATE_TOKEN,
    FAULT_LOSE_ACKED_COUNTER_ADD,
    FAULT_RING_REPEAT_SEQ,
    FAULT_RING_SKIP_SEQ,
)


def _violation_kinds(summary: dict, workload: str) -> set[str]:
    wl = summary["workloads"][workload]
    return {v["kind"] for v in wl["violations"]}


class ReferenceAdapterTests(unittest.TestCase):
    """The thread-safe in-process reference adapter must pass every workload."""

    def test_memory_adapter_passes_all_workloads(self) -> None:
        adapter = MemoryAdapter()
        cfg = WorkloadConfig(
            name_prefix="ref",
            num_clients=4,
            ops_per_client=20,
            payload_bytes=64,
            lock_ttl_s=0.03,
            lock_acquire_timeout_s=0.5,
            stall_prob=0.4,
            stall_multiplier=1.8,
            queue_get_timeout_s=0.02,
            drain_idle_rounds=2,
        )
        with tempfile.TemporaryDirectory(prefix="dw-ref-") as tmp:
            files: list[Path] = []
            for wl in ALL_WORKLOADS:
                p = Path(tmp) / f"{wl}.jsonl"
                with HistoryRecorder(
                    p, workload=wl, adapter=adapter.name, labels=adapter.labels()
                ) as rec:
                    run_workload_threaded(wl, adapter, cfg, rec)
                files.append(p)

            summary = check_history_files(files)
            self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))
            self.assertEqual(summary["total_violations"], 0)
            for wl in ALL_WORKLOADS:
                info = summary["workloads"][wl]
                self.assertEqual(info["violation_count"], 0)
                self.assertGreater(info["outcomes"]["ok"], 0)
                self.assertEqual(info["labels"]["runtime"], "memory")
                self.assertEqual(info["labels"]["consistency"], "linearizable")
                self.assertEqual(info["labels"]["durability"], "memory")

            lock_metrics = summary["workloads"][WORKLOAD_LOCK_FENCING]["metrics"]
            self.assertGreater(
                lock_metrics["stale_writes_refused"] + lock_metrics["lock_takeovers"],
                0,
                msg=f"expected at least one stale write refusal or takeover: {lock_metrics}",
            )

    def test_step_form_drives_all_primitives(self) -> None:
        adapter = MemoryAdapter()
        cfg = WorkloadConfig(
            name_prefix="step",
            num_clients=2,
            ops_per_client=10,
            payload_bytes=32,
            lock_ttl_s=0.03,
            lock_acquire_timeout_s=0.2,
            stall_prob=0.0,
            queue_get_timeout_s=0.01,
            drain_idle_rounds=2,
        )
        rec = InMemoryRecorder(adapter=adapter.name, labels=adapter.labels())

        d0 = DictRwClient(adapter, cfg, "d0", 0)
        d1 = DictRwClient(adapter, cfg, "d1", 1)
        for _ in range(8):
            d0.step(rec)
            d1.step(rec)
        d0.final_read(rec)
        d1.final_read(rec)

        qp = QueueProducerClient(adapter, cfg, "qp0", 0)
        qc = QueueConsumerClient(adapter, cfg, "qc0", 0)
        for _ in range(8):
            qp.step(rec)
            qc.step(rec)
        qc.drain(rec)

        c0 = CounterClient(adapter, cfg, "c0", 0)
        for _ in range(8):
            c0.step(rec)
        c0.final_read(rec)

        l0 = LockFencingClient(adapter, cfg, "l0", 0)
        for _ in range(5):
            l0.step(rec)

        ra = RingAppenderClient(adapter, cfg, "ra0", 0)
        rr = RingReaderClient(adapter, cfg, "rr0", 0)
        for _ in range(8):
            ra.step(rec)
            rr.step(rec)
        rr.drain(rec)

        summary = check_history_records(rec.records)
        self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))
        self.assertEqual(set(summary["workloads"].keys()), set(ALL_WORKLOADS))

    def test_ring_lag_and_seek_recovery_is_valid(self) -> None:
        adapter = MemoryAdapter(ring_capacity=4)
        cfg = WorkloadConfig(
            name_prefix="lag",
            num_clients=2,
            ops_per_client=20,
            payload_bytes=24,
            ring_read_batch=2,
            drain_idle_rounds=2,
        )
        rec = InMemoryRecorder(
            workload=WORKLOAD_RING_FANOUT,
            adapter=adapter.name,
            labels=adapter.labels(),
        )
        app = RingAppenderClient(adapter, cfg, "a0", 0)
        rdr = RingReaderClient(adapter, cfg, "r0", 0)

        # Read initial two entries, then overflow the ring past capacity=4.
        for _ in range(2):
            app.step(rec)
        rdr.step(rec)
        for _ in range(12):
            app.step(rec)
        # Next read must hit RingLagged, record lag, seek_earliest, and recover cleanly.
        rdr.step(rec)
        rdr.drain(rec)

        summary = check_history_records(rec.records)
        self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))
        metrics = summary["workloads"][WORKLOAD_RING_FANOUT]["metrics"]
        self.assertGreaterEqual(metrics["lag_events"], 1)


class FaultInjectionTests(unittest.TestCase):
    """Every fault-injecting variant must be caught with the expected violation kind."""

    def _run_fault(
        self,
        fault: str,
        workload: str,
        *,
        cfg: WorkloadConfig | None = None,
        consistency: str = "linearizable",
    ) -> dict:
        adapter = FaultyMemoryAdapter(fault, consistency=consistency)
        if cfg is None:
            cfg = WorkloadConfig(
                name_prefix=f"fault-{fault}",
                num_clients=4,
                ops_per_client=25,
                payload_bytes=48,
                lock_ttl_s=0.04,
                lock_acquire_timeout_s=0.5,
                stall_prob=0.5,
                stall_multiplier=2.0,
                queue_get_timeout_s=0.02,
                drain_idle_rounds=2,
            )
        rec = InMemoryRecorder(
            workload=workload, adapter=adapter.name, labels=adapter.labels()
        )
        run_workload_threaded(workload, adapter, cfg, rec)
        return check_history_records(rec.records)

    def test_fault_drop_acked_queue_item(self) -> None:
        summary = self._run_fault(FAULT_DROP_ACKED_QUEUE_ITEM, WORKLOAD_QUEUE_MPMC)
        self.assertFalse(summary["ok"])
        self.assertIn(
            "queue_dropped_item",
            _violation_kinds(summary, WORKLOAD_QUEUE_MPMC),
        )

    def test_fault_duplicate_queue_delivery(self) -> None:
        summary = self._run_fault(FAULT_DUPLICATE_QUEUE_DELIVERY, WORKLOAD_QUEUE_MPMC)
        self.assertFalse(summary["ok"])
        self.assertIn(
            "queue_duplicate_delivery",
            _violation_kinds(summary, WORKLOAD_QUEUE_MPMC),
        )

    def test_fault_lose_acked_counter_add(self) -> None:
        summary = self._run_fault(FAULT_LOSE_ACKED_COUNTER_ADD, WORKLOAD_COUNTER_CONTEND)
        self.assertFalse(summary["ok"])
        kinds = _violation_kinds(summary, WORKLOAD_COUNTER_CONTEND)
        self.assertTrue(
            "counter_final_out_of_range" in kinds
            or "counter_duplicate_add_value" in kinds,
            msg=f"unexpected violation kinds: {kinds}",
        )

    def test_fault_accept_stale_fencing_token(self) -> None:
        cfg = WorkloadConfig(
            name_prefix="fault-stale-fence",
            num_clients=4,
            ops_per_client=20,
            payload_bytes=48,
            lock_ttl_s=0.04,
            lock_acquire_timeout_s=0.5,
            stall_prob=0.6,
            stall_multiplier=2.5,
        )
        summary = self._run_fault(
            FAULT_ACCEPT_STALE_FENCING_TOKEN, WORKLOAD_LOCK_FENCING, cfg=cfg
        )
        self.assertFalse(summary["ok"], msg=json.dumps(summary, indent=2))
        self.assertIn(
            "lock_stale_token_accepted",
            _violation_kinds(summary, WORKLOAD_LOCK_FENCING),
        )

    def test_fault_lock_duplicate_token(self) -> None:
        summary = self._run_fault(FAULT_LOCK_DUPLICATE_TOKEN, WORKLOAD_LOCK_FENCING)
        self.assertFalse(summary["ok"])
        self.assertIn(
            "lock_duplicate_token",
            _violation_kinds(summary, WORKLOAD_LOCK_FENCING),
        )

    def test_fault_dict_unwritten_value(self) -> None:
        cfg = WorkloadConfig(
            name_prefix="fault-unwritten",
            num_clients=2,
            ops_per_client=40,
            keys_per_client=2,
            write_ratio=0.4,
        )
        summary = self._run_fault(FAULT_DICT_UNWRITTEN_VALUE, WORKLOAD_DICT_RW, cfg=cfg)
        self.assertFalse(summary["ok"], msg=json.dumps(summary, indent=2))
        self.assertIn(
            "dict_phantom_value",
            _violation_kinds(summary, WORKLOAD_DICT_RW),
        )

    def test_fault_dict_non_monotonic_read_linearizable_vs_eventual(self) -> None:
        cfg = WorkloadConfig(
            name_prefix="fault-nonmono",
            num_clients=1,
            ops_per_client=30,
            keys_per_client=1,
            write_ratio=0.5,
        )
        # Under linearizable reads, reading an older version is a violation.
        summary_lin = self._run_fault(
            FAULT_DICT_NON_MONOTONIC_READ,
            WORKLOAD_DICT_RW,
            cfg=cfg,
            consistency="linearizable",
        )
        self.assertFalse(summary_lin["ok"], msg=json.dumps(summary_lin, indent=2))
        self.assertIn(
            "dict_non_monotonic_read",
            _violation_kinds(summary_lin, WORKLOAD_DICT_RW),
        )

        # Under eventual reads, the monotonic read check is disabled.
        summary_ev = self._run_fault(
            FAULT_DICT_NON_MONOTONIC_READ,
            WORKLOAD_DICT_RW,
            cfg=cfg,
            consistency="eventual",
        )
        self.assertNotIn(
            "dict_non_monotonic_read",
            _violation_kinds(summary_ev, WORKLOAD_DICT_RW),
        )

    def test_fault_ring_skip_seq(self) -> None:
        summary = self._run_fault(FAULT_RING_SKIP_SEQ, WORKLOAD_RING_FANOUT)
        self.assertFalse(summary["ok"], msg=json.dumps(summary, indent=2))
        self.assertIn(
            "ring_seq_gap",
            _violation_kinds(summary, WORKLOAD_RING_FANOUT),
        )

    def test_fault_ring_repeat_seq(self) -> None:
        summary = self._run_fault(FAULT_RING_REPEAT_SEQ, WORKLOAD_RING_FANOUT)
        self.assertFalse(summary["ok"], msg=json.dumps(summary, indent=2))
        kinds = _violation_kinds(summary, WORKLOAD_RING_FANOUT)
        self.assertIn("ring_duplicate_append_seq", kinds)


class AmbiguousAndEdgeCaseTests(unittest.TestCase):
    """Ambiguous outcomes must be accepted in both resolutions (applied or not)."""

    @staticmethod
    def _op(
        workload: str,
        client: str,
        op: str,
        key: str | None,
        value: object,
        outcome: str = OUTCOME_OK,
        start_ns: int = 1000,
        end_ns: int = 2000,
        meta: dict | None = None,
    ) -> dict:
        rec: dict = {
            "workload": workload,
            "client": client,
            "op": op,
            "key": key,
            "value": value,
            "outcome": outcome,
            "start_ns": start_ns,
            "end_ns": end_ns,
        }
        if meta is not None:
            rec["meta"] = meta
        return rec

    def test_queue_ambiguous_put_both_resolutions_and_inversions(self) -> None:
        meta_rec = {
            "type": "meta",
            "workload": WORKLOAD_QUEUE_MPMC,
            "adapter": "test",
            "labels": {"runtime": "test", "consistency": "linearizable", "durability": "raft"},
        }
        base = [
            meta_rec,
            self._op(WORKLOAD_QUEUE_MPMC, "p0", "put", "p0:0", "p0:0", OUTCOME_OK),
            self._op(WORKLOAD_QUEUE_MPMC, "p0", "put", "p0:1", "p0:1", OUTCOME_AMBIGUOUS),
            self._op(WORKLOAD_QUEUE_MPMC, "p0", "put", "p0:2", "p0:2", OUTCOME_OK),
            self._op(WORKLOAD_QUEUE_MPMC, "p0", "put", "p0:3", "p0:3", OUTCOME_REJECTED),
        ]

        # Resolution 1: ambiguous p0:1 NOT applied; delivered out-of-order (p0:2 before p0:0).
        res_not_applied = base + [
            self._op(WORKLOAD_QUEUE_MPMC, "c0", "get", "p0:2", "p0:2", OUTCOME_OK),
            self._op(WORKLOAD_QUEUE_MPMC, "c0", "get", "p0:0", "p0:0", OUTCOME_OK),
        ]
        s1 = check_history_records(res_not_applied)
        self.assertTrue(s1["ok"], msg=json.dumps(s1, indent=2))
        self.assertEqual(s1["workloads"][WORKLOAD_QUEUE_MPMC]["metrics"]["order_inversions"], 1)

        # Resolution 2: ambiguous p0:1 WAS applied and delivered once.
        res_applied = base + [
            self._op(WORKLOAD_QUEUE_MPMC, "c0", "get", "p0:0", "p0:0", OUTCOME_OK),
            self._op(WORKLOAD_QUEUE_MPMC, "c0", "get", "p0:1", "p0:1", OUTCOME_OK),
            self._op(WORKLOAD_QUEUE_MPMC, "c0", "get", "p0:2", "p0:2", OUTCOME_OK),
        ]
        s2 = check_history_records(res_applied)
        self.assertTrue(s2["ok"], msg=json.dumps(s2, indent=2))

        # Ambiguous put delivered TWICE is still a violation.
        res_dup = res_applied + [
            self._op(WORKLOAD_QUEUE_MPMC, "c1", "get", "p0:1", "p0:1", OUTCOME_OK),
        ]
        s3 = check_history_records(res_dup)
        self.assertFalse(s3["ok"])
        self.assertIn("queue_duplicate_delivery", _violation_kinds(s3, WORKLOAD_QUEUE_MPMC))

        # Rejected put delivered is a phantom violation.
        res_rej = res_not_applied + [
            self._op(WORKLOAD_QUEUE_MPMC, "c1", "get", "p0:3", "p0:3", OUTCOME_OK),
        ]
        s4 = check_history_records(res_rej)
        self.assertFalse(s4["ok"])
        self.assertIn("queue_phantom_delivery", _violation_kinds(s4, WORKLOAD_QUEUE_MPMC))

    def test_queue_ambiguous_get_both_resolutions(self) -> None:
        base = [
            self._op(WORKLOAD_QUEUE_MPMC, "p0", "put", "p0:0", "p0:0", OUTCOME_OK),
            self._op(
                WORKLOAD_QUEUE_MPMC,
                "c0",
                "get",
                None,
                None,
                OUTCOME_AMBIGUOUS,
                meta={"claimed_items": ["p0:0"], "max_items": 1},
            ),
        ]
        # Resolution 1: ambiguous ack committed -> 0 ok deliveries is valid.
        self.assertTrue(check_history_records(base)["ok"])
        # Resolution 2: ambiguous ack did not commit -> redelivered once with ok is valid.
        redel = base + [
            self._op(WORKLOAD_QUEUE_MPMC, "c1", "get", "p0:0", "p0:0", OUTCOME_OK),
        ]
        self.assertTrue(check_history_records(redel)["ok"])
        # Delivering a DIFFERENT missing item that was NOT in claimed_items fails.
        missing_other = base + [
            self._op(WORKLOAD_QUEUE_MPMC, "p0", "put", "p0:1", "p0:1", OUTCOME_OK),
        ]
        s_miss = check_history_records(missing_other)
        self.assertFalse(s_miss["ok"])
        self.assertIn("queue_dropped_item", _violation_kinds(s_miss, WORKLOAD_QUEUE_MPMC))

    def test_dict_ambiguous_put_both_resolutions(self) -> None:
        meta_rec = {
            "type": "meta",
            "workload": WORKLOAD_DICT_RW,
            "adapter": "test",
            "labels": {"runtime": "test", "consistency": "linearizable", "durability": "raft"},
        }
        base = [
            meta_rec,
            self._op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 1, OUTCOME_OK),
            self._op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 2, OUTCOME_AMBIGUOUS),
            self._op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 3, OUTCOME_REJECTED),
        ]
        # Resolution 1: ambiguous v2 did NOT apply -> final read == 1.
        s1 = check_history_records(
            base + [self._op(WORKLOAD_DICT_RW, "c0", "final_get", "k:0:0", 1, OUTCOME_OK)]
        )
        self.assertTrue(s1["ok"], msg=json.dumps(s1, indent=2))

        # Resolution 2: ambiguous v2 DID apply -> reader and final read see 2.
        s2 = check_history_records(
            base
            + [
                self._op(WORKLOAD_DICT_RW, "c1", "get", "k:0:0", 2, OUTCOME_OK),
                self._op(WORKLOAD_DICT_RW, "c0", "final_get", "k:0:0", 2, OUTCOME_OK),
            ]
        )
        self.assertTrue(s2["ok"], msg=json.dumps(s2, indent=2))

        # Rejected v3 appearing is a violation.
        s3 = check_history_records(
            base + [self._op(WORKLOAD_DICT_RW, "c1", "get", "k:0:0", 3, OUTCOME_OK)]
        )
        self.assertFalse(s3["ok"])
        self.assertIn("dict_phantom_value", _violation_kinds(s3, WORKLOAD_DICT_RW))

        # Stale final read (None when v1 was acked) is a violation.
        s4 = check_history_records(
            base + [self._op(WORKLOAD_DICT_RW, "c0", "final_get", "k:0:0", None, OUTCOME_OK)]
        )
        self.assertFalse(s4["ok"])
        self.assertIn("dict_stale_final_read", _violation_kinds(s4, WORKLOAD_DICT_RW))

    def test_counter_ambiguous_add_both_resolutions(self) -> None:
        base = [
            self._op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", 1, OUTCOME_OK, meta={"delta": 1}),
            self._op(WORKLOAD_COUNTER_CONTEND, "c1", "add", "ctr", None, OUTCOME_AMBIGUOUS, meta={"delta": 1}),
            self._op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", None, OUTCOME_REJECTED, meta={"delta": 1}),
        ]
        # Resolution 1: ambiguous add did not apply (final=1).
        s1 = check_history_records(
            base + [self._op(WORKLOAD_COUNTER_CONTEND, "c0", "final_get", "ctr", 1)]
        )
        self.assertTrue(s1["ok"])
        # Resolution 2: ambiguous add did apply (final=2).
        s2 = check_history_records(
            base + [self._op(WORKLOAD_COUNTER_CONTEND, "c0", "final_get", "ctr", 2)]
        )
        self.assertTrue(s2["ok"])
        # Out of range: final=3 (exceeds acked + ambiguous).
        s3 = check_history_records(
            base + [self._op(WORKLOAD_COUNTER_CONTEND, "c0", "final_get", "ctr", 3)]
        )
        self.assertFalse(s3["ok"])
        self.assertIn("counter_final_out_of_range", _violation_kinds(s3, WORKLOAD_COUNTER_CONTEND))

    def test_ring_ambiguous_append_both_resolutions(self) -> None:
        base = [
            self._op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:0", 0, OUTCOME_OK),
            self._op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:1", None, OUTCOME_AMBIGUOUS),
        ]
        # Resolution 1: a0:1 did not commit -> next ok append gets seq 1.
        r1 = base + [
            self._op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:2", 1, OUTCOME_OK),
            self._op(WORKLOAD_RING_FANOUT, "r0", "read", "r0", [[0, "a0:0"], [1, "a0:2"]], OUTCOME_OK),
        ]
        self.assertTrue(check_history_records(r1)["ok"])

        # Resolution 2: a0:1 DID commit at seq 1 -> next ok append gets seq 2.
        r2 = base + [
            self._op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:2", 2, OUTCOME_OK),
            self._op(
                WORKLOAD_RING_FANOUT,
                "r0",
                "read",
                "r0",
                [[0, "a0:0"], [1, "a0:1"], [2, "a0:2"]],
                OUTCOME_OK,
            ),
        ]
        self.assertTrue(check_history_records(r2)["ok"])

        # Reading an item never appended is a violation.
        r3 = base + [
            self._op(
                WORKLOAD_RING_FANOUT,
                "r0",
                "read",
                "r0",
                [[0, "a0:0"], [1, "phantom:99"]],
                OUTCOME_OK,
            ),
        ]
        s3 = check_history_records(r3)
        self.assertFalse(s3["ok"])
        self.assertIn("ring_phantom_item", _violation_kinds(s3, WORKLOAD_RING_FANOUT))

    def test_lock_ambiguous_outcomes_both_resolutions(self) -> None:
        base = [
            self._op(WORKLOAD_LOCK_FENCING, "c0", "acquire", "lk", 1, OUTCOME_OK),
            self._op(
                WORKLOAD_LOCK_FENCING,
                "c0",
                "reg_cas",
                "register",
                {"token": 1, "expected_version": 0, "swapped": True, "new_version": 1},
                OUTCOME_OK,
            ),
            self._op(WORKLOAD_LOCK_FENCING, "c1", "acquire", "lk", None, OUTCOME_AMBIGUOUS),
            self._op(WORKLOAD_LOCK_FENCING, "c0", "acquire", "lk", 3, OUTCOME_OK),
            self._op(
                WORKLOAD_LOCK_FENCING,
                "c0",
                "reg_cas",
                "register",
                {"token": 3, "expected_version": 1, "swapped": False, "new_version": 0},
                OUTCOME_AMBIGUOUS,
            ),
        ]
        # Resolution 1: ambiguous CAS did not commit -> next holder (token 4) writes at ver 2.
        r1 = base + [
            self._op(WORKLOAD_LOCK_FENCING, "c1", "acquire", "lk", 4, OUTCOME_OK),
            self._op(
                WORKLOAD_LOCK_FENCING,
                "c1",
                "reg_cas",
                "register",
                {"token": 4, "expected_version": 1, "swapped": True, "new_version": 2},
                OUTCOME_OK,
            ),
        ]
        self.assertTrue(check_history_records(r1)["ok"])

        # Resolution 2: ambiguous CAS DID commit at ver 2 (token 3) -> next holder reads ver 2 & writes ver 3.
        r2 = base + [
            self._op(WORKLOAD_LOCK_FENCING, "c1", "acquire", "lk", 4, OUTCOME_OK),
            self._op(
                WORKLOAD_LOCK_FENCING,
                "c1",
                "reg_read",
                "register",
                {"token": 3, "version": 2},
                OUTCOME_OK,
            ),
            self._op(
                WORKLOAD_LOCK_FENCING,
                "c1",
                "reg_cas",
                "register",
                {"token": 4, "expected_version": 2, "swapped": True, "new_version": 3},
                OUTCOME_OK,
            ),
        ]
        self.assertTrue(check_history_records(r2)["ok"])

        # Stale token observed at a higher register version is caught even if CAS was ambiguous.
        r_bad = base + [
            self._op(
                WORKLOAD_LOCK_FENCING,
                "c1",
                "reg_read",
                "register",
                {"token": 0, "version": 2},
                OUTCOME_OK,
            ),
        ]
        s_bad = check_history_records(r_bad)
        self.assertFalse(s_bad["ok"])
        self.assertIn("lock_stale_token_accepted", _violation_kinds(s_bad, WORKLOAD_LOCK_FENCING))

    def test_cross_client_skewed_clocks_do_not_break_checker(self) -> None:
        # Client c1's monotonic clock is 1_000_000 seconds behind c0's clock.
        recs = [
            {
                "type": "meta",
                "workload": WORKLOAD_DICT_RW,
                "adapter": "test",
                "labels": {"runtime": "test", "consistency": "linearizable", "durability": "raft"},
            },
            self._op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 1, start_ns=10**15, end_ns=10**15 + 500_000),
            self._op(WORKLOAD_DICT_RW, "c1", "get", "k:0:0", 1, start_ns=100, end_ns=300_100),
            self._op(WORKLOAD_DICT_RW, "c0", "final_get", "k:0:0", 1, start_ns=10**15 + 1_000_000, end_ns=10**15 + 1_500_000),
        ]
        summary = check_history_records(recs)
        self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))
        self.assertLess(summary["workloads"][WORKLOAD_DICT_RW]["duration_s"], 1.0)


class CliExitCodeTests(unittest.TestCase):
    """CLI `run` and `check` must return 0 (clean), 1 (violation), 2 (bad input)."""

    def test_cli_run_and_check_exit_codes(self) -> None:
        def _run_cli(argv: list[str]) -> tuple[int, str, str]:
            out_buf = io.StringIO()
            err_buf = io.StringIO()
            with contextlib.redirect_stdout(out_buf), contextlib.redirect_stderr(err_buf):
                rc = cli_main(argv)
            return rc, out_buf.getvalue(), err_buf.getvalue()

        with tempfile.TemporaryDirectory(prefix="dw-cli-") as tmp:
            out_dir = Path(tmp) / "run_out"
            rc, stdout, _stderr = _run_cli(
                [
                    "run",
                    "--adapter",
                    "memory",
                    "--workloads",
                    "comparable",
                    "--clients",
                    "2",
                    "--ops",
                    "10",
                    "--out-dir",
                    str(out_dir),
                ]
            )
            self.assertEqual(rc, 0)
            self.assertIn("workload=dict_rw", stdout)
            self.assertIn("workload=queue_mpmc", stdout)
            self.assertIn("runtime=memory", stdout)
            self.assertTrue((out_dir / "summary.json").is_file())

            # Check clean history files -> exit 0
            rc_check_ok, check_out, _ = _run_cli(["check", str(out_dir)])
            self.assertEqual(rc_check_ok, 0)
            parsed = json.loads(check_out)
            self.assertTrue(parsed["ok"])

            # Check violating history -> exit 1
            bad_val = Path(tmp) / "violation.jsonl"
            bad_val.write_text(
                json.dumps(
                    {
                        "workload": WORKLOAD_QUEUE_MPMC,
                        "client": "p0",
                        "op": "put",
                        "key": "p0:0",
                        "value": "p0:0",
                        "outcome": "ok",
                        "start_ns": 100,
                        "end_ns": 200,
                    }
                )
                + "\n",
                encoding="utf-8",
            )
            rc_viol, viol_out, _ = _run_cli(["check", str(bad_val)])
            self.assertEqual(rc_viol, 1)
            self.assertFalse(json.loads(viol_out)["ok"])

            # Check malformed JSON -> exit 2
            malformed = Path(tmp) / "malformed.jsonl"
            malformed.write_text("{not valid json\n", encoding="utf-8")
            rc_bad, _, _ = _run_cli(["check", str(malformed)])
            self.assertEqual(rc_bad, 2)

            # Missing file -> exit 2
            rc_miss, _, _ = _run_cli(["check", str(Path(tmp) / "does_not_exist.jsonl")])
            self.assertEqual(rc_miss, 2)


if __name__ == "__main__":
    unittest.main()
