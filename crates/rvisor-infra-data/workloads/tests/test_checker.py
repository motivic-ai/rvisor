"""Unit tests for `data_workloads` reference adapter, fault variants, and checker."""

from __future__ import annotations

import contextlib
import io
import json
from pathlib import Path
import tempfile
import time
import unittest

from data_workloads.__main__ import main as cli_main
from data_workloads.checker import check_history_files, check_history_records
from data_workloads.history import (
    BadHistoryError,
    HistoryRecorder,
    InMemoryRecorder,
    OUTCOME_AMBIGUOUS,
    OUTCOME_OK,
    OUTCOME_REJECTED,
)
from data_workloads.memory import (
    FAULT_ACCEPT_STALE_FENCING_TOKEN,
    FAULT_DICT_NON_MONOTONIC_READ,
    FAULT_DICT_UNWRITTEN_VALUE,
    FAULT_DROP_ACKED_QUEUE_ITEM,
    FAULT_DUPLICATE_QUEUE_DELIVERY,
    FAULT_LOCK_DUPLICATE_TOKEN,
    FAULT_LOSE_ACKED_COUNTER_ADD,
    FAULT_QUEUE_WRONG_QUEUE_DELIVERY,
    FAULT_RING_REPEAT_SEQ,
    FAULT_RING_SKIP_SEQ,
    FaultyMemoryAdapter,
    MemoryAdapter,
)
from data_workloads.rvisor_adapter import _is_lock_wait_timeout
from data_workloads.workloads import (
    ALL_WORKLOADS,
    CounterClient,
    DictRwClient,
    LockFencingClient,
    QueueConsumerClient,
    QueueProducerClient,
    QueueRevisionsConsumerClient,
    QueueRevisionsProducerClient,
    RingAppenderClient,
    RingReaderClient,
    WORKLOAD_COUNTER_CONTEND,
    WORKLOAD_DICT_RW,
    WORKLOAD_LOCK_FENCING,
    WORKLOAD_QUEUE_MPMC,
    WORKLOAD_QUEUE_REVISIONS,
    WORKLOAD_RING_FANOUT,
    WorkloadConfig,
    run_workload_threaded,
)


def _violation_kinds(summary: dict, workload: str) -> set[str]:
    return {v["kind"] for v in summary["workloads"][workload]["violations"]}


class _PairBuilder:
    """Helper for constructing valid two-record (`start` + `end`) test histories."""

    def __init__(self) -> None:
        self._seq: dict[tuple[str, str], int] = {}

    def start(
        self,
        workload: str,
        client: str,
        op: str,
        key: str | None,
        value: object,
        *,
        start_ns: int = 1000,
        intended_ns: int | None = None,
        meta: dict | None = None,
    ) -> dict:
        seq = self._seq.get((workload, client), 0)
        self._seq[(workload, client)] = seq + 1
        rec: dict = {
            "type": "start",
            "workload": workload,
            "client": client,
            "seq": seq,
            "op": op,
            "key": key,
            "value": value,
            "start_ns": start_ns,
        }
        if intended_ns is not None:
            rec["intended_ns"] = intended_ns
        if meta is not None:
            rec["meta"] = meta
        return rec

    def op(
        self,
        workload: str,
        client: str,
        op: str,
        key: str | None,
        value: object,
        outcome: str = OUTCOME_OK,
        *,
        start_ns: int = 1000,
        end_ns: int = 2000,
        intended_ns: int | None = None,
        start_value: object = None,
        start_meta: dict | None = None,
        meta: dict | None = None,
    ) -> list[dict]:
        s_val = value if start_value is None else start_value
        s_rec = self.start(
            workload,
            client,
            op,
            key,
            s_val,
            start_ns=start_ns,
            intended_ns=intended_ns,
            meta=start_meta,
        )
        e_rec: dict = {
            "type": "end",
            "workload": workload,
            "client": client,
            "seq": s_rec["seq"],
            "outcome": outcome,
            "end_ns": end_ns,
            "value": value,
        }
        if key is not None:
            e_rec["key"] = key
        if meta is not None:
            e_rec["meta"] = meta
        return [s_rec, e_rec]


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

            # queue_revisions must have put & delivered items on both @1 and @2.
            qrev_queues = summary["workloads"][WORKLOAD_QUEUE_REVISIONS]["metrics"]["queues"]
            self.assertEqual(set(qrev_queues.keys()), {"fnq:ref@1", "fnq:ref@2"})
            for qname, qm in qrev_queues.items():
                self.assertGreater(qm["acked_puts"], 0, msg=f"{qname} had no puts")
                self.assertEqual(qm["unique_delivered"], qm["acked_puts"])

            lock_metrics = summary["workloads"][WORKLOAD_LOCK_FENCING]["metrics"]
            self.assertGreater(
                lock_metrics["stale_writes_refused"] + lock_metrics["lock_takeovers"],
                0,
                msg=f"expected at least one stale write refusal or takeover: {lock_metrics}",
            )

    def test_step_form_with_intended_ns_and_timeouts(self) -> None:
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
        # Simulate a 5ms queueing delay behind intended_ns for every step.
        lag_ns = 5_000_000

        d0 = DictRwClient(adapter, cfg, "d0", 0)
        d1 = DictRwClient(adapter, cfg, "d1", 1)
        for _ in range(8):
            d0.step(rec, intended_ns=time.monotonic_ns() - lag_ns)
            d1.step(rec, intended_ns=time.monotonic_ns() - lag_ns)
        d0.final_read(rec)
        d1.final_read(rec)

        qp = QueueProducerClient(adapter, cfg, "qp0", 0)
        qc = QueueConsumerClient(adapter, cfg, "qc0", 0)
        for _ in range(8):
            qp.step(rec, intended_ns=time.monotonic_ns() - lag_ns)
            qc.step(rec, timeout=0.01, intended_ns=time.monotonic_ns() - lag_ns)
        qc.drain(rec)

        qrp = QueueRevisionsProducerClient(adapter, cfg, "qrp0", 0)
        qrc = QueueRevisionsConsumerClient(adapter, cfg, "qrc0", 0)
        for i in range(8):
            if i == 4:
                qrp.select_revision(2)
            qrp.step(rec, intended_ns=time.monotonic_ns() - lag_ns)
            qrc.step(rec, timeout=0.01, intended_ns=time.monotonic_ns() - lag_ns)
        qrc.drain(rec)

        c0 = CounterClient(adapter, cfg, "c0", 0)
        for _ in range(8):
            c0.step(rec, intended_ns=time.monotonic_ns() - lag_ns)
        c0.final_read(rec)

        l0 = LockFencingClient(adapter, cfg, "l0", 0)
        for _ in range(5):
            l0.step(rec, timeout=0.1, intended_ns=time.monotonic_ns() - lag_ns)

        ra = RingAppenderClient(adapter, cfg, "ra0", 0)
        rr = RingReaderClient(adapter, cfg, "rr0", 0)
        for _ in range(8):
            ra.step(rec, intended_ns=time.monotonic_ns() - lag_ns)
            rr.step(rec, timeout=0.01, intended_ns=time.monotonic_ns() - lag_ns)
        rr.drain(rec)

        summary = check_history_records(rec.records)
        self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))
        self.assertEqual(set(summary["workloads"].keys()), set(ALL_WORKLOADS))
        for wl in ALL_WORKLOADS:
            info = summary["workloads"][wl]
            self.assertIn("intended_latency_ms", info, msg=f"{wl} missing intended_latency_ms")
            self.assertTrue(info["intended_latency_ms"], msg=f"{wl} empty intended_latency_ms")
            for op, stats in info["intended_latency_ms"].items():
                self.assertGreaterEqual(
                    stats["p50_ms"],
                    4.0,
                    msg=f"{wl}.{op} intended p50 should reflect 5ms lag: {stats}",
                )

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

        for _ in range(2):
            app.step(rec)
        rdr.step(rec)
        for _ in range(12):
            app.step(rec)
        rdr.step(rec)
        rdr.drain(rec)

        summary = check_history_records(rec.records)
        self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))
        self.assertGreaterEqual(summary["workloads"][WORKLOAD_RING_FANOUT]["metrics"]["lag_events"], 1)

    def test_ring_server_cursor_mode_counts_redeliveries_after_failover(self) -> None:
        adapter = MemoryAdapter(ring_capacity=64)
        cfg = WorkloadConfig(
            name_prefix="rcur",
            num_clients=2,
            payload_bytes=24,
            ring_read_batch=16,
            drain_idle_rounds=2,
        )
        rec = InMemoryRecorder(
            workload=WORKLOAD_RING_FANOUT,
            adapter=adapter.name,
            labels=adapter.labels(),
        )
        app = RingAppenderClient(adapter, cfg, "a0", 0)
        client_rdr = RingReaderClient(adapter, cfg, "r-client", 0, cursor_mode="client")
        server_rdr = RingReaderClient(adapter, cfg, "r-server", 1, cursor_mode="server")

        for _ in range(5):
            app.step(rec)
        client_rdr.step(rec)
        server_rdr.step(rec)

        # Simulate Raft leader failover dropping volatile server-side ring cursors.
        adapter.reset_ring_cursors()

        for _ in range(3):
            app.step(rec)
        client_rdr.drain(rec)
        server_rdr.drain(rec)

        summary = check_history_records(rec.records)
        self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))
        metrics = summary["workloads"][WORKLOAD_RING_FANOUT]["metrics"]
        self.assertEqual(metrics["ring_redelivered"], 5)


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
        self.assertIn("queue_dropped_item", _violation_kinds(summary, WORKLOAD_QUEUE_MPMC))

    def test_fault_duplicate_queue_delivery(self) -> None:
        summary = self._run_fault(FAULT_DUPLICATE_QUEUE_DELIVERY, WORKLOAD_QUEUE_MPMC)
        self.assertFalse(summary["ok"])
        self.assertIn("queue_duplicate_delivery", _violation_kinds(summary, WORKLOAD_QUEUE_MPMC))

    def test_fault_queue_wrong_queue_delivery(self) -> None:
        summary = self._run_fault(FAULT_QUEUE_WRONG_QUEUE_DELIVERY, WORKLOAD_QUEUE_REVISIONS)
        self.assertFalse(summary["ok"], msg=json.dumps(summary, indent=2))
        self.assertIn(
            "queue_wrong_queue_delivery",
            _violation_kinds(summary, WORKLOAD_QUEUE_REVISIONS),
        )

    def test_fault_lose_acked_counter_add(self) -> None:
        summary = self._run_fault(FAULT_LOSE_ACKED_COUNTER_ADD, WORKLOAD_COUNTER_CONTEND)
        self.assertFalse(summary["ok"])
        kinds = _violation_kinds(summary, WORKLOAD_COUNTER_CONTEND)
        self.assertTrue(
            "counter_final_out_of_range" in kinds or "counter_duplicate_add_value" in kinds,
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
        self.assertIn("lock_stale_token_accepted", _violation_kinds(summary, WORKLOAD_LOCK_FENCING))

    def test_fault_lock_duplicate_token(self) -> None:
        summary = self._run_fault(FAULT_LOCK_DUPLICATE_TOKEN, WORKLOAD_LOCK_FENCING)
        self.assertFalse(summary["ok"])
        self.assertIn("lock_duplicate_token", _violation_kinds(summary, WORKLOAD_LOCK_FENCING))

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
        self.assertIn("dict_phantom_value", _violation_kinds(summary, WORKLOAD_DICT_RW))

    def test_fault_dict_non_monotonic_read_linearizable_vs_eventual(self) -> None:
        cfg = WorkloadConfig(
            name_prefix="fault-nonmono",
            num_clients=1,
            ops_per_client=30,
            keys_per_client=1,
            write_ratio=0.5,
        )
        summary_lin = self._run_fault(
            FAULT_DICT_NON_MONOTONIC_READ, WORKLOAD_DICT_RW, cfg=cfg, consistency="linearizable"
        )
        self.assertFalse(summary_lin["ok"], msg=json.dumps(summary_lin, indent=2))
        self.assertIn("dict_non_monotonic_read", _violation_kinds(summary_lin, WORKLOAD_DICT_RW))

        summary_ev = self._run_fault(
            FAULT_DICT_NON_MONOTONIC_READ, WORKLOAD_DICT_RW, cfg=cfg, consistency="eventual"
        )
        self.assertNotIn("dict_non_monotonic_read", _violation_kinds(summary_ev, WORKLOAD_DICT_RW))

    def test_fault_ring_skip_seq(self) -> None:
        summary = self._run_fault(FAULT_RING_SKIP_SEQ, WORKLOAD_RING_FANOUT)
        self.assertFalse(summary["ok"], msg=json.dumps(summary, indent=2))
        self.assertIn("ring_seq_gap", _violation_kinds(summary, WORKLOAD_RING_FANOUT))

    def test_fault_ring_repeat_seq(self) -> None:
        summary = self._run_fault(FAULT_RING_REPEAT_SEQ, WORKLOAD_RING_FANOUT)
        self.assertFalse(summary["ok"], msg=json.dumps(summary, indent=2))
        self.assertIn("ring_duplicate_append_seq", _violation_kinds(summary, WORKLOAD_RING_FANOUT))


class CrashSafeHistoryTests(unittest.TestCase):
    """Unmatched start records (SIGKILL mid-op) and truncated final lines."""

    def test_truncated_after_start_accepted_in_both_resolutions_for_all_workloads(self) -> None:
        # 1. dict_rw: killed mid-put of version 2 -> final read 1 OR 2 both accepted.
        b = _PairBuilder()
        base = [
            {"type": "meta", "workload": WORKLOAD_DICT_RW, "adapter": "t", "labels": {"consistency": "linearizable"}},
            *b.op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 1),
            b.start(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 2, start_ns=3000),
        ]
        self.assertTrue(check_history_records(base + b.op(WORKLOAD_DICT_RW, "c1", "final_get", "k:0:0", 1))["ok"])
        self.assertTrue(check_history_records(base + b.op(WORKLOAD_DICT_RW, "c1", "final_get", "k:0:0", 2))["ok"])
        self.assertFalse(check_history_records(base + b.op(WORKLOAD_DICT_RW, "c1", "final_get", "k:0:0", 3))["ok"])

        # 2. queue_mpmc: killed mid-put (0 or 1 delivery) and killed mid-get (removed or redelivered).
        b = _PairBuilder()
        base_q = [
            *b.op(WORKLOAD_QUEUE_MPMC, "p0", "put", "p0:0", "p0:0"),
            b.start(WORKLOAD_QUEUE_MPMC, "p0", "put", "p0:1", "p0:1", start_ns=3000),
        ]
        self.assertTrue(check_history_records(base_q + b.op(WORKLOAD_QUEUE_MPMC, "c0", "get", "p0:0", "p0:0"))["ok"])
        self.assertTrue(
            check_history_records(
                base_q
                + b.op(WORKLOAD_QUEUE_MPMC, "c0", "get", "p0:0", "p0:0")
                + b.op(WORKLOAD_QUEUE_MPMC, "c0", "get", "p0:1", "p0:1")
            )["ok"]
        )
        b = _PairBuilder()
        base_qg = [
            *b.op(WORKLOAD_QUEUE_MPMC, "p0", "put", "p0:0", "p0:0"),
            b.start(WORKLOAD_QUEUE_MPMC, "c0", "get", None, None, start_ns=3000, meta={"max_items": 1}),
        ]
        self.assertTrue(check_history_records(base_qg)["ok"])
        self.assertTrue(check_history_records(base_qg + b.op(WORKLOAD_QUEUE_MPMC, "c1", "get", "p0:0", "p0:0"))["ok"])

        # 3. queue_revisions: killed mid-put to @1 -> 0 or 1 delivery from @1 accepted; @2 rejected.
        b = _PairBuilder()
        q1, q2 = "fnq:t@1", "fnq:t@2"
        base_qr = [
            *b.op(WORKLOAD_QUEUE_REVISIONS, "p0", "put", "p0:0", "p0:0", start_meta={"queue": q1}),
            b.start(WORKLOAD_QUEUE_REVISIONS, "p0", "put", "p0:1", "p0:1", start_ns=3000, meta={"queue": q1}),
        ]
        self.assertTrue(
            check_history_records(
                base_qr + b.op(WORKLOAD_QUEUE_REVISIONS, "c0", "get", "p0:0", "p0:0", start_meta={"queue": q1})
            )["ok"]
        )
        self.assertTrue(
            check_history_records(
                base_qr
                + b.op(WORKLOAD_QUEUE_REVISIONS, "c0", "get", "p0:0", "p0:0", start_meta={"queue": q1})
                + b.op(WORKLOAD_QUEUE_REVISIONS, "c0", "get", "p0:1", "p0:1", start_meta={"queue": q1})
            )["ok"]
        )
        wrong_q = check_history_records(
            base_qr
            + b.op(WORKLOAD_QUEUE_REVISIONS, "c0", "get", "p0:0", "p0:0", start_meta={"queue": q1})
            + b.op(WORKLOAD_QUEUE_REVISIONS, "c0", "get", "p0:1", "p0:1", start_meta={"queue": q2})
        )
        self.assertFalse(wrong_q["ok"])
        self.assertIn("queue_wrong_queue_delivery", _violation_kinds(wrong_q, WORKLOAD_QUEUE_REVISIONS))

        # 4. counter_contend: killed mid-add (+1) -> final 1 OR 2 accepted; 3 rejected.
        b = _PairBuilder()
        base_c = [
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", 1, start_value=1, start_meta={"delta": 1}),
            b.start(WORKLOAD_COUNTER_CONTEND, "c1", "add", "ctr", 1, start_ns=3000, meta={"delta": 1}),
        ]
        self.assertTrue(check_history_records(base_c + b.op(WORKLOAD_COUNTER_CONTEND, "c0", "final_get", "ctr", 1))["ok"])
        self.assertTrue(check_history_records(base_c + b.op(WORKLOAD_COUNTER_CONTEND, "c0", "final_get", "ctr", 2))["ok"])
        self.assertFalse(check_history_records(base_c + b.op(WORKLOAD_COUNTER_CONTEND, "c0", "final_get", "ctr", 3))["ok"])

        # 5. lock_fencing: killed mid-reg_cas (token 2, expected v1) -> v2 committed or not both accepted.
        b = _PairBuilder()
        base_l = [
            *b.op(WORKLOAD_LOCK_FENCING, "c0", "acquire", "lk", 1),
            *b.op(
                WORKLOAD_LOCK_FENCING,
                "c0",
                "reg_cas",
                "register",
                {"token": 1, "expected_version": 0, "swapped": True, "new_version": 1},
            ),
            *b.op(WORKLOAD_LOCK_FENCING, "c1", "acquire", "lk", 2),
            b.start(
                WORKLOAD_LOCK_FENCING,
                "c1",
                "reg_cas",
                "register",
                {"token": 2, "expected_version": 1},
                start_ns=3000,
            ),
        ]
        self.assertTrue(
            check_history_records(
                base_l
                + b.op(WORKLOAD_LOCK_FENCING, "c2", "acquire", "lk", 3)
                + b.op(
                    WORKLOAD_LOCK_FENCING,
                    "c2",
                    "reg_cas",
                    "register",
                    {"token": 3, "expected_version": 1, "swapped": True, "new_version": 2},
                )
            )["ok"]
        )
        self.assertTrue(
            check_history_records(
                base_l
                + b.op(WORKLOAD_LOCK_FENCING, "c2", "acquire", "lk", 3)
                + b.op(WORKLOAD_LOCK_FENCING, "c2", "reg_read", "register", {"token": 2, "version": 2})
                + b.op(
                    WORKLOAD_LOCK_FENCING,
                    "c2",
                    "reg_cas",
                    "register",
                    {"token": 3, "expected_version": 2, "swapped": True, "new_version": 3},
                )
            )["ok"]
        )

        # 6. ring_fanout: killed mid-append of a0:1 -> readers see it or not, both accepted.
        b = _PairBuilder()
        base_r = [
            *b.op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:0", 0, start_value="a0:0"),
            b.start(WORKLOAD_RING_FANOUT, "a0", "append", "a0:1", "a0:1", start_ns=3000),
        ]
        self.assertTrue(
            check_history_records(
                base_r
                + b.op(WORKLOAD_RING_FANOUT, "a1", "append", "a1:0", 1, start_value="a1:0")
                + b.op(WORKLOAD_RING_FANOUT, "r0", "read", "r0", [[0, "a0:0"], [1, "a1:0"]])
            )["ok"]
        )
        self.assertTrue(
            check_history_records(
                base_r
                + b.op(WORKLOAD_RING_FANOUT, "a1", "append", "a1:0", 2, start_value="a1:0")
                + b.op(WORKLOAD_RING_FANOUT, "r0", "read", "r0", [[0, "a0:0"], [1, "a0:1"], [2, "a1:0"]])
            )["ok"]
        )

    def test_truncated_partial_json_tolerated_only_as_final_line(self) -> None:
        b = _PairBuilder()
        valid_lines = [
            json.dumps(r, separators=(",", ":"))
            for r in b.op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 1)
            + b.op(WORKLOAD_DICT_RW, "c0", "final_get", "k:0:0", 1)
        ]
        partial = '{"type":"start","workload":"dict_rw","client":"c0"'

        with tempfile.TemporaryDirectory(prefix="dw-trunc-") as tmp:
            # Partial JSON as the final line -> tolerated.
            ok_file = Path(tmp) / "tail_trunc.jsonl"
            ok_file.write_text("\n".join(valid_lines) + "\n" + partial, encoding="utf-8")
            summary = check_history_files([ok_file])
            self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))

            # Partial JSON in the middle (followed by another line) -> BadHistoryError.
            bad_file = Path(tmp) / "mid_trunc.jsonl"
            bad_file.write_text(
                valid_lines[0] + "\n" + partial + "\n" + "\n".join(valid_lines[1:]) + "\n",
                encoding="utf-8",
            )
            with self.assertRaises(BadHistoryError):
                check_history_files([bad_file])


class AmbiguousAndEdgeCaseTests(unittest.TestCase):
    """Explicit ambiguous outcomes and skewed client clocks."""

    def test_queue_ambiguous_put_both_resolutions_and_inversions(self) -> None:
        b = _PairBuilder()
        meta_rec = {
            "type": "meta",
            "workload": WORKLOAD_QUEUE_MPMC,
            "adapter": "test",
            "labels": {"runtime": "test", "consistency": "linearizable", "durability": "raft"},
        }
        base = [
            meta_rec,
            *b.op(WORKLOAD_QUEUE_MPMC, "p0", "put", "p0:0", "p0:0", OUTCOME_OK),
            *b.op(WORKLOAD_QUEUE_MPMC, "p0", "put", "p0:1", "p0:1", OUTCOME_AMBIGUOUS),
            *b.op(WORKLOAD_QUEUE_MPMC, "p0", "put", "p0:2", "p0:2", OUTCOME_OK),
            *b.op(WORKLOAD_QUEUE_MPMC, "p0", "put", "p0:3", "p0:3", OUTCOME_REJECTED),
        ]

        res_not_applied = base + (
            b.op(WORKLOAD_QUEUE_MPMC, "c0", "get", "p0:2", "p0:2")
            + b.op(WORKLOAD_QUEUE_MPMC, "c0", "get", "p0:0", "p0:0")
        )
        s1 = check_history_records(res_not_applied)
        self.assertTrue(s1["ok"], msg=json.dumps(s1, indent=2))
        self.assertEqual(s1["workloads"][WORKLOAD_QUEUE_MPMC]["metrics"]["order_inversions"], 1)

        res_applied = base + (
            b.op(WORKLOAD_QUEUE_MPMC, "c0", "get", "p0:0", "p0:0")
            + b.op(WORKLOAD_QUEUE_MPMC, "c0", "get", "p0:1", "p0:1")
            + b.op(WORKLOAD_QUEUE_MPMC, "c0", "get", "p0:2", "p0:2")
        )
        self.assertTrue(check_history_records(res_applied)["ok"])

        s3 = check_history_records(
            res_applied + b.op(WORKLOAD_QUEUE_MPMC, "c1", "get", "p0:1", "p0:1")
        )
        self.assertFalse(s3["ok"])
        self.assertIn("queue_duplicate_delivery", _violation_kinds(s3, WORKLOAD_QUEUE_MPMC))

        s4 = check_history_records(
            res_not_applied + b.op(WORKLOAD_QUEUE_MPMC, "c1", "get", "p0:3", "p0:3")
        )
        self.assertFalse(s4["ok"])
        self.assertIn("queue_phantom_delivery", _violation_kinds(s4, WORKLOAD_QUEUE_MPMC))

    def test_queue_ambiguous_get_both_resolutions(self) -> None:
        b = _PairBuilder()
        base = [
            *b.op(WORKLOAD_QUEUE_MPMC, "p0", "put", "p0:0", "p0:0"),
            *b.op(
                WORKLOAD_QUEUE_MPMC,
                "c0",
                "get",
                None,
                None,
                OUTCOME_AMBIGUOUS,
                start_meta={"max_items": 1},
                meta={"claimed_items": ["p0:0"]},
            ),
        ]
        self.assertTrue(check_history_records(base)["ok"])
        self.assertTrue(
            check_history_records(base + b.op(WORKLOAD_QUEUE_MPMC, "c1", "get", "p0:0", "p0:0"))["ok"]
        )
        s_miss = check_history_records(
            base + b.op(WORKLOAD_QUEUE_MPMC, "p0", "put", "p0:1", "p0:1")
        )
        self.assertFalse(s_miss["ok"])
        self.assertIn("queue_dropped_item", _violation_kinds(s_miss, WORKLOAD_QUEUE_MPMC))

    def test_dict_ambiguous_put_both_resolutions(self) -> None:
        b = _PairBuilder()
        base = [
            {"type": "meta", "workload": WORKLOAD_DICT_RW, "adapter": "t", "labels": {"consistency": "linearizable"}},
            *b.op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 1, OUTCOME_OK),
            *b.op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 2, OUTCOME_AMBIGUOUS),
            *b.op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 3, OUTCOME_REJECTED),
        ]
        self.assertTrue(
            check_history_records(base + b.op(WORKLOAD_DICT_RW, "c0", "final_get", "k:0:0", 1))["ok"]
        )
        self.assertTrue(
            check_history_records(
                base
                + b.op(WORKLOAD_DICT_RW, "c1", "get", "k:0:0", 2)
                + b.op(WORKLOAD_DICT_RW, "c0", "final_get", "k:0:0", 2)
            )["ok"]
        )
        s3 = check_history_records(base + b.op(WORKLOAD_DICT_RW, "c1", "get", "k:0:0", 3))
        self.assertFalse(s3["ok"])
        self.assertIn("dict_phantom_value", _violation_kinds(s3, WORKLOAD_DICT_RW))

        s4 = check_history_records(base + b.op(WORKLOAD_DICT_RW, "c0", "final_get", "k:0:0", None))
        self.assertFalse(s4["ok"])
        self.assertIn("dict_stale_final_read", _violation_kinds(s4, WORKLOAD_DICT_RW))

    def test_counter_ambiguous_add_both_resolutions(self) -> None:
        b = _PairBuilder()
        base = [
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", 1, OUTCOME_OK, start_value=1, start_meta={"delta": 1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c1", "add", "ctr", None, OUTCOME_AMBIGUOUS, start_value=1, start_meta={"delta": 1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", None, OUTCOME_REJECTED, start_value=1, start_meta={"delta": 1}),
        ]
        self.assertTrue(check_history_records(base + b.op(WORKLOAD_COUNTER_CONTEND, "c0", "final_get", "ctr", 1))["ok"])
        self.assertTrue(check_history_records(base + b.op(WORKLOAD_COUNTER_CONTEND, "c0", "final_get", "ctr", 2))["ok"])
        s3 = check_history_records(base + b.op(WORKLOAD_COUNTER_CONTEND, "c0", "final_get", "ctr", 3))
        self.assertFalse(s3["ok"])
        self.assertIn("counter_final_out_of_range", _violation_kinds(s3, WORKLOAD_COUNTER_CONTEND))

    def test_ring_ambiguous_append_both_resolutions(self) -> None:
        b = _PairBuilder()
        base = [
            *b.op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:0", 0, OUTCOME_OK, start_value="a0:0"),
            *b.op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:1", None, OUTCOME_AMBIGUOUS, start_value="a0:1"),
        ]
        r1 = base + (
            b.op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:2", 1, start_value="a0:2")
            + b.op(WORKLOAD_RING_FANOUT, "r0", "read", "r0", [[0, "a0:0"], [1, "a0:2"]])
        )
        self.assertTrue(check_history_records(r1)["ok"])

        r2 = base + (
            b.op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:2", 2, start_value="a0:2")
            + b.op(WORKLOAD_RING_FANOUT, "r0", "read", "r0", [[0, "a0:0"], [1, "a0:1"], [2, "a0:2"]])
        )
        self.assertTrue(check_history_records(r2)["ok"])

        s3 = check_history_records(
            base + b.op(WORKLOAD_RING_FANOUT, "r0", "read", "r0", [[0, "a0:0"], [1, "phantom:99"]])
        )
        self.assertFalse(s3["ok"])
        self.assertIn("ring_phantom_item", _violation_kinds(s3, WORKLOAD_RING_FANOUT))

    def test_lock_ambiguous_outcomes_both_resolutions(self) -> None:
        b = _PairBuilder()
        base = [
            *b.op(WORKLOAD_LOCK_FENCING, "c0", "acquire", "lk", 1),
            *b.op(
                WORKLOAD_LOCK_FENCING,
                "c0",
                "reg_cas",
                "register",
                {"token": 1, "expected_version": 0, "swapped": True, "new_version": 1},
            ),
            *b.op(WORKLOAD_LOCK_FENCING, "c1", "acquire", "lk", None, OUTCOME_AMBIGUOUS),
            *b.op(WORKLOAD_LOCK_FENCING, "c0", "acquire", "lk", 3),
            *b.op(
                WORKLOAD_LOCK_FENCING,
                "c0",
                "reg_cas",
                "register",
                {"token": 3, "expected_version": 1, "swapped": False, "new_version": 0},
                OUTCOME_AMBIGUOUS,
            ),
        ]
        # Resolution 1: ambiguous CAS did not commit -> next holder writes v2.
        r1 = base + (
            b.op(WORKLOAD_LOCK_FENCING, "c1", "acquire", "lk", 4)
            + b.op(
                WORKLOAD_LOCK_FENCING,
                "c1",
                "reg_cas",
                "register",
                {"token": 4, "expected_version": 1, "swapped": True, "new_version": 2},
            )
        )
        self.assertTrue(check_history_records(r1)["ok"])

        # Resolution 2: ambiguous CAS DID commit at v2 -> next holder reads v2 & writes v3.
        r2 = base + (
            b.op(WORKLOAD_LOCK_FENCING, "c1", "acquire", "lk", 4)
            + b.op(WORKLOAD_LOCK_FENCING, "c1", "reg_read", "register", {"token": 3, "version": 2})
            + b.op(
                WORKLOAD_LOCK_FENCING,
                "c1",
                "reg_cas",
                "register",
                {"token": 4, "expected_version": 2, "swapped": True, "new_version": 3},
            )
        )
        self.assertTrue(check_history_records(r2)["ok"])

        # Stale token observed at v2 is caught even if CAS was ambiguous.
        s_bad = check_history_records(
            base + b.op(WORKLOAD_LOCK_FENCING, "c1", "reg_read", "register", {"token": 0, "version": 2})
        )
        self.assertFalse(s_bad["ok"])
        self.assertIn("lock_stale_token_accepted", _violation_kinds(s_bad, WORKLOAD_LOCK_FENCING))

    def test_cross_client_skewed_clocks_do_not_break_checker(self) -> None:
        b = _PairBuilder()
        recs = [
            {"type": "meta", "workload": WORKLOAD_DICT_RW, "adapter": "t", "labels": {"consistency": "linearizable"}},
            *b.op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 1, start_ns=10**15, end_ns=10**15 + 500_000),
            *b.op(WORKLOAD_DICT_RW, "c1", "get", "k:0:0", 1, start_ns=100, end_ns=300_100),
            *b.op(WORKLOAD_DICT_RW, "c0", "final_get", "k:0:0", 1, start_ns=10**15 + 1_000_000, end_ns=10**15 + 1_500_000),
        ]
        summary = check_history_records(recs)
        self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))
        self.assertLess(summary["workloads"][WORKLOAD_DICT_RW]["duration_s"], 1.0)

    def test_lock_wait_timeout_matcher(self) -> None:
        class _FakeTimeout(Exception):
            def __init__(self, msg: str) -> None:
                self.message = msg

        self.assertTrue(
            _is_lock_wait_timeout(
                _FakeTimeout("timed out waiting 1500ms to acquire lock for 'rvisor-holder-1'")
            )
        )
        self.assertFalse(_is_lock_wait_timeout(_FakeTimeout("raft proposal timed out")))
        self.assertFalse(_is_lock_wait_timeout(_FakeTimeout("operation timed out")))


class CliExitCodeTests(unittest.TestCase):
    """CLI `run` and `check` return 0 (clean), 1 (violation), 2 (bad input) and RESULT lines."""

    def test_cli_run_mark_file_and_check_exit_codes(self) -> None:
        def _run_cli(argv: list[str]) -> tuple[int, str, str]:
            out_buf = io.StringIO()
            err_buf = io.StringIO()
            with contextlib.redirect_stdout(out_buf), contextlib.redirect_stderr(err_buf):
                rc = cli_main(argv)
            return rc, out_buf.getvalue(), err_buf.getvalue()

        with tempfile.TemporaryDirectory(prefix="dw-cli-") as tmp:
            out_dir = Path(tmp) / "run_out"
            mark_file = Path(tmp) / "already.mark"
            mark_file.write_text("mark\n", encoding="utf-8")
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
                    "--mark-file",
                    str(mark_file),
                    "--out-dir",
                    str(out_dir),
                ]
            )
            self.assertEqual(rc, 0)
            result_lines = [ln for ln in stdout.splitlines() if ln.startswith("RESULT ")]
            self.assertEqual(len(result_lines), 3)
            parsed_rows = {}
            for ln in result_lines:
                kv = dict(tok.split("=", 1) for tok in ln.split()[1:])
                parsed_rows[kv["workload"]] = kv
            for wl in (WORKLOAD_DICT_RW, WORKLOAD_QUEUE_MPMC, WORKLOAD_QUEUE_REVISIONS):
                self.assertIn(wl, parsed_rows)
                self.assertEqual(parsed_rows[wl]["runtime"], "memory")
                self.assertEqual(parsed_rows[wl]["violations"], "0")
                self.assertGreater(int(parsed_rows[wl]["ok_after_mark"]), 0)
            self.assertTrue((out_dir / "summary.json").is_file())

            # Check clean history files -> exit 0
            rc_check_ok, check_out, _ = _run_cli(["check", str(out_dir)])
            self.assertEqual(rc_check_ok, 0)
            self.assertTrue(json.loads(check_out)["ok"])

            # Check violating history -> exit 1
            b = _PairBuilder()
            bad_val = Path(tmp) / "violation.jsonl"
            bad_val.write_text(
                "\n".join(
                    json.dumps(r, separators=(",", ":"))
                    for r in b.op(WORKLOAD_QUEUE_MPMC, "p0", "put", "p0:0", "p0:0")
                )
                + "\n",
                encoding="utf-8",
            )
            rc_viol, viol_out, _ = _run_cli(["check", str(bad_val)])
            self.assertEqual(rc_viol, 1)
            self.assertFalse(json.loads(viol_out)["ok"])

            # Check malformed JSON (only line, zero valid records) -> exit 2
            malformed = Path(tmp) / "malformed.jsonl"
            malformed.write_text("{not valid json\n", encoding="utf-8")
            rc_bad, _, _ = _run_cli(["check", str(malformed)])
            self.assertEqual(rc_bad, 2)

            # Missing file -> exit 2
            rc_miss, _, _ = _run_cli(["check", str(Path(tmp) / "does_not_exist.jsonl")])
            self.assertEqual(rc_miss, 2)


if __name__ == "__main__":
    unittest.main()
