"""Process roles for the real-service future_wakeup integration tests."""

from concurrent.futures import ThreadPoolExecutor
from collections import defaultdict
import json
from pathlib import Path
import sys
import threading
import time

from data_workloads.__main__ import main
from data_workloads.checker import _iter_resolved_ops
from data_workloads.history import HistoryRecorder, iter_history_file
from data_workloads.rvisor_adapter import RvisorAdapter
from data_workloads.workloads import FutureResolverClient, FutureWaiterClient, WorkloadConfig, future_labels


RESOLVED_WAIT_S = 25
RETURN_DEADLINE_S = 5


def await_file(path):
    deadline = time.monotonic() + 30
    while not path.exists():
        if time.monotonic() >= deadline:
            raise TimeoutError(f"waiting for {path.name}")
        time.sleep(0.005)


def check_wait_timing(resolver_history, waiter_history):
    # The two processes explicitly share the loopback host's monotonic clock.
    by_round = defaultdict(list)
    for kind, rec in _iter_resolved_ops(waiter_history, is_records=True):
        if kind == "op" and rec["op"] == "wait":
            by_round[rec["key"]].append(rec)
    for kind, rec in _iter_resolved_ops(resolver_history, is_records=True):
        if kind == "op" and rec["op"] == "resolve" and rec["outcome"] == "ok":
            waits = by_round[rec["key"]]
            if len(waits) != rec["meta"]["waiter_count"] or any(w["start_ns"] > rec["start_ns"] for w in waits):
                raise AssertionError(f"{rec['key']}: expected every wait start before resolve")
            deadline_ns = RETURN_DEADLINE_S * 1_000_000_000
            for wait in waits:
                wait_timeout_ns = int(wait["meta"]["timeout_s"] * 1_000_000_000)
                remaining_ns = wait_timeout_ns - (rec["start_ns"] - wait["start_ns"])
                if remaining_ns <= deadline_ns:
                    raise AssertionError(f"{rec['key']}: inconclusive client-completion timing window: a wait timer had "
                                         f"{RETURN_DEADLINE_S}s or less remaining at resolve start")
            elapsed_ns = max(w["end_ns"] for w in waits) - rec["start_ns"]
            if elapsed_ns > deadline_ns:
                raise AssertionError(f"{rec['key']}: last wait returned {elapsed_ns / 1e9:.3f}s after resolve start"
                                     f" (deadline {RETURN_DEADLINE_S}s)")


def run(role, mode, addr):
    pending = mode == "pending"
    counts = (8,) if pending else (1, 8, 64)
    if role == "check":
        status = main(["check", "resolver.jsonl", "waiters.jsonl", "--json-out", "summary.json"])
        if status:
            return status
        info = json.loads(Path("summary.json").read_text())["workloads"]["future_wakeup"]
        rows = info["metrics"]["by_waiter_count"]
        if set(rows) != {str(n) for n in counts}:
            raise AssertionError(f"unexpected waiter counts: {rows}")
        for n in counts:
            row = rows[str(n)]
            print(f"FANOUT {n} successful_wakeups={row['successful_wakeups']} timeouts={row['timeouts']}")
            if row["successful_wakeups"] != (0 if pending else n) or row["timeouts"] != (n if pending else 0):
                raise AssertionError(row)
            if row["errors"] or row["wait_duration_ms"]["count"] != n:
                raise AssertionError(row)
            latency = row["resolve_to_wake_ms"]
            if (pending and latency is not None) or (not pending and (latency or {}).get("count") != n):
                raise AssertionError(row)
        check_wait_timing(iter_history_file("resolver.jsonl"), iter_history_file("waiters.jsonl"))
        print(json.dumps({"fanout": rows, "client_operation_ms": info["latency_ms"]}, separators=(",", ":")))
        return 0

    cfg = WorkloadConfig(future_clock_domain="loopback-test", future_wait_timeout_s=0.2 if pending else RESOLVED_WAIT_S)
    adapter = RvisorAdapter(addr)
    try:
        with HistoryRecorder(
            f"{role}.jsonl", workload="future_wakeup", adapter=adapter.name, labels=future_labels(adapter),
            extra={"command": sys.argv, "placement": "resolver, waiters and service in separate processes on loopback"},
        ) as rec:
            for i, count in enumerate(counts):
                descriptor, ready = Path(f"{i}.handle"), Path(f"{i}.ready")
                if role == "resolver":
                    resolver = FutureResolverClient(adapter, cfg, role, i, count)
                    handle = resolver.create(rec)
                    if handle is None:
                        raise RuntimeError("future creation failed")
                    tmp = descriptor.with_suffix(".tmp")
                    tmp.write_text(json.dumps([resolver.key, handle.hex()]))
                    tmp.replace(descriptor)
                    await_file(ready)
                    if not pending:
                        if resolver.step(rec) != "ok":
                            raise AssertionError("first resolve failed")
                        if i == 0 and resolver.step(rec) != "rejected":
                            raise AssertionError("second resolve should be rejected")
                else:
                    await_file(descriptor)
                    key, handle_hex = json.loads(descriptor.read_text())
                    started = threading.Semaphore(0)
                    with ThreadPoolExecutor(max_workers=count) as pool:
                        steps = []
                        for j in range(count):
                            waiter = FutureWaiterClient(adapter, cfg, f"waiter-{j}", key, count, bytes.fromhex(handle_hex))
                            steps.append(pool.submit(waiter.step, rec, started=started.release))
                        until = time.monotonic() + 30
                        for _ in steps:
                            if not started.acquire(timeout=max(0, until - time.monotonic())):
                                raise TimeoutError("waiting for flushed wait starts")
                        ready.touch()
                        for step in steps:
                            step.result(timeout=15 if pending else RESOLVED_WAIT_S + 5)
    finally:
        adapter.close()
    return 0


if __name__ == "__main__":
    sys.exit(run(*sys.argv[1:]))
