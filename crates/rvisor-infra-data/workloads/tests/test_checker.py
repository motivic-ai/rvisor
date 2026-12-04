"""Unit tests for `data_workloads` reference adapter, fault variants, and checker."""

from __future__ import annotations

import contextlib
import io
import json
from pathlib import Path
import sys
import tempfile
import time
import types
import unittest
from unittest import mock

from tests.future_process import RESOLVED_WAIT_S, check_wait_timing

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
from data_workloads.ports import (
    Adapter,
    Ambiguous,
    CAP_DICT,
    CAP_QUEUE,
    FullAdapter,
    Rejected,
    RingLagged,
)
from data_workloads.rvisor_adapter import RvisorAdapter, _canonicalize_endpoint
from data_workloads.workloads import (
    ALL_WORKLOADS,
    COMPARABLE_WORKLOADS,
    CounterClient,
    DictHotClient,
    DictRwClient,
    FutureResolverClient,
    FutureWaiterClient,
    LockFencingClient,
    QueueConsumerClient,
    QueueProducerClient,
    QueueRevisionsConsumerClient,
    QueueRevisionsProducerClient,
    RingAppenderClient,
    RingReaderClient,
    WORKLOAD_COUNTER_CONTEND,
    WORKLOAD_DICT_HOT,
    WORKLOAD_DICT_RW,
    WORKLOAD_LOCK_FENCING,
    WORKLOAD_QUEUE_MPMC,
    WORKLOAD_QUEUE_REVISIONS,
    WORKLOAD_RING_FANOUT,
    WorkloadConfig,
    WorkloadIncomplete,
    _drain_until_idle,
    _raise_first,
    encode_item_payload,
    future_labels,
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

        dh0 = DictHotClient(adapter, cfg, "dh0", 0)
        dh1 = DictHotClient(adapter, cfg, "dh1", 1)
        for _ in range(8):
            dh0.step(rec, intended_ns=time.monotonic_ns() - lag_ns)
            dh1.step(rec, intended_ns=time.monotonic_ns() - lag_ns)
        dh0.final_read(rec)
        dh1.final_read(rec)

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
        l0.final_read(rec)

        ra = RingAppenderClient(adapter, cfg, "ra0", 0)
        rr = RingReaderClient(adapter, cfg, "rr0", 0)
        for _ in range(8):
            ra.step(rec, intended_ns=time.monotonic_ns() - lag_ns)
            rr.step(rec, timeout=0.01, intended_ns=time.monotonic_ns() - lag_ns)
        rr.drain(rec)

        resolver = FutureResolverClient(adapter, cfg, "resolver", 0, 1)
        handle = resolver.create(rec, intended_ns=time.monotonic_ns() - lag_ns)
        assert handle is not None
        waiter = FutureWaiterClient(adapter, cfg, "waiter", resolver.key, 1, handle)
        waiter.step(rec, timeout=0, intended_ns=time.monotonic_ns() - lag_ns)
        resolver.step(rec, intended_ns=time.monotonic_ns() - lag_ns)
        waiter.final_read(rec, intended_ns=time.monotonic_ns() - lag_ns)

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


class FutureWakeupTests(unittest.TestCase):
    def setUp(self) -> None:
        self.builder = _PairBuilder()

    def op(self, op, value, *, key="round-0", client=None, count=1, domain=None, timeout=RESOLVED_WAIT_S, **kwargs):
        meta = {"waiter_count": count}
        if op == "wait":
            meta["timeout_s"] = timeout
        if domain is not None:
            meta["clock_domain"] = domain
        return self.builder.op("future_wakeup", client or ("r" if op == "resolve" else "w"),
                               op, key, value, start_meta=meta, **kwargs)

    def check(self, *pairs):
        summary = check_history_records([r for pair in pairs for r in pair])
        info = summary["workloads"]["future_wakeup"]
        return {v["kind"] for v in info["violations"]}, info["metrics"]["by_waiter_count"]["1"]

    def check_file_orders(self, *histories):
        with tempfile.TemporaryDirectory() as tmp:
            paths = []
            for i, pairs in enumerate(histories):
                path = Path(tmp) / f"{i}.jsonl"
                path.write_text("".join(json.dumps(r) + "\n" for pair in pairs for r in pair))
                paths.append(path)
            for order in (paths, paths[::-1]):
                yield check_history_files(order)["workloads"]["future_wakeup"]

    def test_memory_run_sweeps_waiter_counts(self):
        cfg = WorkloadConfig(waiter_counts=(1, 8, 64), ops_per_client=2, future_wait_timeout_s=RESOLVED_WAIT_S)
        rec = InMemoryRecorder()
        run_workload_threaded("future_wakeup", MemoryAdapter(), cfg, rec)
        info = check_history_records(rec.records)["workloads"]["future_wakeup"]
        self.assertEqual(info["violation_count"], 0)
        resolves = [r for r in rec.records if r.get("op") == "resolve"]
        self.assertEqual(len({r["value"] for r in resolves}), 2 * len(cfg.waiter_counts))
        check_wait_timing(rec.records, rec.records)
        for n in cfg.waiter_counts:
            row = info["metrics"]["by_waiter_count"][str(n)]
            self.assertEqual(row["successful_wakeups"], 2 * n)
            self.assertEqual(row["timeouts"] + row["errors"], 0)
            self.assertEqual(row["resolve_to_wake_ms"]["count"], 2 * n)
            self.assertEqual(row["wait_duration_ms"]["count"], 2 * n)

    def test_runner_follows_a_timeout_with_one_zero_timeout_read(self):
        adapter = MemoryAdapter()
        reader = mock.Mock()
        reader.wait.return_value = None
        cfg = WorkloadConfig(ops_per_client=1, future_wait_timeout_s=0.2)
        rec = InMemoryRecorder()
        with mock.patch.object(adapter, "open_future", return_value=reader):
            run_workload_threaded("future_wakeup", adapter, cfg, rec)
        self.assertEqual(reader.wait.call_args_list, [mock.call(0.2), mock.call(0.0)])
        self.assertEqual([r["op"] for r in rec.records if r["type"] == "start"],
                         ["create", "wait", "resolve", "final_read"])
        self.assertEqual(_violation_kinds(check_history_records(rec.records), "future_wakeup"),
                         {"future_missed_wake"})

    def test_cli_waiter_counts_and_history_header(self):
        with tempfile.TemporaryDirectory() as tmp, contextlib.redirect_stdout(io.StringIO()):
            args = ["run", "--workloads", "future_wakeup", "--ops", "1", "--waiter-counts", "1,3",
                    "--out-dir", tmp]
            self.assertEqual(cli_main(args), 0)
            self.assertEqual(cli_main(["check", tmp]), 0)
            path = Path(tmp) / "future_wakeup.jsonl"
            header, *rows = map(json.loads, path.read_text().splitlines())
            self.assertEqual(header["extra"]["command"][-len(args):], args)
            self.assertIn("one process", header["extra"]["placement"])
            self.assertEqual({r["meta"]["waiter_count"] for r in rows if r["type"] == "start"}, {1, 3})
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(cli_main(["run", "--waiter-counts", "1,0"]), 2)

    def test_wrong_bytes(self):
        kinds, _ = self.check(self.op("resolve", "0100"), self.op("wait", "0101"))
        self.assertEqual(kinds, {"future_wrong_value"})

    def test_other_round_value(self):
        kinds, _ = self.check(self.op("resolve", "ab"), self.op("wait", "ab", key="round-1"))
        self.assertEqual(kinds, {"future_wrong_value"})

    def test_primary_deadline_after_local_value_or_ack_is_only_a_timeout(self):
        for client in ("w", "r"):
            with self.subTest(client=client):
                kinds, row = self.check(self.op("resolve", "ab"), self.op("wait", "ab"),
                                        self.op("wait", None, client=client, start_ns=3000, end_ns=4000))
                self.assertFalse(kinds)
                self.assertEqual(row["timeouts"], 1)

    def test_local_sdk_deadline_can_expire_without_an_await(self):
        sdk_path = Path(__file__).resolve().parents[4] / "python" / "src"
        with mock.patch.object(sys, "path", [str(sdk_path), *sys.path]):
            import rvisor
            from rvisor.data_client import _FutureAwaitResult

        client = mock.Mock(url="rvdt://example:1")
        client.future_await.return_value = _FutureAwaitResult(True, False, 0, bytes.fromhex("ab"))
        with mock.patch.object(rvisor, "DataClient", return_value=client):
            adapter = RvisorAdapter(client.url, sdk=rvisor)
        self.addCleanup(adapter.close)
        handle = rvisor.Future.from_handle(1, 2, codec="bytes", data_client=client)
        waiter = FutureWaiterClient(adapter, WorkloadConfig(), "w", "round-0", 1, handle.serialize())
        rec = InMemoryRecorder()
        self.assertEqual(waiter.step(rec, timeout=0), ("ok", bytes.fromhex("ab")))
        self.assertEqual(client.future_await.call_count, 1)
        with mock.patch("rvisor.data.time.monotonic", side_effect=[1.0, 1.5]):
            self.assertEqual(waiter.step(rec, timeout=0.2), ("ok", None))
        self.assertEqual(client.future_await.call_count, 1)
        waiter.final_read(rec)
        self.assertEqual(client.future_await.call_args_list, [mock.call(1, 2, wait_ms=0)] * 2)
        kinds, row = self.check(self.op("resolve", "ab"), rec.records)
        self.assertFalse(kinds)
        self.assertEqual((row["successful_wakeups"], row["timeouts"], row["late_wakes"]), (1, 1, 1))

    def sdk_future(self, **kwargs):
        sdk_path = Path(__file__).resolve().parents[4] / "python" / "src"
        with mock.patch.object(sys, "path", [str(sdk_path), *sys.path]):
            import rvisor

        client = mock.Mock(url="rvdt://example:1")
        client.create_or_open_object.return_value = types.SimpleNamespace(object_id=1, read_token=2, write_token=3)
        with mock.patch.object(rvisor, "DataClient", return_value=client):
            adapter = RvisorAdapter(client.url, sdk=rvisor, **kwargs)
        self.addCleanup(adapter.close)
        return adapter, client

    @mock.patch("time.monotonic_ns", new=lambda: 5)
    def test_sdk_zero_timeout_primary_poll_after_empty_delivery(self):
        adapter, client = self.sdk_future()
        from rvisor import TransportError
        from rvisor.data_client import _FutureAwaitResult

        cfg, rec = WorkloadConfig(), InMemoryRecorder()
        with mock.patch("data_workloads.workloads.encode_item_payload", return_value=b""):
            resolver = FutureResolverClient(adapter, cfg, "r", 0, 1)
        handle = resolver.create(rec)
        client.future_resolve.side_effect = TransportError("lost reply")
        self.assertEqual(resolver.step(rec), "ambiguous")
        reader = FutureWaiterClient(adapter, cfg, "w", resolver.key, 1, handle)
        client.future_await.side_effect = [_FutureAwaitResult(resolved, False, 0, b"") for resolved in (True, False, True)]
        self.assertEqual(reader.step(rec, timeout=0), ("ok", b""))
        self.assertEqual(reader.step(rec, timeout=0), ("ok", None))
        reader.final_read(rec)
        self.assertEqual(client.future_await.call_args_list, [mock.call(1, 2, wait_ms=0)] * 3)
        kinds, row = self.check(rec.records)
        self.assertEqual(kinds, {"future_missed_wake"})
        self.assertEqual((row["successful_wakeups"], row["timeouts"], row["late_wakes"]), (1, 1, 1))

    @mock.patch("time.monotonic_ns", new=lambda: 5)
    def test_sdk_zero_timeout_poll_with_conflicting_wait_clocks(self):
        adapter, client = self.sdk_future()
        from rvisor import TransportError
        from rvisor.data_client import _FutureAwaitResult

        cfg = WorkloadConfig(future_clock_domain="D")
        resolver_rec, waiter_rec = InMemoryRecorder(), InMemoryRecorder()
        with mock.patch("data_workloads.workloads.encode_item_payload", return_value=b""):
            resolver = FutureResolverClient(adapter, cfg, "r", 0, 1)
        handle = resolver.create(resolver_rec)
        client.future_resolve.side_effect = TransportError("lost reply")
        self.assertEqual(resolver.step(resolver_rec), "ambiguous")
        reader = FutureWaiterClient(adapter, cfg, "w", resolver.key, 1, handle)
        client.future_await.side_effect = [_FutureAwaitResult(resolved, False, 0, b"") for resolved in (True, False, True)]
        self.assertEqual(reader.step(waiter_rec, timeout=0), ("ok", b""))
        self.assertEqual(reader.step(waiter_rec, timeout=0), ("ok", None))
        reader.final_read(waiter_rec)
        self.assertEqual(client.future_await.call_args_list, [mock.call(1, 2, wait_ms=0)] * 3)
        start, end = waiter_rec.records[:2]
        end["meta"] = {"clock_domain": "D"}
        start["meta"]["clock_domain"] = "B"
        for order, info in enumerate(self.check_file_orders([resolver_rec.records], [waiter_rec.records])):
            with self.subTest(order=order):
                self.assertEqual([(v["kind"], v["count"]) for v in info["violations"]], [("future_missed_wake", 1)])
                row = info["metrics"]["by_waiter_count"]["1"]
                self.assertEqual((row["successful_wakeups"], row["timeouts"], row["late_wakes"]), (1, 1, 1))

    def test_pending_primary_poll_requires_prior_local_evidence(self):
        for evidence in ("read", "ack", "overlap", "other client", "wrong bytes"):
            with self.subTest(evidence=evidence):
                resolve = self.op("resolve", "", outcome="ambiguous" if evidence in ("read", "wrong bytes") else "ok",
                                  start_ns=1, end_ns=9)
                reads = []
                if evidence in ("read", "wrong bytes"):
                    reads = self.op("wait", "" if evidence == "read" else "ab", timeout=0, start_ns=4, end_ns=5)
                start = 5 if evidence == "overlap" else 10
                poll = self.op("wait", None, timeout=0, client="r" if evidence in ("ack", "overlap") else "w",
                               start_ns=start, end_ns=12)
                kinds, row = self.check(resolve, reads, poll)
                expected = ({"future_missed_wake"} if evidence in ("read", "ack") else
                            {"future_wrong_value"} if evidence == "wrong bytes" else set())
                self.assertEqual(kinds, expected)
                self.assertEqual(row["timeouts"], 1)

    def test_pending_poll_during_a_read_on_one_tick(self):
        adapter, cfg, rec = MemoryAdapter(), WorkloadConfig(), InMemoryRecorder()
        resolver = FutureResolverClient(adapter, cfg, "R", 0, 1)
        with mock.patch("time.monotonic_ns", return_value=100):
            waiter = FutureWaiterClient(adapter, cfg, "W", resolver.key, 1, resolver.create(rec))

            def poll_then_resolve():
                self.assertEqual(waiter.step(rec, timeout=0), ("ok", None))
                self.assertEqual(resolver.step(rec), "ok")

            outcome, value = waiter.step(rec, started=poll_then_resolve)
        self.assertEqual(outcome, "ok")
        self.assertIsInstance(value, bytes)
        kinds, row = self.check(rec.records)
        self.assertFalse(kinds)
        self.assertEqual((row["successful_wakeups"], row["timeouts"]), (1, 1))

    def test_pending_poll_after_a_completion_on_the_same_tick(self):
        for evidence in ("read", "ack"):
            if evidence == "read":
                peer = [self.op("resolve", "ab", client="X", outcome="ambiguous", count=2, domain="A",
                                start_ns=6, end_ns=8)]
                completed = self.op("wait", "ab", client="R", count=2, domain="A", start_ns=3, end_ns=5)
            else:
                peer = []
                completed = self.op("resolve", "ab", client="R", count=2, domain="A", start_ns=2, end_ns=5)
            poll = self.op("wait", None, client="R", count=2, domain="A", timeout=0, start_ns=5, end_ns=8)
            for order, info in enumerate(self.check_file_orders(peer, [completed, poll])):
                with self.subTest(evidence=evidence, order=order):
                    self.assertEqual([(v["kind"], v["count"]) for v in info["violations"]],
                                     [("future_missed_wake", 1)])

    def test_timeout_before_resolution_order_is_unknown(self):
        kinds, row = self.check(self.op("resolve", "ab"), self.op("wait", None, start_ns=4000, end_ns=5000))
        self.assertFalse(kinds)
        self.assertEqual(row["timeouts"], 1)

    def test_same_tick_poll_and_ack_in_separate_files(self):
        poll = self.op("wait", None, client="R", domain="A", timeout=0, start_ns=5, end_ns=5)
        ack = self.op("resolve", "ab", client="R", domain="A", start_ns=5, end_ns=5)
        for order, info in enumerate(self.check_file_orders([ack], [poll])):
            with self.subTest(order=order):
                self.assertEqual(info["violation_count"], 0)
                self.assertEqual(info["metrics"]["by_waiter_count"]["1"]["timeouts"], 1)

    def test_overlapping_local_calls_with_consistent_clocks(self):
        read = self.op("wait", "ab", client="R", domain="A", start_ns=1, end_ns=5)
        write = self.op("resolve", "ab", client="R", domain="A", start_ns=4, end_ns=8)
        # Use separate rounds so the earlier read cannot prove a miss for the poll.
        ack = self.op("resolve", "ab", client="R", domain="A", key="poll-round", start_ns=4, end_ns=8)
        poll = self.op("wait", None, client="R", domain="A", key="poll-round", timeout=0, start_ns=7, end_ns=9)
        for order, info in enumerate(self.check_file_orders([read, write], [ack, poll])):
            with self.subTest(order=order):
                self.assertEqual(info["violation_count"], 0)
                row = info["metrics"]["by_waiter_count"]["1"]
                self.assertEqual((row["successful_wakeups"], row["timeouts"]), (1, 1))

    def test_pending_poll_after_ack_with_conflict_on_another_key(self):
        create = self.op("create", None, client="R", key="other", domain="B", meta={"clock_domain": ""},
                         start_ns=0, end_ns=1)
        ack = self.op("resolve", "ab", client="R", domain="A", start_ns=2, end_ns=5)
        for tick in (5, 6):
            poll = self.op("wait", None, client="R", domain="A", timeout=0, start_ns=tick, end_ns=8)
            for order, info in enumerate(self.check_file_orders([create, ack, poll], [])):
                with self.subTest(tick=tick, order=order):
                    self.assertEqual([(v["kind"], v["count"]) for v in info["violations"]],
                                     [("future_missed_wake", 1)])

    def check_split_future_order(self, first_op, target_op, violation):
        for marker in ("after end", "nested", "before evidence"):
            with tempfile.TemporaryDirectory() as tmp:
                recorded = Path(tmp) / "recorded.jsonl"
                first, second = (Path(tmp) / name for name in ("first.jsonl", "second.jsonl"))
                with HistoryRecorder(recorded) as rec:
                    def start(op, key, tick, domain):
                        meta = {"waiter_count": 1, "clock_domain": domain}
                        if op == "wait":
                            meta["timeout_s"] = 0
                        return rec.start_op(workload="future_wakeup", client="R", op=op, key=key,
                                            start_ns=tick, value="ab" if op == "resolve" else None, meta=meta)

                    def end(seq, tick, value, meta=None):
                        rec.end_op(workload="future_wakeup", client="R", seq=seq, outcome="ok",
                                   end_ns=tick, value=value, meta=meta)

                    def create():
                        end(start("create", "other", 6, "B"), 7, None, {"clock_domain": ""})

                    if marker == "before evidence":
                        create()
                    evidence = start(first_op, "k", 3, "A")
                    if marker != "nested":
                        end(evidence, 5, "ab")
                    if marker != "before evidence":
                        create()
                    target = start(target_op, "k", 100, "A")
                    end(target, 101, None if target_op == "wait" else "ab")
                    if marker == "nested":
                        end(evidence, 105, "ab")

                # Keep complete operations together, with the target alone in the second file.
                with first.open("wb") as left, second.open("wb") as right:
                    for line in recorded.read_bytes().splitlines(keepends=True):
                        (right if json.loads(line)["seq"] == target else left).write(line)
                # One stream orders the end and the target start; two streams give no verdict.
                for paths in ((recorded,), (first, second), (second, first)):
                    with self.subTest(marker=marker, files=[path.name for path in paths]):
                        info = check_history_files(paths)["workloads"]["future_wakeup"]
                        self.assertEqual([(v["kind"], v["count"]) for v in info["violations"]],
                                         [(violation, 1)] if marker != "nested" and len(paths) == 1 else [])

    def test_poll_after_ack_is_ordered_in_one_stream_only(self):
        self.check_split_future_order("resolve", "wait", "future_missed_wake")

    def test_read_before_sole_write_is_ordered_in_one_stream_only(self):
        self.check_split_future_order("wait", "resolve", "future_wrong_value")

    def test_tied_poll_in_another_file_is_not_ordered_by_a_later_start(self):
        ack = self.op("resolve", "ab", client="R", domain="A", start_ns=5, end_ns=5)
        earlier_poll = self.op("wait", None, client="R", domain="A", timeout=0, start_ns=5, end_ns=5)
        unfinished = self.op("create", None, client="R", key="other", domain="A", start_ns=5, end_ns=5)[:1]
        later_poll = self.op("wait", None, client="R", domain="A", timeout=0, start_ns=5, end_ns=5)
        for poll in (earlier_poll, later_poll):
            for order, info in enumerate(self.check_file_orders([ack, unfinished], [poll])):
                with self.subTest(poll_seq=poll[0]["seq"], order=order):
                    self.assertEqual(info["violations"], [])

    def test_fresh_recorder_for_the_same_waiter_orders_nothing(self):
        # A recorder numbers a client's starts from zero, so sequence numbers from two files do not compare.
        for clocks in (("A", "B", 1), ("A", "A", 0)):
            with tempfile.TemporaryDirectory() as tmp:
                paths = [Path(tmp) / name for name in ("first.jsonl", "second.jsonl")]
                ticks = iter(range(10, 1000, clocks[2])) if clocks[2] else iter([5] * 100)

                def call(rec, workload, client, op, key, value, result, domain, **meta):
                    seq = rec.start_op(workload=workload, client=client, op=op, key=key, value=value,
                                       start_ns=next(ticks), meta={"clock_domain": domain, **meta})
                    rec.end_op(workload=workload, client=client, seq=seq, outcome="ok", end_ns=next(ticks), value=result)

                with HistoryRecorder(paths[0]) as rec:
                    call(rec, "future_wakeup", "X", "create", "k", None, None, "A", waiter_count=1)
                    call(rec, "counter_contend", "R", "add", "c", 1, 1, "A")
                    call(rec, "counter_contend", "R", "add", "c", 1, 2, "A")
                    call(rec, "future_wakeup", "R", "wait", "k", None, None, "A", waiter_count=1, timeout_s=0)
                    call(rec, "future_wakeup", "X", "resolve", "k", "ab", "ab", "A", waiter_count=1)
                with HistoryRecorder(paths[1]) as rec:
                    call(rec, "future_wakeup", "R", "wait", "k", None, "ab", "A", waiter_count=1, timeout_s=RESOLVED_WAIT_S)
                    call(rec, "future_wakeup", "R", "create", "other", None, None, clocks[1], waiter_count=1)
                records = [json.loads(line) for path in paths for line in path.read_text().splitlines()]
                checks = {"paths": check_history_files(paths), "reversed": check_history_files(paths[::-1]),
                          "list": check_history_records(records)}
                for name, summary in checks.items():
                    with self.subTest(clocks=clocks, input=name):
                        info = summary["workloads"]["future_wakeup"]
                        self.assertEqual(info["violations"], [])
                        row = info["metrics"]["by_waiter_count"]["1"]
                        self.assertEqual((row["successful_wakeups"], row["timeouts"]), (1, 1))

    def test_first_delivery_precedes_poll_despite_later_delivery_at_lower_tick(self):
        write = self.op("resolve", "ab", client="X", outcome="ambiguous")
        first = self.op("wait", "ab", client="R", domain="B", start_ns=50, end_ns=50)
        poll = self.op("wait", None, client="R", domain="D", timeout=0, start_ns=5, end_ns=5)
        last = self.op("wait", "ab", client="R", domain="D", start_ns=1, end_ns=1)
        for order, info in enumerate(self.check_file_orders([first, poll, last], [write])):
            with self.subTest(order=order):
                self.assertEqual([(v["kind"], v["count"]) for v in info["violations"]], [("future_missed_wake", 1)])
                row = info["metrics"]["by_waiter_count"]["1"]
                self.assertEqual((row["successful_wakeups"], row["timeouts"]), (2, 1))

    def test_split_read_and_write_with_conflicting_clocks_and_no_intervening_start(self):
        read = self.op("wait", "ab", client="R", domain="A", start_ns=3, end_ns=5)
        write = self.op("resolve", "ab", client="R", domain="B", start_ns=100, end_ns=101)
        for order, info in enumerate(self.check_file_orders([read], [write])):
            with self.subTest(order=order):
                self.assertEqual(info["violation_count"], 0)
                self.assertEqual(info["metrics"]["by_waiter_count"]["1"]["successful_wakeups"], 1)

    def test_final_read_pending_after_ack(self):
        kinds, _ = self.check(self.op("wait", None), self.op("final_read", None), self.op("resolve", "ab"))
        self.assertEqual(kinds, {"future_missed_wake"})

    def test_primary_delivery_proves_resolution_before_final_read_in_either_file_order(self):
        for unfinished in (False, True):
            with self.subTest(unfinished=unfinished):
                resolve = self.op("resolve", "ab", outcome="ambiguous", count=2)
                for info in self.check_file_orders(
                    [resolve[:1] if unfinished else resolve], [self.op("wait", "ab", client="w1", count=2)],
                    [self.op("wait", None, count=2), self.op("final_read", None, count=2)],
                ):
                    self.assertEqual([(v["kind"], v["count"]) for v in info["violations"]],
                                     [("future_missed_wake", 1)])
                    row = info["metrics"]["by_waiter_count"]["2"]
                    self.assertEqual((row["successful_wakeups"], row["timeouts"], row["errors"]), (1, 1, 0))

    def test_invalid_primary_delivery_does_not_prove_an_ambiguous_resolve(self):
        kinds, _ = self.check(self.op("resolve", "ab", outcome="ambiguous"), self.op("wait", "cd"),
                              self.op("final_read", None, client="other"))
        self.assertEqual(kinds, {"future_wrong_value"})

    def test_final_phase_delivery_does_not_order_another_final_read(self):
        kinds, _ = self.check(self.op("resolve", "ab", outcome="ambiguous"),
                              self.op("wait", None), self.op("wait", None, client="other"),
                              self.op("final_read", "ab"), self.op("final_read", None, client="other"))
        self.assertFalse(kinds)

    def test_duplicate_final_read_is_bad_history(self):
        with self.assertRaisesRegex(BadHistoryError, "duplicate final_read"):
            self.check(self.op("wait", None), self.op("resolve", "ab"),
                       self.op("final_read", "ab", start_ns=3000, end_ns=4000),
                       self.op("final_read", "ab", start_ns=5000, end_ns=6000))

    def test_memory_reader_exposes_only_wait(self):
        adapter = MemoryAdapter()
        handle, control = adapter.create_future()
        reader = adapter.open_future(handle)
        self.assertFalse(hasattr(reader, "resolve"))
        self.assertIsNone(reader.wait(0))
        control.resolve(b"")
        self.assertEqual(reader.wait(0), b"")

    def test_late_value_on_final_read(self):
        kinds, row = self.check(self.op("wait", None), self.op("resolve", "ab"),
                                self.op("final_read", "ab", start_ns=3000, end_ns=4000))
        self.assertFalse(kinds)
        self.assertEqual((row["timeouts"], row["late_wakes"], row["successful_wakeups"]), (1, 1, 0))

    def test_second_resolve_even_with_identical_bytes(self):
        kinds, _ = self.check(self.op("resolve", "ab"), self.op("resolve", "ab"))
        self.assertEqual(kinds, {"future_double_resolve"})

    def test_conflicting_acknowledgements_have_no_consistent_value(self):
        for info in self.check_file_orders([self.op("resolve", "ab")], [self.op("resolve", "cd", client="r2")],
                                           [self.op("wait", "ab")]):
            self.assertEqual({v["kind"] for v in info["violations"]}, {"future_double_resolve", "future_wrong_value"})
            self.assertEqual(info["metrics"]["by_waiter_count"]["1"]["errors"], 1)

    def test_second_resolve_rejected_by_port_and_checker(self):
        adapter, cfg, rec = MemoryAdapter(), WorkloadConfig(), InMemoryRecorder()
        resolver = FutureResolverClient(adapter, cfg, "r", 0, 1)
        handle = resolver.create(rec)
        self.assertIsNotNone(handle)
        self.assertEqual(resolver.step(rec), "ok")
        self.assertEqual(resolver.step(rec), "rejected")
        w = FutureWaiterClient(adapter, cfg, "w", resolver.key, 1, handle)
        self.assertEqual(w.step(rec, timeout=0, intended_ns=time.monotonic_ns())[0], "ok")
        info = check_history_records(rec.records)["workloads"]["future_wakeup"]
        self.assertEqual(info["violation_count"], 0)
        self.assertEqual(info["intended_latency_ms"]["wait"]["count"], 1)

    def test_ambiguous_and_unfinished_resolve_in_either_resolution(self):
        for value in (None, "", "ab"):
            for unfinished in (False, True):
                with self.subTest(value=value, unfinished=unfinished):
                    resolve = self.op("resolve", value or "", outcome="ambiguous")
                    kinds, _ = self.check(self.op("wait", value), resolve[:1] if unfinished else resolve)
                    self.assertFalse(kinds)

    def test_multiple_ambiguous_resolves_cannot_deliver_different_values(self):
        for info in self.check_file_orders(
            [self.op("resolve", "01", outcome="ambiguous"), self.op("resolve", "02", outcome="ambiguous")],
            [self.op("wait", "01")], [self.op("wait", "01", client="w2")], [self.op("wait", "02", client="w3")],
        ):
            self.assertEqual([(v["kind"], v["count"]) for v in info["violations"]], [("future_wrong_value", 3)])
            row = info["metrics"]["by_waiter_count"]["1"]
            self.assertEqual((row["successful_wakeups"], row["errors"]), (0, 3))

    def test_rejected_resolve_cannot_explain_value(self):
        kinds, _ = self.check(self.op("resolve", "ab", outcome="rejected"), self.op("wait", "ab"))
        self.assertEqual(kinds, {"future_wrong_value"})

    def test_wait_errors_and_unfinished_waits(self):
        kinds, row = self.check(self.op("wait", None, outcome="rejected"),
                                self.op("wait", None, outcome="ambiguous"), self.op("wait", None)[:1])
        self.assertFalse(kinds)
        self.assertEqual(row["errors"], 3)
        self.assertEqual(row["timeouts"], 0)
        self.assertEqual(row["wait_duration_ms"]["count"], 2)

    def test_sdk_pending_and_rpc_failures_have_distinct_outcomes(self):
        class Sdk(_StubSdk):
            class RvisorTimeoutError(Exception):
                pass

            class DataTimeoutError(_StubSdk.DataError, RvisorTimeoutError):
                pass

        sdk = Sdk()
        future, handle = mock.Mock(), mock.Mock()
        sdk.Future = mock.Mock(return_value=future)
        future.serialize.return_value = b"read handle"
        sdk.Future.from_handle = mock.Mock(return_value=handle)
        adapter = RvisorAdapter("rvdt://example:1", sdk=sdk)
        try:
            token, writer = adapter.create_future()
            reader = adapter.open_future(token)
            handle.get.side_effect = [sdk.RvisorTimeoutError(), sdk.DataTimeoutError(), sdk.DataError()]
            self.assertIsNone(reader.wait(0.1))
            with self.assertRaises(Ambiguous):
                reader.wait(0.1)
            with self.assertRaises(Rejected):
                reader.wait(0.1)
            handle.get.side_effect = sdk.TransportError("failed to connect to RVDT server after retry")
            with self.assertRaises(Ambiguous):
                reader.wait(0.1)
            self.assertEqual(handle.get.call_args_list, [mock.call(timeout=0.1)] * 4)
            future.result.side_effect = sdk.TransportError("lost reply")
            with self.assertRaises(Ambiguous):
                writer.resolve(b"value")
            future.result.assert_called_once_with(b"value")
        finally:
            adapter.close()

    def test_same_client_ids_do_not_bypass_latency_domain_check(self):
        for first, second in (("R", "W"), ("", ""), (None, None)):
            with self.subTest(domains=(first, second)):
                kinds, row = self.check(self.op("resolve", "ab", domain=first),
                                        self.op("wait", "ab", client="r", domain=second))
                self.assertFalse(kinds)
                self.assertIsNone(row["resolve_to_wake_ms"])

    def test_domain_conflict_on_another_round_disables_client_samples(self):
        for client in ("r", "w"):
            with self.subTest(client=client):
                kinds, row = self.check(self.op("resolve", "ab", domain="A"), self.op("wait", "ab", domain="A"),
                                        self.op("create", None, client=client, domain="B", key="round-1"))
                self.assertFalse(kinds)
                self.assertIsNone(row["resolve_to_wake_ms"])

    def test_value_before_sole_local_candidate_is_impossible(self):
        for outcome in ("ok", "ambiguous"):
            for op in ("wait", "final_read"):
                with self.subTest(outcome=outcome, op=op):
                    kinds, row = self.check(self.op(op, "ab", client="r", domain="A"),
                                            self.op("resolve", "ab", outcome=outcome, domain="A",
                                                    start_ns=3000, end_ns=4000))
                    self.assertEqual(kinds, {"future_wrong_value"})
                    self.assertEqual(row["successful_wakeups"], 0)
                    self.assertIsNone(row["resolve_to_wake_ms"])

    def test_only_matching_candidates_can_explain_a_primary_delivery(self):
        for other_value, local_start, valid in (("cd", 6, False), ("ab", 6, True), ("cd", 5, True)):
            with self.subTest(other_value=other_value, local_start=local_start):
                other = self.op("resolve", other_value, client="X", domain="X", count=2, outcome="ambiguous",
                                start_ns=1, end_ns=2)
                read = self.op("wait", "ab", client="R", domain="R", count=2, start_ns=3, end_ns=5)
                local = self.op("resolve", "ab", client="R", domain="R", count=2, outcome="ambiguous",
                                start_ns=local_start, end_ns=8)
                pending = [self.op("wait", None, count=2), self.op("final_read", None, count=2)]
                for order, info in enumerate(self.check_file_orders([other], [read, local], pending)):
                    with self.subTest(order=order):
                        expected = "future_missed_wake" if valid else "future_wrong_value"
                        self.assertEqual([(v["kind"], v["count"]) for v in info["violations"]], [(expected, 1)])
                        row = info["metrics"]["by_waiter_count"]["2"]
                        self.assertEqual((row["successful_wakeups"], row["timeouts"], row["errors"]),
                                         (1, 1, 0) if valid else (0, 1, 1))

    def test_ambiguous_write_cannot_replace_a_later_acknowledged_write(self):
        other = self.op("resolve", "ab", client="X", domain="A", start_ns=1, end_ns=2, outcome="ambiguous")
        read = self.op("wait", "ab", client="R", domain="A", start_ns=3, end_ns=5)
        ack = self.op("resolve", "ab", client="R", domain="A", start_ns=6, end_ns=8)
        for order, info in enumerate(self.check_file_orders([other], [read, ack])):
            with self.subTest(order=order):
                self.assertEqual([(v["kind"], v["count"]) for v in info["violations"]], [("future_wrong_value", 1)])
                row = info["metrics"]["by_waiter_count"]["1"]
                self.assertEqual((row["successful_wakeups"], row["errors"]), (0, 1))

    def test_local_read_before_only_write_without_a_named_clock(self):
        for domain in (None, ""):
            read = self.op("wait", "ab", client="R", count=2, domain=domain, start_ns=3, end_ns=5)
            write = self.op("resolve", "ab", client="R", count=2, domain=domain, start_ns=6, end_ns=8,
                            outcome="ambiguous")
            for peer in ([], [self.op("wait", None, count=2, domain=domain),
                              self.op("final_read", None, count=2, domain=domain)]):
                for order, info in enumerate(self.check_file_orders([read, write], peer)):
                    with self.subTest(domain=domain, pending=bool(peer), order=order):
                        self.assertEqual([(v["kind"], v["count"]) for v in info["violations"]],
                                         [("future_wrong_value", 1)])
                        row = info["metrics"]["by_waiter_count"]["2"]
                        self.assertEqual((row["successful_wakeups"], row["errors"], row["timeouts"]),
                                         (0, 1, int(bool(peer))))

    def test_sole_write_on_another_clock_can_explain_a_read(self):
        write = self.op("resolve", "ab", client="X", domain="X", start_ns=100, end_ns=101, outcome="ambiguous")
        read = self.op("wait", "ab", client="R", domain="R", start_ns=3, end_ns=5)
        kinds, row = self.check(write, read)
        self.assertFalse(kinds)
        self.assertEqual(row["successful_wakeups"], 1)

    def test_missing_domain_preserves_local_read_before_write(self):
        for missing in (None, ""):
            create = self.op("create", None, client="R", key="unrelated", domain=missing, start_ns=0, end_ns=1)
            for prior, rd, wr in (([create], "A", "A"), ([], missing, "A"), ([], "A", missing)):
                read = self.op("wait", "ab", client="R", domain=rd, start_ns=3, end_ns=5)
                write = self.op("resolve", "ab", client="R", domain=wr, start_ns=6, end_ns=8, outcome="ambiguous")
                for order, info in enumerate(self.check_file_orders([*prior, read, write], [])):
                    with self.subTest(missing=missing, read=rd, write=wr, order=order):
                        self.assertEqual([(v["kind"], v["count"]) for v in info["violations"]],
                                         [("future_wrong_value", 1)])
                        row = info["metrics"]["by_waiter_count"]["1"]
                        self.assertEqual((row["successful_wakeups"], row["errors"]), (0, 1))

    def test_latency_uses_the_domains_on_the_sampled_operations(self):
        for resolve_domain, wait_domain in (("A", "A"), (None, "A"), ("A", "")):
            with self.subTest(resolve=resolve_domain, wait=wait_domain):
                _, row = self.check(self.op("create", None, client="r", key="other", domain="A"),
                                    self.op("create", None, client="w", key="other", domain="A"),
                                    self.op("create", None, client="r", key="unlabelled"),
                                    self.op("resolve", "ab", domain=resolve_domain),
                                    self.op("wait", "ab", domain=wait_domain))
                self.assertEqual((row["resolve_to_wake_ms"] or {}).get("count", 0),
                                 int(resolve_domain == wait_domain))

    def check_recorded_clocks(self, resolver_ops, peer_ops):
        with tempfile.TemporaryDirectory() as tmp:
            paths = [Path(tmp) / name for name in ("resolver.jsonl", "peer.jsonl")]
            for path, ops in zip(paths, (resolver_ops, peer_ops)):
                with HistoryRecorder(path, workload="future_wakeup") as rec:
                    for op, client, start, end, start_clock, end_clock in ops:
                        meta = {"waiter_count": 1, "clock_domain": start_clock}
                        if op == "wait":
                            meta["timeout_s"] = 1
                        seq = rec.start_op(workload="future_wakeup", client=client, op=op,
                                           key="other" if op == "create" else "k", start_ns=start,
                                           value="ab" if op == "resolve" else None, meta=meta)
                        rec.end_op(workload="future_wakeup", client=client, seq=seq, outcome="ok",
                                   end_ns=end, value=None if op == "create" else "ab",
                                   meta=None if end_clock is None else {"clock_domain": end_clock})
            for order in (paths, paths[::-1]):
                with self.subTest(first=order[0].name):
                    info = check_history_files(order)["workloads"]["future_wakeup"]
                    self.assertEqual(info["violation_count"], 0)
                    row = info["metrics"]["by_waiter_count"]["1"]
                    self.assertEqual(row["successful_wakeups"], 1)
                    self.assertIsNone(row["resolve_to_wake_ms"])

    def test_empty_resolve_end_clock_preserves_local_contradiction(self):
        self.check_recorded_clocks(
            [("resolve", "R", 100, 101, "B", ""), ("wait", "R", 3, 5, "A", None)],
            [("create", "X", 0, 1, "X", None)],
        )

    def test_read_before_local_write_with_conflicting_clocks(self):
        create = self.op("create", None, client="R", key="other", domain="B", meta={"clock_domain": ""},
                         start_ns=0, end_ns=1)
        peer = self.op("resolve", "ab", client="X", outcome="ambiguous")
        for on_write, outcome, other_writer in (
            (True, "ok", False), (False, "ok", False), (False, "ambiguous", False),
            (False, "unfinished", False), (False, "ambiguous", True),
        ):
            read = self.op("wait", "ab", client="R", domain="A", start_ns=3, end_ns=5)
            write = self.op("resolve", "ab", client="R", start_ns=100, end_ns=101,
                            domain="B" if on_write else "A", meta={"clock_domain": ""} if on_write else None,
                            outcome="ok" if outcome == "unfinished" else outcome)
            history = [read, write] if on_write else [create, read, write[:1] if outcome == "unfinished" else write]
            for order, info in enumerate(self.check_file_orders(history, [peer] if other_writer else [])):
                with self.subTest(on_write=on_write, outcome=outcome, other_writer=other_writer, order=order):
                    self.assertEqual([(v["kind"], v["count"]) for v in info["violations"]],
                                     [] if other_writer else [("future_wrong_value", 1)])
                    row = info["metrics"]["by_waiter_count"]["1"]
                    self.assertEqual((row["errors"], row["successful_wakeups"]), (0, 1) if other_writer else (1, 0))

    def test_conflicting_resolve_end_clock_suppresses_latency(self):
        self.check_recorded_clocks(
            [("create", "R", 1, 2, "", None), ("resolve", "R", 3, 4, "B", "A")],
            [("wait", "W", 8, 10, "A", None)],
        )

    def test_conflicting_wait_end_clock_suppresses_latency(self):
        self.check_recorded_clocks(
            [("resolve", "R", 3, 4, "A", None)],
            [("wait", "W", 8, 10, "B", "A")],
        )

    def test_empty_create_end_clock_preserves_latency_contradiction(self):
        self.check_recorded_clocks(
            [("create", "R", 1, 2, "B", ""), ("resolve", "R", 3, 4, "A", None)],
            [("wait", "W", 8, 10, "A", None)],
        )

    def test_conflicting_local_domains_cannot_rule_out_a_resolve(self):
        for unrelated in (False, True):
            with self.subTest(unrelated=unrelated):
                resolve = self.op("resolve", "ab", client="r", domain="A", start_ns=100, end_ns=101,
                                  outcome="ambiguous" if unrelated else "ok")
                other = self.op("resolve", "cd", client="x", outcome="ambiguous") if unrelated else []
                read = self.op("wait", "ab", client="r", domain="B", start_ns=1, end_ns=2)
                kinds, row = self.check(resolve, other, read)
                self.assertFalse(kinds)
                self.assertEqual(row["successful_wakeups"], 1)
                self.assertIsNone(row["resolve_to_wake_ms"])

    def test_fixture_accepts_wait_and_resolve_starts_on_one_tick(self):
        resolver = self.op("resolve", "ab", count=2, start_ns=100, end_ns=100)
        waits = self.op("wait", "ab", count=2, start_ns=100, end_ns=100)
        waits += self.op("wait", "ab", client="w2", count=2, start_ns=100, end_ns=100)
        check_wait_timing(resolver, waits)

    def test_fixture_rejects_one_timer_driven_return(self):
        resolver = self.op("resolve", "ab", count=2, start_ns=2, end_ns=4)
        waits = self.op("wait", "ab", count=2, start_ns=1, end_ns=5)
        waits += self.op("wait", "ab", client="w2", count=2, start_ns=1, end_ns=25_000_000_001)
        with self.assertRaisesRegex(AssertionError, "last wait returned"):
            check_wait_timing(resolver, waits)

    def test_fixture_is_inconclusive_when_a_wait_can_expire_within_the_deadline(self):
        resolve_start = 20_000_000_000
        resolver = self.op("resolve", "ab", count=2, start_ns=resolve_start, end_ns=resolve_start + 1)
        waits = self.op("wait", "ab", count=2, start_ns=resolve_start, end_ns=resolve_start + 1)
        waits += self.op("wait", "ab", client="w2", count=2, start_ns=0, end_ns=25_000_000_000)
        with self.assertRaisesRegex(AssertionError, "inconclusive client-completion timing window"):
            check_wait_timing(resolver, waits)

    def test_fixture_ignores_a_delayed_rejected_resolve(self):
        resolver = self.op("resolve", "ab", start_ns=0, end_ns=1)
        resolver += self.op("resolve", "ab", outcome="rejected", start_ns=20_000_000_000, end_ns=20_000_000_001)
        check_wait_timing(resolver, self.op("wait", "ab", start_ns=0, end_ns=1))

    def test_resolve_before_all_shared_clock_wait_starts_fails_fixture(self):
        resolver = self.op("resolve", "ab", count=2, start_ns=2, end_ns=4)
        waiters = self.op("wait", "ab", count=2, start_ns=1, end_ns=5)
        waiters += self.op("wait", "ab", client="w2", count=2, start_ns=3, end_ns=6)
        with self.assertRaisesRegex(AssertionError, "every wait start before resolve"):
            check_wait_timing(resolver, waiters)

    def test_rvisor_cli_reports_effective_future_durability(self):
        # Exercise the real CLI and adapter labels with local future operations.
        memory = MemoryAdapter()
        with (mock.patch.dict(sys.modules, rvisor=_StubSdk()),
              mock.patch.object(RvisorAdapter, "create_future", memory.create_future),
              mock.patch.object(RvisorAdapter, "open_future", memory.open_future),
              contextlib.redirect_stdout(io.StringIO()), tempfile.TemporaryDirectory() as tmp):
            for urls, expected in (("one:1", "durable"), ("one:1,two:2", "raft")):
                with self.subTest(urls=urls):
                    self.assertEqual(cli_main(["run", "--adapter", "rvisor", "--urls", urls, "--no-durable",
                                               "--workloads", "future_wakeup", "--ops", "1", "--out-dir", tmp]), 0)
                    info = check_history_files([Path(tmp) / "future_wakeup.jsonl"])["workloads"]["future_wakeup"]
                    self.assertEqual(info["labels"]["durability"], expected)

    def test_split_resolver_records_effective_future_durability(self):
        adapter, client = self.sdk_future(durable=False)
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "resolver.jsonl"
            with HistoryRecorder(path, workload="future_wakeup", adapter=adapter.name, labels=future_labels(adapter)) as rec:
                resolver = FutureResolverClient(adapter, WorkloadConfig(), "r", 0, 1)
                self.assertIsNotNone(resolver.create(rec))
            self.assertTrue(client.create_or_open_object.call_args.kwargs["durable_default"])
            self.assertEqual(check_history_files([path])["workloads"]["future_wakeup"]["labels"]["durability"], "durable")

    def test_latency_requires_shared_clock(self):
        for domain, expected in (("A", 3.0), ("B", None), (None, None)):
            kinds, row = self.check(self.op("wait", "ab", domain=domain, start_ns=0, end_ns=4_000_000),
                                    self.op("resolve", "ab", domain="A", start_ns=1_000_000, end_ns=5_000_000))
            self.assertFalse(kinds)
            self.assertEqual(row["wait_duration_ms"]["p95_ms"], 4.0)
            if expected is None:
                self.assertIsNone(row["resolve_to_wake_ms"])
                self.assertTrue(row["resolve_to_wake_reason"])
            else:
                self.assertEqual(row["resolve_to_wake_ms"]["p95_ms"], expected)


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
        meta_rec = {"type": "meta", "workload": WORKLOAD_DICT_RW, "adapter": "t", "labels": {"consistency": "linearizable"}}
        valid_lines = [
            json.dumps(r, separators=(",", ":"))
            for r in [meta_rec]
            + b.op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 1)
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

            # Truncated multi-byte UTF-8 sequence on final line -> tolerated; mid-file -> BadHistoryError.
            utf8_tail = Path(tmp) / "utf8_tail.jsonl"
            utf8_tail.write_bytes(("\n".join(valid_lines) + "\n").encode("utf-8") + b'{"type":"start","key":"\xe2\x9c')
            summary_utf8 = check_history_files([utf8_tail])
            self.assertTrue(summary_utf8["ok"], msg=json.dumps(summary_utf8, indent=2))

            utf8_mid = Path(tmp) / "utf8_mid.jsonl"
            utf8_mid.write_bytes(
                (valid_lines[0] + "\n").encode("utf-8")
                + b'{"type":"start","key":"\xe2\x9c\n'
                + ("\n".join(valid_lines[1:]) + "\n").encode("utf-8")
            )
            with self.assertRaises(BadHistoryError):
                check_history_files([utf8_mid])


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
            self.assertEqual(len(result_lines), len(COMPARABLE_WORKLOADS))
            parsed_rows = {}
            for ln in result_lines:
                kv = dict(tok.split("=", 1) for tok in ln.split()[1:])
                parsed_rows[kv["workload"]] = kv
            for wl in (WORKLOAD_DICT_RW, WORKLOAD_DICT_HOT, WORKLOAD_QUEUE_MPMC, WORKLOAD_QUEUE_REVISIONS):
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


class SyntheticHistoryRegressionTests(unittest.TestCase):
    """Regression tests for reviewer synthetic histories v1..v9 (violating) and l1..l3 (legal)."""

    def test_v1_dict_rollback_after_ambig_read(self) -> None:
        b = _PairBuilder()
        recs = [
            {"type": "meta", "workload": WORKLOAD_DICT_RW, "adapter": "t", "labels": {"consistency": "linearizable"}},
            *b.op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 1, OUTCOME_OK),
            *b.op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 2, OUTCOME_AMBIGUOUS),
            *b.op(WORKLOAD_DICT_RW, "c1", "get", "k:0:0", 2, OUTCOME_OK),
            *b.op(WORKLOAD_DICT_RW, "c0", "final_get", "k:0:0", 1, OUTCOME_OK),
        ]
        summary = check_history_records(recs)
        self.assertFalse(summary["ok"], msg=json.dumps(summary, indent=2))
        self.assertIn("dict_stale_final_read", _violation_kinds(summary, WORKLOAD_DICT_RW))

    def test_v2_counter_rollback_below_observed_add(self) -> None:
        b = _PairBuilder()
        recs = [
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", 1, OUTCOME_OK, start_value=1, start_meta={"delta": 1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c1", "add", "ctr", 2, OUTCOME_OK, start_value=1, start_meta={"delta": 1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c2", "add", "ctr", None, OUTCOME_AMBIGUOUS, start_value=1, start_meta={"delta": 1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", 4, OUTCOME_OK, start_value=1, start_meta={"delta": 1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "final_get", "ctr", 3, OUTCOME_OK),
        ]
        summary = check_history_records(recs)
        self.assertFalse(summary["ok"], msg=json.dumps(summary, indent=2))
        self.assertIn("counter_final_out_of_range", _violation_kinds(summary, WORKLOAD_COUNTER_CONTEND))

    def test_v3_ring_ambig_append_multi_seq(self) -> None:
        b = _PairBuilder()
        recs = [
            *b.op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:0", 0, OUTCOME_OK, start_value="a0:0"),
            *b.op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:1", None, OUTCOME_AMBIGUOUS, start_value="a0:1"),
            *b.op(
                WORKLOAD_RING_FANOUT,
                "r0",
                "read",
                "r0",
                [[0, "a0:0"], [1, "a0:1"], [2, "a0:1"], [3, "a0:1"]],
                OUTCOME_OK,
                start_meta={"cursor_mode": "client"},
            ),
        ]
        summary = check_history_records(recs)
        self.assertFalse(summary["ok"], msg=json.dumps(summary, indent=2))
        self.assertIn("ring_duplicate_ambiguous_append", _violation_kinds(summary, WORKLOAD_RING_FANOUT))

    def test_v4_ring_all_appends_lost(self) -> None:
        b = _PairBuilder()
        recs = [
            *b.op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:0", 0, OUTCOME_OK, start_value="a0:0"),
            *b.op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:1", 1, OUTCOME_OK, start_value="a0:1"),
            *b.op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:2", 2, OUTCOME_OK, start_value="a0:2"),
            *b.op(
                WORKLOAD_RING_FANOUT,
                "r0",
                "read",
                "r0",
                [],
                OUTCOME_OK,
                start_meta={"cursor_mode": "client", "drain": True},
            ),
            *b.op(
                WORKLOAD_RING_FANOUT,
                "r0",
                "read",
                "r0",
                [],
                OUTCOME_OK,
                start_meta={"cursor_mode": "client", "drain": True},
            ),
        ]
        summary = check_history_records(recs)
        self.assertFalse(summary["ok"], msg=json.dumps(summary, indent=2))
        self.assertIn("ring_dropped_append", _violation_kinds(summary, WORKLOAD_RING_FANOUT))

    def test_v5_ring_gap_beyond_seek_earliest(self) -> None:
        b = _PairBuilder()
        recs: list[dict] = []
        for i in range(15):
            recs.extend(b.op(WORKLOAD_RING_FANOUT, "a0", "append", f"a0:{i}", i, OUTCOME_OK, start_value=f"a0:{i}"))
        recs.extend(
            b.op(WORKLOAD_RING_FANOUT, "r0", "read", "r0", [[0, "a0:0"]], OUTCOME_OK, start_meta={"cursor_mode": "client"})
        )
        recs.extend(
            b.op(
                WORKLOAD_RING_FANOUT,
                "r0",
                "read",
                "r0",
                {"lagged": True, "requested_seq": 1, "earliest_seq": 5, "tail_seq": 15},
                OUTCOME_OK,
                start_meta={"cursor_mode": "client"},
            )
        )
        recs.extend(b.op(WORKLOAD_RING_FANOUT, "r0", "seek_earliest", "r0", 5, OUTCOME_OK))
        recs.extend(
            b.op(WORKLOAD_RING_FANOUT, "r0", "read", "r0", [[12, "a0:12"]], OUTCOME_OK, start_meta={"cursor_mode": "client"})
        )
        summary = check_history_records(recs)
        self.assertFalse(summary["ok"], msg=json.dumps(summary, indent=2))
        self.assertIn("ring_seq_gap", _violation_kinds(summary, WORKLOAD_RING_FANOUT))

    def test_v6_lock_token_regression_and_stale_check(self) -> None:
        b = _PairBuilder()
        recs = [
            *b.op(WORKLOAD_LOCK_FENCING, "c0", "acquire", "lk", 10, OUTCOME_OK),
            *b.op(
                WORKLOAD_LOCK_FENCING,
                "c0",
                "reg_cas",
                "register",
                {"token": 10, "expected_version": 0, "swapped": True, "new_version": 1},
                OUTCOME_OK,
            ),
            *b.op(WORKLOAD_LOCK_FENCING, "c0", "release", "lk", {"token": 10}, OUTCOME_OK),
            *b.op(WORKLOAD_LOCK_FENCING, "c0", "acquire", "lk", 2, OUTCOME_OK),
            *b.op(WORKLOAD_LOCK_FENCING, "c0", "reg_read", "register", {"token": 10, "version": 1}, OUTCOME_OK),
            *b.op(
                WORKLOAD_LOCK_FENCING,
                "c0",
                "reg_refused",
                "register",
                {"token": 2, "register_token": 10, "register_version": 1},
                OUTCOME_OK,
            ),
            *b.op(WORKLOAD_LOCK_FENCING, "c0", "check", "lk", {"token": 2, "valid": True}, OUTCOME_OK),
        ]
        summary = check_history_records(recs)
        self.assertFalse(summary["ok"], msg=json.dumps(summary, indent=2))
        kinds = _violation_kinds(summary, WORKLOAD_LOCK_FENCING)
        self.assertIn("lock_token_non_monotonic", kinds)
        self.assertIn("lock_stale_check_valid", kinds)

    def test_v7_queue_phantom_in_ambig_claimed(self) -> None:
        b = _PairBuilder()
        recs = [
            *b.op(WORKLOAD_QUEUE_MPMC, "p0", "put", "p0:0", "p0:0", OUTCOME_OK),
            *b.op(WORKLOAD_QUEUE_MPMC, "c0", "get", "p0:0", "p0:0", OUTCOME_OK),
            *b.op(
                WORKLOAD_QUEUE_MPMC,
                "c0",
                "get",
                None,
                None,
                OUTCOME_AMBIGUOUS,
                start_meta={"max_items": 1},
                meta={"claimed_items": ["phantom:99"]},
            ),
        ]
        summary = check_history_records(recs)
        self.assertFalse(summary["ok"], msg=json.dumps(summary, indent=2))
        self.assertIn("queue_phantom_delivery", _violation_kinds(summary, WORKLOAD_QUEUE_MPMC))

    def test_v8_queue_ambig_get_overbudget(self) -> None:
        b = _PairBuilder()
        recs = [
            *b.op(WORKLOAD_QUEUE_MPMC, "p0", "put", "p0:0", "p0:0", OUTCOME_OK),
            *b.op(WORKLOAD_QUEUE_MPMC, "p0", "put", "p0:1", "p0:1", OUTCOME_OK),
            b.start(WORKLOAD_QUEUE_MPMC, "c0", "get", None, None, start_ns=3000, meta={"max_items": 1}),
        ]
        summary = check_history_records(recs)
        self.assertFalse(summary["ok"], msg=json.dumps(summary, indent=2))
        self.assertIn("queue_dropped_item", _violation_kinds(summary, WORKLOAD_QUEUE_MPMC))

    def test_v9_dict_stale_read_your_own_write(self) -> None:
        b = _PairBuilder()
        recs = [
            {"type": "meta", "workload": WORKLOAD_DICT_RW, "adapter": "t", "labels": {"consistency": "linearizable"}},
            *b.op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 1, OUTCOME_OK),
            *b.op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 2, OUTCOME_OK),
            *b.op(WORKLOAD_DICT_RW, "c0", "get", "k:0:0", 1, OUTCOME_OK),
            *b.op(WORKLOAD_DICT_RW, "c0", "final_get", "k:0:0", 2, OUTCOME_OK),
        ]
        summary = check_history_records(recs)
        self.assertFalse(summary["ok"], msg=json.dumps(summary, indent=2))
        self.assertIn("dict_non_monotonic_read", _violation_kinds(summary, WORKLOAD_DICT_RW))

    def test_l1_legal_ambig_put_once_and_killed_get(self) -> None:
        b = _PairBuilder()
        recs = [
            *b.op(WORKLOAD_QUEUE_MPMC, "p0", "put", "p0:0", "p0:0", OUTCOME_OK),
            *b.op(WORKLOAD_QUEUE_MPMC, "p0", "put", "p0:1", "p0:1", OUTCOME_AMBIGUOUS),
            *b.op(WORKLOAD_QUEUE_MPMC, "c0", "get", "p0:1", "p0:1", OUTCOME_OK),
            b.start(WORKLOAD_QUEUE_MPMC, "c1", "get", None, None, start_ns=3000, meta={"max_items": 1}),
        ]
        summary = check_history_records(recs)
        self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))

    def test_l2_legal_redelivery_after_ambig_ack(self) -> None:
        b = _PairBuilder()
        recs = [
            *b.op(WORKLOAD_QUEUE_MPMC, "p0", "put", "p0:0", "p0:0", OUTCOME_OK),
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
            *b.op(WORKLOAD_QUEUE_MPMC, "c1", "get", "p0:0", "p0:0", OUTCOME_OK),
        ]
        summary = check_history_records(recs)
        self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))

    def test_l3_legal_counter_mixed_deltas(self) -> None:
        b = _PairBuilder()
        recs = [
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", 1, OUTCOME_OK, start_value=1, start_meta={"delta": 1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c1", "add", "ctr", 0, OUTCOME_OK, start_value=-1, start_meta={"delta": -1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", 1, OUTCOME_OK, start_value=1, start_meta={"delta": 1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "final_get", "ctr", 1, OUTCOME_OK),
        ]
        summary = check_history_records(recs)
        self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))


class CheckerAdditionalInvariantTests(unittest.TestCase):
    """Additional tests for Findings 1, 2, 3, 6, 10, and 11."""

    def test_ring_non_monotonic_append_and_killed_or_lagged_readers(self) -> None:
        b = _PairBuilder()
        non_mono = [
            *b.op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:0", 2, OUTCOME_OK, start_value="a0:0"),
            *b.op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:1", 1, OUTCOME_OK, start_value="a0:1"),
            *b.op(WORKLOAD_RING_FANOUT, "r0", "read", "r0", [[1, "a0:1"], [2, "a0:0"]], OUTCOME_OK),
        ]
        s_nm = check_history_records(non_mono)
        self.assertFalse(s_nm["ok"])
        self.assertIn("ring_append_not_monotonic", _violation_kinds(s_nm, WORKLOAD_RING_FANOUT))

        # Killed reader (last op incomplete) must not trigger ring_dropped_append.
        b = _PairBuilder()
        killed = [
            *b.op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:0", 0, OUTCOME_OK, start_value="a0:0"),
            *b.op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:1", 1, OUTCOME_OK, start_value="a0:1"),
            *b.op(WORKLOAD_RING_FANOUT, "r0", "read", "r0", [[0, "a0:0"]], OUTCOME_OK),
            b.start(WORKLOAD_RING_FANOUT, "r0", "read", "r0", None, start_ns=3000),
        ]
        self.assertTrue(check_history_records(killed)["ok"])

        # Reader whose last non-empty read was followed by a lag event must not trigger ring_dropped_append.
        b = _PairBuilder()
        trailing_lag = [
            *b.op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:0", 0, OUTCOME_OK, start_value="a0:0"),
            *b.op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:1", 1, OUTCOME_OK, start_value="a0:1"),
            *b.op(WORKLOAD_RING_FANOUT, "r0", "read", "r0", [[0, "a0:0"]], OUTCOME_OK),
            *b.op(
                WORKLOAD_RING_FANOUT,
                "r0",
                "read",
                "r0",
                {"lagged": True, "requested_seq": 1, "earliest_seq": 1, "tail_seq": 2},
                OUTCOME_OK,
            ),
        ]
        self.assertTrue(check_history_records(trailing_lag)["ok"])

    def test_counter_bounds_monotonicity_negative_and_zero_deltas(self) -> None:
        # Out-of-bounds add return value caught even with mixed deltas.
        b = _PairBuilder()
        oob = [
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", 10, OUTCOME_OK, start_value=1, start_meta={"delta": 1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c1", "add", "ctr", 0, OUTCOME_OK, start_value=-1, start_meta={"delta": -1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "final_get", "ctr", 0, OUTCOME_OK),
        ]
        s_oob = check_history_records(oob)
        self.assertFalse(s_oob["ok"])
        self.assertIn("counter_add_out_of_range", _violation_kinds(s_oob, WORKLOAD_COUNTER_CONTEND))

        # Per-client non-monotonic add under all-positive deltas caught.
        b = _PairBuilder()
        non_mono = [
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", 2, OUTCOME_OK, start_value=1, start_meta={"delta": 1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c1", "add", "ctr", 3, OUTCOME_OK, start_value=1, start_meta={"delta": 1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", 1, OUTCOME_OK, start_value=1, start_meta={"delta": 1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "final_get", "ctr", 3, OUTCOME_OK),
        ]
        s_nm = check_history_records(non_mono)
        self.assertFalse(s_nm["ok"])
        self.assertIn("counter_non_monotonic_add", _violation_kinds(s_nm, WORKLOAD_COUNTER_CONTEND))

        # All-negative deltas: rollback above observed add caught.
        b = _PairBuilder()
        neg_rb = [
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", -1, OUTCOME_OK, start_value=-1, start_meta={"delta": -1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c1", "add", "ctr", None, OUTCOME_AMBIGUOUS, start_value=-1, start_meta={"delta": -1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", -3, OUTCOME_OK, start_value=-1, start_meta={"delta": -1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "final_get", "ctr", -2, OUTCOME_OK),
        ]
        s_neg = check_history_records(neg_rb)
        self.assertFalse(s_neg["ok"])
        self.assertIn("counter_final_out_of_range", _violation_kinds(s_neg, WORKLOAD_COUNTER_CONTEND))

        # Zero delta mixed with positive allows duplicate return values while enforcing bounds.
        b = _PairBuilder()
        with_zero = [
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", 1, OUTCOME_OK, start_value=1, start_meta={"delta": 1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c1", "add", "ctr", 1, OUTCOME_OK, start_value=0, start_meta={"delta": 0}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "final_get", "ctr", 1, OUTCOME_OK),
        ]
        self.assertTrue(check_history_records(with_zero)["ok"])

    def test_dict_missing_meta_or_consistency_is_bad_history_exit_2(self) -> None:
        b = _PairBuilder()
        no_meta = [
            *b.op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 1),
            *b.op(WORKLOAD_DICT_RW, "c0", "final_get", "k:0:0", 1),
        ]
        with self.assertRaises(BadHistoryError):
            check_history_records(no_meta)

        no_consistency = [
            {"type": "meta", "workload": WORKLOAD_DICT_RW, "adapter": "t", "labels": {"runtime": "t"}},
            *no_meta,
        ]
        with self.assertRaises(BadHistoryError):
            check_history_records(no_consistency)

        with tempfile.TemporaryDirectory(prefix="dw-nometa-") as tmp:
            p = Path(tmp) / "dict_nometa.jsonl"
            p.write_text("\n".join(json.dumps(r) for r in no_meta) + "\n", encoding="utf-8")
            buf_out, buf_err = io.StringIO(), io.StringIO()
            with contextlib.redirect_stdout(buf_out), contextlib.redirect_stderr(buf_err):
                rc = cli_main(["check", str(p)])
            self.assertEqual(rc, 2)

        # Under eventual consistency, v1 and v9 linearizable-only checks do not fire.
        b = _PairBuilder()
        ev = [
            {"type": "meta", "workload": WORKLOAD_DICT_RW, "adapter": "t", "labels": {"consistency": "eventual"}},
            *b.op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 1, OUTCOME_OK),
            *b.op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 2, OUTCOME_AMBIGUOUS),
            *b.op(WORKLOAD_DICT_RW, "c1", "get", "k:0:0", 2, OUTCOME_OK),
            *b.op(WORKLOAD_DICT_RW, "c0", "final_get", "k:0:0", 1, OUTCOME_OK),
        ]
        self.assertTrue(check_history_records(ev)["ok"])

    def test_queue_claimed_items_validation_and_revisions_phantom_check(self) -> None:
        # Non-list claimed_items -> BadHistoryError.
        b = _PairBuilder()
        bad_claimed = [
            *b.op(WORKLOAD_QUEUE_MPMC, "p0", "put", "p0:0", "p0:0", OUTCOME_OK),
            *b.op(
                WORKLOAD_QUEUE_MPMC,
                "c0",
                "get",
                None,
                None,
                OUTCOME_AMBIGUOUS,
                start_meta={"max_items": 1},
                meta={"claimed_items": "p0:0"},
            ),
        ]
        with self.assertRaises(BadHistoryError):
            check_history_records(bad_claimed)

        # queue_revisions: phantom and wrong-queue items in claimed_items are caught.
        b = _PairBuilder()
        q1, q2 = "fnq:t@1", "fnq:t@2"
        qrev_bad = [
            *b.op(WORKLOAD_QUEUE_REVISIONS, "p0", "put", "p0:0", "p0:0", OUTCOME_OK, start_meta={"queue": q1}),
            *b.op(WORKLOAD_QUEUE_REVISIONS, "c0", "get", "p0:0", "p0:0", OUTCOME_OK, start_meta={"queue": q1}),
            *b.op(
                WORKLOAD_QUEUE_REVISIONS,
                "c0",
                "get",
                None,
                None,
                OUTCOME_AMBIGUOUS,
                start_meta={"queue": q2, "max_items": 2},
                meta={"claimed_items": ["p0:0", "phantom:1"]},
            ),
        ]
        s_qr = check_history_records(qrev_bad)
        self.assertFalse(s_qr["ok"])
        kinds = _violation_kinds(s_qr, WORKLOAD_QUEUE_REVISIONS)
        self.assertIn("queue_phantom_delivery", kinds)
        self.assertIn("queue_wrong_queue_delivery", kinds)

    def test_duplicate_completed_op_id_and_bool_as_int_are_bad_history(self) -> None:
        b = _PairBuilder()
        pair = b.op(WORKLOAD_QUEUE_MPMC, "p0", "put", "p0:0", "p0:0", OUTCOME_OK)
        with self.assertRaises(BadHistoryError):
            check_history_records(pair + pair)

        with tempfile.TemporaryDirectory(prefix="dw-dup-") as tmp:
            p = Path(tmp) / "q.jsonl"
            p.write_text("\n".join(json.dumps(r) for r in pair) + "\n", encoding="utf-8")
            with self.assertRaises(BadHistoryError):
                check_history_files([p, p])

        # bool is not accepted as int in checker.py
        b = _PairBuilder()
        bool_dict = [
            {"type": "meta", "workload": WORKLOAD_DICT_RW, "adapter": "t", "labels": {"consistency": "linearizable"}},
            *b.op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", True, OUTCOME_OK),
        ]
        with self.assertRaises(BadHistoryError):
            check_history_records(bool_dict)

        b = _PairBuilder()
        bool_ctr = [
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", True, OUTCOME_OK, start_value=1, start_meta={"delta": 1}),
        ]
        with self.assertRaises(BadHistoryError):
            check_history_records(bool_ctr)

    def test_comparable_only_adapter_satisfies_adapter_protocol(self) -> None:
        mem = MemoryAdapter()

        class _ComparableOnly:
            name = "comparable-only"

            def capabilities(self) -> frozenset[str]:
                return frozenset({CAP_DICT, CAP_QUEUE})

            def labels(self) -> dict[str, str]:
                return {"runtime": "comparable-only", "consistency": "linearizable", "durability": "memory"}

            def open_dict(self, name: str):
                return mem.open_dict(name)

            def open_queue(self, name: str):
                return mem.open_queue(name)

            def close(self) -> None:
                pass

        comp = _ComparableOnly()
        self.assertIsInstance(comp, Adapter)
        self.assertNotIsInstance(comp, FullAdapter)
        self.assertIsInstance(mem, FullAdapter)

        cfg = WorkloadConfig(name_prefix="comp", num_clients=2, ops_per_client=6, drain_idle_rounds=2)
        for wl in COMPARABLE_WORKLOADS:
            rec = InMemoryRecorder(workload=wl, adapter=comp.name, labels=comp.labels())
            run_workload_threaded(wl, comp, cfg, rec)
            self.assertTrue(check_history_records(rec.records)["ok"])


class _StubSdk:
    """Minimal public-API stub of the `rvisor` SDK for deterministic adapter unit tests."""

    class DataError(Exception):
        def __init__(self, message: str = "") -> None:
            super().__init__(message)
            self.message = message

    class NotLeaderError(DataError):
        def __init__(self, message: str = "not leader", *, leader_addr: str = "") -> None:
            super().__init__(message)
            self.leader_addr = leader_addr

    class DrainingError(DataError):
        pass

    class RingLaggedError(DataError):
        def __init__(
            self,
            message: str = "lagged",
            *,
            requested_seq: int = 0,
            earliest_seq: int = 5,
            tail_seq: int = 10,
        ) -> None:
            super().__init__(message)
            self.requested_seq = requested_seq
            self.earliest_seq = earliest_seq
            self.tail_seq = tail_seq

    class DataTimeoutError(DataError):
        pass

    class TransportError(DataError):
        pass

    class TxConflictError(DataError):
        pass

    class LockContendedError(DataError):
        pass

    class LockExpiredError(DataError):
        pass

    class LockTakenError(DataError):
        pass

    class LockNotHeldError(DataError):
        pass

    class LockMode:
        EXCLUSIVE = "exclusive"

    class data_client:
        MAX_LONG_POLL_WAIT_MS = 60_000

    class _Msg:
        def __init__(self, raw: bytes, delivery_id: int) -> None:
            self.raw = raw
            self.delivery_id = delivery_id

    class _LockRes:
        def __init__(self, token: int) -> None:
            self.fencing_token = token

    def __init__(self) -> None:
        self.clients: list[object] = []
        self.counter_add_fn = lambda delta, durable: 1
        self.counter_get_fn = lambda stale_ok: 1
        self.dict_get_fn = lambda key, stale_ok: b"v"
        self.dict_transaction_fn = lambda expected, writes, durable: 1
        self.queue_get_many_fn = lambda n, timeout, auto_ack, consumer: []
        self.queue_ack_fn = lambda *dids: len(dids)
        self.lock_acquire_fn = lambda oid, hid, mode, ttl_ms, wait_ms: self._LockRes(1)
        self.ring_read_fn = lambda reader, from_seq, max_items, timeout: []

    def DataClient(self, *, url: str, timeout: float = 10.0, max_retries: int = 0) -> object:
        sdk = self

        class _Client:
            def __init__(self) -> None:
                raw = url.strip()
                self.url = raw if "://" in raw else f"rvdt://{raw}"
                self.timeout = timeout
                self.closed = False

            def lock_acquire(self, oid: int, hid: str, mode: str, *, ttl_ms: int, wait_ms: int):
                return sdk.lock_acquire_fn(oid, hid, mode, ttl_ms, wait_ms)

            def lock_check(self, oid: int, hid: str, tok: int) -> None:
                pass

            def lock_release(self, oid: int, hid: str, tok: int) -> None:
                pass

            def close(self) -> None:
                self.closed = True

        cli = _Client()
        self.clients.append(cli)
        return cli

    def Dict(self, name: str, **kwargs: object) -> object:
        sdk = self

        class _DictObj:
            def get(self, key: str, *, stale_ok: bool = False):
                return sdk.dict_get_fn(key, stale_ok)

            def put(self, key: str, raw: bytes, *, durable: bool = True) -> None:
                pass

            def transaction(self, expected: dict, writes: dict, *, durable: bool = True) -> int:
                return sdk.dict_transaction_fn(expected, writes, durable)

        return _DictObj()

    def Counter(self, name: str, **kwargs: object) -> object:
        sdk = self

        class _CounterObj:
            def add(self, delta: int, *, durable: bool = True) -> int:
                return sdk.counter_add_fn(delta, durable)

            def get(self, *, stale_ok: bool = False) -> int:
                return sdk.counter_get_fn(stale_ok)

        return _CounterObj()

    def Queue(self, name: str, **kwargs: object) -> object:
        sdk = self

        class _QueueObj:
            def get_many(self, n: int, *, timeout: float = 0.0, auto_ack: bool = False, consumer: str = ""):
                return sdk.queue_get_many_fn(n, timeout, auto_ack, consumer)

            def ack(self, *dids: int) -> int:
                return sdk.queue_ack_fn(*dids)

        return _QueueObj()

    def Lock(self, name: str, **kwargs: object) -> object:
        class _LockObj:
            object_id = 42

        return _LockObj()

    def Ring(self, name: str, **kwargs: object) -> object:
        sdk = self

        class _RingObj:
            def read(
                self,
                *,
                reader: str,
                from_seq: int | None = None,
                max_items: int = 16,
                timeout: float = 0.0,
            ):
                return sdk.ring_read_fn(reader, from_seq, max_items, timeout)

        return _RingObj()


class RvisorAdapterErrorMappingTests(unittest.TestCase):
    """Deterministic unit tests for RvisorAdapter error mapping (Finding 5 & 8)."""

    def _make_adapter(self, **kwargs: object) -> tuple[_StubSdk, RvisorAdapter]:
        sdk = _StubSdk()
        adapter = RvisorAdapter(
            ["127.0.0.1:4001", "127.0.0.1:4002", "127.0.0.1:4003"],
            sdk=sdk,
            **kwargs,  # type: ignore[arg-type]
        )
        return sdk, adapter

    def test_not_leader_and_draining_map_to_rejected_and_update_target(self) -> None:
        sdk, adapter = self._make_adapter()
        ctr = adapter.open_counter("c")

        # NotLeaderError with bare host:port hint -> Rejected and target jumps to index 2.
        sdk.counter_add_fn = lambda d, dur: (_ for _ in ()).throw(
            sdk.NotLeaderError("not leader", leader_addr="127.0.0.1:4003")
        )
        with self.assertRaises(Rejected):
            ctr.add(1)
        self.assertEqual(adapter._current_target()[0], 2)

        # NotLeaderError with rvdt:// hint -> Rejected and target jumps to index 1.
        sdk.counter_add_fn = lambda d, dur: (_ for _ in ()).throw(
            sdk.NotLeaderError("not leader", leader_addr="rvdt://127.0.0.1:4002")
        )
        with self.assertRaises(Rejected):
            ctr.add(1)
        self.assertEqual(adapter._current_target()[0], 1)

        # DrainingError -> Rejected and target rotates away from index 1.
        sdk.counter_add_fn = lambda d, dur: (_ for _ in ()).throw(sdk.DrainingError("draining"))
        with self.assertRaises(Rejected):
            ctr.add(1)
        self.assertNotEqual(adapter._current_target()[0], 1)

    def test_counter_add_timeout_and_transport_errors(self) -> None:
        sdk, adapter = self._make_adapter()
        ctr = adapter.open_counter("c")

        # DataTimeoutError on CounterAdd -> Ambiguous (catches Mutation (c)).
        sdk.counter_add_fn = lambda d, dur: (_ for _ in ()).throw(sdk.DataTimeoutError("raft proposal timed out"))
        with self.assertRaises(Ambiguous):
            ctr.add(1)

        # Post-send TransportError on CounterAdd -> Ambiguous (also catches Mutation (c)).
        sdk.counter_add_fn = lambda d, dur: (_ for _ in ()).throw(sdk.TransportError("connection reset by peer"))
        with self.assertRaises(Ambiguous):
            ctr.add(1)

        # Pre-send connect failure on non-idempotent CounterAdd -> Rejected.
        sdk.counter_add_fn = lambda d, dur: (_ for _ in ()).throw(
            sdk.TransportError("failed to connect to RVDT server rvdt://127.0.0.1:4001: connection refused")
        )
        with self.assertRaises(Rejected):
            ctr.add(1)

        # Pre-send connect failure on idempotent CounterGet (SDK may retry on reused socket) -> Ambiguous.
        sdk.counter_get_fn = lambda stale_ok: (_ for _ in ()).throw(
            sdk.TransportError("failed to connect to RVDT server rvdt://127.0.0.1:4001: connection refused")
        )
        with self.assertRaises(Ambiguous):
            ctr.get()

        # Post-send TransportError on idempotent DictGet -> Ambiguous.
        d = adapter.open_dict("d")
        sdk.dict_get_fn = lambda k, stale_ok: (_ for _ in ()).throw(sdk.TransportError("EOF while reading header"))
        with self.assertRaises(Ambiguous):
            d.get("k")

    def test_lock_acquire_timeout_wait_vs_proposal(self) -> None:
        sdk, adapter = self._make_adapter()
        lk = adapter.open_lock("lk")

        # Definite wait-deadline expiry now returns LockContended (status 7) -> returns None
        # (not Ambiguous); generic error translation maps LockContendedError to Rejected.
        sdk.lock_acquire_fn = lambda oid, hid, mode, ttl_ms, wait_ms: (_ for _ in ()).throw(
            sdk.LockContendedError("lock held by 'other-holder'")
        )
        self.assertIsNone(lk.acquire(0.2, 0.05))
        translated = adapter._translate_error(
            sdk.LockContendedError("lock held by 'other-holder'"),
            used_idx=0,
            sdk_may_retry_on_reused=False,
        )
        self.assertIsInstance(translated, Rejected)

        # Raft proposal / commit timeout (status 16) -> raises Ambiguous.
        sdk.lock_acquire_fn = lambda oid, hid, mode, ttl_ms, wait_ms: (_ for _ in ()).throw(
            sdk.DataTimeoutError("raft proposal timed out")
        )
        with self.assertRaises(Ambiguous):
            lk.acquire(0.2, 0.05)

        # Even if a DataTimeoutError carries the old wait-expiry text, status 16 is always
        # Ambiguous (message-text matching is gone).
        sdk.lock_acquire_fn = lambda oid, hid, mode, ttl_ms, wait_ms: (_ for _ in ()).throw(
            sdk.DataTimeoutError("timed out waiting 50ms to acquire lock for 'rvisor-holder-1'")
        )
        with self.assertRaises(Ambiguous):
            lk.acquire(0.2, 0.05)

    def test_queue_get_many_claim_and_ack_mapping(self) -> None:
        sdk, adapter = self._make_adapter(queue_visibility_timeout=2.5)
        q = adapter.open_queue("q")
        self.assertEqual(q.visibility_timeout_s, 2.5)

        # Claim failure (DataTimeoutError / post-send TransportError) -> Ambiguous with items == [].
        sdk.queue_get_many_fn = lambda n, t, auto_ack, c: (_ for _ in ()).throw(sdk.DataTimeoutError("timeout"))
        with self.assertRaises(Ambiguous) as cm_t:
            q.get_many(2, timeout=0.05)
        self.assertEqual(cm_t.exception.items, [])

        sdk.queue_get_many_fn = lambda n, t, auto_ack, c: (_ for _ in ()).throw(sdk.TransportError("socket closed"))
        with self.assertRaises(Ambiguous) as cm_tr:
            q.get_many(2, timeout=0.05)
        self.assertEqual(cm_tr.exception.items, [])

        # Claim succeeds with 2 messages; ack returns 0 -> Ambiguous with claimed payloads (Finding 5).
        m1, m2 = sdk._Msg(b"p1", 101), sdk._Msg(b"p2", 102)
        sdk.queue_get_many_fn = lambda n, t, auto_ack, c: [m1, m2]
        sdk.queue_ack_fn = lambda *dids: 0
        with self.assertRaises(Ambiguous) as cm_zero:
            q.get_many(2, timeout=0.05)
        self.assertEqual(cm_zero.exception.items, [b"p1", b"p2"])

        # Partial ack (1 of 2) -> Ambiguous with claimed payloads.
        sdk.queue_ack_fn = lambda *dids: 1
        with self.assertRaises(Ambiguous) as cm_part:
            q.get_many(2, timeout=0.05)
        self.assertEqual(cm_part.exception.items, [b"p1", b"p2"])

        # Ack transport/timeout failure -> Ambiguous with claimed payloads.
        sdk.queue_ack_fn = lambda *dids: (_ for _ in ()).throw(sdk.DataTimeoutError("ack timed out"))
        with self.assertRaises(Ambiguous) as cm_ackt:
            q.get_many(2, timeout=0.05)
        self.assertEqual(cm_ackt.exception.items, [b"p1", b"p2"])

        # Full ack -> returns payloads cleanly.
        sdk.queue_ack_fn = lambda *dids: len(dids)
        self.assertEqual(q.get_many(2, timeout=0.05), [b"p1", b"p2"])

    def test_ring_read_lagged_and_dict_cas_conflict_mapping(self) -> None:
        sdk, adapter = self._make_adapter()

        # Ring.read: RingLaggedError maps to RingLagged with seq fields preserved.
        ring = adapter.open_ring("r")
        sdk.ring_read_fn = lambda rdr, fs, m, t: (_ for _ in ()).throw(
            sdk.RingLaggedError("lagged", requested_seq=2, earliest_seq=7, tail_seq=12)
        )
        with self.assertRaises(RingLagged) as cm_lag:
            ring.read("r0", 8)
        self.assertEqual(cm_lag.exception.requested_seq, 2)
        self.assertEqual(cm_lag.exception.earliest_seq, 7)
        self.assertEqual(cm_lag.exception.tail_seq, 12)

        # Dict.cas: TxConflictError maps to (False, 0); success maps to (True, version).
        d = adapter.open_dict("d")
        sdk.dict_transaction_fn = lambda exp, w, dur: (_ for _ in ()).throw(sdk.TxConflictError("conflict"))
        self.assertEqual(d.cas("k", 1, b"v"), (False, 0))

        sdk.dict_transaction_fn = lambda exp, w, dur: 5
        self.assertEqual(d.cas("k", 1, b"v"), (True, 5))

        sdk.dict_transaction_fn = lambda exp, w, dur: (_ for _ in ()).throw(sdk.DataTimeoutError("timeout"))
        with self.assertRaises(Ambiguous):
            d.cas("k", 1, b"v")

        # Malformed bracketed unix:// and file:// hints return None instead of raising ValueError.
        self.assertIsNone(_canonicalize_endpoint("unix://[::1"))
        self.assertIsNone(_canonicalize_endpoint("file://[::1"))

    def test_ring_client_cursor_never_reads_from_the_server_stored_cursor(self) -> None:
        sdk, adapter = self._make_adapter()
        ring = adapter.open_ring("r")
        entries = [types.SimpleNamespace(seq=i, raw=encode_item_payload(f"a0:{i}", 24)) for i in range(3)]
        seen: list[int | None] = []
        server_cursor = 0

        def read(reader: str, from_seq: int | None, max_items: int, timeout: float) -> list:
            nonlocal server_cursor
            seen.append(from_seq)
            start = server_cursor if from_seq is None else from_seq
            batch = [e for e in entries if e.seq >= start][:max_items]
            if batch:
                server_cursor = batch[-1].seq + 1
            if len(seen) == 1:
                raise sdk.DataTimeoutError("reply lost after the server advanced its cursor")
            return batch

        sdk.ring_read_fn = read
        with self.assertRaises(Ambiguous):
            ring.read("r0", 8)
        self.assertEqual([seq for seq, _ in ring.read("r0", 8)], [0, 1, 2])
        self.assertEqual(ring.read("r0", 8), [])
        self.assertEqual(seen, [0, 0, 3])

        # The server-stored cursor is still what `server_cursor=True` asks for.
        ring.read("r1", 8, server_cursor=True)
        self.assertIsNone(seen[-1])


class WorkloadBehaviorTests(unittest.TestCase):
    """Tests for Finding 5b (ambiguous claim drain wait) and Finding 9 (post-mark duration)."""

    def test_queue_drain_waits_past_visibility_timeout_after_ambiguous_claim(self) -> None:
        vis_s = 0.25

        class _DelayedRedeliveryQueue:
            visibility_timeout_s = vis_s

            def __init__(self) -> None:
                self._items: list[bytes] = []
                self._in_flight: list[tuple[float, bytes]] = []
                self._injected = False

            def put(self, item: bytes) -> None:
                self._items.append(bytes(item))

            def put_many(self, items) -> None:
                for x in items:
                    self._items.append(bytes(x))

            def _reap(self) -> None:
                now = time.monotonic()
                still: list[tuple[float, bytes]] = []
                for exp, raw in self._in_flight:
                    if now >= exp:
                        self._items.append(raw)
                    else:
                        still.append((exp, raw))
                self._in_flight = still

            def get(self, timeout: float = 0.0) -> bytes | None:
                batch = self.get_many(1, timeout=timeout)
                return batch[0] if batch else None

            def get_many(self, n: int, timeout: float = 0.0) -> list[bytes]:
                self._reap()
                if self._items and not self._injected:
                    self._injected = True
                    claimed = self._items.pop(0)
                    self._in_flight.append((time.monotonic() + vis_s, claimed))
                    raise Ambiguous("simulated claim timeout", items=[])
                if self._items:
                    out = self._items[:n]
                    del self._items[:n]
                    return out
                if timeout > 0.0:
                    time.sleep(min(timeout, 0.05))
                return []

        class _Adapter:
            name = "delayed-q"

            def __init__(self) -> None:
                self._q = _DelayedRedeliveryQueue()

            def capabilities(self) -> frozenset[str]:
                return frozenset({CAP_QUEUE})

            def labels(self) -> dict[str, str]:
                return {"runtime": "test", "consistency": "linearizable", "durability": "memory"}

            def open_dict(self, name: str):
                raise NotImplementedError

            def open_queue(self, name: str):
                return self._q

            def close(self) -> None:
                pass

        adapter = _Adapter()
        cfg = WorkloadConfig(
            name_prefix="vis",
            num_clients=2,
            ops_per_client=1,
            queue_get_timeout_s=0.02,
            drain_idle_rounds=2,
            drain_timeout_s=5.0,
        )
        rec = InMemoryRecorder(workload=WORKLOAD_QUEUE_MPMC, adapter=adapter.name, labels=adapter.labels())
        prod = QueueProducerClient(adapter, cfg, "p0", 0)
        cons = QueueConsumerClient(adapter, cfg, "c0", 0)
        prod.step(rec)
        outcome, _ = cons.step(rec, timeout=0.02)
        self.assertEqual(outcome, OUTCOME_AMBIGUOUS)
        self.assertTrue(cons.saw_ambiguous_claim)
        t0 = time.monotonic()
        cons.drain(rec)
        elapsed = time.monotonic() - t0
        self.assertGreaterEqual(elapsed, vis_s)
        summary = check_history_records(rec.records)
        self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))
        self.assertEqual(summary["workloads"][WORKLOAD_QUEUE_MPMC]["metrics"]["unique_delivered"], 1)

    def test_post_mark_duration_starts_clock_when_mark_appears(self) -> None:
        with tempfile.TemporaryDirectory(prefix="dw-postmark-") as tmp:
            mark_file = Path(tmp) / "kill.mark"
            out_dir = Path(tmp) / "out"

            # --post-mark-duration without --mark-file -> exit 2
            buf_out, buf_err = io.StringIO(), io.StringIO()
            with contextlib.redirect_stdout(buf_out), contextlib.redirect_stderr(buf_err):
                rc_bad = cli_main(["run", "--adapter", "memory", "--workloads", "dict_rw", "--post-mark-duration", "1"])
            self.assertEqual(rc_bad, 2)

            # Write mark_file 0.2s after start; workload runs ~0.25s post-mark, far less than --duration 10.
            adapter = MemoryAdapter()
            cfg = WorkloadConfig(
                name_prefix="pm",
                num_clients=2,
                ops_per_client=None,
                duration_s=10.0,
                post_mark_duration_s=0.25,
                drain_idle_rounds=2,
            )
            hpath = out_dir / "qrev.jsonl"
            import threading

            def _write_mark() -> None:
                time.sleep(0.2)
                mark_file.write_text("kill\n", encoding="utf-8")

            t = threading.Thread(target=_write_mark)
            t0 = time.monotonic()
            t.start()
            with HistoryRecorder(
                hpath, workload=WORKLOAD_QUEUE_REVISIONS, adapter=adapter.name, labels=adapter.labels(), mark_file=mark_file
            ) as rec:
                run_workload_threaded(WORKLOAD_QUEUE_REVISIONS, adapter, cfg, rec)
            t.join()
            elapsed = time.monotonic() - t0
            self.assertLess(elapsed, 4.0)
            summary = check_history_files([hpath])
            self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))
            info = summary["workloads"][WORKLOAD_QUEUE_REVISIONS]
            self.assertGreater(info["ok_before_mark"], 0)
            self.assertGreater(info["ok_after_mark"], 0)
            self.assertEqual(set(info["metrics"]["queues"].keys()), {"fnq:pm@1", "fnq:pm@2"})


class Review2RegressionTests(unittest.TestCase):
    """Regression tests for second-review findings (ring, dict, counter)."""

    def test_viol_1_ring_tail_dropped_after_seek_earliest(self) -> None:
        for mode in ("client", "server"):
            b = _PairBuilder()
            recs: list[dict] = []
            for i in range(10):
                recs.extend(
                    b.op(WORKLOAD_RING_FANOUT, "a0", "append", f"a0:{i}", i, OUTCOME_OK, start_value=f"a0:{i}")
                )
            recs.extend(
                b.op(
                    WORKLOAD_RING_FANOUT,
                    "r0",
                    "read",
                    "r0",
                    [[0, "a0:0"]],
                    OUTCOME_OK,
                    start_meta={"cursor_mode": mode},
                )
            )
            recs.extend(
                b.op(
                    WORKLOAD_RING_FANOUT,
                    "r0",
                    "read",
                    "r0",
                    {"lagged": True, "requested_seq": 1, "earliest_seq": 5, "tail_seq": 10},
                    OUTCOME_OK,
                    start_meta={"cursor_mode": mode},
                )
            )
            recs.extend(b.op(WORKLOAD_RING_FANOUT, "r0", "seek_earliest", "r0", 5, OUTCOME_OK))
            recs.extend(
                b.op(
                    WORKLOAD_RING_FANOUT,
                    "r0",
                    "read",
                    "r0",
                    [],
                    OUTCOME_OK,
                    start_meta={"cursor_mode": mode, "drain": True},
                )
            )
            recs.extend(
                b.op(
                    WORKLOAD_RING_FANOUT,
                    "r0",
                    "read",
                    "r0",
                    [],
                    OUTCOME_OK,
                    start_meta={"cursor_mode": mode, "drain": True},
                )
            )
            summary = check_history_records(recs)
            self.assertFalse(summary["ok"], msg=f"mode={mode}: {json.dumps(summary, indent=2)}")
            self.assertIn("ring_dropped_append", _violation_kinds(summary, WORKLOAD_RING_FANOUT))

    def test_legal_1_ring_rejected_last_read(self) -> None:
        b = _PairBuilder()
        recs = [
            *b.op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:0", 0, OUTCOME_OK, start_value="a0:0"),
            *b.op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:1", 1, OUTCOME_OK, start_value="a0:1"),
            *b.op(
                WORKLOAD_RING_FANOUT,
                "r0",
                "read",
                "r0",
                [[0, "a0:0"]],
                OUTCOME_OK,
                start_meta={"cursor_mode": "client"},
            ),
            *b.op(
                WORKLOAD_RING_FANOUT,
                "r0",
                "read",
                "r0",
                None,
                OUTCOME_REJECTED,
                start_meta={"cursor_mode": "client", "drain": True},
                meta={"error": "not leader"},
            ),
        ]
        summary = check_history_records(recs)
        self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))

    def test_legal_2_ring_reader_stops_before_final_append(self) -> None:
        b = _PairBuilder()
        recs = [
            *b.op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:0", 0, OUTCOME_OK, start_value="a0:0"),
            *b.op(
                WORKLOAD_RING_FANOUT,
                "r0",
                "read",
                "r0",
                [[0, "a0:0"]],
                OUTCOME_OK,
                start_meta={"cursor_mode": "client"},
            ),
            *b.op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:1", 1, OUTCOME_OK, start_value="a0:1"),
        ]
        summary = check_history_records(recs)
        self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))

    def test_legal_8_ring_reader_key_none(self) -> None:
        b = _PairBuilder()
        recs = [
            *b.op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:0", 0, OUTCOME_OK, start_value="a0:0"),
            *b.op(
                WORKLOAD_RING_FANOUT,
                "r0",
                "read",
                None,
                [[0, "a0:0"]],
                OUTCOME_OK,
                start_meta={"cursor_mode": "client"},
            ),
            *b.op(
                WORKLOAD_RING_FANOUT,
                "r0",
                "read",
                None,
                [],
                OUTCOME_OK,
                start_meta={"cursor_mode": "client", "drain": True},
            ),
        ]
        summary = check_history_records(recs)
        self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))

    def test_legal_3_dict_stale_ok_final_read(self) -> None:
        b = _PairBuilder()
        recs = [
            {
                "type": "meta",
                "workload": WORKLOAD_DICT_RW,
                "adapter": "rvisor",
                "labels": {"runtime": "rvisor", "consistency": "stale_ok", "durability": "raft"},
            },
            *b.op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 1, OUTCOME_OK),
            *b.op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 2, OUTCOME_OK),
            *b.op(WORKLOAD_DICT_RW, "c0", "final_get", "k:0:0", 1, OUTCOME_OK),
        ]
        summary = check_history_records(recs)
        self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))

        # Phantom value on final_get still fails under stale_ok.
        b2 = _PairBuilder()
        phantom = [
            {
                "type": "meta",
                "workload": WORKLOAD_DICT_RW,
                "adapter": "rvisor",
                "labels": {"runtime": "rvisor", "consistency": "stale_ok", "durability": "raft"},
            },
            *b2.op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 1, OUTCOME_OK),
            *b2.op(WORKLOAD_DICT_RW, "c0", "final_get", "k:0:0", 99, OUTCOME_OK),
        ]
        s_ph = check_history_records(phantom)
        self.assertFalse(s_ph["ok"], msg=json.dumps(s_ph, indent=2))
        self.assertIn("dict_phantom_value", _violation_kinds(s_ph, WORKLOAD_DICT_RW))

    def test_legal_7_dict_ambig_commits_between_two_final_gets(self) -> None:
        b = _PairBuilder()
        recs = [
            {"type": "meta", "workload": WORKLOAD_DICT_RW, "adapter": "t", "labels": {"consistency": "linearizable"}},
            *b.op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 1, OUTCOME_OK),
            *b.op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 2, OUTCOME_AMBIGUOUS),
            *b.op(WORKLOAD_DICT_RW, "c0", "final_get", "k:0:0", 1, OUTCOME_OK),
            *b.op(WORKLOAD_DICT_RW, "c1", "final_get", "k:0:0", 2, OUTCOME_OK),
        ]
        summary = check_history_records(recs)
        self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))

    def test_viol_2_counter_rollback_with_zero_delta(self) -> None:
        b = _PairBuilder()
        recs = [
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", 1, OUTCOME_OK, start_value=1, start_meta={"delta": 1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c1", "add", "ctr", None, OUTCOME_AMBIGUOUS, start_value=1, start_meta={"delta": 1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c2", "add", "ctr", 2, OUTCOME_OK, start_value=0, start_meta={"delta": 0}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", 3, OUTCOME_OK, start_value=1, start_meta={"delta": 1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "final_get", "ctr", 2, OUTCOME_OK),
        ]
        summary = check_history_records(recs)
        self.assertFalse(summary["ok"], msg=json.dumps(summary, indent=2))
        self.assertIn("counter_final_out_of_range", _violation_kinds(summary, WORKLOAD_COUNTER_CONTEND))

    def test_viol_5_counter_non_monotonic_add_with_zero_delta(self) -> None:
        b = _PairBuilder()
        recs = [
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", 2, OUTCOME_OK, start_value=1, start_meta={"delta": 1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c1", "add", "ctr", 2, OUTCOME_OK, start_value=0, start_meta={"delta": 0}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", 1, OUTCOME_OK, start_value=1, start_meta={"delta": 1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "final_get", "ctr", 2, OUTCOME_OK),
        ]
        summary = check_history_records(recs)
        self.assertFalse(summary["ok"], msg=json.dumps(summary, indent=2))
        self.assertIn("counter_non_monotonic_add", _violation_kinds(summary, WORKLOAD_COUNTER_CONTEND))

    def test_dict_two_clients_writing_same_key_is_bad_history(self) -> None:
        b = _PairBuilder()
        recs = [
            {"type": "meta", "workload": WORKLOAD_DICT_RW, "adapter": "t", "labels": {"consistency": "linearizable"}},
            *b.op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 1, OUTCOME_OK),
            *b.op(WORKLOAD_DICT_RW, "c1", "put", "k:0:0", 2, OUTCOME_OK),
        ]
        with self.assertRaises(BadHistoryError) as cm:
            check_history_records(recs)
        msg = str(cm.exception)
        self.assertIn("k:0:0", msg)
        self.assertIn("c0", msg)
        self.assertIn("c1", msg)

        with tempfile.TemporaryDirectory(prefix="dw-two-writers-") as tmp:
            p = Path(tmp) / "dict_two_writers.jsonl"
            p.write_text("\n".join(json.dumps(r) for r in recs) + "\n", encoding="utf-8")
            buf_out, buf_err = io.StringIO(), io.StringIO()
            with contextlib.redirect_stdout(buf_out), contextlib.redirect_stderr(buf_err):
                rc = cli_main(["check", str(p)])
            self.assertEqual(rc, 2)
            self.assertIn("k:0:0", buf_err.getvalue())

    def test_ring_seek_past_max_acked_is_a_drop_and_ambiguous_drain_is_legal(self) -> None:
        # A ring never empties once appended to, so a drained reader that sought past every
        # acknowledged append and then read nothing has lost them all.
        for mode in ("client", "server"):
            b = _PairBuilder()
            recs: list[dict] = []
            for i in range(5):
                recs.extend(
                    b.op(WORKLOAD_RING_FANOUT, "a0", "append", f"a0:{i}", i, OUTCOME_OK, start_value=f"a0:{i}")
                )
            recs.extend(
                b.op(
                    WORKLOAD_RING_FANOUT,
                    "r0",
                    "read",
                    "r0",
                    {"lagged": True, "requested_seq": 0, "earliest_seq": 6, "tail_seq": 6},
                    OUTCOME_OK,
                    start_meta={"cursor_mode": mode},
                )
            )
            recs.extend(b.op(WORKLOAD_RING_FANOUT, "r0", "seek_earliest", "r0", 6, OUTCOME_OK))
            recs.extend(
                b.op(
                    WORKLOAD_RING_FANOUT,
                    "r0",
                    "read",
                    "r0",
                    [],
                    OUTCOME_OK,
                    start_meta={"cursor_mode": mode, "drain": True},
                )
            )
            summary = check_history_records(recs)
            self.assertIn(
                "ring_dropped_append", _violation_kinds(summary, WORKLOAD_RING_FANOUT), msg=f"mode={mode}"
            )

        # Ambiguous final drain read is not checked for dropped appends.
        b = _PairBuilder()
        ambig_last = [
            *b.op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:0", 0, OUTCOME_OK, start_value="a0:0"),
            *b.op(
                WORKLOAD_RING_FANOUT,
                "r0",
                "read",
                "r0",
                None,
                OUTCOME_AMBIGUOUS,
                start_meta={"cursor_mode": "client", "drain": True},
            ),
        ]
        self.assertTrue(check_history_records(ambig_last)["ok"])

        # Non-drain empty read before a later append is not checked for dropped appends.
        b = _PairBuilder()
        nondrain_empty = [
            *b.op(WORKLOAD_RING_FANOUT, "a0", "append", "a0:0", 0, OUTCOME_OK, start_value="a0:0"),
            *b.op(
                WORKLOAD_RING_FANOUT,
                "r0",
                "read",
                "r0",
                [],
                OUTCOME_OK,
                start_meta={"cursor_mode": "client"},
            ),
        ]
        self.assertTrue(check_history_records(nondrain_empty)["ok"])

    def test_counter_non_increasing_and_zero_delta_order(self) -> None:
        # Non-increasing (negative + zero) rollback is caught.
        b = _PairBuilder()
        neg_rb = [
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", -1, OUTCOME_OK, start_value=-1, start_meta={"delta": -1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c1", "add", "ctr", None, OUTCOME_AMBIGUOUS, start_value=-1, start_meta={"delta": -1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c2", "add", "ctr", -2, OUTCOME_OK, start_value=0, start_meta={"delta": 0}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", -3, OUTCOME_OK, start_value=-1, start_meta={"delta": -1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "final_get", "ctr", -2, OUTCOME_OK),
        ]
        s_neg_rb = check_history_records(neg_rb)
        self.assertFalse(s_neg_rb["ok"])
        self.assertIn("counter_final_out_of_range", _violation_kinds(s_neg_rb, WORKLOAD_COUNTER_CONTEND))

        # Non-strict order for delta == 0 on same client is legal; regression on delta == 0 is caught.
        b = _PairBuilder()
        ok_zero = [
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", 1, OUTCOME_OK, start_value=1, start_meta={"delta": 1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", 1, OUTCOME_OK, start_value=0, start_meta={"delta": 0}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", 2, OUTCOME_OK, start_value=1, start_meta={"delta": 1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "final_get", "ctr", 2, OUTCOME_OK),
        ]
        self.assertTrue(check_history_records(ok_zero)["ok"])

        b = _PairBuilder()
        bad_zero_reg = [
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", 2, OUTCOME_OK, start_value=1, start_meta={"delta": 1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c1", "add", "ctr", 1, OUTCOME_OK, start_value=1, start_meta={"delta": 1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", 1, OUTCOME_OK, start_value=0, start_meta={"delta": 0}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "final_get", "ctr", 2, OUTCOME_OK),
        ]
        s_bad_zero = check_history_records(bad_zero_reg)
        self.assertFalse(s_bad_zero["ok"])
        self.assertIn("counter_non_monotonic_add", _violation_kinds(s_bad_zero, WORKLOAD_COUNTER_CONTEND))

        # Non-increasing (negative + zero) per-client non-monotonic add is caught.
        b = _PairBuilder()
        bad_neg_mono = [
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", -2, OUTCOME_OK, start_value=-1, start_meta={"delta": -1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c1", "add", "ctr", -2, OUTCOME_OK, start_value=0, start_meta={"delta": 0}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "add", "ctr", -1, OUTCOME_OK, start_value=-1, start_meta={"delta": -1}),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "final_get", "ctr", -2, OUTCOME_OK),
        ]
        s_bad_neg = check_history_records(bad_neg_mono)
        self.assertFalse(s_bad_neg["ok"])
        self.assertIn("counter_non_monotonic_add", _violation_kinds(s_bad_neg, WORKLOAD_COUNTER_CONTEND))


class Review3RegressionTests(unittest.TestCase):
    """Cases from the third review of the ring, counter and dict rules."""

    @staticmethod
    def _append(b: _PairBuilder, client: str, i: int, seq: int, outcome: str = OUTCOME_OK) -> list[dict]:
        item = f"{client}:{i}"
        value = seq if outcome == OUTCOME_OK else None
        return b.op(WORKLOAD_RING_FANOUT, client, "append", item, value, outcome, start_value=item)

    @staticmethod
    def _read(b: _PairBuilder, value: object, mode: str, *, drain: bool = False, outcome: str = OUTCOME_OK) -> list[dict]:
        meta: dict = {"cursor_mode": mode}
        if drain:
            meta["drain"] = True
        return b.op(WORKLOAD_RING_FANOUT, "r0", "read", "r0", value, outcome, start_meta=meta)

    def test_ring_ambiguous_appends_evicting_every_acked_append_is_legal(self) -> None:
        b = _PairBuilder()
        recs = [
            *self._append(b, "a0", 0, 0),
            *self._append(b, "a0", 1, 1),
            *self._append(b, "a0", 2, 0, OUTCOME_AMBIGUOUS),
            *self._append(b, "a0", 3, 0, OUTCOME_AMBIGUOUS),
            *self._read(b, [[0, "a0:0"]], "client"),
            *self._read(b, {"lagged": True, "requested_seq": 1, "earliest_seq": 2, "tail_seq": 4}, "client"),
            *b.op(WORKLOAD_RING_FANOUT, "r0", "seek_earliest", "r0", 2, OUTCOME_OK),
            *self._read(b, [[2, "a0:2"], [3, "a0:3"]], "client", drain=True),
            *self._read(b, [], "client", drain=True),
        ]
        summary = check_history_records(recs)
        self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))

    def test_ring_server_cursor_jump_after_failover_on_a_small_ring_is_legal(self) -> None:
        adapter = MemoryAdapter(ring_capacity=4)
        cfg = WorkloadConfig(name_prefix="r3a", payload_bytes=24, ring_read_batch=2, drain_idle_rounds=2)
        rec = InMemoryRecorder(workload=WORKLOAD_RING_FANOUT, adapter=adapter.name, labels=adapter.labels())
        app = RingAppenderClient(adapter, cfg, "a0", 0)
        rdr = RingReaderClient(adapter, cfg, "r0", 0, cursor_mode="server")
        for _ in range(3):
            app.step(rec)
        rdr.step(rec)
        adapter.reset_ring_cursors()
        for _ in range(4):
            app.step(rec)
        rdr.drain(rec)
        summary = check_history_records(rec.records)
        self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))

        # The same jump with a client-side cursor is a gap: nothing reported a lag.
        b = _PairBuilder()
        recs: list[dict] = []
        for i in range(7):
            recs.extend(self._append(b, "a0", i, i))
        recs.extend(self._read(b, [[0, "a0:0"], [1, "a0:1"]], "client"))
        recs.extend(self._read(b, [[3, "a0:3"], [4, "a0:4"]], "client", drain=True))
        recs.extend(self._read(b, [[5, "a0:5"], [6, "a0:6"]], "client", drain=True))
        recs.extend(self._read(b, [], "client", drain=True))
        bad = check_history_records(recs)
        self.assertIn("ring_seq_gap", _violation_kinds(bad, WORKLOAD_RING_FANOUT))

    def test_ring_server_cursor_ambiguous_read_excuses_the_drain_check_only_in_server_mode(self) -> None:
        for mode, legal in (("server", True), ("client", False)):
            b = _PairBuilder()
            recs = [
                *self._append(b, "a0", 0, 0),
                *self._append(b, "a0", 1, 1),
                *self._append(b, "a0", 2, 2),
                *self._read(b, [[0, "a0:0"], [1, "a0:1"]], mode),
                *self._read(b, None, mode, drain=True, outcome=OUTCOME_AMBIGUOUS),
                *self._read(b, [], mode, drain=True),
            ]
            summary = check_history_records(recs)
            if legal:
                self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))
            else:
                self.assertIn("ring_dropped_append", _violation_kinds(summary, WORKLOAD_RING_FANOUT))

    def test_ring_drain_reads_on_after_a_lag_with_one_idle_round(self) -> None:
        adapter = MemoryAdapter(ring_capacity=2)
        cfg = WorkloadConfig(name_prefix="r3d", payload_bytes=24, ring_read_batch=2, drain_idle_rounds=1)
        rec = InMemoryRecorder(workload=WORKLOAD_RING_FANOUT, adapter=adapter.name, labels=adapter.labels())
        app = RingAppenderClient(adapter, cfg, "a0", 0)
        rdr = RingReaderClient(adapter, cfg, "r0", 0)
        app.step(rec)
        rdr.step(rec)
        for _ in range(4):
            app.step(rec)
        rdr.drain(rec)
        ends = [r for r in rec.records if r.get("type") == "end" and r.get("client") == "r0"]
        self.assertEqual(ends[-1]["value"], [])
        summary = check_history_records(rec.records)
        self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))
        metrics = summary["workloads"][WORKLOAD_RING_FANOUT]["metrics"]
        self.assertGreaterEqual(metrics["lag_events"], 1)
        self.assertEqual(metrics["entries_read"], 3)

    def test_ring_seek_earliest_going_backwards_is_a_violation(self) -> None:
        b = _PairBuilder()
        recs: list[dict] = []
        for i in range(10):
            recs.extend(self._append(b, "a0", i, i))
        recs.extend(b.op(WORKLOAD_RING_FANOUT, "r0", "seek_earliest", "r0", 6, OUTCOME_OK))
        recs.extend(self._read(b, [[6, "a0:6"], [7, "a0:7"]], "client"))
        recs.extend(b.op(WORKLOAD_RING_FANOUT, "r0", "seek_earliest", "r0", 3, OUTCOME_OK))
        recs.extend(self._read(b, [[i, f"a0:{i}"] for i in range(3, 10)], "client", drain=True))
        recs.extend(self._read(b, [], "client", drain=True))
        summary = check_history_records(recs)
        self.assertIn("ring_seek_regression", _violation_kinds(summary, WORKLOAD_RING_FANOUT))

    @staticmethod
    def _add(b: _PairBuilder, client: str, delta: int, returned: int) -> list[dict]:
        return b.op(
            WORKLOAD_COUNTER_CONTEND, client, "add", "ctr", returned, start_value=delta, start_meta={"delta": delta}
        )

    def test_counter_duplicate_positive_add_with_a_zero_delta_present(self) -> None:
        b = _PairBuilder()
        recs = [
            *self._add(b, "c0", 1, 1),
            *self._add(b, "c2", 0, 1),
            *self._add(b, "c1", 1, 2),
            *self._add(b, "c0", 1, 2),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "final_get", "ctr", 3),
        ]
        summary = check_history_records(recs)
        self.assertIn("counter_duplicate_add_value", _violation_kinds(summary, WORKLOAD_COUNTER_CONTEND))

    def test_counter_add_returning_less_than_its_own_delta_above_the_previous(self) -> None:
        b = _PairBuilder()
        recs = [
            *self._add(b, "c0", 5, 5),
            *self._add(b, "c0", 5, 6),
            *b.op(WORKLOAD_COUNTER_CONTEND, "c0", "final_get", "ctr", 10),
        ]
        summary = check_history_records(recs)
        self.assertIn("counter_non_monotonic_add", _violation_kinds(summary, WORKLOAD_COUNTER_CONTEND))

    def test_dict_put_of_version_zero_is_bad_history(self) -> None:
        b = _PairBuilder()
        recs = [
            {"type": "meta", "workload": WORKLOAD_DICT_RW, "adapter": "x", "labels": {"consistency": "linearizable"}},
            *b.op(WORKLOAD_DICT_RW, "c0", "put", "k:0:0", 0),
        ]
        with self.assertRaises(BadHistoryError):
            check_history_records(recs)


class RingCheckerFollowupTests(unittest.TestCase):
    """Tests for issue #1516 ring checker and drain follow-ups."""

    @staticmethod
    def _append(b: _PairBuilder, client: str, i: int, seq: int, outcome: str = OUTCOME_OK) -> list[dict]:
        item = f"{client}:{i}"
        value = seq if outcome == OUTCOME_OK else None
        return b.op(WORKLOAD_RING_FANOUT, client, "append", item, value, outcome, start_value=item)

    @staticmethod
    def _read(
        b: _PairBuilder,
        value: object,
        mode: str,
        *,
        drain: bool = False,
        outcome: str = OUTCOME_OK,
        max_items: int | None = None,
    ) -> list[dict]:
        meta: dict = {"cursor_mode": mode}
        if max_items is not None:
            meta["max_items"] = max_items
        if drain:
            meta["drain"] = True
        return b.op(WORKLOAD_RING_FANOUT, "r0", "read", "r0", value, outcome, start_meta=meta)

    def test_ring_reader_records_max_items_in_start_meta(self) -> None:
        for mode in ("client", "server"):
            adapter = MemoryAdapter()
            cfg = WorkloadConfig(
                name_prefix=f"rmax-{mode}", payload_bytes=24, ring_read_batch=8, drain_idle_rounds=1
            )
            rec = InMemoryRecorder(workload=WORKLOAD_RING_FANOUT, adapter=adapter.name, labels=adapter.labels())
            app = RingAppenderClient(adapter, cfg, "a0", 0)
            rdr = RingReaderClient(adapter, cfg, "r0", 0, cursor_mode=mode)
            app.step(rec)
            rdr.step(rec)
            rdr.drain(rec)
            read_starts = [
                r for r in rec.records if r.get("type") == "start" and r.get("op") == "read"
            ]
            self.assertGreaterEqual(len(read_starts), 2)
            for r in read_starts:
                meta = r.get("meta") or {}
                self.assertEqual(meta.get("cursor_mode"), mode)
                self.assertEqual(meta.get("max_items"), 8)

    def test_ring_server_cursor_ambiguous_read_budget_bounds_dropped_append(self) -> None:
        # 1. Legal within budget in server mode; still a violation in client mode.
        for mode, legal in (("server", True), ("client", False)):
            b = _PairBuilder()
            recs = [
                *self._append(b, "a0", 0, 0),
                *self._append(b, "a0", 1, 1),
                *self._append(b, "a0", 2, 2),
                *self._read(b, [[0, "a0:0"], [1, "a0:1"]], mode, max_items=2),
                *self._read(b, None, mode, drain=True, outcome=OUTCOME_AMBIGUOUS, max_items=1),
                *self._read(b, [], mode, drain=True, max_items=1),
            ]
            summary = check_history_records(recs)
            if legal:
                self.assertTrue(summary["ok"], msg=json.dumps(summary, indent=2))
            else:
                self.assertIn("ring_dropped_append", _violation_kinds(summary, WORKLOAD_RING_FANOUT))

        # 2. One early ambiguous read with max_items=8 cannot excuse 100 unseen acked appends.
        b = _PairBuilder()
        recs_over: list[dict] = [self._append(b, "a0", i, i) for i in range(102)]
        flat_over = [r for pair in recs_over for r in pair]
        flat_over.extend(self._read(b, [[0, "a0:0"], [1, "a0:1"]], "server", max_items=8))
        flat_over.extend(self._read(b, None, "server", outcome=OUTCOME_AMBIGUOUS, max_items=8))
        flat_over.extend(self._read(b, [], "server", drain=True, max_items=8))
        s_over = check_history_records(flat_over)
        self.assertIn("ring_dropped_append", _violation_kinds(s_over, WORKLOAD_RING_FANOUT))

        # 3. Same when reader never completed any non-empty read (high_seq is None).
        b = _PairBuilder()
        flat_none = [r for i in range(100) for r in self._append(b, "a0", i, i)]
        flat_none.extend(self._read(b, None, "server", outcome=OUTCOME_AMBIGUOUS, max_items=8))
        flat_none.extend(self._read(b, [], "server", drain=True, max_items=8))
        s_none = check_history_records(flat_none)
        self.assertIn("ring_dropped_append", _violation_kinds(s_none, WORKLOAD_RING_FANOUT))

        # 4. Budget is NOT cleared by later acknowledged reads (timed-out fetch can execute late).
        for total_appends, legal in ((101, True), (102, False)):
            b = _PairBuilder()
            recs_late = [r for i in range(total_appends) for r in self._append(b, "a0", i, i)]
            recs_late.extend(self._read(b, [[0, "a0:0"], [1, "a0:1"]], "server", max_items=8))
            recs_late.extend(self._read(b, None, "server", outcome=OUTCOME_AMBIGUOUS, max_items=8))
            recs_late.extend(
                self._read(b, [[i, f"a0:{i}"] for i in range(2, 93)], "server", max_items=91)
            )
            recs_late.extend(self._read(b, [], "server", drain=True, max_items=8))
            s_late = check_history_records(recs_late)
            if legal:
                self.assertTrue(s_late["ok"], msg=json.dumps(s_late, indent=2))
            else:
                self.assertIn("ring_dropped_append", _violation_kinds(s_late, WORKLOAD_RING_FANOUT))

        # 5. Unmatched start (no end) counts as ambiguous and sums with other ambiguous reads.
        for total_appends, legal in ((10, True), (11, False)):
            b = _PairBuilder()
            recs_inc = [r for i in range(total_appends) for r in self._append(b, "a0", i, i)]
            recs_inc.extend(self._read(b, [[0, "a0:0"], [1, "a0:1"]], "server", max_items=4))
            recs_inc.extend(self._read(b, None, "server", outcome=OUTCOME_AMBIGUOUS, max_items=4))
            recs_inc.append(
                b.start(
                    WORKLOAD_RING_FANOUT,
                    "r0",
                    "read",
                    "r0",
                    None,
                    meta={"cursor_mode": "server", "max_items": 4},
                )
            )
            recs_inc.extend(self._read(b, [], "server", drain=True, max_items=4))
            s_inc = check_history_records(recs_inc)
            if legal:
                self.assertTrue(s_inc["ok"], msg=json.dumps(s_inc, indent=2))
            else:
                self.assertIn("ring_dropped_append", _violation_kinds(s_inc, WORKLOAD_RING_FANOUT))

        # 6. seek_earliest advances floor before an ambiguous read consumes the remaining tail.
        for ambig_max, legal in ((4, True), (3, False)):
            b = _PairBuilder()
            recs_seek = [r for i in range(102) for r in self._append(b, "a0", i, i)]
            recs_seek.extend(self._read(b, [[0, "a0:0"], [1, "a0:1"]], "server", max_items=4))
            recs_seek.extend(
                self._read(
                    b,
                    {"lagged": True, "requested_seq": 2, "earliest_seq": 98, "tail_seq": 102},
                    "server",
                    max_items=4,
                )
            )
            recs_seek.extend(b.op(WORKLOAD_RING_FANOUT, "r0", "seek_earliest", "r0", 98, OUTCOME_OK))
            recs_seek.extend(self._read(b, None, "server", outcome=OUTCOME_AMBIGUOUS, max_items=ambig_max))
            recs_seek.extend(self._read(b, [], "server", drain=True, max_items=4))
            s_seek = check_history_records(recs_seek)
            if legal:
                self.assertTrue(s_seek["ok"], msg=json.dumps(s_seek, indent=2))
            else:
                self.assertIn("ring_dropped_append", _violation_kinds(s_seek, WORKLOAD_RING_FANOUT))

        # 7. Legacy history (no max_items) and max_items=0 (unbounded) remain exempt.
        for legacy_max in (None, 0):
            b = _PairBuilder()
            recs_leg = [r for i in range(100) for r in self._append(b, "a0", i, i)]
            recs_leg.extend(self._read(b, None, "server", outcome=OUTCOME_AMBIGUOUS, max_items=legacy_max))
            recs_leg.extend(self._read(b, [], "server", drain=True))
            s_leg = check_history_records(recs_leg)
            self.assertTrue(s_leg["ok"], msg=f"max_items={legacy_max}: {json.dumps(s_leg, indent=2)}")

        # 8. Negative or non-int max_items is BadHistoryError.
        for bad_max in (-1, "8", True):
            b = _PairBuilder()
            recs_bad = [
                *self._append(b, "a0", 0, 0),
                *b.op(
                    WORKLOAD_RING_FANOUT,
                    "r0",
                    "read",
                    "r0",
                    None,
                    OUTCOME_AMBIGUOUS,
                    start_meta={"cursor_mode": "server", "max_items": bad_max},
                ),
            ]
            with self.assertRaises(BadHistoryError, msg=f"bad_max={bad_max!r}"):
                check_history_records(recs_bad)

    def test_ring_read_below_highest_seek_earliest_is_violation_in_both_modes(self) -> None:
        for mode in ("client", "server"):
            # Immediate read below seek_earliest.
            b = _PairBuilder()
            recs_imm = [r for i in range(10) for r in self._append(b, "a0", i, i)]
            recs_imm.extend(b.op(WORKLOAD_RING_FANOUT, "r0", "seek_earliest", "r0", 6, OUTCOME_OK))
            recs_imm.extend(self._read(b, [[4, "a0:4"], [5, "a0:5"]], mode, max_items=4))
            recs_imm.extend(self._read(b, [[6, "a0:6"], [7, "a0:7"], [8, "a0:8"], [9, "a0:9"]], mode, drain=True))
            recs_imm.extend(self._read(b, [], mode, drain=True))
            s_imm = check_history_records(recs_imm)
            self.assertIn(
                "ring_seq_not_increasing",
                _violation_kinds(s_imm, WORKLOAD_RING_FANOUT),
                msg=f"immediate mode={mode}",
            )

            # Later read below highest seek_earliest (after an intervening ok read).
            b = _PairBuilder()
            recs_later = [r for i in range(10) for r in self._append(b, "a0", i, i)]
            recs_later.extend(b.op(WORKLOAD_RING_FANOUT, "r0", "seek_earliest", "r0", 6, OUTCOME_OK))
            recs_later.extend(self._read(b, [[6, "a0:6"], [7, "a0:7"]], mode, max_items=4))
            recs_later.extend(self._read(b, [[4, "a0:4"], [5, "a0:5"]], mode, max_items=4))
            recs_later.extend(self._read(b, [[8, "a0:8"], [9, "a0:9"]], mode, drain=True))
            recs_later.extend(self._read(b, [], mode, drain=True))
            s_later = check_history_records(recs_later)
            self.assertIn(
                "ring_seq_not_increasing",
                _violation_kinds(s_later, WORKLOAD_RING_FANOUT),
                msg=f"later mode={mode}",
            )

            # Read below highest seek_earliest after a lag event without a new seek.
            b = _PairBuilder()
            recs_lag = [r for i in range(10) for r in self._append(b, "a0", i, i)]
            recs_lag.extend(b.op(WORKLOAD_RING_FANOUT, "r0", "seek_earliest", "r0", 6, OUTCOME_OK))
            recs_lag.extend(
                self._read(
                    b,
                    {"lagged": True, "requested_seq": 6, "earliest_seq": 7, "tail_seq": 10},
                    mode,
                    max_items=4,
                )
            )
            recs_lag.extend(self._read(b, [[4, "a0:4"], [5, "a0:5"]], mode, max_items=4))
            recs_lag.extend(self._read(b, [[6, "a0:6"], [7, "a0:7"], [8, "a0:8"], [9, "a0:9"]], mode, drain=True))
            recs_lag.extend(self._read(b, [], mode, drain=True))
            s_lag = check_history_records(recs_lag)
            self.assertIn(
                "ring_seq_not_increasing",
                _violation_kinds(s_lag, WORKLOAD_RING_FANOUT),
                msg=f"after-lag mode={mode}",
            )

        # Legal server-cursor redelivery AT or ABOVE highest seek_earliest (failover reset).
        b = _PairBuilder()
        recs_ok = [r for i in range(10) for r in self._append(b, "a0", i, i)]
        recs_ok.extend(b.op(WORKLOAD_RING_FANOUT, "r0", "seek_earliest", "r0", 6, OUTCOME_OK))
        recs_ok.extend(self._read(b, [[6, "a0:6"], [7, "a0:7"]], "server", max_items=4))
        recs_ok.extend(
            self._read(b, [[6, "a0:6"], [7, "a0:7"], [8, "a0:8"], [9, "a0:9"]], "server", drain=True)
        )
        recs_ok.extend(self._read(b, [], "server", drain=True))
        s_ok = check_history_records(recs_ok)
        self.assertTrue(s_ok["ok"], msg=json.dumps(s_ok, indent=2))
        self.assertEqual(s_ok["workloads"][WORKLOAD_RING_FANOUT]["metrics"]["ring_redelivered"], 2)

    def test_ring_second_backwards_seek_6_3_4_reports_two_regressions(self) -> None:
        for mode in ("client", "server"):
            b = _PairBuilder()
            recs = [r for i in range(10) for r in self._append(b, "a0", i, i)]
            recs.extend(b.op(WORKLOAD_RING_FANOUT, "r0", "seek_earliest", "r0", 6, OUTCOME_OK))
            recs.extend(self._read(b, [[6, "a0:6"], [7, "a0:7"]], mode))
            recs.extend(b.op(WORKLOAD_RING_FANOUT, "r0", "seek_earliest", "r0", 3, OUTCOME_OK))
            recs.extend(b.op(WORKLOAD_RING_FANOUT, "r0", "seek_earliest", "r0", 4, OUTCOME_OK))
            recs.extend(self._read(b, [[i, f"a0:{i}"] for i in range(4, 10)], mode, drain=True))
            recs.extend(self._read(b, [], mode, drain=True))
            summary = check_history_records(recs)
            by_kind = {v["kind"]: v for v in summary["workloads"][WORKLOAD_RING_FANOUT]["violations"]}
            self.assertIn("ring_seek_regression", by_kind, msg=f"mode={mode}")
            self.assertEqual(by_kind["ring_seek_regression"]["count"], 2, msg=f"mode={mode}")
            self.assertIn("ring_seq_not_increasing", by_kind, msg=f"mode={mode}")

    def test_ring_lag_report_floors_what_an_ambiguous_read_must_cover(self) -> None:
        # The seek after the lag report is lost, so only the report says the ring starts at 98.
        for seek_outcome in (OUTCOME_AMBIGUOUS, OUTCOME_REJECTED):
            for max_items, legal in ((4, True), (3, False)):
                b = _PairBuilder()
                recs = [r for i in range(102) for r in self._append(b, "a0", i, i)]
                recs.extend(self._read(b, [[0, "a0:0"], [1, "a0:1"]], "server", max_items=max_items))
                lagged = {"lagged": True, "requested_seq": 2, "earliest_seq": 98, "tail_seq": 102}
                recs.extend(self._read(b, lagged, "server", max_items=max_items))
                recs.extend(b.op(WORKLOAD_RING_FANOUT, "r0", "seek_earliest", "r0", None, seek_outcome))
                recs.extend(self._read(b, None, "server", outcome=OUTCOME_AMBIGUOUS, max_items=max_items))
                recs.extend(self._read(b, [], "server", drain=True, max_items=max_items))
                summary = check_history_records(recs)
                msg = f"seek={seek_outcome} max_items={max_items}"
                if legal:
                    self.assertTrue(summary["ok"], msg=msg + json.dumps(summary, indent=2))
                else:
                    self.assertIn("ring_dropped_append", _violation_kinds(summary, WORKLOAD_RING_FANOUT), msg=msg)

    def test_ring_drain_sleeps_on_repeated_lag_until_timeout(self) -> None:
        read_calls = 0
        seek_calls = 0

        class _AlwaysLagRing:
            def append(self, item: bytes) -> int:
                raise AssertionError("unexpected append")

            def read(
                self,
                reader: str,
                max_items: int,
                timeout: float = 0.0,
                *,
                server_cursor: bool = False,
            ) -> list[tuple[int, bytes]]:
                nonlocal read_calls
                read_calls += 1
                raise RingLagged(requested_seq=0, earliest_seq=1, tail_seq=2)

            def seek_earliest(self, reader: str) -> int:
                nonlocal seek_calls
                seek_calls += 1
                return 1

        class _AlwaysLagAdapter:
            name = "always-lag"

            def open_ring(self, name: str) -> _AlwaysLagRing:
                return _AlwaysLagRing()

        cfg = WorkloadConfig(
            name_prefix="lagspin",
            ring_read_batch=4,
            drain_idle_rounds=2,
            drain_timeout_s=0.06,
        )
        rec = InMemoryRecorder(
            workload=WORKLOAD_RING_FANOUT,
            adapter="always-lag",
            labels={"runtime": "stub", "consistency": "linearizable", "durability": "memory"},
        )
        rdr = RingReaderClient(_AlwaysLagAdapter(), cfg, "r0", 0)  # type: ignore[arg-type]
        with self.assertRaises(WorkloadIncomplete):
            rdr.drain(rec)
        self.assertEqual(seek_calls, read_calls)
        self.assertGreaterEqual(read_calls, 1)
        self.assertLessEqual(read_calls, 20)


class _FakeTime:
    def __init__(self) -> None:
        self.now = 0.0

    def monotonic(self) -> float:
        return self.now

    def monotonic_ns(self) -> int:
        return int(self.now * 1e9)

    def sleep(self, seconds: float) -> None:
        self.now += seconds


class _StubAdapter:
    name = "stub"

    def __init__(self, port: object) -> None:
        self._port = port

    def open_queue(self, name: str) -> object:
        return self._port

    def open_ring(self, name: str) -> object:
        return self._port


def _stub_recorder(workload: str) -> InMemoryRecorder:
    return InMemoryRecorder(
        workload=workload,
        adapter="stub",
        labels={"runtime": "stub", "consistency": "linearizable", "durability": "memory"},
    )


class DrainTimeoutTests(unittest.TestCase):
    """A drain gives up only when it stops making progress, and the CLI reports that as incomplete."""

    def test_queue_drain_gives_up_on_a_queue_that_redelivers_one_item_forever(self) -> None:
        calls = 0

        class _Queue:
            def get(self, timeout: float = 0.0) -> bytes:
                nonlocal calls
                calls += 1
                return encode_item_payload("p0:0", 24)

            def get_many(self, n: int, timeout: float = 0.0) -> list[bytes]:
                return [self.get()]

        cfg = WorkloadConfig(name_prefix="redeliver", drain_idle_rounds=2, drain_timeout_s=0.05)
        for cls, wl in (
            (QueueConsumerClient, WORKLOAD_QUEUE_MPMC),
            (QueueRevisionsConsumerClient, WORKLOAD_QUEUE_REVISIONS),
        ):
            t0 = time.monotonic()
            with self.assertRaises(WorkloadIncomplete, msg=wl):
                cls(_StubAdapter(_Queue()), cfg, "c0", 0).drain(_stub_recorder(wl))  # type: ignore[arg-type]
            self.assertLess(time.monotonic() - t0, 2.0, msg=wl)
        self.assertLessEqual(calls, 40, "a stale step must back off, not spin")

    def test_ring_drain_gives_up_on_a_ring_that_repeats_one_entry_forever(self) -> None:
        calls = 0

        class _Ring:
            def read(self, reader: str, max_items: int, timeout: float = 0.0, *, server_cursor: bool = False):
                nonlocal calls
                calls += 1
                return [(0, encode_item_payload("a0:0", 24))]

        cfg = WorkloadConfig(name_prefix="repeat", drain_idle_rounds=2, drain_timeout_s=0.05)
        t0 = time.monotonic()
        with self.assertRaises(WorkloadIncomplete):
            RingReaderClient(_StubAdapter(_Ring()), cfg, "r0", 0).drain(  # type: ignore[arg-type]
                _stub_recorder(WORKLOAD_RING_FANOUT)
            )
        self.assertLess(time.monotonic() - t0, 2.0)
        self.assertLessEqual(calls, 20, "a stale step must back off, not spin")

    def _drain_scripted_ring(self, batches: list[list[int]], mode: str, fake: _FakeTime, repeat: bool) -> None:
        # Each read takes 5 s on the fake clock, a quarter of the drain timeout.
        script = iter(batches)

        class _Ring:
            def read(self, reader: str, max_items: int, timeout: float = 0.0, *, server_cursor: bool = False):
                nonlocal script
                fake.now += 5.0
                batch = next(script, None)
                if batch is None and repeat:
                    script = iter(batches)
                    batch = next(script)
                return [(seq, encode_item_payload(f"a0:{seq}", 24)) for seq in batch or []]

        cfg = WorkloadConfig(name_prefix="scripted", drain_idle_rounds=2, drain_timeout_s=20.0)
        rdr = RingReaderClient(_StubAdapter(_Ring()), cfg, "r0", 0, cursor_mode=mode)  # type: ignore[arg-type]
        with mock.patch("data_workloads.workloads.time", fake):
            rdr.drain(_stub_recorder(WORKLOAD_RING_FANOUT))

    def test_ring_drain_follows_a_server_cursor_reset_to_the_end(self) -> None:
        # The drain has read up to 47 when a leader change resets the stored cursor to 0: twelve
        # reads of entries it has already seen, a minute on the fake clock, before a new one.
        replay = [[40, 41, 42, 43, 44, 45, 46, 47]] + [list(range(i, i + 4)) for i in range(0, 52, 4)]
        fake = _FakeTime()
        self._drain_scripted_ring(replay, "server", fake, repeat=False)
        self.assertGreater(fake.now, 60.0)
        with self.assertRaises(WorkloadIncomplete):
            self._drain_scripted_ring(replay, "client", _FakeTime(), repeat=False)

    def test_ring_drain_gives_up_on_a_ring_that_cycles_forever(self) -> None:
        cycle = [list(range(0, 16)), list(range(16, 32))]
        for mode in ("server", "client"):
            fake = _FakeTime()
            with self.assertRaises(WorkloadIncomplete, msg=mode):
                self._drain_scripted_ring(cycle, mode, fake, repeat=True)
            self.assertLess(fake.now, 200.0, msg=mode)

    def test_drain_gives_up_when_every_claim_stays_ambiguous(self) -> None:
        fake = _FakeTime()
        cfg = WorkloadConfig(drain_timeout_s=20.0)

        def step() -> tuple[str, int]:
            self.assertLess(fake.now, 1000.0, "the wait for an ambiguous claim was extended without bound")
            fake.now += 0.1
            return OUTCOME_AMBIGUOUS, 0

        with mock.patch("data_workloads.workloads.time", fake), self.assertRaises(WorkloadIncomplete):
            _drain_until_idle(
                step, cfg, "ambiguous", min_wait_until_fn=lambda: fake.now + 15.5, max_extension_s=15.5
            )
        self.assertGreaterEqual(fake.now, 20.0 + 15.5)
        self.assertLess(fake.now, 60.0)

    def test_drain_stops_at_the_overall_cap_even_while_items_keep_arriving(self) -> None:
        fake = _FakeTime()
        cfg = WorkloadConfig(drain_timeout_s=20.0, drain_cap_s=100.0)

        def step() -> tuple[str, int]:
            self.assertLess(fake.now, 1000.0, "the overall cap was not applied")
            fake.now += 1.0
            return OUTCOME_OK, 1

        with mock.patch("data_workloads.workloads.time", fake):
            with self.assertRaisesRegex(WorkloadIncomplete, "still running after 100.0s"):
                _drain_until_idle(step, cfg, "endless")
        self.assertLess(fake.now, 110.0)

    def test_an_incomplete_client_does_not_hide_another_clients_error(self) -> None:
        incomplete, crash = WorkloadIncomplete("gave up"), ValueError("truncated item payload")
        with self.assertRaises(ValueError):
            _raise_first([incomplete, crash])
        with self.assertRaises(WorkloadIncomplete):
            _raise_first([incomplete, WorkloadIncomplete("also gave up")])
        _raise_first([])

    def test_drain_outlasts_its_timeout_while_items_keep_arriving(self) -> None:
        cfg = WorkloadConfig(drain_idle_rounds=2, drain_timeout_s=0.05)
        left = 12

        def step() -> tuple[str, int]:
            nonlocal left
            if left == 0:
                return OUTCOME_OK, 0
            left -= 1
            time.sleep(0.01)
            return OUTCOME_OK, 1

        t0 = time.monotonic()
        _drain_until_idle(step, cfg, "slow")
        self.assertEqual(left, 0)
        self.assertGreater(time.monotonic() - t0, cfg.drain_timeout_s)

    def test_drain_gives_up_after_the_timeout_without_progress(self) -> None:
        cfg = WorkloadConfig(drain_idle_rounds=2, drain_timeout_s=0.05)
        left = 3

        def step() -> tuple[str, int]:
            nonlocal left
            if left == 0:
                return OUTCOME_REJECTED, 0
            left -= 1
            return OUTCOME_OK, 1

        t0 = time.monotonic()
        with self.assertRaises(WorkloadIncomplete):
            _drain_until_idle(step, cfg, "stuck")
        self.assertLess(time.monotonic() - t0, 2.0)

    def test_revision_consumer_stays_on_the_queue_that_has_items(self) -> None:
        adapter = MemoryAdapter()
        cfg = WorkloadConfig(name_prefix="revstay", payload_bytes=24)
        rec = InMemoryRecorder(
            workload=WORKLOAD_QUEUE_REVISIONS, adapter=adapter.name, labels=adapter.labels()
        )
        prod = QueueRevisionsProducerClient(adapter, cfg, "p0", 0)
        cons = QueueRevisionsConsumerClient(adapter, cfg, "c0", 0)
        for _ in range(6):
            prod.step(rec)
        self.assertGreater(min(cons.step(rec, timeout=0.0)[1] for _ in range(6)), 0)
        prod.select_revision(2)
        for _ in range(3):
            prod.step(rec)
        self.assertEqual(cons.step(rec, timeout=0.0)[1], 0)
        self.assertGreater(cons.step(rec, timeout=0.0)[1], 0)
        cons.drain(rec)
        self.assertTrue(check_history_records(rec.records)["ok"])

    def test_cli_reports_an_incomplete_workload_with_its_own_exit_status(self) -> None:
        def _give_up(workload: str, *a: object, **k: object) -> None:
            run_workload_threaded(workload, *a, **k)  # type: ignore[arg-type]
            if workload == WORKLOAD_QUEUE_MPMC:
                raise WorkloadIncomplete("queue_mpmc drain made no progress for 20.0s")

        out_buf, err_buf = io.StringIO(), io.StringIO()
        with (
            tempfile.TemporaryDirectory(prefix="dw-incomplete-") as tmp,
            mock.patch("data_workloads.__main__.run_workload_threaded", _give_up),
            contextlib.redirect_stdout(out_buf),
            contextlib.redirect_stderr(err_buf),
        ):
            rc = cli_main(
                ["run", "--adapter", "memory", "--workloads", "dict_rw,queue_mpmc", "--out-dir", tmp]
            )
            summary = json.loads((Path(tmp) / "summary.json").read_text(encoding="utf-8"))
        self.assertEqual(rc, 3)
        self.assertFalse(summary["ok"])
        rows = {}
        for ln in out_buf.getvalue().splitlines():
            if ln.startswith("RESULT "):
                kv = dict(tok.split("=", 1) for tok in ln.split()[1:])
                rows[kv["workload"]] = kv
        self.assertEqual(rows[WORKLOAD_DICT_RW]["incomplete"], "0")
        self.assertEqual(rows[WORKLOAD_QUEUE_MPMC]["incomplete"], "1")
        self.assertEqual(list(summary["incomplete"]), [WORKLOAD_QUEUE_MPMC])
        self.assertIn("incomplete: queue_mpmc: queue_mpmc drain made no progress", err_buf.getvalue())
        self.assertNotIn("Traceback", err_buf.getvalue())

    def test_cli_exits_1_only_for_a_violation_in_a_workload_that_completed(self) -> None:
        def _give_up(workload: str, *a: object, **k: object) -> None:
            run_workload_threaded(workload, *a, **k)  # type: ignore[arg-type]
            if workload == WORKLOAD_QUEUE_MPMC:
                raise WorkloadIncomplete("gave up")

        for violated, want in ((WORKLOAD_DICT_RW, 1), (WORKLOAD_QUEUE_MPMC, 3)):

            def _check(paths: list[Path], violated: str = violated) -> dict:
                summary = check_history_files(paths)
                summary["workloads"][violated]["violation_count"] = 1
                summary["ok"] = False
                return summary

            with (
                tempfile.TemporaryDirectory(prefix="dw-exit-") as tmp,
                mock.patch("data_workloads.__main__.run_workload_threaded", _give_up),
                mock.patch("data_workloads.__main__.check_history_files", _check),
                contextlib.redirect_stdout(io.StringIO()),
                contextlib.redirect_stderr(io.StringIO()),
            ):
                rc = cli_main(
                    ["run", "--adapter", "memory", "--workloads", "dict_rw,queue_mpmc", "--out-dir", tmp]
                )
            self.assertEqual(rc, want, msg=violated)

    def test_cli_refuses_durations_that_are_not_finite_numbers_in_range(self) -> None:
        cases = [("--drain-timeout", bad) for bad in ("0", "-1", "nan", "inf")]
        for flag in ("--timeout", "--open-timeout", "--lock-ttl", "--lock-acquire-timeout"):
            cases += [(flag, "nan"), (flag, "inf"), (flag, "-1")]
        cases += [("--timeout", "0"), ("--lock-ttl", "0")]
        cases += [("--stall-prob", "nan"), ("--stall-prob", "1.5")]
        for flag, bad in cases:
            with contextlib.redirect_stderr(io.StringIO()) as err_buf:
                rc = cli_main(["run", "--adapter", "memory", "--workloads", "dict_rw", "--ops", "1", flag, bad])
            self.assertEqual(rc, 2, msg=f"{flag} {bad}")
            self.assertIn(flag, err_buf.getvalue(), msg=f"{flag} {bad}")


if __name__ == "__main__":
    unittest.main()
