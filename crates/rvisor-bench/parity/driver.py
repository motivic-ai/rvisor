"""Open-loop multi-process fleet driver for comparable data-primitive workloads.

Runs one OS process per client against `memory-shared`, `modal`, or `rvisor`,
schedules operations on an open-loop arrival grid (`t0 + phase + k / rate`)
without shifting late sends, coordinates workload phases over pipes (no sleeps),
optionally kills one client with `SIGKILL` mid-run, checks the collected crash-safe
JSONL histories with `data_workloads.checker`, and prints one `RESULT` line.

`--workload future_wakeup` is not on the arrival grid. It runs rounds: a resolver
process creates a future, the first N waiter processes wait on its handle, the
resolver resolves once every waiter has signalled that its wait started, and a
waiter that timed out reads once more after the resolver and all waits are done.
"""

from __future__ import annotations

import argparse
from collections import deque
import json
import math
import os
from pathlib import Path
import platform
import secrets
import select
import selectors
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, Callable, Mapping, Sequence, TextIO

EXIT_CLEAN = 0
EXIT_VIOLATIONS = 1
EXIT_BAD_HISTORY = 2
EXIT_INCOMPLETE = 3

_PARITY_DIR = Path(__file__).resolve().parent
_DEFAULT_WORKLOADS_DIR = Path(__file__).resolve().parents[2] / "rvisor-infra-data" / "workloads"
_DEFAULT_RVISOR_SDK_DIR = Path(__file__).resolve().parents[3] / "python" / "src"

_STARTUP_TIMEOUT_S = 30.0
_START_LEAD_NS = 100_000_000  # 100 ms common start lead time after all clients are READY
_DEFAULT_HARD_TIMEOUT_MARGIN_S = 5.0
_MAX_UNIX_SOCK_BYTES = 100  # safely below macOS (104) and Linux (108) AF_UNIX sun_path limits


def _one_line_error(exc: BaseException) -> str:
    text = " ".join(str(exc).splitlines()).strip()
    return text or type(exc).__name__


def _configure_sys_path(workloads_dir: Path, rvisor_sdk_dir: Path | None = None) -> None:
    for path in (_PARITY_DIR, workloads_dir):
        text = str(path.resolve())
        if text not in sys.path:
            sys.path.insert(0, text)
    if rvisor_sdk_dir is not None and rvisor_sdk_dir.exists():
        sdk_text = str(rvisor_sdk_dir.resolve())
        if sdk_text not in sys.path:
            sys.path.insert(0, sdk_text)


class _LinePipeReader:
    """Non-buffering-hazard line reader directly over an OS file descriptor."""

    def __init__(self, fd: int) -> None:
        self.fd = fd
        self._buf = bytearray()
        self._lines: deque[str] = deque()
        self.eof = False

    def poll_line(self) -> str | None:
        if self._lines:
            return self._lines.popleft()
        return None

    def read_ready(self) -> list[str]:
        if not self.eof:
            try:
                chunk = os.read(self.fd, 4096)
            except BlockingIOError:
                chunk = b""
            except OSError:
                self.eof = True
                chunk = b""
            else:
                if not chunk:
                    self.eof = True
                else:
                    self._buf.extend(chunk)
                    while True:
                        idx = self._buf.find(b"\n")
                        if idx < 0:
                            break
                        line = bytes(self._buf[:idx]).decode("utf-8", errors="replace")
                        del self._buf[: idx + 1]
                        self._lines.append(line)
        out: list[str] = []
        while self._lines:
            out.append(self._lines.popleft())
        return out

    def wait_line(self, timeout: float | None = None) -> str | None:
        """Wait up to `timeout` seconds for one line; returns None on timeout, '' on EOF."""
        if self._lines:
            return self._lines.popleft()
        if self.eof:
            return ""
        deadline = None if timeout is None else (time.monotonic() + max(0.0, timeout))
        polled = False
        while True:
            if self._lines:
                return self._lines.popleft()
            if self.eof:
                return ""
            if deadline is None:
                rem: float | None = None
            else:
                rem = deadline - time.monotonic()
                if rem <= 0.0:
                    if polled:
                        return None
                    rem = 0.0
            polled = True
            ready, _, _ = select.select([self.fd], [], [], rem)
            if not ready:
                return None
            lines = self.read_ready()
            if lines:
                for extra in lines[1:]:
                    self._lines.append(extra)
                return lines[0]


class OpenLoopSchedule:
    """Open-loop arrival schedule with fixed grid `t0 + phase + k / rate`.

    Late steps are sent immediately without shifting subsequent intended times.
    """

    def __init__(
        self,
        t0_ns: int,
        rate: float,
        *,
        phase_ns: int = 0,
        duration_s: float | None = None,
    ) -> None:
        if rate <= 0.0 or not math.isfinite(rate):
            raise ValueError(f"rate must be finite and > 0, got {rate!r}")
        self.t0_ns = int(t0_ns)
        self.rate = float(rate)
        self.phase_ns = int(phase_ns)
        self.end_ns: int | None = (
            None if duration_s is None else self.t0_ns + round(float(duration_s) * 1_000_000_000.0)
        )

    def intended_ns(self, k: int) -> int:
        return self.t0_ns + self.phase_ns + round(k * 1_000_000_000.0 / self.rate)

    def run(
        self,
        step_fn: Callable[[int], Any],
        *,
        clock_ns: Callable[[], int] = time.monotonic_ns,
        sleep_fn: Callable[[float], Any] = time.sleep,
        should_stop: Callable[[], bool] | None = None,
    ) -> list[int]:
        lateness_ns: list[int] = []
        k = 0
        while True:
            if should_stop is not None and should_stop():
                break
            target_ns = self.intended_ns(k)
            if self.end_ns is not None and target_ns >= self.end_ns:
                break
            while True:
                if should_stop is not None and should_stop():
                    return lateness_ns
                now_ns = clock_ns()
                if self.end_ns is not None and now_ns >= self.end_ns:
                    return lateness_ns
                rem_ns = target_ns - now_ns
                if rem_ns <= 0:
                    break
                sleep_fn(rem_ns / 1_000_000_000.0)
            actual_ns = clock_ns()
            if self.end_ns is not None and actual_ns >= self.end_ns:
                break
            lateness_ns.append(max(0, actual_ns - target_ns))
            step_fn(target_ns)
            k += 1
        return lateness_ns


def _phase_ns(client_index: int, num_clients: int, rate: float) -> int:
    if num_clients <= 1:
        return 0
    return round((client_index / num_clients) * (1_000_000_000.0 / rate))


def _percentile_ms(sorted_ns: Sequence[int], pct: float) -> float:
    n = len(sorted_ns)
    if n == 0:
        return 0.0
    idx = max(0, min(n - 1, int(round((pct / 100.0) * (n - 1)))))
    return round(sorted_ns[idx] / 1_000_000.0, 4)


def _summarize_ns(samples: Sequence[int]) -> dict[str, float | int]:
    ordered = sorted(samples)
    return {
        "count": len(ordered),
        "p50_ms": _percentile_ms(ordered, 50.0),
        "p99_ms": _percentile_ms(ordered, 99.0),
        "max_ms": round(ordered[-1] / 1_000_000.0, 4) if ordered else 0.0,
    }


def _collect_schedule_stats(history_paths: Sequence[Path]) -> dict[str, Any]:
    """Compute open-loop lateness, intended-time latency, and per-op latency from JSONL histories."""
    from data_workloads.history import OUTCOME_OK, iter_history_file

    lateness_ns: list[int] = []
    intended_latencies_ns: list[int] = []
    op_latencies_ns: dict[str, list[int]] = {}
    pending_intended: dict[tuple[str, str, int], int] = {}
    pending_ops: dict[tuple[str, str, int], tuple[str, int]] = {}
    scheduled_ops = 0
    scheduled_ok = 0

    for path in history_paths:
        if not path.exists():
            continue
        for rec in iter_history_file(path):
            rtype = rec.get("type")
            if rtype == "start":
                op_id = (str(rec["workload"]), str(rec["client"]), int(rec["seq"]))
                start_val = int(rec["start_ns"])
                pending_ops[op_id] = (str(rec["op"]), start_val)
                intended = rec.get("intended_ns")
                if intended is not None:
                    intended_val = int(intended)
                    lateness_ns.append(max(0, start_val - intended_val))
                    pending_intended[op_id] = intended_val
                    scheduled_ops += 1
            elif rtype == "end":
                op_id = (str(rec["workload"]), str(rec["client"]), int(rec["seq"]))
                intended_val = pending_intended.pop(op_id, None)
                op_start = pending_ops.pop(op_id, None)
                if rec.get("outcome") == OUTCOME_OK and intended_val is not None:
                    scheduled_ok += 1
                if rec.get("outcome") == OUTCOME_OK and rec.get("end_ns") is not None:
                    end_val = int(rec["end_ns"])
                    if intended_val is not None:
                        intended_latencies_ns.append(max(0, end_val - intended_val))
                    if op_start is not None:
                        op_name, start_val = op_start
                        op_latencies_ns.setdefault(op_name, []).append(max(0, end_val - start_val))

    return {
        "scheduled_ops": scheduled_ops,
        "scheduled_ok": scheduled_ok,
        "lateness_ms": _summarize_ns(lateness_ns),
        "intended_latency_ms": _summarize_ns(intended_latencies_ns),
        "op_latency_ms": {
            op: _summarize_ns(samples) for op, samples in sorted(op_latencies_ns.items())
        },
    }


def _client_roles(workload: str, num_clients: int) -> list[tuple[str, str]]:
    """Return `(role, client_id)` for each client index `0 .. num_clients - 1`."""
    if workload == "future_wakeup":
        return [("resolver", "future-resolver")] + [
            ("waiter", f"future-w{i}") for i in range(num_clients - 1)
        ]
    if workload == "dict_rw":
        return [("dict", f"dict-c{i}") for i in range(num_clients)]
    if workload == "dict_hot":
        return [("dict", f"hot-c{i}") for i in range(num_clients)]
    n_prod = num_clients // 2
    prefix = "q" if workload == "queue_mpmc" else "qrev"
    roles: list[tuple[str, str]] = []
    for i in range(num_clients):
        if i < n_prod:
            roles.append(("producer", f"{prefix}-p{i}"))
        else:
            roles.append(("consumer", f"{prefix}-c{i}"))
    return roles


def _build_worker_adapter(cfg: Mapping[str, Any]) -> Any:
    adapter_name = str(cfg["adapter"])
    if adapter_name == "memory-shared":
        from shared_memory_adapter import SharedMemoryAdapter

        return SharedMemoryAdapter(cfg["socket_path"])
    if adapter_name == "modal":
        from modal_adapter import ModalAdapter

        return ModalAdapter(
            str(cfg["namespace"]),
            owner=False,
            environment_name=cfg.get("modal_environment"),
        )
    if adapter_name == "rvisor":
        from data_workloads.rvisor_adapter import RvisorAdapter

        return RvisorAdapter(
            cfg["urls"],
            namespace=str(cfg["namespace"]),
            durable=bool(cfg.get("durable", True)),
            stale_ok=bool(cfg.get("stale_ok", False)),
            timeout=float(cfg.get("timeout", 10.0)),
            open_timeout=float(cfg.get("open_timeout", 30.0)),
            queue_visibility_timeout=float(cfg.get("queue_visibility_timeout", 15.0)),
            queue_ack=str(cfg.get("queue_ack", "explicit")),
        )
    raise ValueError(f"unknown adapter {adapter_name!r}")


def _emit_ctrl(line: str) -> None:
    sys.stdout.write(line + "\n")
    sys.stdout.flush()


def _start_worker_watchdog(
    parent_pid: int | None,
    hard_deadline_mono: float | None,
    done_event: threading.Event,
) -> None:
    """Exit the worker process if its parent dies or it outlives the run budget."""
    if parent_pid is None and hard_deadline_mono is None:
        return

    def _watch() -> None:
        while not done_event.wait(0.2):
            if parent_pid is not None and os.getppid() != parent_pid:
                # Allow a brief window for the main thread to notice stdin EOF and flush
                # its recorder cleanly before forcing exit.
                if done_event.wait(0.5):
                    return
                os._exit(EXIT_INCOMPLETE)
            if hard_deadline_mono is not None and time.monotonic() >= hard_deadline_mono:
                os._exit(EXIT_INCOMPLETE)

    t = threading.Thread(target=_watch, name="rvp-worker-watchdog", daemon=True)
    t.start()


def _run_future_worker(
    adapter: Any,
    recorder: Any,
    wl_config: Any,
    client_id: str,
    stdin_reader: _LinePipeReader,
    deadline: float,
) -> int:
    """Answer the driver's round commands until `EXIT`: `CREATE` and `RESOLVE` as the
    resolver, `WAIT` and `FINAL` as a waiter."""
    from data_workloads.workloads import FutureResolverClient, FutureWaiterClient

    resolver: Any = None
    waiter: Any = None
    while True:
        line = stdin_reader.wait_line(timeout=max(0.0, deadline - time.monotonic()))
        if not line:
            return EXIT_INCOMPLETE
        verb, _, raw = line.partition(" ")
        if verb == "EXIT":
            _emit_ctrl("DONE")
            return EXIT_CLEAN
        if verb == "CREATE":
            round_index, count = json.loads(raw)
            resolver = FutureResolverClient(adapter, wl_config, client_id, round_index, count)
            handle = resolver.create(recorder)
            if handle is None:
                _emit_ctrl("CREATE_FAILED")
            else:
                _emit_ctrl("CREATED " + json.dumps([resolver.key, handle.hex()]))
        elif verb == "RESOLVE":
            _emit_ctrl(f"RESOLVED {resolver.step(recorder)}")
        elif verb == "WAIT":
            key, count, handle_hex = json.loads(raw)
            waiter = FutureWaiterClient(
                adapter, wl_config, client_id, key, count, bytes.fromhex(handle_hex)
            )
            outcome, _value = waiter.step(recorder, started=lambda: _emit_ctrl("STARTED"))
            _emit_ctrl(f"WAITED {outcome} {int(waiter.timed_out)}")
        elif verb == "FINAL":
            waiter.final_read(recorder)
            _emit_ctrl("FINAL_DONE")
        else:
            return EXIT_INCOMPLETE


def _run_worker(config_path: str) -> int:
    cfg = json.loads(Path(config_path).read_text(encoding="utf-8"))
    workloads_dir = Path(cfg["workloads_dir"])
    rvisor_sdk_dir = Path(cfg["rvisor_sdk_dir"]) if cfg.get("rvisor_sdk_dir") else None
    _configure_sys_path(workloads_dir, rvisor_sdk_dir if cfg["adapter"] == "rvisor" else None)

    from data_workloads.history import HistoryRecorder
    from data_workloads.workloads import (
        DictHotClient,
        DictRwClient,
        QueueConsumerClient,
        QueueProducerClient,
        QueueRevisionsConsumerClient,
        QueueRevisionsProducerClient,
        WORKLOAD_DICT_HOT,
        WORKLOAD_DICT_RW,
        WORKLOAD_FUTURE_WAKEUP,
        WORKLOAD_QUEUE_MPMC,
        WORKLOAD_QUEUE_REVISIONS,
        WorkloadConfig,
        future_labels,
        validate_capabilities,
    )

    workload = str(cfg["workload"])
    role = str(cfg["role"])
    client_id = str(cfg["client_id"])
    client_index = int(cfg["client_index"])
    num_clients = int(cfg["num_clients"])
    rate = float(cfg["rate"])
    duration_s = float(cfg["duration"])
    drain_timeout_s = float(cfg["drain_timeout"])
    parent_pid_raw = cfg.get("parent_pid")
    parent_pid = int(parent_pid_raw) if parent_pid_raw is not None else None
    hard_limit_raw = cfg.get("hard_limit_s")
    worker_hard_deadline: float | None = (
        None
        if hard_limit_raw is None
        else (time.monotonic() + _STARTUP_TIMEOUT_S + float(hard_limit_raw) + 2.0)
    )
    worker_done = threading.Event()
    _start_worker_watchdog(parent_pid, worker_hard_deadline, worker_done)

    wl_config = WorkloadConfig(
        name_prefix=str(cfg["name_prefix"]),
        num_clients=num_clients,
        ops_per_client=None,
        duration_s=duration_s,
        payload_bytes=int(cfg["payload_bytes"]),
        hot_keys=int(cfg.get("hot_keys", 1)),
        seed=int(cfg["seed"]),
        drain_timeout_s=drain_timeout_s,
        final_read_timeout_s=drain_timeout_s,
        queue_visibility_timeout_s=float(cfg.get("queue_visibility_timeout", 0.0)),
        future_wait_timeout_s=float(cfg.get("future_wait_timeout", 5.0)),
        future_clock_domain=cfg.get("future_clock_domain"),
    )

    stdin_reader = _LinePipeReader(sys.stdin.fileno())
    adapter = None
    recorder = None
    try:
        adapter = _build_worker_adapter(cfg)
        validate_capabilities(adapter, workload)

        is_future = workload == WORKLOAD_FUTURE_WAKEUP
        recorder = HistoryRecorder(
            cfg["history_path"],
            workload=workload,
            adapter=adapter.name,
            labels=future_labels(adapter) if is_future else adapter.labels(),
            extra=cfg.get("history_extra"),
            mark_file=cfg.get("mark_file"),
        )

        if is_future:
            _emit_ctrl("READY")
            return _run_future_worker(
                adapter,
                recorder,
                wl_config,
                client_id,
                stdin_reader,
                time.monotonic() + _STARTUP_TIMEOUT_S + float(hard_limit_raw),
            )

        client: Any
        if workload == WORKLOAD_DICT_RW:
            client = DictRwClient(adapter, wl_config, client_id, client_index)
        elif workload == WORKLOAD_DICT_HOT:
            client = DictHotClient(adapter, wl_config, client_id, client_index)
        elif workload == WORKLOAD_QUEUE_MPMC:
            if role == "producer":
                client = QueueProducerClient(adapter, wl_config, client_id, client_index)
            else:
                client = QueueConsumerClient(adapter, wl_config, client_id, client_index)
        elif workload == WORKLOAD_QUEUE_REVISIONS:
            if role == "producer":
                client = QueueRevisionsProducerClient(adapter, wl_config, client_id, client_index)
            else:
                client = QueueRevisionsConsumerClient(adapter, wl_config, client_id, client_index)
        else:
            raise ValueError(f"unsupported workload {workload!r}")

        _emit_ctrl("READY")

        start_line = stdin_reader.wait_line(timeout=_STARTUP_TIMEOUT_S + 5.0)
        if not start_line or not start_line.startswith("START "):
            return EXIT_INCOMPLETE
        t0_ns = int(start_line.split(" ", 1)[1].strip())
        phase = _phase_ns(client_index, num_clients, rate)
        ctrl_wait_deadline = (
            time.monotonic() + float(hard_limit_raw)
            if hard_limit_raw is not None
            else (time.monotonic() + duration_s + drain_timeout_s + _DEFAULT_HARD_TIMEOUT_MARGIN_S)
        )

        pending_cmds: deque[str] = deque()
        parent_eof = False

        def _poll_ctrl(timeout: float) -> bool:
            nonlocal parent_eof
            if parent_eof or pending_cmds:
                return True
            line = stdin_reader.wait_line(timeout=timeout)
            if line is None:
                return False
            if line == "":
                parent_eof = True
                return True
            pending_cmds.append(line)
            return True

        def _check_ctrl() -> bool:
            return _poll_ctrl(0.0)

        def _ctrl_sleep(secs: float) -> None:
            _poll_ctrl(secs)

        def _next_ctrl_cmd() -> str | None:
            if pending_cmds:
                return pending_cmds.popleft()
            if parent_eof:
                return ""
            rem = max(0.0, ctrl_wait_deadline - time.monotonic())
            return stdin_reader.wait_line(timeout=rem)

        if workload in (WORKLOAD_DICT_RW, WORKLOAD_DICT_HOT):
            sched = OpenLoopSchedule(t0_ns, rate, phase_ns=phase, duration_s=duration_s)
            sched.run(
                lambda intended: client.step(recorder, intended_ns=intended),
                sleep_fn=_ctrl_sleep,
                should_stop=_check_ctrl,
            )
            if parent_eof:
                return EXIT_INCOMPLETE
            _emit_ctrl("PHASE1_DONE")
            cmd = _next_ctrl_cmd()
            if cmd != "PHASE2":
                return EXIT_INCOMPLETE
            try:
                client.final_read(recorder)
            except TimeoutError as exc:
                _emit_ctrl(f"DRAIN_TIMEOUT {exc}")
                return EXIT_INCOMPLETE
            _emit_ctrl("DONE")
            return EXIT_CLEAN

        if role == "producer":
            sched = OpenLoopSchedule(t0_ns, rate, phase_ns=phase, duration_s=duration_s)
            switch_at_ns = t0_ns + round(
                duration_s * wl_config.revision_switch_fraction * 1_000_000_000.0
            )
            switched = False

            def _prod_step(intended: int) -> None:
                nonlocal switched
                if workload == WORKLOAD_QUEUE_REVISIONS and not switched and intended >= switch_at_ns:
                    client.select_revision(2)
                    switched = True
                client.step(recorder, intended_ns=intended)

            sched.run(_prod_step, sleep_fn=_ctrl_sleep, should_stop=_check_ctrl)
            if parent_eof:
                return EXIT_INCOMPLETE
            _emit_ctrl("PHASE1_DONE")
            _emit_ctrl("DONE")
            return EXIT_CLEAN

        # Consumer: open-loop step until parent signals DRAIN over stdin pipe.
        sched = OpenLoopSchedule(t0_ns, rate, phase_ns=phase, duration_s=None)
        sched.run(
            lambda intended: client.step(recorder, timeout=0.0, intended_ns=intended),
            sleep_fn=_ctrl_sleep,
            should_stop=_check_ctrl,
        )
        if parent_eof:
            return EXIT_INCOMPLETE
        cmd = _next_ctrl_cmd() or ""
        if cmd != "DRAIN":
            return EXIT_INCOMPLETE
        try:
            client.drain(recorder)
        except TimeoutError as exc:
            _emit_ctrl(f"DRAIN_TIMEOUT {exc}")
            return EXIT_INCOMPLETE
        _emit_ctrl("DONE")
        return EXIT_CLEAN
    except Exception as exc:
        print(f"error: {client_id}: {_one_line_error(exc)}", file=sys.stderr)
        return EXIT_INCOMPLETE
    finally:
        worker_done.set()
        if recorder is not None:
            try:
                recorder.close()
            except Exception:
                pass
        if adapter is not None:
            try:
                adapter.close()
            except Exception:
                pass


def _parse_urls(raw_urls: Sequence[str]) -> list[str]:
    urls: list[str] = []
    for raw in raw_urls:
        urls.extend(part.strip() for part in raw.split(",") if part.strip())
    if not urls:
        env_url = os.environ.get("RVISOR_DATA_URL", "").strip()
        if env_url:
            urls = [part.strip() for part in env_url.split(",") if part.strip()]
    return urls


def _validate_args(args: argparse.Namespace) -> str | None:
    workloads_dir = Path(args.workloads_dir)
    if not (workloads_dir / "data_workloads").is_dir():
        return f"--workloads-dir does not contain data_workloads/: {workloads_dir}"
    if args.cleanup_namespace is not None:
        if not str(args.cleanup_namespace).strip():
            return "--cleanup-namespace must be non-empty"
        if args.adapter != "modal":
            return "--cleanup-namespace is only supported with --adapter modal"
        return None
    if args.workload == "future_wakeup":
        if args.adapter == "modal":
            return (
                "future_wakeup has no modal column: the provider's public Python API has no "
                "standalone future that another process resolves (see README, future_wakeup)"
            )
        if args.kill_client is not None:
            return "--kill-client is not supported with future_wakeup"
        if args.rounds < 1:
            return "--rounds must be >= 1"
        if not math.isfinite(args.future_wait_timeout) or args.future_wait_timeout <= 0.0:
            return "--future-wait-timeout must be finite and > 0"
        if args.rtt_pings < 0:
            return "--rtt-pings must be >= 0"
    if args.clients < 1:
        return "--clients must be >= 1"
    if args.hot_keys < 1:
        return "--hot-keys must be >= 1"
    if args.workload in ("queue_mpmc", "queue_revisions") and args.clients < 2:
        return f"{args.workload} requires --clients >= 2 (at least one producer and one consumer)"
    if not math.isfinite(args.rate) or args.rate <= 0.0:
        return "--rate must be finite and > 0"
    if not math.isfinite(args.duration) or args.duration <= 0.0:
        return "--duration must be finite and > 0"
    if not math.isfinite(args.drain_timeout) or args.drain_timeout <= 0.0:
        return "--drain-timeout must be finite and > 0"
    if not math.isfinite(args.hard_timeout_margin) or args.hard_timeout_margin < 0.0:
        return "--hard-timeout-margin must be finite and >= 0"
    if args.payload_bytes < 8:
        return "--payload-bytes must be >= 8"
    if args.kill_client is not None:
        if args.kill_client < 0 or args.kill_client >= args.clients:
            return f"--kill-client must be in 0..{args.clients - 1}, got {args.kill_client}"
        if args.workload in ("queue_mpmc", "queue_revisions"):
            roles = _client_roles(args.workload, args.clients)
            consumers = [i for i, (role, _) in enumerate(roles) if role == "consumer"]
            if args.kill_client in consumers and len(consumers) <= 1:
                return (
                    f"--kill-client {args.kill_client} would kill the only consumer for "
                    f"{args.workload} (use --clients >= 3 to keep a surviving consumer)"
                )
        if args.kill_after is not None and (not math.isfinite(args.kill_after) or args.kill_after < 0.0):
            return "--kill-after must be finite and >= 0"
    elif args.kill_after is not None:
        return "--kill-after requires --kill-client"
    if args.out is not None:
        out_path = Path(args.out)
        if out_path.exists():
            if not out_path.is_dir():
                return f"--out path exists and is not a directory: {out_path}"
            if any(out_path.iterdir()):
                return f"--out directory must be empty: {out_path}"
    if args.queue_ack is not None and args.adapter != "rvisor":
        return f"--queue-ack is only supported with --adapter rvisor (got --adapter {args.adapter})"
    if args.adapter == "rvisor" and not _parse_urls(args.urls):
        return "--adapter rvisor requires --urls or RVISOR_DATA_URL"
    return None


def _allocate_socket_path(scratch_dir: Path) -> tuple[Path, Path | None]:
    """Return `(socket_path, extra_sock_dir_to_remove)` bounded below AF_UNIX limits."""
    candidate = scratch_dir / "s.sock"
    if len(os.fsencode(str(candidate))) <= _MAX_UNIX_SOCK_BYTES:
        return candidate, None
    # TMPDIR produces a socket path exceeding the platform AF_UNIX sun_path limit
    # (104 bytes on macOS, 108 on Linux). tempfile.mkdtemp under /tmp is safe here
    # because the directory name is unique, mode 0700, and removed in finally:.
    sock_dir = Path(tempfile.mkdtemp(prefix="rvp-", dir="/tmp"))
    return sock_dir / "s.sock", sock_dir


def _preopen_modal_objects(
    owner: Any,
    workload: str,
    name_prefix: str,
) -> None:
    from modal_adapter import workload_objects

    for kind, raw_name in workload_objects(workload, name_prefix=name_prefix):
        before = set(owner.created_objects())
        if kind == "dict":
            owner.open_dict(raw_name)
        else:
            owner.open_queue(raw_name)
        for _k, mapped in sorted(set(owner.created_objects()) - before):
            print(f"CREATED {mapped}", flush=True)


def _run_cleanup_namespace(args: argparse.Namespace) -> int:
    workloads_dir = Path(args.workloads_dir).resolve()
    _configure_sys_path(workloads_dir, None)
    namespace = str(args.cleanup_namespace).strip()
    name_prefix = "parity"
    try:
        from modal_adapter import cleanup_namespace_objects

        print(f"NAMESPACE {namespace}", flush=True)
        results = cleanup_namespace_objects(
            namespace,
            args.workload,
            name_prefix=name_prefix,
            environment_name=args.modal_environment,
        )
    except ImportError as exc:
        print(f"error: missing dependency for adapter 'modal': {_one_line_error(exc)}", file=sys.stderr)
        return EXIT_BAD_HISTORY
    except Exception as exc:
        print(f"error: cleanup failed: {_one_line_error(exc)}", file=sys.stderr)
        return EXIT_INCOMPLETE

    had_error = False
    for _kind, mapped, status, err in results:
        if status == "deleted":
            print(f"DELETED {mapped}", flush=True)
        elif status == "not_found":
            print(f"NOT_FOUND {mapped}", flush=True)
        else:
            had_error = True
            print(f"LEFT {mapped}: {err}", flush=True)
    if had_error:
        print("error: one or more objects could not be deleted", file=sys.stderr)
        return EXIT_INCOMPLETE
    return EXIT_CLEAN


def _send_line(proc: subprocess.Popen[bytes], line: str) -> None:
    if proc.stdin is None:
        return
    try:
        proc.stdin.write((line + "\n").encode("utf-8"))
        proc.stdin.flush()
    except OSError:
        pass


def _reap_all(procs: Sequence[subprocess.Popen[bytes]]) -> None:
    for proc in procs:
        if proc.stdin is not None:
            try:
                proc.stdin.close()
            except OSError:
                pass
        if proc.stdout is not None:
            try:
                proc.stdout.close()
            except OSError:
                pass
    alive = [p for p in procs if p.poll() is None]
    for proc in alive:
        try:
            proc.terminate()
        except OSError:
            pass
    deadline = time.monotonic() + 1.5
    for proc in alive:
        rem = max(0.0, deadline - time.monotonic())
        try:
            proc.wait(timeout=rem)
        except subprocess.TimeoutExpired:
            try:
                proc.kill()
            except OSError:
                pass
            try:
                proc.wait(timeout=2.0)
            except subprocess.TimeoutExpired:
                pass
    for proc in procs:
        if proc.poll() is None:
            try:
                proc.wait(timeout=1.0)
            except subprocess.TimeoutExpired:
                pass


def _format_result_line(
    workload: str,
    info: Mapping[str, Any],
    *,
    clients: int,
    duration_s: float,
    intended_rate: float,
    achieved_rate: float,
    ok_rate: float,
    lateness: Mapping[str, Any],
    intended_latency: Mapping[str, Any],
    hot_keys: int | None = None,
    queue_ack: str | None = None,
) -> str:
    labels = info.get("labels") or {}
    outcomes = info.get("outcomes") or {}
    parts = [
        "RESULT",
        f"workload={workload}",
        *(f"{k}={v}" for k, v in sorted(labels.items())),
    ]
    if workload == "dict_hot" and hot_keys is not None:
        parts.append(f"hot_keys={hot_keys}")
    if workload in ("queue_mpmc", "queue_revisions") and queue_ack is not None:
        parts.append(f"queue_ack={queue_ack}")
    parts.extend(
        [
            f"clients={clients}",
            f"duration_s={duration_s:.4f}",
            f"intended_rate={intended_rate:.2f}",
            f"achieved_rate={achieved_rate:.2f}",
            f"ok_rate={ok_rate:.2f}",
            f"ok={outcomes.get('ok', 0)}",
            f"rejected={outcomes.get('rejected', 0)}",
            f"ambiguous={outcomes.get('ambiguous', 0)}",
            f"violations={info.get('violation_count', 0)}",
            f"lateness_p50_ms={lateness['p50_ms']:.4f}",
            f"lateness_p99_ms={lateness['p99_ms']:.4f}",
            f"lateness_max_ms={lateness['max_ms']:.4f}",
            f"intended_latency_p50_ms={intended_latency['p50_ms']:.4f}",
            f"intended_latency_p99_ms={intended_latency['p99_ms']:.4f}",
            f"intended_latency_max_ms={intended_latency['max_ms']:.4f}",
        ]
    )
    return " ".join(parts)


def _waiter_counts(raw: str) -> tuple[int, ...]:
    try:
        counts = tuple(int(part) for part in raw.split(","))
    except ValueError:
        counts = ()
    if not counts or min(counts) < 1:
        raise argparse.ArgumentTypeError("expected comma-separated positive waiter counts")
    return counts


def _measure_rtt(urls: Sequence[str], pings: int, timeout: float) -> list[dict[str, Any]]:
    """Round trips of the data service's Ping from this process to each node, after one ping."""
    import rvisor

    rows: list[dict[str, Any]] = []
    for node, url in enumerate(urls):
        with rvisor.DataClient(url=url, timeout=timeout) as client:
            client.ping()
            samples: list[int] = []
            for _ in range(pings):
                start_ns = time.perf_counter_ns()
                client.ping()
                samples.append(time.perf_counter_ns() - start_ns)
        samples.sort()
        rows.append(
            {
                "node": node,
                "url": url,
                "pings": pings,
                "p50_us": round(_percentile_ms(samples, 50.0) * 1000.0, 1),
                "p99_us": round(_percentile_ms(samples, 99.0) * 1000.0, 1),
                "max_us": round(samples[-1] / 1000.0, 1),
            }
        )
    return rows


def _waits_short(
    rows: Mapping[str, Mapping[str, Any]], expected_waits: Mapping[int, int]
) -> str | None:
    """Name a waiter count whose waits in the checked histories are not the ones the rounds ran."""
    for count, expected in sorted(expected_waits.items()):
        row = rows.get(str(count)) or {}
        seen = sum(int(row.get(field, 0)) for field in ("successful_wakeups", "timeouts", "errors"))
        if seen != expected:
            return f"{seen} of {expected} waits at {count} waiter(s) are in the histories"
    return None


def _format_future_lines(
    info: Mapping[str, Any], *, waiter_counts: Sequence[int], rounds: int
) -> list[str]:
    labels = info.get("labels") or {}
    outcomes = info.get("outcomes") or {}
    rows = info["metrics"]["by_waiter_count"]
    fields = ("successful_wakeups", "timeouts", "errors", "late_wakes")
    lines = [
        " ".join(
            [
                "RESULT",
                "workload=future_wakeup",
                *(f"{k}={v}" for k, v in sorted(labels.items())),
                f"waiter_counts={','.join(str(c) for c in waiter_counts)}",
                f"rounds={rounds}",
                f"ok={outcomes.get('ok', 0)}",
                f"rejected={outcomes.get('rejected', 0)}",
                f"ambiguous={outcomes.get('ambiguous', 0)}",
                f"violations={info.get('violation_count', 0)}",
                *(f"{field}={sum(row[field] for row in rows.values())}" for field in fields),
            ]
        )
    ]
    for count in sorted(set(waiter_counts)):
        row = rows[str(count)]
        parts = ["FANOUT", f"waiters={count}", *(f"{field}={row[field]}" for field in fields)]
        for name in ("wait_duration_ms", "resolve_to_wake_ms"):
            cell = row.get(name)
            stem = name[: -len("_ms")]
            if cell is None:
                parts.append(f"{stem}_n=0")
            else:
                parts.append(f"{stem}_n={cell['count']}")
                parts.extend(
                    f"{stem}_{pct}_ms={cell[f'{pct}_ms']:.4f}" for pct in ("p50", "p95", "p99")
                )
        lines.append(" ".join(parts))
    return lines


def _run_future(
    args: argparse.Namespace,
    *,
    procs: Sequence[subprocess.Popen[bytes]],
    readers: Mapping[int, _LinePipeReader],
    sel: selectors.BaseSelector,
    stderr_paths: Sequence[Path],
    history_paths: Sequence[Path],
    interrupted: Sequence[int],
    out_dir: Path,
    round_budget_s: float,
    driver_info: dict[str, Any],
) -> int:
    """Run the rounds with client 0 as the resolver and clients 1.. as waiters, then check."""
    from data_workloads.checker import check_history_files
    from data_workloads.history import BadHistoryError

    inbox: list[deque[str]] = [deque() for _ in procs]

    def answers(want: Sequence[int], verb: str, deadline: float) -> dict[int, str] | None:
        """One control line starting with `verb` from each client in `want`."""
        got: dict[int, str] = {}
        while True:
            for idx in want:
                if idx not in got and inbox[idx]:
                    line = inbox[idx].popleft()
                    if line.split(" ", 1)[0] != verb:
                        print(
                            f"error: client {idx} answered {line!r}, expected {verb}",
                            file=sys.stderr,
                        )
                        return None
                    got[idx] = line
            if len(got) == len(want):
                return got
            if interrupted:
                return None
            waiting = [idx for idx in want if idx not in got]
            for idx in waiting:
                if readers[idx].eof:
                    try:
                        procs[idx].wait(timeout=2.0)
                    except subprocess.TimeoutExpired:
                        pass
                    _report_client_failure(idx, procs[idx].returncode, stderr_paths[idx])
                    return None
            rem = deadline - time.monotonic()
            if rem <= 0.0:
                print(f"error: client(s) {waiting} did not answer {verb} in time", file=sys.stderr)
                return None
            for key, _ in sel.select(timeout=min(0.1, rem)):
                idx = int(key.data)
                inbox[idx].extend(readers[idx].read_ready())
                if readers[idx].eof:
                    sel.unregister(readers[idx].fd)

    counts: Sequence[int] = args.waiter_counts
    schedule = [
        (r * len(counts) + i, count) for r in range(args.rounds) for i, count in enumerate(counts)
    ]
    for round_index, count in schedule:
        waiters = list(range(1, count + 1))
        round_deadline = time.monotonic() + round_budget_s
        _send_line(procs[0], "CREATE " + json.dumps([round_index, count]))
        created = answers([0], "CREATED", round_deadline)
        if created is None:
            return EXIT_INCOMPLETE
        key, handle_hex = json.loads(created[0].split(" ", 1)[1])
        for idx in waiters:
            _send_line(procs[idx], "WAIT " + json.dumps([key, count, handle_hex]))
        if answers(waiters, "STARTED", round_deadline) is None:
            return EXIT_INCOMPLETE
        _send_line(procs[0], "RESOLVE")
        if answers([0], "RESOLVED", round_deadline) is None:
            return EXIT_INCOMPLETE
        waited = answers(waiters, "WAITED", round_deadline)
        if waited is None:
            return EXIT_INCOMPLETE
        timed_out = [idx for idx in waiters if waited[idx].endswith(" 1")]
        for idx in timed_out:
            _send_line(procs[idx], "FINAL")
        if answers(timed_out, "FINAL_DONE", round_deadline) is None:
            return EXIT_INCOMPLETE

    for proc in procs:
        _send_line(proc, "EXIT")
    if answers(range(len(procs)), "DONE", time.monotonic() + _STARTUP_TIMEOUT_S) is None:
        return EXIT_INCOMPLETE
    for idx, proc in enumerate(procs):
        try:
            rc = proc.wait(timeout=5.0)
        except subprocess.TimeoutExpired:
            print(f"error: client {idx} did not exit within reap window", file=sys.stderr)
            return EXIT_INCOMPLETE
        if rc != 0:
            _report_client_failure(idx, rc, stderr_paths[idx])
            return EXIT_INCOMPLETE

    # A result read from fewer files than the run wrote looks like a clean run.
    missing = [path.name for path in history_paths if not path.is_file()]
    if missing:
        print(f"error: incomplete collection: missing history file(s) {missing}", file=sys.stderr)
        return EXIT_INCOMPLETE
    try:
        summary = check_history_files(history_paths)
    except BadHistoryError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return EXIT_BAD_HISTORY
    info = summary["workloads"].get("future_wakeup")
    rows = info["metrics"]["by_waiter_count"] if info is not None else {}
    expected_waits = {count: count * counts.count(count) * args.rounds for count in set(counts)}
    problem = _waits_short(rows, expected_waits)
    if problem is not None:
        print(f"error: incomplete collection: {problem}", file=sys.stderr)
        return EXIT_INCOMPLETE

    summary["driver"] = driver_info
    if args.out is not None:
        (out_dir / "summary.json").write_text(
            json.dumps(summary, indent=2, sort_keys=True) + "\n", encoding="utf-8"
        )
    for line in _format_future_lines(info, waiter_counts=counts, rounds=args.rounds):
        print(line)
    if not summary["ok"]:
        print(json.dumps(summary, indent=2, sort_keys=True), file=sys.stderr)
    return EXIT_CLEAN if summary["ok"] else EXIT_VIOLATIONS


def run_driver(args: argparse.Namespace) -> int:
    err = _validate_args(args)
    if err is not None:
        print(f"error: {err}", file=sys.stderr)
        return EXIT_BAD_HISTORY

    if args.cleanup_namespace is not None:
        return _run_cleanup_namespace(args)

    workloads_dir = Path(args.workloads_dir).resolve()
    rvisor_sdk_dir = Path(args.rvisor_sdk_dir).resolve() if args.rvisor_sdk_dir else _DEFAULT_RVISOR_SDK_DIR
    _configure_sys_path(workloads_dir, rvisor_sdk_dir if args.adapter == "rvisor" else None)

    try:
        from data_workloads.checker import check_history_files
        from data_workloads.history import BadHistoryError
    except ImportError as exc:
        print(f"error: missing dependency: {_one_line_error(exc)}", file=sys.stderr)
        return EXIT_BAD_HISTORY

    namespace = args.namespace or f"rvp-{secrets.token_hex(4)}"
    name_prefix = "parity"
    kill_client: int | None = args.kill_client
    kill_after_s: float | None = (
        None
        if kill_client is None
        else (float(args.kill_after) if args.kill_after is not None else float(args.duration) * 0.5)
    )

    scratch_dir: Path | None = None
    sock_dir: Path | None = None
    auto_out_dir: Path | None = None
    server = None
    owner_adapter = None
    procs: list[subprocess.Popen[bytes]] = []
    stderr_files: list[TextIO] = []
    stderr_paths: list[Path] = []
    interrupted: list[int] = []

    prev_sigint = signal.getsignal(signal.SIGINT)
    prev_sigterm = signal.getsignal(signal.SIGTERM)

    def _on_signal(signum: int, _frame: Any) -> None:
        if not interrupted:
            interrupted.append(signum)
        for p in procs:
            if p.poll() is None:
                try:
                    p.send_signal(signum)
                except OSError:
                    pass

    try:
        signal.signal(signal.SIGINT, _on_signal)
        signal.signal(signal.SIGTERM, _on_signal)

        try:
            scratch_dir = Path(tempfile.mkdtemp(prefix="rvp-"))
            if args.out is not None:
                out_dir = Path(args.out)
                out_dir.mkdir(parents=True, exist_ok=True)
            else:
                auto_out_dir = Path(tempfile.mkdtemp(prefix="rvp-out-"))
                out_dir = auto_out_dir

            socket_path: str | None = None
            if args.adapter == "memory-shared":
                from shared_memory_adapter import SharedMemoryServer

                sock_p, sock_dir = _allocate_socket_path(scratch_dir)
                server = SharedMemoryServer(sock_p, fault=args.shared_fault)
                server.start()
                socket_path = str(sock_p)
            elif args.adapter == "modal":
                from modal_adapter import ModalAdapter

                print(f"NAMESPACE {namespace}", flush=True)
                owner_adapter = ModalAdapter(
                    namespace,
                    owner=True,
                    environment_name=args.modal_environment,
                )
                _preopen_modal_objects(owner_adapter, args.workload, name_prefix)
        except ImportError as exc:
            print(
                f"error: missing dependency for adapter {args.adapter!r}: {_one_line_error(exc)}",
                file=sys.stderr,
            )
            return EXIT_BAD_HISTORY
        except Exception as exc:
            print(f"error: setup failed: {_one_line_error(exc)}", file=sys.stderr)
            return EXIT_INCOMPLETE

        if interrupted:
            return EXIT_INCOMPLETE

        effective_queue_ack = (
            (args.queue_ack or "explicit") if args.adapter == "rvisor" else "auto"
        )
        phase2_budget_s = float(args.drain_timeout) * (
            2.0 if args.workload == "queue_revisions" else 1.0
        )
        if (
            args.adapter == "rvisor"
            and args.workload in ("queue_mpmc", "queue_revisions")
            and effective_queue_ack != "auto"
        ):
            phase2_budget_s += float(args.queue_visibility_timeout)
        hard_limit_s = (
            (_START_LEAD_NS / 1_000_000_000.0)
            + float(args.duration)
            + phase2_budget_s
            + float(args.hard_timeout_margin)
        )

        is_future = args.workload == "future_wakeup"
        roles = _client_roles(
            args.workload, 1 + max(args.waiter_counts) if is_future else args.clients
        )
        urls = _parse_urls(args.urls) if args.adapter == "rvisor" else []
        future_cfg: dict[str, Any] = {}
        driver_info: dict[str, Any] = {}
        round_budget_s = 0.0
        if is_future:
            # One round: the waits, a create or resolve and a final read, and the margin.
            round_budget_s = (
                float(args.future_wait_timeout)
                + 2.0 * float(args.timeout)
                + float(args.hard_timeout_margin)
            )
            hard_limit_s = args.rounds * len(args.waiter_counts) * round_budget_s
            rtt: list[dict[str, Any]] | None = None
            if args.adapter == "rvisor" and args.rtt_pings > 0:
                try:
                    rtt = _measure_rtt(urls, args.rtt_pings, float(args.timeout))
                except Exception as exc:
                    print(f"error: setup failed: {_one_line_error(exc)}", file=sys.stderr)
                    return EXIT_INCOMPLETE
                for row in rtt:
                    print(
                        "RTT node={node} pings={pings} p50_us={p50_us} p99_us={p99_us} "
                        "max_us={max_us}".format(**row),
                        flush=True,
                    )
            placement = (
                f"1 resolver process and {len(roles) - 1} waiter processes on the driver's host "
                f"({platform.system()} {platform.machine()}); "
            ) + (
                f"data service at {','.join(urls)}"
                if args.adapter == "rvisor"
                else "test-only service in the driver process"
            )
            if args.placement:
                placement = f"{placement}; {args.placement}"
            # Every process is this host's, so one monotonic clock times a resolve and its wakes.
            clock_domain = f"parity-driver-{namespace}"
            driver_info = {
                "command": list(getattr(args, "invocation", [])),
                "placement": placement,
                "rtt": rtt,
                "waiter_counts": list(args.waiter_counts),
                "rounds": args.rounds,
                "wait_timeout_s": float(args.future_wait_timeout),
                "clock_domain": clock_domain,
            }
            future_cfg = {
                "future_wait_timeout": float(args.future_wait_timeout),
                "future_clock_domain": clock_domain,
                "history_extra": {key: driver_info[key] for key in ("command", "placement", "rtt")},
            }
        mark_file = scratch_dir / "kill.mark"
        history_paths: list[Path] = []
        driver_script = str(Path(__file__).resolve())
        env = dict(os.environ)
        env["PYTHONDONTWRITEBYTECODE"] = "1"
        parent_pid = os.getpid()

        try:
            for idx, (role, client_id) in enumerate(roles):
                hist_path = out_dir / f"client-{idx}.jsonl"
                history_paths.append(hist_path)
                cfg_path = scratch_dir / f"worker-{idx}.json"
                worker_cfg: dict[str, Any] = {
                    "workloads_dir": str(workloads_dir),
                    "rvisor_sdk_dir": str(rvisor_sdk_dir),
                    "adapter": args.adapter,
                    "workload": args.workload,
                    "role": role,
                    "client_id": client_id,
                    "client_index": idx,
                    "num_clients": len(roles),
                    "rate": float(args.rate),
                    "duration": float(args.duration),
                    "seed": int(args.seed),
                    "drain_timeout": float(args.drain_timeout),
                    "payload_bytes": int(args.payload_bytes),
                    "hot_keys": int(args.hot_keys),
                    "namespace": namespace,
                    "name_prefix": name_prefix,
                    "history_path": str(hist_path),
                    "mark_file": str(mark_file),
                    "socket_path": socket_path,
                    "modal_environment": args.modal_environment,
                    "urls": urls,
                    "durable": bool(args.durable),
                    "stale_ok": bool(args.stale_ok),
                    "timeout": float(args.timeout),
                    "open_timeout": float(args.open_timeout),
                    "queue_visibility_timeout": float(args.queue_visibility_timeout),
                    "queue_ack": effective_queue_ack,
                    "parent_pid": parent_pid,
                    "hard_limit_s": hard_limit_s,
                    **future_cfg,
                }
                cfg_path.write_text(json.dumps(worker_cfg), encoding="utf-8")
                err_path = scratch_dir / f"client-{idx}.stderr"
                stderr_paths.append(err_path)
                err_fh = err_path.open("w", encoding="utf-8")
                stderr_files.append(err_fh)
                proc = subprocess.Popen(
                    [sys.executable, driver_script, "--_worker-config", str(cfg_path)],
                    stdin=subprocess.PIPE,
                    stdout=subprocess.PIPE,
                    stderr=err_fh,
                    env=env,
                )
                procs.append(proc)
        except Exception as exc:
            print(f"error: failed to spawn client processes: {_one_line_error(exc)}", file=sys.stderr)
            return EXIT_INCOMPLETE

        sel = selectors.DefaultSelector()
        readers: dict[int, _LinePipeReader] = {}
        try:
            for idx, proc in enumerate(procs):
                assert proc.stdout is not None
                reader = _LinePipeReader(proc.stdout.fileno())
                readers[idx] = reader
                sel.register(reader.fd, selectors.EVENT_READ, data=idx)

            ready_set: set[int] = set()
            startup_deadline = time.monotonic() + _STARTUP_TIMEOUT_S
            while len(ready_set) < len(procs):
                if interrupted:
                    return EXIT_INCOMPLETE
                rem = startup_deadline - time.monotonic()
                if rem <= 0.0:
                    print("error: timed out waiting for client processes to become ready", file=sys.stderr)
                    return EXIT_INCOMPLETE
                events = sel.select(timeout=min(0.1, rem))
                for key, _ in events:
                    idx = int(key.data)
                    reader = readers[idx]
                    for line in reader.read_ready():
                        if line == "READY":
                            ready_set.add(idx)
                    if reader.eof:
                        sel.unregister(reader.fd)
                for idx, proc in enumerate(procs):
                    if idx not in ready_set and proc.poll() is not None:
                        _report_client_failure(idx, proc.returncode, stderr_paths[idx])
                        return EXIT_INCOMPLETE

            if is_future:
                return _run_future(
                    args,
                    procs=procs,
                    readers=readers,
                    sel=sel,
                    stderr_paths=stderr_paths,
                    history_paths=history_paths,
                    interrupted=interrupted,
                    out_dir=out_dir,
                    round_budget_s=round_budget_s,
                    driver_info=driver_info,
                )

            t0_ns = time.monotonic_ns() + _START_LEAD_NS
            hard_deadline = time.monotonic() + hard_limit_s
            kill_at_ns: int | None = (
                None if kill_after_s is None else (t0_ns + round(kill_after_s * 1_000_000_000.0))
            )
            for proc in procs:
                _send_line(proc, f"START {t0_ns}")

            phase1_done: set[int] = set()
            done_set: set[int] = set()
            killed_set: set[int] = set()
            phase2_sent = False
            phase1_end_ns: int | None = None
            producers = {i for i, (role, _) in enumerate(roles) if role == "producer"}
            consumers = {i for i, (role, _) in enumerate(roles) if role == "consumer"}

            while True:
                if interrupted:
                    return EXIT_INCOMPLETE

                surviving_all = set(range(args.clients)) - killed_set
                if time.monotonic() >= hard_deadline:
                    hung = [i for i in sorted(surviving_all) if procs[i].poll() is None]
                    for i in hung:
                        try:
                            procs[i].kill()
                        except OSError:
                            pass
                    print(
                        f"error: client(s) {hung} exceeded hard wall-clock limit ({hard_limit_s:.2f}s)",
                        file=sys.stderr,
                    )
                    return EXIT_INCOMPLETE

                now_ns = time.monotonic_ns()
                if (
                    kill_client is not None
                    and kill_at_ns is not None
                    and kill_client not in killed_set
                    and now_ns >= kill_at_ns
                ):
                    if procs[kill_client].poll() is None:
                        mark_file.write_text("kill\n", encoding="utf-8")
                        try:
                            os.kill(procs[kill_client].pid, signal.SIGKILL)
                        except ProcessLookupError:
                            pass
                        try:
                            procs[kill_client].wait(timeout=2.0)
                        except subprocess.TimeoutExpired:
                            pass
                        killed_set.add(kill_client)
                        if readers[kill_client].fd in sel.get_map():
                            sel.unregister(readers[kill_client].fd)

                if not phase2_sent:
                    if args.workload in ("dict_rw", "dict_hot"):
                        surviving = set(range(args.clients)) - killed_set
                        if surviving.issubset(phase1_done):
                            phase1_end_ns = time.monotonic_ns()
                            phase2_sent = True
                            for idx in sorted(surviving):
                                _send_line(procs[idx], "PHASE2")
                    else:
                        alive_prods = producers - killed_set
                        if alive_prods.issubset(phase1_done):
                            phase1_end_ns = time.monotonic_ns()
                            phase2_sent = True
                            for idx in sorted(consumers - killed_set):
                                _send_line(procs[idx], "DRAIN")

                surviving_all = set(range(args.clients)) - killed_set
                if surviving_all.issubset(done_set) and all(
                    procs[i].poll() is not None for i in surviving_all
                ):
                    break

                timeout_s = min(0.05, max(0.0, hard_deadline - time.monotonic()))
                if (
                    kill_client is not None
                    and kill_at_ns is not None
                    and kill_client not in killed_set
                ):
                    timeout_s = min(timeout_s, max(0.0, (kill_at_ns - time.monotonic_ns()) / 1e9))

                if sel.get_map():
                    events = sel.select(timeout=timeout_s)
                    for key, _ in events:
                        idx = int(key.data)
                        reader = readers[idx]
                        for line in reader.read_ready():
                            if line == "PHASE1_DONE":
                                phase1_done.add(idx)
                            elif line == "DONE":
                                done_set.add(idx)
                            elif line.startswith("DRAIN_TIMEOUT"):
                                print(f"error: client {idx}: {line}", file=sys.stderr)
                                return EXIT_INCOMPLETE
                        if reader.eof and reader.fd in sel.get_map():
                            sel.unregister(reader.fd)
                else:
                    time.sleep(min(0.02, timeout_s))

                for idx, proc in enumerate(procs):
                    rc = proc.poll()
                    if rc is None:
                        continue
                    if idx in killed_set:
                        continue
                    if rc != 0:
                        _report_client_failure(idx, rc, stderr_paths[idx])
                        return EXIT_INCOMPLETE
                    if idx not in done_set:
                        # Process exited 0 without DONE yet; drain remaining pipe lines with bounded wait.
                        while True:
                            line = readers[idx].wait_line(timeout=0.5)
                            if line is None or line == "":
                                break
                            if line == "PHASE1_DONE":
                                phase1_done.add(idx)
                            elif line == "DONE":
                                done_set.add(idx)
                            elif line.startswith("DRAIN_TIMEOUT"):
                                print(f"error: client {idx}: {line}", file=sys.stderr)
                                return EXIT_INCOMPLETE
                        if idx not in done_set:
                            print(f"error: client {idx} exited unexpectedly before DONE", file=sys.stderr)
                            return EXIT_INCOMPLETE
        finally:
            sel.close()

        # Verify final exit codes for all clients before running checker.
        for idx, proc in enumerate(procs):
            try:
                rc = proc.wait(timeout=2.0)
            except subprocess.TimeoutExpired:
                print(f"error: client {idx} did not exit within reap window", file=sys.stderr)
                return EXIT_INCOMPLETE
            if idx in killed_set:
                if rc not in (-signal.SIGKILL, 0):
                    _report_client_failure(idx, rc, stderr_paths[idx])
                    return EXIT_INCOMPLETE
            elif rc != 0:
                _report_client_failure(idx, rc, stderr_paths[idx])
                return EXIT_INCOMPLETE

        try:
            summary = check_history_files(history_paths)
            sched_stats = _collect_schedule_stats(history_paths)
        except BadHistoryError as exc:
            print(f"error: {exc}", file=sys.stderr)
            return EXIT_BAD_HISTORY

        wl_info = summary["workloads"].get(args.workload)
        if wl_info is None:
            print(f"error: checker summary missing workload {args.workload!r}", file=sys.stderr)
            return EXIT_BAD_HISTORY

        elapsed_phase1_s = (
            max(0.001, (phase1_end_ns - t0_ns) / 1_000_000_000.0)
            if phase1_end_ns is not None and phase1_end_ns > t0_ns
            else float(args.duration)
        )
        intended_rate = float(args.clients) * float(args.rate)
        achieved_rate = float(sched_stats["scheduled_ops"]) / elapsed_phase1_s
        # A step counts as achieved when it starts, whatever its outcome; this counts the ones
        # that ended ok.
        ok_rate = float(sched_stats["scheduled_ok"]) / elapsed_phase1_s

        summary["driver"] = {
            "clients": args.clients,
            "rate_per_client": float(args.rate),
            "duration_s": float(args.duration),
            "phase1_elapsed_s": round(elapsed_phase1_s, 4),
            "intended_rate": round(intended_rate, 4),
            "achieved_rate": round(achieved_rate, 4),
            "ok_rate": round(ok_rate, 4),
            "killed_client": kill_client if kill_client in killed_set else None,
            **({"hot_keys": int(args.hot_keys)} if args.workload == "dict_hot" else {}),
            **(
                {"queue_ack": effective_queue_ack}
                if args.workload in ("queue_mpmc", "queue_revisions")
                else {}
            ),
            **sched_stats,
        }
        if args.out is not None:
            (out_dir / "summary.json").write_text(
                json.dumps(summary, indent=2, sort_keys=True) + "\n", encoding="utf-8"
            )

        print(
            _format_result_line(
                args.workload,
                wl_info,
                clients=args.clients,
                duration_s=elapsed_phase1_s,
                intended_rate=intended_rate,
                achieved_rate=achieved_rate,
                ok_rate=ok_rate,
                lateness=sched_stats["lateness_ms"],
                intended_latency=sched_stats["intended_latency_ms"],
                hot_keys=int(args.hot_keys) if args.workload == "dict_hot" else None,
                queue_ack=(
                    effective_queue_ack
                    if args.workload in ("queue_mpmc", "queue_revisions")
                    else None
                ),
            )
        )
        if not summary["ok"]:
            print(json.dumps(summary, indent=2, sort_keys=True), file=sys.stderr)
        return EXIT_CLEAN if summary["ok"] else EXIT_VIOLATIONS
    finally:
        signal.signal(signal.SIGINT, prev_sigint)
        signal.signal(signal.SIGTERM, prev_sigterm)
        _reap_all(procs)
        for fh in stderr_files:
            try:
                fh.close()
            except OSError:
                pass
        if server is not None:
            try:
                server.stop()
            except Exception as exc:
                print(f"warning: shared memory server stop failed: {exc}", file=sys.stderr)
        if owner_adapter is not None:
            try:
                results, close_err = owner_adapter.close_with_report()
                for _kind, mapped, reason in results:
                    if reason is None:
                        print(f"DELETED {mapped}", flush=True)
                    else:
                        print(f"LEFT {mapped}: {reason}", flush=True)
                if close_err is not None:
                    print(
                        f"warning: owner adapter cleanup failed: {_one_line_error(close_err)}",
                        file=sys.stderr,
                    )
            except Exception as exc:
                print(
                    f"warning: owner adapter cleanup failed: {_one_line_error(exc)}",
                    file=sys.stderr,
                )
        if sock_dir is not None:
            shutil.rmtree(sock_dir, ignore_errors=True)
        if scratch_dir is not None:
            shutil.rmtree(scratch_dir, ignore_errors=True)
        if auto_out_dir is not None:
            shutil.rmtree(auto_out_dir, ignore_errors=True)


def _report_client_failure(idx: int, returncode: int | None, stderr_path: Path) -> None:
    detail = ""
    try:
        detail = stderr_path.read_text(encoding="utf-8", errors="replace").strip()
    except OSError:
        pass
    msg = f"error: client {idx} failed with exit code {returncode}"
    if detail:
        msg = f"{msg}\n{detail}"
    print(msg, file=sys.stderr)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="driver.py",
        description="Open-loop multi-process parity driver for comparable data workloads.",
    )
    parser.add_argument(
        "--workloads-dir",
        default=str(_DEFAULT_WORKLOADS_DIR),
        help="Path to crates/rvisor-infra-data/workloads (added to sys.path).",
    )
    parser.add_argument(
        "--adapter",
        choices=("memory-shared", "modal", "rvisor"),
        default="memory-shared",
        help="Target adapter.",
    )
    parser.add_argument(
        "--workload",
        choices=("dict_rw", "dict_hot", "queue_mpmc", "queue_revisions", "future_wakeup"),
        default="dict_rw",
        help="Workload to execute. future_wakeup runs rounds, not the arrival grid: "
        "--clients, --rate and --duration do not apply to it.",
    )
    parser.add_argument(
        "--waiter-counts",
        type=_waiter_counts,
        default=(1, 8, 64),
        metavar="N[,N...]",
        help="future_wakeup: waiters per round, one round each (default: 1,8,64).",
    )
    parser.add_argument(
        "--rounds",
        type=int,
        default=1,
        help="future_wakeup: times to run the --waiter-counts list.",
    )
    parser.add_argument(
        "--future-wait-timeout",
        type=float,
        default=30.0,
        help="future_wakeup: seconds a waiter waits before it counts as a timeout.",
    )
    parser.add_argument(
        "--rtt-pings",
        type=int,
        default=100,
        help="future_wakeup with --adapter rvisor: pings per node for the recorded round-trip "
        "time (0 skips).",
    )
    parser.add_argument(
        "--placement",
        default=None,
        help="future_wakeup: where the service's nodes run, added to the recorded placement.",
    )
    parser.add_argument("--clients", type=int, default=2, help="Number of client processes.")
    parser.add_argument("--rate", type=float, default=20.0, help="Target steps/s per client.")
    parser.add_argument("--duration", type=float, default=5.0, help="Run duration in seconds.")
    parser.add_argument("--seed", type=int, default=1, help="Base PRNG seed.")
    parser.add_argument(
        "--out",
        default=None,
        help="Output directory for JSONL histories and summary.json (must not exist or be empty).",
    )
    parser.add_argument(
        "--namespace",
        default=None,
        help="Run namespace/id for provider object naming (default: random).",
    )
    parser.add_argument(
        "--cleanup-namespace",
        default=None,
        help="Delete provider objects for the given namespace and --workload (--adapter modal only) without running a workload.",
    )
    parser.add_argument(
        "--kill-client",
        type=int,
        default=None,
        help="Client index to SIGKILL mid-run (spot loss).",
    )
    parser.add_argument(
        "--kill-after",
        type=float,
        default=None,
        help="Seconds after t0 before SIGKILLing --kill-client.",
    )
    parser.add_argument(
        "--drain-timeout",
        type=float,
        default=20.0,
        help="Consumer drain timeout in seconds.",
    )
    parser.add_argument("--payload-bytes", type=int, default=64, help="Payload size in bytes.")
    parser.add_argument("--hot-keys", type=int, default=1, help="Number of hot keys for dict_hot.")
    parser.add_argument(
        "--modal-environment",
        default=None,
        help="Optional Modal environment_name for --adapter modal.",
    )
    parser.add_argument(
        "--urls",
        action="append",
        default=[],
        help="Comma-separated or repeated rvisor-infra-data URLs for --adapter rvisor.",
    )
    parser.add_argument(
        "--rvisor-sdk-dir",
        default=str(_DEFAULT_RVISOR_SDK_DIR),
        help="Path to python/src for --adapter rvisor.",
    )
    parser.add_argument(
        "--durable",
        action=argparse.BooleanOptionalAction,
        default=True,
        help="Durability flag for --adapter rvisor.",
    )
    parser.add_argument(
        "--stale-ok",
        action="store_true",
        help="Allow stale reads for --adapter rvisor.",
    )
    parser.add_argument("--timeout", type=float, default=10.0, help="RPC timeout for rvisor.")
    parser.add_argument(
        "--open-timeout", type=float, default=30.0, help="Initial open timeout for rvisor."
    )
    parser.add_argument(
        "--queue-visibility-timeout",
        type=float,
        default=15.0,
        help="Queue visibility timeout in seconds for --adapter rvisor.",
    )
    parser.add_argument(
        "--queue-ack",
        choices=("explicit", "auto"),
        default=None,
        help="Queue removal mode for --adapter rvisor (explicit=claim+ack, auto=one-call auto_ack; default: explicit).",
    )
    parser.add_argument(
        "--hard-timeout-margin",
        type=float,
        default=_DEFAULT_HARD_TIMEOUT_MARGIN_S,
        help=argparse.SUPPRESS,
    )
    parser.add_argument(
        "--shared-fault",
        default=None,
        help=argparse.SUPPRESS,
    )
    parser.add_argument(
        "--_worker-config",
        dest="worker_config",
        default=None,
        help=argparse.SUPPRESS,
    )
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    sys.dont_write_bytecode = True
    os.environ["PYTHONDONTWRITEBYTECODE"] = "1"
    parser = build_parser()
    try:
        args = parser.parse_args(argv)
    except SystemExit as exc:
        return int(exc.code) if isinstance(exc.code, int) else EXIT_BAD_HISTORY
    if args.worker_config is not None:
        return _run_worker(args.worker_config)
    args.invocation = [Path(__file__).name, *(sys.argv[1:] if argv is None else argv)]
    return run_driver(args)


if __name__ == "__main__":
    raise SystemExit(main())
